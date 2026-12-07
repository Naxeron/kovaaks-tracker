//! Self-calibrating Potential v2 scoring engine, live-editable JSON profile/rules,
//! sandboxed formula script hook, and full per-scenario breakdown model.
//!
//! Fits a per-user logit-population skill curve (`logit(pct) = a + b * log10(entries)`),
//! fine-grained scenario name sub-tags (+ custom hot-reloaded rules), and leave-one-out
//! friend-anchored collaborative filtering, plus local score-density (tie walls & leverage),
//! duration normalization (`pts/min`, with unplayed name inference), PB age decay, empirical
//! PB probability from score variance, popularity growth, abort friction, PB readiness,
//! clean score trend, and plateau decay.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;

use chrono::{Local, NaiveDate};
use serde::{Deserialize, Serialize};

use crate::db::{FriendScore, ScenarioRecord, ScoreEventRecord, ScoreRecord};
use crate::formula_expr::{CompiledFormula, FormulaFeatures, normal_cdf, var_idx};
use crate::scoring::{calculate_rank_percentile, clean_aim_type};
use crate::stats::LocalScenarioStats;

pub const POTENTIAL_PROFILE_FILENAME: &str = "potential_profile.json";
pub const POTENTIAL_RULES_FILENAME: &str = "potential_rules.json";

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
fn default_capture_floor() -> f64 {
    0.10
}
fn default_capture_span() -> f64 {
    0.65
}
fn default_capture_scale() -> f64 {
    0.45
}
fn default_tie_wall_min_ahead() -> i64 {
    10
}
fn default_tie_wall_min_any() -> i64 {
    20
}
fn default_tie_wall_add_scale() -> f64 {
    0.35
}
fn default_leverage_scale_pts() -> f64 {
    1500.0
}
fn default_leverage_max_boost() -> f64 {
    0.35
}
fn default_leverage_min_gap_pct() -> f64 {
    0.2
}
fn default_leverage_max_gap_pct() -> f64 {
    10.0
}
fn default_readiness_center() -> f64 {
    0.91
}
fn default_readiness_scale() -> f64 {
    0.08
}
fn default_duration_min_factor() -> f64 {
    0.35
}
fn default_duration_max_factor() -> f64 {
    2.5
}
fn default_aim_resid_prior() -> f64 {
    8.0
}
fn default_friend_overlap_prior() -> f64 {
    20.0
}
fn default_friend_var_floor() -> f64 {
    0.15
}
fn default_pb_age_weight() -> f64 {
    0.10
}
fn default_pb_age_half_life_days() -> f64 {
    90.0
}
fn default_score_prob_weight() -> f64 {
    0.15
}
fn default_popularity_growth_weight() -> f64 {
    0.08
}
fn default_abort_friction_weight() -> f64 {
    0.15
}
fn default_stay_potential_ratio() -> f64 {
    0.75
}
fn default_decay_potential_ratio() -> f64 {
    0.55
}
fn default_min_stay_potential() -> i64 {
    500
}
fn default_max_runs_per_scenario() -> u32 {
    8
}
fn default_cooldown_len() -> usize {
    12
}
fn default_explore_rank_min() -> usize {
    6
}
fn default_explore_rank_max() -> usize {
    35
}

/// Hot-reloadable Smart Autoplay stay/rotate & exploration policy.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AutoplayPolicy {
    /// Stay after a PB if remaining Potential >= `next_pot * stay_potential_ratio`.
    #[serde(default = "default_stay_potential_ratio")]
    pub stay_potential_ratio: f64,

    /// Rotate early on a dry run if remaining Potential < `next_pot * decay_potential_ratio`.
    #[serde(default = "default_decay_potential_ratio")]
    pub decay_potential_ratio: f64,

    /// Minimum remaining Potential required to stay on a scenario after a PB.
    #[serde(default = "default_min_stay_potential")]
    pub min_stay_potential: i64,

    /// Hard cap on consecutive runs on a single scenario before forcing rotation.
    #[serde(default = "default_max_runs_per_scenario")]
    pub max_runs_per_scenario: u32,

    /// Optional live override for `config.autoplay_max_dry_runs` (None uses Settings value).
    #[serde(default)]
    pub max_dry_runs: Option<u32>,

    /// Number of recently rotated-off scenarios held on cooldown.
    #[serde(default = "default_cooldown_len")]
    pub cooldown_len: usize,

    /// Exploration cadence: `0` = off; `N > 0` picks an exploration slot every Nth rotation.
    #[serde(default)]
    pub explore_every_n: u32,

    /// Inclusive 1-based rank window `[explore_rank_min, explore_rank_max]` for exploration picks.
    #[serde(default = "default_explore_rank_min")]
    pub explore_rank_min: usize,

    #[serde(default = "default_explore_rank_max")]
    pub explore_rank_max: usize,
}

impl Default for AutoplayPolicy {
    fn default() -> Self {
        Self {
            stay_potential_ratio: default_stay_potential_ratio(),
            decay_potential_ratio: default_decay_potential_ratio(),
            min_stay_potential: default_min_stay_potential(),
            max_runs_per_scenario: default_max_runs_per_scenario(),
            max_dry_runs: None,
            cooldown_len: default_cooldown_len(),
            explore_every_n: 0,
            explore_rank_min: default_explore_rank_min(),
            explore_rank_max: default_explore_rank_max(),
        }
    }
}

impl AutoplayPolicy {
    pub fn sanitized(mut self) -> Self {
        self.stay_potential_ratio = clean_clamp(self.stay_potential_ratio, 0.10, 2.0, 0.75);
        self.decay_potential_ratio = clean_clamp(self.decay_potential_ratio, 0.05, 1.5, 0.55);
        self.min_stay_potential = self.min_stay_potential.clamp(0, 50_000);
        self.max_runs_per_scenario = self.max_runs_per_scenario.clamp(1, 50);
        self.max_dry_runs = self.max_dry_runs.map(|n| n.clamp(1, 20));
        self.cooldown_len = self.cooldown_len.clamp(1, 100);
        self.explore_every_n = self.explore_every_n.min(50);
        self.explore_rank_min = self.explore_rank_min.clamp(2, 200);
        self.explore_rank_max = self.explore_rank_max.clamp(self.explore_rank_min, 500);
        self
    }
}

/// Declarative hot-reloadable sub-tag rule (matched against scenario name & aim type).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CustomSubtagRule {
    pub tag: String,
    #[serde(default)]
    pub keywords: Vec<String>,
    /// Optional additive shift in logit space (`-2.0..=2.0`) applied when matched.
    #[serde(default)]
    pub logit_bias: f64,
    /// Optional final Potential multiplier (`0.1..=3.0`) applied when matched.
    #[serde(default = "default_one")]
    pub multiplier: f64,
}

impl CustomSubtagRule {
    pub fn sanitized(mut self) -> Self {
        self.tag = self.tag.trim().to_ascii_lowercase();
        self.keywords = self
            .keywords
            .into_iter()
            .map(|k| k.trim().to_ascii_lowercase())
            .filter(|k| !k.is_empty())
            .collect();
        self.logit_bias = clean_clamp(self.logit_bias, -2.0, 2.0, 0.0);
        self.multiplier = clean_clamp(self.multiplier, 0.1, 3.0, 1.0);
        self
    }
}

/// Optional standalone hot-reloadable rules file (`data/potential_rules.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct PotentialRules {
    #[serde(default)]
    pub custom_subtags: Vec<CustomSubtagRule>,
    /// Exact scenario name or `lid` -> final Potential multiplier (`0.0..=3.0`).
    #[serde(default)]
    pub scenario_overrides: HashMap<String, f64>,
}

impl PotentialRules {
    pub fn sanitized(mut self) -> Self {
        self.custom_subtags = self
            .custom_subtags
            .into_iter()
            .map(CustomSubtagRule::sanitized)
            .filter(|r| !r.tag.is_empty() && !r.keywords.is_empty())
            .collect();
        self.scenario_overrides = self
            .scenario_overrides
            .into_iter()
            .filter(|(k, _)| !k.trim().is_empty())
            .map(|(k, v)| (k, clean_clamp(v, 0.0, 3.0, 1.0)))
            .collect();
        self
    }

    pub fn is_empty(&self) -> bool {
        self.custom_subtags.is_empty() && self.scenario_overrides.is_empty()
    }
}

/// Load `data_dir/potential_rules.json` if present (missing file -> empty default).
pub fn load_potential_rules(path: &Path) -> Result<PotentialRules, String> {
    match fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str::<PotentialRules>(&raw)
            .map(PotentialRules::sanitized)
            .map_err(|e| format!("Invalid {}: {e}", path.display())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(PotentialRules::default()),
        Err(err) => Err(format!("Could not read {}: {err}", path.display())),
    }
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

    /// Optional short description of the latest live edit (shown in the hot-reload toast & ledger).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,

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

    /// Scale Potential toward points-per-minute when local CSV or inferred scenario duration is known.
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

    // --- Curve shape knobs (previously hardcoded in Rust, now live-tunable) ---
    #[serde(default = "default_capture_floor")]
    pub capture_floor: f64,

    #[serde(default = "default_capture_span")]
    pub capture_span: f64,

    #[serde(default = "default_capture_scale")]
    pub capture_scale: f64,

    #[serde(default = "default_tie_wall_min_ahead")]
    pub tie_wall_min_ahead: i64,

    #[serde(default = "default_tie_wall_min_any")]
    pub tie_wall_min_any: i64,

    #[serde(default = "default_tie_wall_add_scale")]
    pub tie_wall_add_scale: f64,

    #[serde(default = "default_leverage_scale_pts")]
    pub leverage_scale_pts: f64,

    #[serde(default = "default_leverage_max_boost")]
    pub leverage_max_boost: f64,

    #[serde(default = "default_leverage_min_gap_pct")]
    pub leverage_min_gap_pct: f64,

    #[serde(default = "default_leverage_max_gap_pct")]
    pub leverage_max_gap_pct: f64,

    #[serde(default = "default_readiness_center")]
    pub readiness_center: f64,

    #[serde(default = "default_readiness_scale")]
    pub readiness_scale: f64,

    #[serde(default = "default_duration_min_factor")]
    pub duration_min_factor: f64,

    #[serde(default = "default_duration_max_factor")]
    pub duration_max_factor: f64,

    #[serde(default = "default_aim_resid_prior")]
    pub aim_resid_prior: f64,

    #[serde(default = "default_friend_overlap_prior")]
    pub friend_overlap_prior: f64,

    #[serde(default = "default_friend_var_floor")]
    pub friend_var_floor: f64,

    // --- New predictive signals ---
    /// Boost for stale leaderboard PBs (`scores.user_date` age) reflecting skill growth since PB.
    #[serde(default = "default_pb_age_weight")]
    pub pb_age_weight: f64,

    /// Half-life scale in days for PB-age saturation (`1 - exp(-age_days / half_life)`).
    #[serde(default = "default_pb_age_half_life_days")]
    pub pb_age_half_life_days: f64,

    /// Blend weight (0.0..=1.0) for empirical `P(next_score > PB)` from recent score distribution.
    #[serde(default = "default_score_prob_weight")]
    pub score_prob_weight: f64,

    /// Weight (0.0..=1.0) for growing scenarios (`popularity_trend` / `new_entries_24h` compounding pts).
    #[serde(default = "default_popularity_growth_weight")]
    pub popularity_growth_weight: f64,

    /// Discount weight (0.0..=1.0) for scenarios with high local abort/restart rate.
    #[serde(default = "default_abort_friction_weight")]
    pub abort_friction_weight: f64,

    /// Optional discount/boost weight (`-0.5..=0.5`) for friend prediction dispersion on a scenario.
    #[serde(default)]
    pub friend_dispersion_weight: f64,

    /// Infer duration from scenario names (`15s`, `30s`, `3 min`, etc.) when no CSV duration exists.
    #[serde(default = "default_true")]
    pub infer_unplayed_duration: bool,

    // --- Hot-reloadable Smart Autoplay policy & inline rule overrides ---
    #[serde(default)]
    pub autoplay: AutoplayPolicy,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_subtags: Vec<CustomSubtagRule>,

    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub scenario_overrides: HashMap<String, f64>,
}

impl Default for PotentialProfile {
    fn default() -> Self {
        Self {
            name: default_profile_name(),
            note: None,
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
            capture_floor: default_capture_floor(),
            capture_span: default_capture_span(),
            capture_scale: default_capture_scale(),
            tie_wall_min_ahead: default_tie_wall_min_ahead(),
            tie_wall_min_any: default_tie_wall_min_any(),
            tie_wall_add_scale: default_tie_wall_add_scale(),
            leverage_scale_pts: default_leverage_scale_pts(),
            leverage_max_boost: default_leverage_max_boost(),
            leverage_min_gap_pct: default_leverage_min_gap_pct(),
            leverage_max_gap_pct: default_leverage_max_gap_pct(),
            readiness_center: default_readiness_center(),
            readiness_scale: default_readiness_scale(),
            duration_min_factor: default_duration_min_factor(),
            duration_max_factor: default_duration_max_factor(),
            aim_resid_prior: default_aim_resid_prior(),
            friend_overlap_prior: default_friend_overlap_prior(),
            friend_var_floor: default_friend_var_floor(),
            pb_age_weight: default_pb_age_weight(),
            pb_age_half_life_days: default_pb_age_half_life_days(),
            score_prob_weight: default_score_prob_weight(),
            popularity_growth_weight: default_popularity_growth_weight(),
            abort_friction_weight: default_abort_friction_weight(),
            friend_dispersion_weight: 0.0,
            infer_unplayed_duration: default_true(),
            autoplay: AutoplayPolicy::default(),
            custom_subtags: Vec::new(),
            scenario_overrides: HashMap::new(),
        }
    }
}

impl PotentialProfile {
    /// Sanitize all numeric fields to finite, safe ranges.
    pub fn sanitized(mut self) -> Self {
        if self.name.trim().is_empty() {
            self.name = default_profile_name();
        }
        self.note = self.note.and_then(|n| {
            let trimmed = n.trim();
            (!trimmed.is_empty()).then(|| trimmed.chars().take(200).collect())
        });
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

        self.capture_floor = clean_clamp(self.capture_floor, 0.01, 0.60, 0.10);
        self.capture_span = clean_clamp(
            self.capture_span,
            0.05,
            (1.0 - self.capture_floor).max(0.05),
            0.65,
        );
        self.capture_scale = clean_clamp(self.capture_scale, 0.10, 2.0, 0.45);
        self.tie_wall_min_ahead = self.tie_wall_min_ahead.clamp(1, 5_000);
        self.tie_wall_min_any = self.tie_wall_min_any.clamp(2, 10_000);
        self.tie_wall_add_scale = clean_clamp(self.tie_wall_add_scale, 0.0, 1.5, 0.35);
        self.leverage_scale_pts = clean_clamp(self.leverage_scale_pts, 100.0, 20_000.0, 1500.0);
        self.leverage_max_boost = clean_clamp(self.leverage_max_boost, 0.0, 1.0, 0.35);
        self.leverage_min_gap_pct = clean_clamp(self.leverage_min_gap_pct, 0.01, 5.0, 0.2);
        self.leverage_max_gap_pct = clean_clamp(
            self.leverage_max_gap_pct,
            self.leverage_min_gap_pct + 0.1,
            50.0,
            10.0,
        );
        self.readiness_center = clean_clamp(self.readiness_center, 0.70, 0.99, 0.91);
        self.readiness_scale = clean_clamp(self.readiness_scale, 0.02, 0.30, 0.08);
        self.duration_min_factor = clean_clamp(self.duration_min_factor, 0.10, 1.0, 0.35);
        self.duration_max_factor = clean_clamp(self.duration_max_factor, 1.0, 5.0, 2.5);
        self.aim_resid_prior = clean_clamp(self.aim_resid_prior, 1.0, 100.0, 8.0);
        self.friend_overlap_prior = clean_clamp(self.friend_overlap_prior, 1.0, 200.0, 20.0);
        self.friend_var_floor = clean_clamp(self.friend_var_floor, 0.01, 2.0, 0.15);

        self.pb_age_weight = clean_clamp(self.pb_age_weight, 0.0, 1.0, 0.10);
        self.pb_age_half_life_days = clean_clamp(self.pb_age_half_life_days, 7.0, 730.0, 90.0);
        self.score_prob_weight = clean_clamp(self.score_prob_weight, 0.0, 1.0, 0.15);
        self.popularity_growth_weight = clean_clamp(self.popularity_growth_weight, 0.0, 1.0, 0.08);
        self.abort_friction_weight = clean_clamp(self.abort_friction_weight, 0.0, 1.0, 0.15);
        self.friend_dispersion_weight = clean_clamp(self.friend_dispersion_weight, -0.5, 0.5, 0.0);

        self.autoplay = self.autoplay.sanitized();
        self.custom_subtags = self
            .custom_subtags
            .into_iter()
            .map(CustomSubtagRule::sanitized)
            .filter(|r| !r.tag.is_empty() && !r.keywords.is_empty())
            .collect();
        self.scenario_overrides = self
            .scenario_overrides
            .into_iter()
            .filter(|(k, _)| !k.trim().is_empty())
            .map(|(k, v)| (k, clean_clamp(v, 0.0, 3.0, 1.0)))
            .collect();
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

    /// Deterministic 16-hex-char content hash across profile parameters + optional formula & rules
    /// so every logged `score_events` row is cleanly attributed to its exact model version.
    pub fn content_hash(&self, formula_src: Option<&str>, rules: Option<&PotentialRules>) -> String {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mix = |hash: &mut u64, bytes: &[u8]| {
            for &b in bytes {
                *hash ^= u64::from(b);
                *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        };
        let mut stripped = self.clone().sanitized();
        // Exclude display-only `note` so adding/editing notes doesn't split identical configs
        // unnecessarily, while keeping `name` + every numeric/rule/autoplay parameter hashed.
        stripped.note = None;
        if let Ok(json) = serde_json::to_string(&stripped) {
            mix(&mut h, json.as_bytes());
        }
        if let Some(src) = formula_src {
            mix(&mut h, b"|formula|");
            mix(&mut h, src.trim().as_bytes());
        }
        if let Some(r) = rules
            && !r.is_empty()
            && let Ok(rjson) = serde_json::to_string(r)
        {
            mix(&mut h, b"|rules|");
            mix(&mut h, rjson.as_bytes());
        }
        format!("{h:016x}")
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

/// Expected fraction of a played scenario's target gap captured on a single clean run (default shape).
pub fn played_capture_probability(logit_gap: f64, center: f64) -> f64 {
    played_capture_probability_curved(
        logit_gap,
        center,
        default_capture_floor(),
        default_capture_span(),
        default_capture_scale(),
    )
}

/// Parameterized played single-run capture probability curve.
pub fn played_capture_probability_curved(
    logit_gap: f64,
    center: f64,
    floor: f64,
    span: f64,
    scale: f64,
) -> f64 {
    let s = scale.max(0.05);
    (floor + span * sigmoid((logit_gap - center) / s)).clamp(0.01, 1.0)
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
                    let pred = gap
                        * played_capture_probability_curved(
                            dl,
                            c,
                            base.capture_floor,
                            base.capture_span,
                            base.capture_scale,
                        );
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
                raw_gap
                    * played_capture_probability_curved(
                        dl,
                        cal_center,
                        base.capture_floor,
                        base.capture_span,
                        base.capture_scale,
                    )
            };
            (gain - pred).abs()
        })
        .sum();

    let mut calibrated = base.clone();
    calibrated.name = "Calibrated Climb".to_string();
    calibrated.note = Some(format!(
        "Auto-calibrated on {total_runs} runs (unpl {:.0}%, center +{cal_center:.2})",
        cal_unpl * 100.0
    ));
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

/// Summary of the fitted per-user logit-population skill curve (for the Inspector footer & live state).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PotentialBreakdown {
    pub final_potential: i64,
    pub is_unplayed: bool,
    pub is_unsynced_played: bool,
    pub current_pct: Option<f64>,
    pub pop_curve_pct: f64,
    pub aim_subtag_pct: f64,
    pub friend_anchor_pct: Option<f64>,
    pub friend_anchor_count: u16,
    #[serde(default)]
    pub friend_dispersion: Option<f64>,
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
    #[serde(default)]
    pub duration_inferred: bool,
    pub duration_factor: f64,
    pub readiness_ratio: Option<f64>,
    pub readiness_factor: f64,
    pub trend_factor: f64,
    pub plateau_factor: f64,
    #[serde(default)]
    pub pb_age_days: Option<f64>,
    #[serde(default = "default_one")]
    pub pb_age_factor: f64,
    #[serde(default)]
    pub recent_score_mean: Option<f64>,
    #[serde(default)]
    pub recent_score_std: Option<f64>,
    #[serde(default)]
    pub pb_zscore: Option<f64>,
    #[serde(default)]
    pub empirical_pb_prob: Option<f64>,
    #[serde(default)]
    pub abort_rate: Option<f64>,
    #[serde(default = "default_one")]
    pub abort_factor: f64,
    #[serde(default = "default_one")]
    pub popularity_factor: f64,
    #[serde(default)]
    pub used_custom_formula: bool,
    pub runs_since_pb: u32,
    pub clean_runs: u32,
    pub true_pb_score: Option<f64>,
    pub matched_subtags: Vec<String>,
}

impl PotentialBreakdown {
    /// Concise 1-line summary for cell hover tooltips.
    pub fn short_summary(&self) -> String {
        if self.is_unsynced_played {
            return "Score not synced yet — refresh to calculate Potential".to_string();
        }
        let mut parts = Vec::with_capacity(6);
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
            let tag = if self.duration_inferred { "~" } else { "" };
            parts.push(format!("{tag}{d:.0}s (×{:.2}/m)", self.duration_factor));
        }
        if let Some(age) = self.pb_age_days
            && age >= 60.0
            && self.pb_age_factor > 1.01
        {
            parts.push(format!("PB {:.0}d old", age));
        }
        if self.plateau_factor < 0.995 {
            parts.push(format!("Plateau ×{:.2}", self.plateau_factor));
        }
        if self.used_custom_formula {
            parts.push("Custom expr".to_string());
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
    formula: Option<Arc<CompiledFormula>>,
    rules: Option<Arc<PotentialRules>>,
    reference_date: NaiveDate,
    n_played: usize,
    global_pct_sum: f64,
    aim_pct_sum: HashMap<&'static str, f64>,
    aim_pct_cnt: HashMap<&'static str, usize>,
    aim_resid_sum: HashMap<&'static str, f64>,
    aim_resid_cnt: HashMap<&'static str, usize>,
    tag_resid_sum: HashMap<String, f64>,
    tag_resid_cnt: HashMap<String, usize>,
    friend_stats: HashMap<String, FriendStats>,
    played_logits: HashMap<String, (f64, f64, f64)>, // lid -> (actual_pct, actual_logit, pop_base_logit)
}

impl PotentialModel {
    /// Fit all self-calibrating curves using the profile only (backward-compatible entry point).
    pub fn fit(
        scenarios: &[ScenarioRecord],
        scores: &HashMap<String, ScoreRecord>,
        profile: PotentialProfile,
    ) -> Self {
        Self::fit_with_extras(scenarios, scores, profile, None, None)
    }

    /// Fit all self-calibrating curves with optional hot-reloaded formula script & custom rules.
    pub fn fit_with_extras(
        scenarios: &[ScenarioRecord],
        scores: &HashMap<String, ScoreRecord>,
        profile: PotentialProfile,
        formula: Option<Arc<CompiledFormula>>,
        rules: Option<Arc<PotentialRules>>,
    ) -> Self {
        let profile = profile.sanitized();
        let all_custom_rules = collect_custom_rules(&profile, rules.as_deref());

        // Pass 1: Collect played observations.
        struct PlayedObs<'a> {
            lid: &'a str,
            aim: &'static str,
            tags: Vec<String>,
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
                let (tags, _, _) =
                    extract_all_subtags(&sc.name, sc.aim_type.as_deref(), &all_custom_rules);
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
        let mut tag_resid_sum: HashMap<String, f64> = HashMap::new();
        let mut tag_resid_cnt: HashMap<String, usize> = HashMap::new();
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
            for tag in &o.tags {
                *tag_resid_sum.entry(tag.clone()).or_insert(0.0) += resid;
                *tag_resid_cnt.entry(tag.clone()).or_insert(0) += 1;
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
            formula,
            rules,
            reference_date: Local::now().date_naive(),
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

    /// Override the reference calendar date used for PB-age decay (helpful for deterministic tests/backtests).
    pub fn with_reference_date(mut self, date: NaiveDate) -> Self {
        self.reference_date = date;
        self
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
            pb_age_factor: 1.0,
            abort_factor: 1.0,
            popularity_factor: 1.0,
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
        let custom_rules = collect_custom_rules(&self.profile, self.rules.as_deref());
        let (tags, custom_logit_bias, custom_tag_mult) =
            extract_all_subtags(&sc.name, sc.aim_type.as_deref(), &custom_rules);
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
            let aim_adj = asum / (ac as f64 + self.profile.aim_resid_prior);
            base_logit += pop_w * aim_adj;
        }

        if self.profile.subtag_weight > 0.0 && !tags.is_empty() && self.n_played >= 5 {
            let mut sum_tag_adj = 0.0;
            for tag in &tags {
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
        base_logit += custom_logit_bias;
        bd.aim_subtag_pct = sigmoid(base_logit) * 100.0;

        // 4. Friend-anchored collaborative filtering in logit space (strict LOO) + dispersion.
        let mut nw = 0.0;
        let mut dw = 0.0;
        let mut nw_sq = 0.0;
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
                let w = (n_other as f64 / (n_other as f64 + self.profile.friend_overlap_prior))
                    / (st.var_logit + self.profile.friend_var_floor);
                nw += w * est_l;
                nw_sq += w * est_l * est_l;
                dw += w;
                anchor_cnt = anchor_cnt.saturating_add(1);
            }
        }
        bd.friend_anchor_count = anchor_cnt;
        let final_logit = if dw > 0.0 {
            let mean_l = nw / dw;
            bd.friend_anchor_pct = Some(sigmoid(mean_l) * 100.0);
            if anchor_cnt >= 2 {
                let var_l = (nw_sq / dw - mean_l * mean_l).max(0.0);
                bd.friend_dispersion = Some(var_l.sqrt());
            }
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

        // 5b. Single-run capture probability (`E[pts/run]`) in logit space,
        //     optionally blended with empirical P(next_score > PB) from clean recent runs.
        let api_pb_score = valid_user
            .and_then(|u| parse_score_number(&u.score))
            .filter(|&v| v > 0.0 && v.is_finite());
        let local_best = lstats
            .and_then(|ls| ls.best_score)
            .filter(|&v| v > 0.0 && v.is_finite());
        let true_pb = match (local_best, api_pb_score) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        bd.true_pb_score = true_pb;

        if !unplayed
            && let (Some(ls), Some(pb)) = (lstats, true_pb)
            && let Some((mean, std, z, prob)) =
                compute_score_distribution(&ls.clean_recent_scores, pb)
        {
            bd.recent_score_mean = Some(mean);
            bd.recent_score_std = Some(std);
            bd.pb_zscore = Some(z);
            bd.empirical_pb_prob = Some(prob);
        }

        let cap_w = self.profile.played_capture_weight;
        if unplayed {
            bd.capture_factor = 1.0 - cap_w + cap_w * self.profile.unplayed_capture_rate;
        } else if let Some(cur_pct) = bd.current_pct {
            let d_logit = final_logit - logit(cur_pct / 100.0);
            bd.logit_gap = Some(d_logit);
            let mut raw_cap = played_capture_probability_curved(
                d_logit,
                self.profile.capture_logit_center,
                self.profile.capture_floor,
                self.profile.capture_span,
                self.profile.capture_scale,
            );
            if self.profile.score_prob_weight > 0.0
                && let Some(emp_prob) = bd.empirical_pb_prob
            {
                let sw = self.profile.score_prob_weight;
                raw_cap = (1.0 - sw) * raw_cap + sw * emp_prob;
            }
            bd.capture_factor = 1.0 - cap_w + cap_w * raw_cap;
        }
        base_potential *= bd.capture_factor;

        // 6. Tie-wall & multi-friend local score-leverage signals from cached friend scores (played only).
        if let Some(u) = valid_user
            && let Some(user_score_num) = parse_score_number(&u.score)
            && user_score_num > 0.0
        {
            let mut tie_ahead_span = 0i64;
            let mut tie_any_span = 0i64;
            let mut above_slopes: Vec<(f64, f64)> = Vec::new(); // (score_gap_pct, pts_per_1pct)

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
                    if gap_pct >= self.profile.leverage_min_gap_pct
                        && gap_pct <= self.profile.leverage_max_gap_pct
                    {
                        let pts_per_1pct = (u.rank - f.rank) as f64 / gap_pct;
                        above_slopes.push((gap_pct, pts_per_1pct));
                    }
                }
            }

            let effective_tie_span = if tie_ahead_span >= self.profile.tie_wall_min_ahead {
                tie_ahead_span
            } else if tie_any_span >= self.profile.tie_wall_min_any {
                tie_any_span / 2
            } else {
                0
            };
            if effective_tie_span >= self.profile.tie_wall_min_ahead
                && self.profile.tie_wall_weight > 0.0
            {
                bd.tie_wall_ranks = effective_tie_span;
                let tie_floor = (effective_tie_span as f64 * self.profile.tie_wall_weight).min(headroom);
                let boosted = (base_potential + tie_floor * self.profile.tie_wall_add_scale)
                    .max(tie_floor)
                    .min(headroom);
                bd.tie_wall_bonus = (boosted - base_potential).round_ties_even().max(0.0) as i64;
                base_potential = boosted;
            }

            if !above_slopes.is_empty() {
                above_slopes.sort_by(|a, b| a.0.total_cmp(&b.0));
                // Inverse-gap weighted average across up to 3 closest friends above user score.
                let mut w_sum = 0.0;
                let mut val_sum = 0.0;
                for &(gap, slope) in above_slopes.iter().take(3) {
                    let w = 1.0 / (gap + 0.25);
                    w_sum += w;
                    val_sum += w * slope;
                }
                let pts_per_1pct = if w_sum > 0.0 {
                    val_sum / w_sum
                } else {
                    above_slopes[0].1
                };
                bd.leverage_pts_per_1pct = Some(pts_per_1pct);
                if self.profile.leverage_weight > 0.0 {
                    let norm = ((pts_per_1pct / self.profile.leverage_scale_pts).ln_1p() / 1.2)
                        .clamp(0.0, 1.0);
                    bd.leverage_factor =
                        1.0 + self.profile.leverage_weight * norm * self.profile.leverage_max_boost;
                }
            }
        }

        // 6b. PB age signal (stale PBs on played scenarios reflect untapped skill growth).
        if let Some(u) = valid_user
            && let Some(age_days) = parse_pb_age_days(&u.date, self.reference_date)
        {
            bd.pb_age_days = Some(age_days);
            if self.profile.pb_age_weight > 0.0 && age_days > 1.0 {
                let sat = 1.0 - (-age_days / self.profile.pb_age_half_life_days).exp();
                bd.pb_age_factor = (1.0 + self.profile.pb_age_weight * sat).clamp(1.0, 2.0);
            }
        }

        // 6c. Popularity growth signal (growing scenarios yield passive compounding points).
        if self.profile.popularity_growth_weight > 0.0
            && (sc.popularity_trend > 0.0 || sc.new_entries_24h > 0)
        {
            let trend_signal = (sc.popularity_trend.max(0.0) / 1.5).clamp(0.0, 1.0);
            let daily_signal = if sc.entries > 0 {
                ((sc.new_entries_24h.max(0) as f64 / sc.entries as f64) * 50.0).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let growth = (0.65 * trend_signal + 0.35 * daily_signal).clamp(0.0, 1.0);
            bd.popularity_factor = 1.0 + self.profile.popularity_growth_weight * growth;
        }

        // 6d. Optional friend dispersion modifier.
        if self.profile.friend_dispersion_weight.abs() > 1e-6
            && let Some(disp) = bd.friend_dispersion
        {
            let norm_disp = (disp / 1.0).clamp(0.0, 1.5);
            // Negative weight penalizes high-variance RNG scenarios; positive encourages exploration.
            let disp_mult = (1.0 + self.profile.friend_dispersion_weight * norm_disp).clamp(0.6, 1.4);
            base_potential *= disp_mult;
        }

        // 7. Clean local stats modifiers (plateau, PB readiness, trend, abort friction, duration pts/min).
        if let Some(ls) = lstats {
            bd.clean_runs = ls.pb_observations;
            bd.duration_secs = ls.median_duration_secs;

            let total_attempts = ls.count.saturating_add(ls.aborted_count);
            if total_attempts >= 3 && ls.aborted_count > 0 {
                let rate = (ls.aborted_count as f64 / total_attempts as f64).clamp(0.0, 0.95);
                bd.abort_rate = Some(rate);
                if self.profile.abort_friction_weight > 0.0 {
                    bd.abort_factor =
                        (1.0 - self.profile.abort_friction_weight * rate).clamp(0.4, 1.0);
                }
            }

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

                // PB Readiness: clean recent median / true PB.
                if ls.recent_sample_count >= 3
                    && let (Some(med), Some(best)) = (ls.recent_median_score, true_pb)
                    && best > 0.0
                    && med.is_finite()
                {
                    let ratio = (med / best).clamp(0.0, 1.2);
                    bd.readiness_ratio = Some(ratio);
                    if self.profile.readiness_weight > 0.0 {
                        let delta = ((ratio - self.profile.readiness_center)
                            / self.profile.readiness_scale)
                            .clamp(-1.0, 1.0);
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
        }

        // Unplayed (or no-CSV-duration) name-based duration inference.
        if bd.duration_secs.is_none()
            && self.profile.infer_unplayed_duration
            && let Some(inferred) = infer_duration_secs_from_name(&sc.name)
        {
            bd.duration_secs = Some(inferred);
            bd.duration_inferred = true;
        }

        // Duration normalization (pts per reference minute).
        if self.profile.duration_normalize
            && let Some(dur) = bd.duration_secs
            && dur >= 3.0
            && dur.is_finite()
        {
            bd.duration_factor = (self.profile.reference_duration_secs / dur)
                .clamp(self.profile.duration_min_factor, self.profile.duration_max_factor);
        }

        // 8. Final priority score (with optional declarative override / custom formula script).
        let override_mult = lookup_scenario_override(&self.profile, self.rules.as_deref(), sc)
            * custom_tag_mult;
        let adjusted_pts = (base_potential
            * bd.leverage_factor
            * bd.plateau_factor
            * bd.readiness_factor
            * bd.trend_factor
            * bd.pb_age_factor
            * bd.popularity_factor
            * bd.abort_factor)
            .min(headroom);
        let default_final_val = adjusted_pts * bd.duration_factor * override_mult;

        let effective_val = if let Some(ref formula) = self.formula {
            let features =
                build_formula_features(sc, &bd, check_rank, headroom, raw_gap, default_final_val);
            match formula.eval(&features) {
                Ok(v) if v.is_finite() => {
                    bd.used_custom_formula = true;
                    v.max(0.0)
                }
                _ => default_final_val,
            }
        } else {
            default_final_val
        };

        bd.final_potential = if effective_val > 0.0 {
            let max_cap = (headroom * bd.duration_factor.max(1.0) * override_mult.max(1.0))
                .ceil() as i64;
            (effective_val.round_ties_even() as i64).clamp(1, max_cap.max(1))
        } else {
            0
        };

        bd
    }
}

fn build_formula_features(
    sc: &ScenarioRecord,
    bd: &PotentialBreakdown,
    rank: i64,
    headroom: f64,
    raw_gap: f64,
    default_potential: f64,
) -> FormulaFeatures {
    let mut f = FormulaFeatures::default();
    let entries_f = sc.entries.max(0) as f64;
    f.set(var_idx::ENTRIES, entries_f);
    f.set(var_idx::LOG_ENTRIES, (sc.entries.max(1) as f64).log10());
    f.set(var_idx::RANK, rank as f64);
    f.set(var_idx::IS_UNPLAYED, if bd.is_unplayed { 1.0 } else { 0.0 });
    f.set(var_idx::CURRENT_PCT, bd.current_pct.unwrap_or(0.0));
    f.set(var_idx::HEADROOM, headroom);
    f.set(var_idx::PLAYS, sc.plays.max(0) as f64);
    f.set(
        var_idx::PLAYS_PER_ENTRY,
        if sc.entries > 0 && sc.plays > 0 {
            sc.plays as f64 / sc.entries as f64
        } else {
            0.0
        },
    );
    f.set(var_idx::POP_CURVE_PCT, bd.pop_curve_pct);
    f.set(var_idx::AIM_SUBTAG_PCT, bd.aim_subtag_pct);
    f.set(
        var_idx::HAS_FRIEND_ANCHOR,
        if bd.friend_anchor_pct.is_some() { 1.0 } else { 0.0 },
    );
    f.set(
        var_idx::FRIEND_ANCHOR_PCT,
        bd.friend_anchor_pct.unwrap_or(bd.aim_subtag_pct),
    );
    f.set(var_idx::FRIEND_ANCHOR_COUNT, bd.friend_anchor_count as f64);
    f.set(var_idx::FRIEND_DISPERSION, bd.friend_dispersion.unwrap_or(0.0));
    f.set(var_idx::EXPECTED_PCT, bd.expected_pct);
    f.set(var_idx::TARGET_RANK, bd.target_rank as f64);
    f.set(var_idx::RAW_GAP, raw_gap);
    f.set(var_idx::BASE_GAIN_PTS, bd.base_gain_pts as f64);
    f.set(var_idx::LOGIT_GAP, bd.logit_gap.unwrap_or(0.0));
    f.set(var_idx::CAPTURE_FACTOR, bd.capture_factor);
    f.set(var_idx::TIE_WALL_RANKS, bd.tie_wall_ranks as f64);
    f.set(var_idx::TIE_WALL_BONUS, bd.tie_wall_bonus as f64);
    f.set(
        var_idx::HAS_LEVERAGE,
        if bd.leverage_pts_per_1pct.is_some() { 1.0 } else { 0.0 },
    );
    f.set(
        var_idx::LEVERAGE_PTS_PER_1PCT,
        bd.leverage_pts_per_1pct.unwrap_or(0.0),
    );
    f.set(var_idx::LEVERAGE_FACTOR, bd.leverage_factor);
    f.set(
        var_idx::HAS_DURATION,
        if bd.duration_secs.is_some() { 1.0 } else { 0.0 },
    );
    f.set(var_idx::DURATION_SECS, bd.duration_secs.unwrap_or(60.0));
    f.set(var_idx::DURATION_FACTOR, bd.duration_factor);
    f.set(var_idx::POPULARITY_TREND, sc.popularity_trend);
    f.set(var_idx::NEW_ENTRIES_24H, sc.new_entries_24h as f64);
    f.set(var_idx::POPULARITY_FACTOR, bd.popularity_factor);
    f.set(var_idx::CLEAN_RUNS, bd.clean_runs as f64);
    f.set(var_idx::RUNS_SINCE_PB, bd.runs_since_pb as f64);
    f.set(var_idx::PLATEAU_FACTOR, bd.plateau_factor);
    f.set(
        var_idx::HAS_READINESS,
        if bd.readiness_ratio.is_some() { 1.0 } else { 0.0 },
    );
    f.set(var_idx::READINESS_RATIO, bd.readiness_ratio.unwrap_or(0.91));
    f.set(var_idx::READINESS_FACTOR, bd.readiness_factor);
    f.set(var_idx::TREND_FACTOR, bd.trend_factor);
    f.set(
        var_idx::HAS_PB_AGE,
        if bd.pb_age_days.is_some() { 1.0 } else { 0.0 },
    );
    f.set(var_idx::PB_AGE_DAYS, bd.pb_age_days.unwrap_or(0.0));
    f.set(var_idx::PB_AGE_FACTOR, bd.pb_age_factor);
    f.set(
        var_idx::HAS_SCORE_STATS,
        if bd.empirical_pb_prob.is_some() { 1.0 } else { 0.0 },
    );
    let mean = bd.recent_score_mean.unwrap_or(0.0);
    let std = bd.recent_score_std.unwrap_or(0.0);
    f.set(var_idx::RECENT_SCORE_MEAN, mean);
    f.set(var_idx::RECENT_SCORE_STD, std);
    f.set(
        var_idx::SCORE_CV,
        if mean > 1e-6 { std / mean } else { 0.0 },
    );
    f.set(var_idx::PB_ZSCORE, bd.pb_zscore.unwrap_or(0.0));
    f.set(var_idx::EMPIRICAL_PB_PROB, bd.empirical_pb_prob.unwrap_or(0.0));
    f.set(var_idx::ABORT_RATE, bd.abort_rate.unwrap_or(0.0));
    f.set(var_idx::ABORT_FACTOR, bd.abort_factor);
    f.set(var_idx::DEFAULT_POTENTIAL, default_potential);
    f.tags = bd.matched_subtags.clone();
    f
}

fn collect_custom_rules<'a>(
    profile: &'a PotentialProfile,
    external: Option<&'a PotentialRules>,
) -> Vec<&'a CustomSubtagRule> {
    let mut out = Vec::with_capacity(
        profile.custom_subtags.len() + external.map_or(0, |r| r.custom_subtags.len()),
    );
    for r in &profile.custom_subtags {
        out.push(r);
    }
    if let Some(ext) = external {
        for r in &ext.custom_subtags {
            out.push(r);
        }
    }
    out
}

fn lookup_scenario_override(
    profile: &PotentialProfile,
    external: Option<&PotentialRules>,
    sc: &ScenarioRecord,
) -> f64 {
    if let Some(&v) = profile
        .scenario_overrides
        .get(&sc.lid)
        .or_else(|| profile.scenario_overrides.get(&sc.name))
    {
        return clean_clamp(v, 0.0, 3.0, 1.0);
    }
    if let Some(ext) = external
        && let Some(&v) = ext
            .scenario_overrides
            .get(&sc.lid)
            .or_else(|| ext.scenario_overrides.get(&sc.name))
    {
        return clean_clamp(v, 0.0, 3.0, 1.0);
    }
    1.0
}

/// Parse PB calendar age in days from KovaaK's `YYYY-MM-DD` or ISO timestamp string.
pub fn parse_pb_age_days(date_str: &str, ref_date: NaiveDate) -> Option<f64> {
    let trimmed = date_str.trim();
    if trimmed.len() < 10 {
        return None;
    }
    let date_part = &trimmed[..10];
    let parsed = NaiveDate::parse_from_str(date_part, "%Y-%m-%d").ok()?;
    let days = (ref_date - parsed).num_days();
    Some(days.max(0) as f64)
}

/// Compute `(mean, sample_std, zscore_to_pb, empirical_pb_prob)` from >= 3 clean recent scores.
pub fn compute_score_distribution(
    clean_scores: &[f64],
    true_pb: f64,
) -> Option<(f64, f64, f64, f64)> {
    if !true_pb.is_finite() || true_pb <= 0.0 {
        return None;
    }
    let vals: Vec<f64> = clean_scores
        .iter()
        .copied()
        .filter(|v| v.is_finite() && *v > 0.0)
        .collect();
    if vals.len() < 3 {
        return None;
    }
    let n = vals.len() as f64;
    let mean = vals.iter().sum::<f64>() / n;
    let var = vals.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1.0);
    let std = var.sqrt();
    if std <= 1e-6 || !std.is_finite() {
        return None;
    }
    let z = ((true_pb - mean) / std).clamp(-4.0, 6.0);
    let prob = (1.0 - normal_cdf(z)).clamp(0.01, 0.95);
    Some((mean, std, z, prob))
}

/// Infer scenario duration in seconds from explicit duration tokens in its name
/// (e.g., `"30s"`, `"15sec"`, `"2 min"`, `"3m"`, `"endurance"`), avoiding false positives
/// like `"1w6ts"`, `"S5"`, `"50cm"`, `"180"`, or `"360"`.
pub fn infer_duration_secs_from_name(name: &str) -> Option<f64> {
    let lower = name.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        if bytes[i].is_ascii_digit() && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric()) {
            let num_start = i;
            while i < len && bytes[i].is_ascii_digit() {
                i += 1;
            }
            let num_end = i;
            let val: f64 = lower[num_start..num_end].parse().ok()?;

            // Skip optional single whitespace between number and unit (e.g. "3 min", "30 sec").
            let mut unit_start = num_end;
            let had_space = unit_start < len && bytes[unit_start] == b' ';
            if had_space {
                unit_start += 1;
            }
            let mut unit_end = unit_start;
            while unit_end < len && bytes[unit_end].is_ascii_alphabetic() {
                unit_end += 1;
            }
            let unit = &lower[unit_start..unit_end];
            let boundary_after = unit_end == len || !bytes[unit_end].is_ascii_alphanumeric();
            if boundary_after {
                let secs_opt = match unit {
                    "s" if !had_space && (5.0..=300.0).contains(&val) => Some(val),
                    "sec" | "secs" | "second" | "seconds" if (5.0..=600.0).contains(&val) => {
                        Some(val)
                    }
                    "m" if !had_space && (1.0..=10.0).contains(&val) => Some(val * 60.0),
                    "min" | "mins" | "minute" | "minutes" if (1.0..=15.0).contains(&val) => {
                        Some(val * 60.0)
                    }
                    _ => None,
                };
                if let Some(secs) = secs_opt {
                    return Some(secs);
                }
            }
            continue;
        }
        i += 1;
    }

    if contains_ascii_word(&lower, "endurance") {
        return Some(180.0);
    }
    None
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

fn extract_all_subtags(
    scenario_name: &str,
    raw_aim_type: Option<&str>,
    custom_rules: &[&CustomSubtagRule],
) -> (Vec<String>, f64, f64) {
    let mut tags: Vec<String> = extract_subtags(scenario_name, raw_aim_type)
        .into_iter()
        .map(str::to_string)
        .collect();
    if custom_rules.is_empty() {
        return (tags, 0.0, 1.0);
    }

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

    let mut logit_bias = 0.0;
    let mut mult = 1.0;
    for rule in custom_rules {
        let matched = rule.keywords.iter().any(|kw| {
            if kw.contains(' ') {
                combo.contains(kw.as_str())
            } else {
                contains_ascii_word(&combo, kw)
            }
        });
        if matched {
            if !tags.iter().any(|t| t == &rule.tag) {
                tags.push(rule.tag.clone());
            }
            logit_bias += rule.logit_bias;
            mult *= rule.multiplier;
        }
    }
    (tags, logit_bias.clamp(-2.5, 2.5), mult.clamp(0.1, 3.0))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infers_unplayed_durations_without_false_positives() {
        assert_eq!(infer_duration_secs_from_name("Amare beanTS Smooth 30s"), Some(30.0));
        assert_eq!(infer_duration_secs_from_name("Pasu Reload Goated 5s"), Some(5.0));
        assert_eq!(infer_duration_secs_from_name("1wall 1target 3 min"), Some(180.0));
        assert_eq!(infer_duration_secs_from_name("Smoothbot 2m"), Some(120.0));
        assert_eq!(infer_duration_secs_from_name("Tracking Endurance"), Some(180.0));
        assert_eq!(infer_duration_secs_from_name("1w6ts reload v2"), None);
        assert_eq!(infer_duration_secs_from_name("VT Air Angelic Novice S5"), None);
        assert_eq!(infer_duration_secs_from_name("Flower Easier 50cm"), None);
        assert_eq!(infer_duration_secs_from_name("Centering I 180"), None);
    }

    #[test]
    fn parses_pb_age_and_score_distribution() {
        let ref_d = NaiveDate::from_ymd_opt(2026, 12, 7).unwrap();
        assert_eq!(parse_pb_age_days("2026-12-07", ref_d), Some(0.0));
        assert_eq!(parse_pb_age_days("2026-09-08", ref_d), Some(90.0));
        assert_eq!(parse_pb_age_days("2024-12-05T10:00:00Z", ref_d), Some(732.0));

        let (mean, std, z, prob) =
            compute_score_distribution(&[96.0, 98.0, 97.0, 99.0], 100.0).unwrap();
        assert!((mean - 97.5).abs() < 1e-6);
        assert!(std > 1.0);
        assert!(z > 1.5 && z < 2.5);
        assert!(prob > 0.01 && prob < 0.10);
    }

    #[test]
    fn profile_hash_is_deterministic_and_sensitive_to_changes() {
        let p1 = PotentialProfile::default();
        let mut p2 = p1.clone();
        p2.note = Some("display note only".to_string());
        assert_eq!(p1.content_hash(None, None), p2.content_hash(None, None));

        p2.pb_age_weight = 0.25;
        assert_ne!(p1.content_hash(None, None), p2.content_hash(None, None));
        assert_ne!(
            p1.content_hash(None, None),
            p1.content_hash(Some("default_potential * 1.1"), None)
        );
    }
}
