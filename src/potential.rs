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

use crate::benchmarks::{ActiveBenchmarkScenarioSignal, BenchmarkTaxonomy};
use crate::db::{FriendScore, ScenarioRecord, ScoreEventRecord, ScoreRecord};
use crate::formula_expr::{CompiledFormula, FormulaFeatures, normal_cdf, var_idx};
use crate::scoring::{calculate_rank_percentile, clean_aim_type, has_camel_ts_token};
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
    0.25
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
    0.80
}
fn default_capture_logit_center() -> f64 {
    1.85
}
fn default_capture_floor() -> f64 {
    0.05
}
fn default_capture_span() -> f64 {
    0.70
}
fn default_capture_scale() -> f64 {
    0.36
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
    2.0
}
fn default_aim_resid_prior() -> f64 {
    8.0
}
fn default_friend_overlap_prior() -> f64 {
    20.0
}
fn default_friend_var_floor() -> f64 {
    0.08
}
fn default_pb_age_weight() -> f64 {
    0.10
}
fn default_pb_age_half_life_days() -> f64 {
    90.0
}
fn default_score_prob_weight() -> f64 {
    0.40
}
fn default_popularity_growth_weight() -> f64 {
    0.08
}
fn default_abort_friction_weight() -> f64 {
    0.15
}
fn default_duration_overhead_secs() -> f64 {
    22.0
}
fn default_token_ridge_lambda() -> f64 {
    12.0
}
fn default_friend_corr_damping() -> f64 {
    0.02
}
fn default_prior_effort_weight() -> f64 {
    0.10
}
fn default_sens_alignment_weight() -> f64 {
    0.5
}
fn default_top_meta_leverage_weight() -> f64 {
    0.25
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

    /// Apply ONLY this preset's climbing strategy parameters (unplayed preference, capture
    /// priority weighting, tie-wall/leverage focus, and plateau rotation patience) on top of
    /// `base`, preserving all empirically calibrated model parameters (LOO ridge/friend weights,
    /// capture curve, overhead, benchmark boost, custom rules, and Autoplay policy).
    pub fn apply_to(self, base: &PotentialProfile) -> PotentialProfile {
        let mut out = base.clone();
        out.name = self.profile_name().to_string();
        match self {
            ClimbPreset::Balanced => {
                out.unplayed_multiplier = default_one();
                out.played_capture_weight = default_one();
                out.tie_wall_weight = default_tie_wall_weight();
                out.leverage_weight = default_leverage_weight();
                out.plateau_start_runs = default_plateau_start();
                out.plateau_decay_runs = default_plateau_decay();
                out.plateau_max_penalty = default_plateau_max_penalty();
            }
            ClimbPreset::MaxVelocity => {
                out.unplayed_multiplier = 1.15;
                out.played_capture_weight = 1.0;
                out.tie_wall_weight = 0.80;
                out.leverage_weight = 0.30;
                out.plateau_start_runs = 2;
                out.plateau_decay_runs = 4.0;
                out.plateau_max_penalty = 0.75;
            }
            ClimbPreset::PbPush => {
                out.unplayed_multiplier = 0.65;
                out.played_capture_weight = 0.35;
                out.tie_wall_weight = 1.0;
                out.leverage_weight = 0.40;
                out.plateau_start_runs = 5;
                out.plateau_decay_runs = 10.0;
                out.plateau_max_penalty = 0.50;
            }
        }
        out.sanitized()
    }

    pub fn to_profile(self) -> PotentialProfile {
        self.apply_to(&PotentialProfile::default())
    }
}

/// Persisted metadata describing the last empirical auto-tune / calibration pass.
/// Excluded from `content_hash` so metadata refreshes never split identical model versions.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CalibrationMeta {
    #[serde(default)]
    pub tuned_at_unix: i64,
    #[serde(default)]
    pub loo_scenarios: usize,
    #[serde(default)]
    pub replay_runs: usize,
    #[serde(default)]
    pub replay_played_scenarios: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loo_logit_rmse: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cv_replay_rmse: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cv_spearman_rho: Option<f64>,
}

impl CalibrationMeta {
    pub fn sanitized(mut self) -> Self {
        self.loo_logit_rmse = self.loo_logit_rmse.filter(|v| v.is_finite() && *v >= 0.0);
        self.cv_replay_rmse = self.cv_replay_rmse.filter(|v| v.is_finite() && *v >= 0.0);
        self.cv_spearman_rho = self
            .cv_spearman_rho
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(-1.0, 1.0));
        self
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

    /// Per-run launch/load/transition overhead in seconds added to duration normalization
    /// `(ref + overhead) / (dur + overhead)` so 30s/15s maps aren't over-valued vs 60s maps.
    #[serde(default = "default_duration_overhead_secs")]
    pub duration_overhead_secs: f64,

    /// Blend weight (0.0..=1.0) for auto-learned joint ridge regression over scenario name tokens,
    /// aim types, sub-tags, and log-entries curvature (active when `n_played >= 30`).
    #[serde(default = "default_one")]
    pub token_ridge_weight: f64,

    /// L2 ridge regularization penalty `lambda` for auto-learned token/aim/subtag features.
    #[serde(default = "default_token_ridge_lambda")]
    pub token_ridge_lambda: f64,

    /// Blend (0.0..=1.0) between empirical-Bayes per-friend residual slope (`1.0`) and legacy
    /// fixed slope=1.0 friend offset (`0.0`).
    #[serde(default = "default_one")]
    pub friend_slope_shrinkage: f64,

    /// Sublinear pooling damping (`0.0..=0.5`) across multiple correlated friends on one scenario.
    #[serde(default = "default_friend_corr_damping")]
    pub friend_corr_damping: f64,

    /// Probit-logit Jensen expectation correction (`0.0..=1.0`) converting conditional logit mean
    /// and empirical LOO variance into unbiased `E[sigmoid(Z)]`.
    #[serde(default = "default_one")]
    pub jensen_correction_weight: f64,

    /// Prior-effort adjustment weight (`0.0..=0.5`): boosts cold 1–2 run played follow-ups and
    /// applies freshness-weighted order-statistics decay to heavily grinded PBs.
    #[serde(default = "default_prior_effort_weight")]
    pub prior_effort_weight: f64,

    /// Optional active-benchmark priority boost (`0.0..=1.5`, default `0.0`): raises scenarios
    /// in your active benchmark proportionally to their Benchmark Potential & rank-unblock status.
    #[serde(default)]
    pub benchmark_boost: f64,

    /// Weight (`0.0..=1.0`, default `0.5`) for the self-calibrated strict-LOO `cm/360` vs Top-100
    /// IQR sensitivity alignment slope (auto-zeroed if your history shows no mismatch drag).
    #[serde(default = "default_sens_alignment_weight")]
    pub sens_alignment_weight: f64,

    /// Weight (`0.0..=1.0`, default `0.25`) for friend-free Top-100 score-compression leverage
    /// when neither friends nor top-100 rank anchors sit directly ahead of you.
    #[serde(default = "default_top_meta_leverage_weight")]
    pub top_meta_leverage_weight: f64,

    // --- Hot-reloadable Smart Autoplay policy & inline rule overrides ---
    #[serde(default)]
    pub autoplay: AutoplayPolicy,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_subtags: Vec<CustomSubtagRule>,

    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub scenario_overrides: HashMap<String, f64>,

    /// Metadata from the latest empirical auto-tune / calibration pass (preserved across presets).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibration: Option<CalibrationMeta>,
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
            duration_overhead_secs: default_duration_overhead_secs(),
            token_ridge_weight: default_one(),
            token_ridge_lambda: default_token_ridge_lambda(),
            friend_slope_shrinkage: default_one(),
            friend_corr_damping: default_friend_corr_damping(),
            jensen_correction_weight: default_one(),
            prior_effort_weight: default_prior_effort_weight(),
            benchmark_boost: 0.0,
            sens_alignment_weight: default_sens_alignment_weight(),
            top_meta_leverage_weight: default_top_meta_leverage_weight(),
            autoplay: AutoplayPolicy::default(),
            custom_subtags: Vec::new(),
            scenario_overrides: HashMap::new(),
            calibration: None,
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
        self.friend_prior_precision = clean_clamp(self.friend_prior_precision, 0.05, 20.0, 0.25);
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
        self.unplayed_capture_rate =
            clean_clamp(self.unplayed_capture_rate, 0.25, 1.25, default_unplayed_capture_rate());
        self.capture_logit_center =
            clean_clamp(self.capture_logit_center, 0.40, 2.80, default_capture_logit_center());

        self.capture_floor = clean_clamp(self.capture_floor, 0.01, 0.60, default_capture_floor());
        self.capture_span = clean_clamp(
            self.capture_span,
            0.05,
            (1.0 - self.capture_floor).max(0.05),
            default_capture_span(),
        );
        self.capture_scale =
            clean_clamp(self.capture_scale, 0.10, 2.0, default_capture_scale());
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
        self.duration_max_factor = clean_clamp(self.duration_max_factor, 1.0, 5.0, default_duration_max_factor());
        self.aim_resid_prior = clean_clamp(self.aim_resid_prior, 1.0, 100.0, 8.0);
        self.friend_overlap_prior = clean_clamp(self.friend_overlap_prior, 1.0, 200.0, 20.0);
        self.friend_var_floor = clean_clamp(self.friend_var_floor, 0.01, 2.0, 0.08);

        self.pb_age_weight = clean_clamp(self.pb_age_weight, 0.0, 1.0, 0.10);
        self.pb_age_half_life_days = clean_clamp(self.pb_age_half_life_days, 7.0, 730.0, 90.0);
        self.score_prob_weight = clean_clamp(self.score_prob_weight, 0.0, 1.0, default_score_prob_weight());
        self.popularity_growth_weight = clean_clamp(self.popularity_growth_weight, 0.0, 1.0, 0.08);
        self.abort_friction_weight = clean_clamp(self.abort_friction_weight, 0.0, 1.0, 0.15);
        self.friend_dispersion_weight = clean_clamp(self.friend_dispersion_weight, -0.5, 0.5, 0.0);
        self.duration_overhead_secs =
            clean_clamp(self.duration_overhead_secs, 0.0, 60.0, default_duration_overhead_secs());
        self.token_ridge_weight = clean_clamp(self.token_ridge_weight, 0.0, 1.0, 1.0);
        self.token_ridge_lambda = clean_clamp(self.token_ridge_lambda, 2.0, 200.0, 12.0);
        self.friend_slope_shrinkage = clean_clamp(self.friend_slope_shrinkage, 0.0, 1.0, 1.0);
        self.friend_corr_damping = clean_clamp(self.friend_corr_damping, 0.0, 0.5, 0.02);
        self.jensen_correction_weight = clean_clamp(self.jensen_correction_weight, 0.0, 1.0, 1.0);
        self.prior_effort_weight =
            clean_clamp(self.prior_effort_weight, 0.0, 0.5, default_prior_effort_weight());
        self.benchmark_boost = clean_clamp(self.benchmark_boost, 0.0, 1.5, 0.0);
        self.sens_alignment_weight = clean_clamp(self.sens_alignment_weight, 0.0, 1.0, 0.5);
        self.top_meta_leverage_weight = clean_clamp(self.top_meta_leverage_weight, 0.0, 1.0, 0.25);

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
        self.calibration = self.calibration.map(CalibrationMeta::sanitized);
        self
    }

    /// Copy ONLY the empirically calibrated parameters (Stage-1 LOO weights + Stage-2 capture
    /// curve & overhead) and `calibration` metadata from `tuned` onto `self`, preserving `self`'s
    /// active strategy layer (`name`, `unplayed_multiplier`, `played_capture_weight`, `tie_wall_weight`,
    /// `leverage_weight`, `plateau_*`, `benchmark_boost`, `autoplay`, custom rules, overrides).
    pub fn merge_empirical_calibration_from(
        &mut self,
        tuned: &PotentialProfile,
        copy_note: bool,
    ) {
        self.token_ridge_lambda = tuned.token_ridge_lambda;
        self.friend_prior_precision = tuned.friend_prior_precision;
        self.friend_slope_shrinkage = tuned.friend_slope_shrinkage;
        self.friend_corr_damping = tuned.friend_corr_damping;
        self.friend_var_floor = tuned.friend_var_floor;
        self.subtag_weight = tuned.subtag_weight;
        self.subtag_prior = tuned.subtag_prior;
        self.aim_resid_prior = tuned.aim_resid_prior;

        self.unplayed_capture_rate = tuned.unplayed_capture_rate;
        self.capture_logit_center = tuned.capture_logit_center;
        self.capture_floor = tuned.capture_floor;
        self.capture_span = tuned.capture_span;
        self.capture_scale = tuned.capture_scale;
        self.score_prob_weight = tuned.score_prob_weight;
        self.duration_overhead_secs = tuned.duration_overhead_secs;

        self.calibration = tuned.calibration.clone();
        if copy_note {
            self.note = tuned.note.clone();
        }
        *self = self.clone().sanitized();
    }

    /// Short human-readable summary of the latest empirical auto-tune state (for Inspector footer).
    pub fn calibration_summary(&self) -> Option<String> {
        let cal = self.calibration.as_ref()?;
        let mut parts = Vec::new();
        if cal.loo_scenarios > 0 {
            if let Some(rmse) = cal.loo_logit_rmse {
                parts.push(format!(
                    "{} LOO ({rmse:.3})",
                    crate::scoring::format_with_commas(cal.loo_scenarios as i64)
                ));
            } else {
                parts.push(format!(
                    "{} LOO",
                    crate::scoring::format_with_commas(cal.loo_scenarios as i64)
                ));
            }
        }
        if cal.replay_runs > 0 {
            let rho = cal
                .cv_spearman_rho
                .map(|r| format!(" · ρ {r:+.2}"))
                .unwrap_or_default();
            parts.push(format!(
                "{} runs (ovh {:.0}s · +{:.2} dL{rho})",
                cal.replay_runs, self.duration_overhead_secs, self.capture_logit_center
            ));
        }
        (!parts.is_empty()).then(|| format!("Auto-tuned · {}", parts.join(" · ")))
    }

    /// Return the matching built-in strategy preset if this profile's strategy layer matches one.
    /// Empirical calibration parameters (LOO weights, capture curve, overhead) are intentionally
    /// excluded so switching presets preserves calibration and calibrating preserves the active mode.
    pub fn matching_preset(&self) -> Option<ClimbPreset> {
        for preset in ClimbPreset::ALL {
            let p = preset.to_profile();
            let same_strategy = (self.unplayed_multiplier - p.unplayed_multiplier).abs() < 1e-6
                && (self.played_capture_weight - p.played_capture_weight).abs() < 1e-6
                && (self.tie_wall_weight - p.tie_wall_weight).abs() < 1e-6
                && (self.leverage_weight - p.leverage_weight).abs() < 1e-6
                && self.plateau_start_runs == p.plateau_start_runs
                && (self.plateau_decay_runs - p.plateau_decay_runs).abs() < 1e-6
                && (self.plateau_max_penalty - p.plateau_max_penalty).abs() < 1e-6;
            if same_strategy {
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
        // Exclude display-only `note` & `calibration` metadata so refreshes don't split identical
        // model parameters unnecessarily, while keeping `name` + every numeric/rule/autoplay field.
        stripped.note = None;
        stripped.calibration = None;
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

/// Result of scenario-weighted, grouped-CV-guarded empirical calibration against logged
/// `local_run` `score_events`.
#[derive(Debug, Clone)]
pub struct CalibrationResult {
    pub profile: PotentialProfile,
    pub total_runs: usize,
    pub unplayed_runs: usize,
    pub played_runs: usize,
    pub distinct_played_scenarios: usize,
    pub old_mae: f64,
    pub new_mae: f64,
    pub old_rmse: f64,
    pub new_rmse: f64,
    pub cv_rmse: Option<f64>,
    pub cv_base_rmse: Option<f64>,
    pub cv_spearman_rho: Option<f64>,
    pub cv_guarded_capture: bool,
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

/// Pool prior logit-gap capture odds with empirical `P(next_score > PB)` from clean local runs
/// using a sample-size-ramped logarithmic opinion pool (`prior^(1 - w) * emp^w`) so consistent
/// deep-cold misses (`emp_prob ~ 1%`) break dry-run traps while near-PB runs stay viable.
pub(crate) fn blend_capture_with_empirical_prob(
    prior_cap: f64,
    emp_prob: f64,
    clean_runs: u32,
    score_prob_weight: f64,
) -> f64 {
    if score_prob_weight <= 0.0 || !emp_prob.is_finite() {
        return prior_cap.clamp(0.01, 1.0);
    }
    let sample_ramp = 1.0 + 0.8 * ((clean_runs.saturating_sub(3) as f64) / 4.0).clamp(0.0, 1.0);
    let eff_w = (score_prob_weight * sample_ramp).clamp(0.0, 0.85);
    let p_prior = prior_cap.clamp(0.005, 1.0);
    let p_emp = emp_prob.clamp(0.005, 0.95);
    (p_prior.powf(1.0 - eff_w) * p_emp.powf(eff_w)).clamp(0.01, 1.0)
}

/// Beta-Bernoulli posterior decay (`k / (k + m)`, `k = 4.0`) for played scenarios with 1+
/// consecutive dry runs before the 3-run empirical PB score distribution activates, preventing
/// Run 1–2 misses from sitting flat or spiking when a short local CSV duration is first recorded.
pub(crate) fn apply_early_dry_run_decay(prior_cap: f64, runs_since_pb: u32) -> f64 {
    if runs_since_pb == 0 || !prior_cap.is_finite() {
        return prior_cap.clamp(0.01, 1.0);
    }
    const DRY_PRIOR_STRENGTH: f64 = 4.0;
    let m = runs_since_pb.min(12) as f64;
    (prior_cap * (DRY_PRIOR_STRENGTH / (DRY_PRIOR_STRENGTH + m))).clamp(0.01, 1.0)
}

/// Compute PB readiness multiplier from `recent_median / true_pb` and clean sample count.
/// Positive boosts remain bounded at `+1.0` scale unit, while deep cold misses (`ratio < center - scale`)
/// extend down to `-2.5` scale units so 70%-of-PB openers dampen immediately instead of saturating flat.
pub(crate) fn compute_readiness_factor(
    ratio: f64,
    sample_count: u32,
    profile: &PotentialProfile,
) -> f64 {
    if profile.readiness_weight <= 0.0 || !ratio.is_finite() {
        return 1.0;
    }
    let raw_delta = (ratio - profile.readiness_center) / profile.readiness_scale.max(0.02);
    let delta = raw_delta.clamp(-2.5, 1.0);
    let min_conf = if raw_delta < -1.0 { 0.50 } else { 0.35 };
    let conf = if sample_count > 0 {
        (sample_count as f64 / 3.0).clamp(min_conf, 1.0)
    } else {
        1.0
    };
    (1.0 + profile.readiness_weight * conf * delta).clamp(0.50, 1.50)
}

#[derive(Debug, Clone)]
struct Stage2Obs {
    lid: String,
    is_unplayed: bool,
    raw_gap: f64,
    headroom: f64,
    dl: f64,
    gain: f64,
    dur_secs: f64,
    ovh_secs: Option<f64>,
    runs_since_pb: u32,
    clean_runs: u32,
    empirical_pb_prob: Option<f64>,
    modifier_prod: f64,
}

#[derive(Debug, Clone, Copy)]
struct Stage2Params {
    unplayed_capture_rate: f64,
    capture_logit_center: f64,
    capture_floor: f64,
    capture_span: f64,
    capture_scale: f64,
    score_prob_weight: f64,
    duration_overhead_secs: f64,
}

impl Stage2Params {
    fn from_profile(p: &PotentialProfile) -> Self {
        Self {
            unplayed_capture_rate: p.unplayed_capture_rate,
            capture_logit_center: p.capture_logit_center,
            capture_floor: p.capture_floor,
            capture_span: p.capture_span,
            capture_scale: p.capture_scale,
            score_prob_weight: p.score_prob_weight,
            duration_overhead_secs: p.duration_overhead_secs,
        }
    }

    fn predict_phys_pts(&self, o: &Stage2Obs) -> f64 {
        if o.is_unplayed {
            (o.raw_gap * self.unplayed_capture_rate).clamp(0.0, o.headroom)
        } else {
            let mut rc = played_capture_probability_curved(
                o.dl,
                self.capture_logit_center,
                self.capture_floor,
                self.capture_span,
                self.capture_scale,
            );
            if self.score_prob_weight > 0.0
                && let Some(emp_p) = o.empirical_pb_prob
            {
                rc = blend_capture_with_empirical_prob(
                    rc,
                    emp_p,
                    o.clean_runs.max(3),
                    self.score_prob_weight,
                );
            } else if o.runs_since_pb > 0 {
                rc = apply_early_dry_run_decay(rc, o.runs_since_pb);
            }
            (o.raw_gap * rc * o.modifier_prod).clamp(0.0, o.headroom)
        }
    }

    fn predict_priority_and_actual_rate(&self, o: &Stage2Obs, base: &PotentialProfile) -> (f64, f64) {
        let phys = self.predict_phys_pts(o);
        let dur_f = if base.duration_normalize && o.dur_secs >= 3.0 && o.dur_secs.is_finite() {
            let ovh = self.duration_overhead_secs.max(0.0);
            ((base.reference_duration_secs + ovh) / (o.dur_secs + ovh))
                .clamp(base.duration_min_factor, base.duration_max_factor)
        } else {
            1.0
        };
        let eff_ovh = o
            .ovh_secs
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(self.duration_overhead_secs)
            .clamp(0.0, 120.0);
        let actual_rate = if base.duration_normalize && o.dur_secs >= 3.0 && o.dur_secs.is_finite()
        {
            o.gain * (base.reference_duration_secs + eff_ovh) / (o.dur_secs + eff_ovh)
        } else {
            o.gain
        };
        let unpl_prio = if o.is_unplayed {
            base.unplayed_multiplier
        } else {
            1.0
        };
        (phys * dur_f * unpl_prio, actual_rate)
    }
}

/// Spearman rank correlation on `(predicted, actual)` pairs using fractional tie ranks.
pub(crate) fn spearman_correlation(pairs: &[(f64, f64)]) -> Option<f64> {
    let n = pairs.len();
    if n < 3 {
        return None;
    }
    let rx = fractional_ranks(&pairs.iter().map(|(x, _)| *x).collect::<Vec<_>>());
    let ry = fractional_ranks(&pairs.iter().map(|(_, y)| *y).collect::<Vec<_>>());
    let mx = rx.iter().sum::<f64>() / n as f64;
    let my = ry.iter().sum::<f64>() / n as f64;
    let mut num = 0.0;
    let mut vx = 0.0;
    let mut vy = 0.0;
    for i in 0..n {
        let dx = rx[i] - mx;
        let dy = ry[i] - my;
        num += dx * dy;
        vx += dx * dx;
        vy += dy * dy;
    }
    let denom = (vx * vy).sqrt();
    (denom > 1e-12).then(|| (num / denom).clamp(-1.0, 1.0))
}

fn fractional_ranks(vals: &[f64]) -> Vec<f64> {
    let n = vals.len();
    let mut idx: Vec<usize> = (0..n).collect();
    idx.sort_by(|&a, &b| vals[a].total_cmp(&vals[b]));
    let mut ranks = vec![0.0; n];
    let mut i = 0;
    while i < n {
        let mut j = i + 1;
        while j < n && (vals[idx[j]] - vals[idx[i]]).abs() <= 1e-12 {
            j += 1;
        }
        let avg_rank = (i + j - 1) as f64 * 0.5 + 1.0;
        for &k in &idx[i..j] {
            ranks[k] = avg_rank;
        }
        i = j;
    }
    ranks
}

fn fit_stage2_params(
    train: &[&Stage2Obs],
    base: &PotentialProfile,
    extra_overheads: &[f64],
) -> Stage2Params {
    let mut unpl_gap = 0.0f64;
    let mut unpl_gain = 0.0f64;
    let mut unplayed_runs = 0usize;
    let mut played_obs: Vec<&Stage2Obs> = Vec::new();
    let mut overheads: Vec<f64> = Vec::with_capacity(train.len() + extra_overheads.len());
    overheads.extend_from_slice(extra_overheads);

    for &o in train {
        if let Some(ovh) = o.ovh_secs {
            overheads.push(ovh);
        }
        if o.is_unplayed {
            unpl_gap += o.raw_gap;
            unpl_gain += o.gain;
            unplayed_runs += 1;
        } else {
            played_obs.push(o);
        }
    }

    // 1. Bayesian-shrunk unplayed capture rate (prior 0.80 with pseudo-count 6 runs).
    let cal_unpl = if unplayed_runs > 0 && unpl_gap > 0.0 {
        let emp = (unpl_gain / unpl_gap).clamp(0.25, 1.15);
        let n = unplayed_runs as f64;
        let shrunk = ((n * emp + 6.0 * default_unplayed_capture_rate()) / (n + 6.0))
            .clamp(0.35, 1.05);
        (shrunk * 1000.0).round() / 1000.0
    } else {
        base.unplayed_capture_rate
    };

    // 2. Bayesian-shrunk empirical turnaround overhead (prior 22s with pseudo-count 5 runs).
    let cal_ovh = if overheads.len() >= 5
        && let Some(med) = crate::stats::median_f64(&overheads)
    {
        let n = overheads.len() as f64;
        let shrunk = (n * med + 5.0 * default_duration_overhead_secs()) / (n + 5.0);
        (shrunk.clamp(5.0, 60.0) * 2.0).round() / 2.0
    } else {
        base.duration_overhead_secs
    };

    // 3. Scenario-weighted regularized MSE search for `(capture_logit_center, capture_floor, capture_scale)`,
    //    preserving the profile's upper capture asymptote (`floor + span`). Weighting each run by
    //    `1 / sqrt(runs_on_same_lid)` stops repeated dry-run traps on 1–2 scenarios from hijacking
    //    the curve, and shrinkage scales by effective distinct scenarios (`n_eff`).
    let cap_ceiling = (base.capture_floor + base.capture_span).clamp(0.25, 1.0);
    let (cal_center, cal_floor, cal_span, cal_scale, cal_spw) = if played_obs.len() >= 4 {
        let mut lid_counts: HashMap<&str, usize> = HashMap::new();
        let mut emp_lids: HashSet<&str> = HashSet::new();
        for &o in &played_obs {
            *lid_counts.entry(o.lid.as_str()).or_insert(0) += 1;
            if o.empirical_pb_prob.is_some() {
                emp_lids.insert(o.lid.as_str());
            }
        }
        let weights: Vec<f64> = played_obs
            .iter()
            .map(|o| 1.0 / (lid_counts[o.lid.as_str()] as f64).sqrt())
            .collect();
        let w_sum: f64 = weights.iter().sum::<f64>().max(1e-9);
        let avg_g2: f64 = played_obs
            .iter()
            .zip(&weights)
            .map(|(o, &w)| w * o.raw_gap * o.raw_gap)
            .sum::<f64>()
            / w_sum;
        let n_eff = lid_counts.len() as f64;
        let reg_scale = (6.0 / (n_eff + 6.0)) * avg_g2 * 0.05;

        let floor_grid = [0.04, 0.05, 0.07, 0.10, 0.14];
        let scale_grid = [0.24, 0.30, 0.36, 0.44, 0.55];
        let mut best_c = default_capture_logit_center();
        let mut best_fl = default_capture_floor().min((cap_ceiling - 0.10).max(0.04));
        let mut best_sc = default_capture_scale();
        let mut best_loss = f64::INFINITY;

        for &fl in &floor_grid {
            if fl > cap_ceiling - 0.10 {
                continue;
            }
            let sp = (cap_ceiling - fl).max(0.05);
            for &sc in &scale_grid {
                for step in 0..=40 {
                    let c = 0.70 + step as f64 * 0.05; // 0.70 ..= 2.70
                    let cand = Stage2Params {
                        unplayed_capture_rate: cal_unpl,
                        capture_logit_center: c,
                        capture_floor: fl,
                        capture_span: sp,
                        capture_scale: sc,
                        score_prob_weight: base.score_prob_weight,
                        duration_overhead_secs: cal_ovh,
                    };
                    let mse: f64 = played_obs
                        .iter()
                        .zip(&weights)
                        .map(|(o, &w)| {
                            let err = cand.predict_phys_pts(o) - o.gain;
                            w * err * err
                        })
                        .sum::<f64>()
                        / w_sum;
                    let reg_c = reg_scale * (c - default_capture_logit_center()).powi(2);
                    let reg_fl =
                        reg_scale * 2.5 * ((fl - default_capture_floor()) / 0.05).powi(2);
                    let reg_sc =
                        reg_scale * 1.5 * ((sc - default_capture_scale()) / 0.15).powi(2);
                    let loss = mse + reg_c + reg_fl + reg_sc;
                    if loss < best_loss {
                        best_loss = loss;
                        best_c = c;
                        best_fl = fl;
                        best_sc = sc;
                    }
                }
            }
        }
        let c_round = (best_c * 100.0).round() / 100.0;
        let fl_round = (best_fl * 100.0).round() / 100.0;
        let sp_round = ((cap_ceiling - fl_round).max(0.05) * 100.0).round() / 100.0;
        let sc_round = (best_sc * 100.0).round() / 100.0;

        // Only tune `score_prob_weight` once at least 8 distinct played scenarios have empirical
        // score-distribution probabilities, preventing small-sample overfitting on 1–2 trap maps.
        let mut best_spw = base.score_prob_weight;
        if emp_lids.len() >= 8 {
            let mut spw_best_loss = f64::INFINITY;
            for &spw in &[0.25, 0.35, 0.40, 0.50, 0.60] {
                let cand = Stage2Params {
                    unplayed_capture_rate: cal_unpl,
                    capture_logit_center: c_round,
                    capture_floor: fl_round,
                    capture_span: sp_round,
                    capture_scale: sc_round,
                    score_prob_weight: spw,
                    duration_overhead_secs: cal_ovh,
                };
                let mse: f64 = played_obs
                    .iter()
                    .zip(&weights)
                    .map(|(o, &w)| {
                        let err = cand.predict_phys_pts(o) - o.gain;
                        w * err * err
                    })
                    .sum::<f64>()
                    / w_sum;
                let reg_spw = reg_scale * 1.5 * ((spw - default_score_prob_weight()) / 0.20).powi(2);
                if mse + reg_spw < spw_best_loss {
                    spw_best_loss = mse + reg_spw;
                    best_spw = spw;
                }
            }
        }

        (c_round, fl_round, sp_round, sc_round, best_spw)
    } else {
        (
            base.capture_logit_center,
            base.capture_floor,
            base.capture_span,
            base.capture_scale,
            base.score_prob_weight,
        )
    };

    Stage2Params {
        unplayed_capture_rate: cal_unpl,
        capture_logit_center: cal_center,
        capture_floor: cal_floor,
        capture_span: cal_span,
        capture_scale: cal_scale,
        score_prob_weight: cal_spw,
        duration_overhead_secs: cal_ovh,
    }
}

/// Fit `unplayed_capture_rate`, `(capture_logit_center, capture_floor, capture_scale)`,
/// optional `score_prob_weight`, and empirical `duration_overhead_secs` from logged `local_run`
/// `score_events` using scenario-weighted Bayesian shrinkage and a scenario-grouped K-fold CV guard.
/// Preserves the profile's strategy layer (`name`, `played_capture_weight`, `unplayed_multiplier`,
/// `plateau_*`, `tie_wall_weight`, `leverage_weight`, `autoplay`, etc.).
pub fn calibrate_profile_from_events(
    base: &PotentialProfile,
    events: &[ScoreEventRecord],
) -> Result<CalibrationResult, String> {
    let mut obs: Vec<Stage2Obs> = Vec::new();
    let mut extra_overheads: Vec<f64> = Vec::new();
    let mut old_ae_sum = 0.0f64;
    let mut unplayed_runs = 0usize;
    let mut played_runs = 0usize;
    let mut played_lids: HashSet<String> = HashSet::new();

    for ev in events {
        if ev.trigger != "local_run" || ev.entries_after <= 0 {
            continue;
        }
        let ovh_opt = ev
            .overhead_secs
            .filter(|v| v.is_finite() && (0.0..=180.0).contains(v));
        let (Some(pred_before), Some(exp_pct)) = (ev.potential_before, ev.expected_pct_before)
        else {
            if let Some(ovh) = ovh_opt {
                extra_overheads.push(ovh);
            }
            continue;
        };
        if !exp_pct.is_finite() || exp_pct <= 0.0 || exp_pct >= 100.0 {
            if let Some(ovh) = ovh_opt {
                extra_overheads.push(ovh);
            }
            continue;
        }
        let bd_opt = ev
            .breakdown_before_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<PotentialBreakdown>(raw).ok());
        let eff_exp_pct = bd_opt
            .as_ref()
            .map(|bd| bd.expected_pct)
            .filter(|v| v.is_finite() && *v > 0.0 && *v < 100.0)
            .unwrap_or(exp_pct);
        let ent = ev.entries_after as f64;
        let target_rank = (ent * ((100.0 - eff_exp_pct) / 100.0) - 1e-9)
            .ceil()
            .max(1.0);
        let gain = ev.climb_points_delta.max(0) as f64;
        let dur_secs = bd_opt
            .as_ref()
            .and_then(|bd| bd.duration_secs)
            .or(ev.run_duration_secs)
            .filter(|v| v.is_finite() && *v >= 3.0)
            .unwrap_or(60.0);

        if let Some(rb) = ev.rank_before {
            if rb < 1 || rb > ev.entries_after {
                if let Some(ovh) = ovh_opt {
                    extra_overheads.push(ovh);
                }
                continue;
            }
            let Some(cur_pct) = calculate_rank_percentile(rb, ev.entries_after) else {
                if let Some(ovh) = ovh_opt {
                    extra_overheads.push(ovh);
                }
                continue;
            };
            // Match live `evaluate_scenario` pre-Jensen `dL = expected_logit - logit(cur_pct)`
            // whenever `breakdown_before_json` is available; fall back to `expected_pct_before`
            // for legacy pre-Jensen events.
            let dl = bd_opt
                .as_ref()
                .and_then(|bd| {
                    bd.logit_gap.filter(|v| v.is_finite()).or_else(|| {
                        (bd.expected_logit.is_finite() && bd.expected_logit != 0.0)
                            .then(|| bd.expected_logit - logit(cur_pct / 100.0))
                    })
                })
                .unwrap_or_else(|| logit(eff_exp_pct / 100.0) - logit(cur_pct / 100.0));
            let headroom = (rb - 1).max(0) as f64;
            let raw_gap = (rb as f64 - target_rank)
                .max(headroom * base.stretch_floor)
                .max(1.0);
            let safe_mult = |v: f64| if v.is_finite() && v > 0.05 { v } else { 1.0 };
            let (runs_since_pb, clean_runs, empirical_pb_prob, modifier_prod) =
                if let Some(ref bd) = bd_opt {
                    let mp = safe_mult(bd.leverage_factor)
                        * safe_mult(bd.plateau_factor)
                        * safe_mult(bd.effort_factor)
                        * safe_mult(bd.readiness_factor)
                        * safe_mult(bd.trend_factor)
                        * safe_mult(bd.pb_age_factor);
                    (
                        bd.runs_since_pb,
                        bd.clean_runs,
                        bd.empirical_pb_prob.filter(|v| v.is_finite()),
                        mp,
                    )
                } else {
                    (0, 0, None, 1.0)
                };
            played_runs += 1;
            played_lids.insert(ev.lid.clone());
            obs.push(Stage2Obs {
                lid: ev.lid.clone(),
                is_unplayed: false,
                raw_gap,
                headroom,
                dl,
                gain,
                dur_secs,
                ovh_secs: ovh_opt,
                runs_since_pb,
                clean_runs,
                empirical_pb_prob,
                modifier_prod,
            });
        } else {
            let raw_gap = ((ent + 1.0) - target_rank).clamp(1.0, ent);
            unplayed_runs += 1;
            obs.push(Stage2Obs {
                lid: ev.lid.clone(),
                is_unplayed: true,
                raw_gap,
                headroom: ent,
                dl: 0.0,
                gain,
                dur_secs,
                ovh_secs: ovh_opt,
                runs_since_pb: 0,
                clean_runs: 0,
                empirical_pb_prob: None,
                modifier_prod: 1.0,
            });
        }
        old_ae_sum += (gain - pred_before.max(0) as f64).abs();
    }

    let total_runs = obs.len();
    if total_runs < 10 {
        return Err(format!(
            "Need at least 10 logged runs to calibrate (currently {total_runs}). Keep playing!"
        ));
    }
    let distinct_played_scenarios = played_lids.len();

    let all_refs: Vec<&Stage2Obs> = obs.iter().collect();
    let base_params = Stage2Params::from_profile(base);
    let mut fitted = fit_stage2_params(&all_refs, base, &extra_overheads);

    // Scenario-grouped K-fold out-of-sample CV guard (when >= 5 distinct scenarios exist).
    let mut distinct_all_lids: Vec<String> = obs
        .iter()
        .map(|o| o.lid.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    distinct_all_lids.sort();

    let mut cv_rmse = None;
    let mut cv_base_rmse = None;
    let mut cv_spearman_rho = None;
    let mut cv_guarded_capture = false;

    if distinct_all_lids.len() >= 5 {
        let k_folds = distinct_all_lids.len().min(5);
        let lid_to_fold: HashMap<&str, usize> = distinct_all_lids
            .iter()
            .enumerate()
            .map(|(i, l)| (l.as_str(), i % k_folds))
            .collect();

        let mut oos_fit_se = 0.0;
        let mut oos_base_se = 0.0;
        let mut oos_fit_played_se = 0.0;
        let mut oos_base_played_se = 0.0;
        let mut oos_played_n = 0usize;
        let mut oos_pairs: Vec<(f64, f64)> = Vec::with_capacity(total_runs);

        for fold in 0..k_folds {
            let mut train_fold: Vec<&Stage2Obs> = Vec::with_capacity(total_runs);
            let mut test_fold: Vec<&Stage2Obs> = Vec::new();
            for o in &obs {
                if lid_to_fold[o.lid.as_str()] == fold {
                    test_fold.push(o);
                } else {
                    train_fold.push(o);
                }
            }
            if train_fold.is_empty() || test_fold.is_empty() {
                continue;
            }
            let fold_params = fit_stage2_params(&train_fold, base, &extra_overheads);
            for o in test_fold {
                let p_fit = fold_params.predict_phys_pts(o);
                let p_base = base_params.predict_phys_pts(o);
                let e_fit = (p_fit - o.gain).powi(2);
                let e_base = (p_base - o.gain).powi(2);
                oos_fit_se += e_fit;
                oos_base_se += e_base;
                if !o.is_unplayed {
                    oos_fit_played_se += e_fit;
                    oos_base_played_se += e_base;
                    oos_played_n += 1;
                }
                oos_pairs.push(fold_params.predict_priority_and_actual_rate(o, base));
            }
        }

        let fit_all_rmse = (oos_fit_se / total_runs as f64).sqrt();
        let base_all_rmse = (oos_base_se / total_runs as f64).sqrt();
        cv_rmse = Some(fit_all_rmse);
        cv_base_rmse = Some(base_all_rmse);
        cv_spearman_rho = spearman_correlation(&oos_pairs);

        if distinct_played_scenarios >= 5 && oos_played_n >= 5 {
            let fit_pl_rmse = (oos_fit_played_se / oos_played_n as f64).sqrt();
            let base_pl_rmse = (oos_base_played_se / oos_played_n as f64).sqrt();
            if fit_pl_rmse > base_pl_rmse * 1.015 {
                // Out-of-sample CV regressed on unseen played scenarios: keep base's played
                // capture curve while still accepting well-shrunk unplayed capture & overhead.
                fitted.capture_logit_center = base_params.capture_logit_center;
                fitted.capture_floor = base_params.capture_floor;
                fitted.capture_span = base_params.capture_span;
                fitted.capture_scale = base_params.capture_scale;
                fitted.score_prob_weight = base_params.score_prob_weight;
                cv_guarded_capture = true;
            }
        }
    }

    let mut old_se_sum = 0.0;
    let mut new_ae_sum = 0.0;
    let mut new_se_sum = 0.0;
    for o in &obs {
        let p_old = base_params.predict_phys_pts(o);
        let p_new = fitted.predict_phys_pts(o);
        old_se_sum += (o.gain - p_old).powi(2);
        new_ae_sum += (o.gain - p_new).abs();
        new_se_sum += (o.gain - p_new).powi(2);
    }

    let mut calibrated = base.clone();
    // Preserve strategy layer (`name`, `played_capture_weight`, `unplayed_multiplier`, `plateau_*`, etc.)!
    calibrated.unplayed_capture_rate = fitted.unplayed_capture_rate;
    calibrated.capture_logit_center = fitted.capture_logit_center;
    calibrated.capture_floor = fitted.capture_floor;
    calibrated.capture_span = fitted.capture_span;
    calibrated.capture_scale = fitted.capture_scale;
    calibrated.score_prob_weight = fitted.score_prob_weight;
    calibrated.duration_overhead_secs = fitted.duration_overhead_secs;

    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let mut meta = calibrated.calibration.clone().unwrap_or_default();
    meta.tuned_at_unix = now_unix;
    meta.replay_runs = total_runs;
    meta.replay_played_scenarios = distinct_played_scenarios;
    meta.cv_replay_rmse = cv_rmse;
    meta.cv_spearman_rho = cv_spearman_rho;
    calibrated.calibration = Some(meta);

    let ovh_cnt = obs.iter().filter(|o| o.ovh_secs.is_some()).count() + extra_overheads.len();
    let guard_suffix = if cv_guarded_capture { " · CV-held" } else { "" };
    calibrated.note = Some(if ovh_cnt >= 5 {
        format!(
            "Auto-calibrated on {total_runs} runs (unpl {:.0}%, center +{:.2}, sc {:.2}, fl {:.0}%, ovh {:.0}s{guard_suffix})",
            fitted.unplayed_capture_rate * 100.0,
            fitted.capture_logit_center,
            fitted.capture_scale,
            fitted.capture_floor * 100.0,
            fitted.duration_overhead_secs,
        )
    } else {
        format!(
            "Auto-calibrated on {total_runs} runs (unpl {:.0}%, center +{:.2}, sc {:.2}, fl {:.0}%{guard_suffix})",
            fitted.unplayed_capture_rate * 100.0,
            fitted.capture_logit_center,
            fitted.capture_scale,
            fitted.capture_floor * 100.0,
        )
    });
    calibrated = calibrated.sanitized();

    Ok(CalibrationResult {
        profile: calibrated,
        total_runs,
        unplayed_runs,
        played_runs,
        distinct_played_scenarios,
        old_mae: old_ae_sum / total_runs as f64,
        new_mae: new_ae_sum / total_runs as f64,
        old_rmse: (old_se_sum / total_runs as f64).sqrt(),
        new_rmse: (new_se_sum / total_runs as f64).sqrt(),
        cv_rmse,
        cv_base_rmse,
        cv_spearman_rho,
        cv_guarded_capture,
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
    #[serde(default)]
    pub expected_logit: f64,
    #[serde(default)]
    pub pred_logit_std: f64,
    pub expected_pct: f64,
    pub target_rank: i64,
    pub base_gain_pts: i64,
    pub used_stretch_floor: bool,
    pub logit_gap: Option<f64>,
    pub capture_factor: f64,
    /// Physical single-run capture probability before `played_capture_weight` priority blending.
    #[serde(default)]
    pub raw_capture_prob: f64,
    /// Physical expected global points gained on a single clean run (before duration/strategic multipliers).
    #[serde(default)]
    pub expected_pts_per_run: f64,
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
    #[serde(default = "default_one")]
    pub effort_factor: f64,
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
    #[serde(default = "default_one")]
    pub benchmark_boost_factor: f64,
    #[serde(default)]
    pub user_cm360: Option<f64>,
    #[serde(default)]
    pub top100_cm360_p50: Option<f64>,
    #[serde(default)]
    pub top100_cm360_iqr: Option<f64>,
    #[serde(default)]
    pub cm360_mismatch_z: Option<f64>,
    #[serde(default)]
    pub sens_logit_adj: f64,
    #[serde(default)]
    pub top100_score_spread: Option<f64>,
    #[serde(default)]
    pub score_to_top100_ratio: Option<f64>,
    #[serde(default)]
    pub bench_peer_tier: Option<f64>,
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

const MAX_RIDGE_TOKENS: usize = 384;
const MIN_RIDGE_TOKEN_COUNT: usize = 10;
const MIN_RIDGE_CURATED_BENCH_COUNT: usize = 4;
const MIN_RIDGE_PLAYED_SCENARIOS: usize = 30;
const FRIEND_SLOPE_PRIOR_MEAN: f64 = 0.45;
const FRIEND_SLOPE_PRIOR_STRENGTH: f64 = 15.0;
const SENS_SLOPE_PRIOR_STRENGTH: f64 = 25.0;
const MIN_SENS_FIT_SAMPLES: usize = 15;

#[derive(Debug, Clone)]
struct TokenRidgeModel {
    mean_log_entries: f64,
    vocab: HashMap<String, usize>,
    weights: Vec<f64>, // [intercept, d_log_e, d_log_e^2, token_0, ..., token_{V-1}]
}

impl TokenRidgeModel {
    fn predict_unplayed(&self, log_e: f64, features: &[String]) -> f64 {
        let dl = log_e - self.mean_log_entries;
        let mut pred = self.weights[0] + self.weights[1] * dl + self.weights[2] * dl * dl;
        for feat in features {
            if let Some(&col) = self.vocab.get(feat) {
                pred += self.weights[col];
            }
        }
        pred
    }
}

#[derive(Debug, Clone, Copy)]
struct FriendStats {
    count: usize,
    sum_diff_logit: f64,
    var_diff_logit: f64,
    sum_x: f64,
    sum_y: f64,
    sum_xx: f64,
    sum_xy: f64,
    resid_var: f64,
}

#[derive(Debug, Clone, Copy)]
struct PlayedEntry {
    actual_pct: f64,
    actual_logit: f64,
    pop_loo: f64,
    base_loo: f64,
}

#[derive(Debug, Clone, Copy, Default)]
struct SensMismatchStats {
    count: usize,
    sum_x: f64,
    sum_y: f64,
    sum_xx: f64,
    sum_xy: f64,
}

impl SensMismatchStats {
    fn slope_excluding(&self, own: Option<(f64, f64)>) -> f64 {
        let (n, sx, sy, sxx_raw, sxy_raw) = match own {
            Some((x, y)) => (
                self.count.saturating_sub(1),
                self.sum_x - x,
                self.sum_y - y,
                self.sum_xx - x * x,
                self.sum_xy - x * y,
            ),
            None => (self.count, self.sum_x, self.sum_y, self.sum_xx, self.sum_xy),
        };
        if n < MIN_SENS_FIT_SAMPLES {
            return 0.0;
        }
        let nf = n as f64;
        let mx = sx / nf;
        let my = sy / nf;
        let sxx = (sxx_raw - nf * mx * mx).max(0.0);
        let sxy = sxy_raw - nf * mx * my;
        // Negative-only shrunk slope: penalizes extreme cm/360 mismatch ONLY if this user's own
        // strict-LOO residuals show sensitivity mismatch drag.
        (sxy / (sxx + SENS_SLOPE_PRIOR_STRENGTH)).clamp(-0.35, 0.0)
    }
}

fn compute_user_median_cm360(local_stats: &HashMap<String, LocalScenarioStats>) -> Option<f64> {
    let mut vals: Vec<f64> = local_stats
        .values()
        .filter_map(|ls| ls.recent_cm360)
        .filter(|v| v.is_finite() && (2.0..=250.0).contains(v))
        .collect();
    if vals.is_empty() {
        return None;
    }
    vals.sort_by(|a, b| a.total_cmp(b));
    let mid = vals.len() / 2;
    if vals.len().is_multiple_of(2) {
        Some((vals[mid - 1] + vals[mid]) * 0.5)
    } else {
        Some(vals[mid])
    }
}

/// Fitted per-user Potential v3 model across the loaded scenario catalog.
#[derive(Debug, Clone)]
pub struct PotentialModel {
    pub profile: PotentialProfile,
    pub curve: FittedCurveSummary,
    formula: Option<Arc<CompiledFormula>>,
    rules: Option<Arc<PotentialRules>>,
    taxonomy: Option<Arc<BenchmarkTaxonomy>>,
    reference_date: NaiveDate,
    n_played: usize,
    global_pct_sum: f64,
    aim_pct_sum: HashMap<&'static str, f64>,
    aim_pct_cnt: HashMap<&'static str, usize>,
    aim_resid_sum: HashMap<&'static str, f64>,
    aim_resid_cnt: HashMap<&'static str, usize>,
    tag_resid_sum: HashMap<String, f64>,
    tag_resid_cnt: HashMap<String, usize>,
    token_ridge: Option<TokenRidgeModel>,
    friend_stats: HashMap<String, FriendStats>,
    played_entries: HashMap<String, PlayedEntry>,
    user_median_cm360: Option<f64>,
    sens_stats: SensMismatchStats,
    sens_obs_by_lid: HashMap<String, (f64, f64)>,
    loo_var_with_friends: f64,
    loo_var_no_friends: f64,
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
        Self::fit_with_taxonomy(scenarios, scores, profile, formula, rules, None)
    }

    /// Fit all self-calibrating curves with optional formula script, custom rules, and
    /// curated benchmark taxonomy (injecting benchmark category/subcategory tags into
    /// residual & token-ridge features and active-benchmark signals into `FormulaFeatures`).
    pub fn fit_with_taxonomy(
        scenarios: &[ScenarioRecord],
        scores: &HashMap<String, ScoreRecord>,
        profile: PotentialProfile,
        formula: Option<Arc<CompiledFormula>>,
        rules: Option<Arc<PotentialRules>>,
        taxonomy: Option<Arc<BenchmarkTaxonomy>>,
    ) -> Self {
        Self::fit_with_context(scenarios, scores, profile, formula, rules, taxonomy, None)
    }

    /// Full entry point with curated benchmark taxonomy and optional local stats (for global
    /// active `cm/360` and strict-LOO sensitivity-mismatch calibration against `top_meta`).
    pub fn fit_with_context(
        scenarios: &[ScenarioRecord],
        scores: &HashMap<String, ScoreRecord>,
        profile: PotentialProfile,
        formula: Option<Arc<CompiledFormula>>,
        rules: Option<Arc<PotentialRules>>,
        taxonomy: Option<Arc<BenchmarkTaxonomy>>,
        local_stats: Option<&HashMap<String, LocalScenarioStats>>,
    ) -> Self {
        let profile = profile.sanitized();
        let all_custom_rules = collect_custom_rules(&profile, rules.as_deref());
        let user_median_cm360 = local_stats.and_then(compute_user_median_cm360);

        // Pass 1: Collect played observations.
        struct PlayedObs<'a> {
            lid: &'a str,
            name: &'a str,
            aim: &'static str,
            tags: Vec<String>,
            ridge_feats: Vec<String>,
            custom_logit_bias: f64,
            log_e: f64,
            pct: f64,
            logit_p: f64,
            entries: i64,
            friends: &'a [FriendScore],
            top_cm: Option<[f64; 5]>,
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
                let (mut tags, custom_logit_bias, _) =
                    extract_all_subtags(&sc.name, sc.aim_type.as_deref(), &all_custom_rules);
                if let Some(ref tax) = taxonomy {
                    for bt in tax.tags_for(&sc.lid, &sc.name) {
                        if !tags.iter().any(|t| t == bt) {
                            tags.push(bt.clone());
                        }
                    }
                }
                let ridge_feats = extract_ridge_features(&sc.name, aim, &tags);
                let log_e = (sc.entries.max(1) as f64).log10();
                let logit_p = logit(pct / 100.0);
                global_pct_sum += pct;
                *aim_pct_sum.entry(aim).or_insert(0.0) += pct;
                *aim_pct_cnt.entry(aim).or_insert(0) += 1;
                obs.push(PlayedObs {
                    lid: sc.lid.as_str(),
                    name: sc.name.as_str(),
                    aim,
                    tags,
                    ridge_feats,
                    custom_logit_bias,
                    log_e,
                    pct,
                    logit_p,
                    entries: sc.entries,
                    friends: rec.friends.as_slice(),
                    top_cm: sc.top_meta.as_ref().and_then(|tm| tm.cm),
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

        // Pass 2a: Strict LOO population curve + aim-type residuals.
        let mut pop_loos: Vec<f64> = Vec::with_capacity(n_played);
        let mut pop_resids: Vec<f64> = Vec::with_capacity(n_played);
        let mut aim_resid_sum: HashMap<&'static str, f64> = HashMap::new();
        let mut aim_resid_cnt: HashMap<&'static str, usize> = HashMap::new();

        for o in &obs {
            let zhat = intercept + slope * o.log_e;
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
            pop_loos.push(pop_loo);
            pop_resids.push(resid);
            *aim_resid_sum.entry(o.aim).or_insert(0.0) += resid;
            *aim_resid_cnt.entry(o.aim).or_insert(0) += 1;
        }

        // Pass 2b: Sequential post-aim sub-tag residuals (eliminates aim + subtag double-counting!).
        let mut tag_resid_sum: HashMap<String, f64> = HashMap::new();
        let mut tag_resid_cnt: HashMap<String, usize> = HashMap::new();
        let mut aim_loos: Vec<f64> = Vec::with_capacity(n_played);
        let mut post_aim_resids: Vec<f64> = Vec::with_capacity(n_played);

        for (idx, o) in obs.iter().enumerate() {
            let own_r = pop_resids[idx];
            let aim_adj = if n_played >= 3 {
                let ac = aim_resid_cnt
                    .get(o.aim)
                    .copied()
                    .unwrap_or(0)
                    .saturating_sub(1);
                let asum = aim_resid_sum.get(o.aim).copied().unwrap_or(0.0) - own_r;
                asum / (ac as f64 + profile.aim_resid_prior)
            } else {
                0.0
            };
            let post_aim = own_r - aim_adj;
            aim_loos.push(aim_adj);
            post_aim_resids.push(post_aim);
            for tag in &o.tags {
                *tag_resid_sum.entry(tag.clone()).or_insert(0.0) += post_aim;
                *tag_resid_cnt.entry(tag.clone()).or_insert(0) += 1;
            }
        }

        // Pass 2c: Optional joint auto-token ridge regression over `[1, d_logE, d_logE^2, aim, tags, tokens]`
        // with exact Cholesky LOO hat leverage (zero leakage!).
        let (token_ridge, ridge_loos) = if profile.token_ridge_weight > 0.0
            && n_played >= MIN_RIDGE_PLAYED_SCENARIOS
        {
            let log_es: Vec<f64> = obs.iter().map(|o| o.log_e).collect();
            let feat_refs: Vec<&[String]> = obs.iter().map(|o| o.ridge_feats.as_slice()).collect();
            match fit_token_ridge_loo(
                &log_es,
                mean_log_entries,
                &feat_refs,
                &pop_resids,
                profile.token_ridge_lambda,
            ) {
                Some((model, loos)) => (Some(model), Some(loos)),
                None => (None, None),
            }
        } else {
            (None, None)
        };

        // Pass 2d: Compute exact LOO `base_loo` for every played scenario & build `played_entries`.
        let pop_w = profile.population_curve_weight;
        let rw = if token_ridge.is_some() {
            profile.token_ridge_weight
        } else {
            0.0
        };
        let mut played_entries: HashMap<String, PlayedEntry> = HashMap::with_capacity(n_played);
        let mut base_loos: Vec<f64> = Vec::with_capacity(n_played);

        for (idx, o) in obs.iter().enumerate() {
            let peer_cnt = n_played.saturating_sub(1);
            let flat_prior = if peer_cnt > 0 {
                (global_pct_sum - o.pct) / peer_cnt as f64
            } else {
                50.0
            };
            let cat_cnt = aim_pct_cnt
                .get(o.aim)
                .copied()
                .unwrap_or(0)
                .saturating_sub(1);
            let cat_sum = aim_pct_sum.get(o.aim).copied().unwrap_or(0.0) - o.pct;
            let flat_cat_pct =
                ((cat_sum + 5.0 * flat_prior) / (cat_cnt as f64 + 5.0)).clamp(0.1, 99.9);

            let pop_loo = if n_played >= 2 {
                pop_loos[idx]
            } else {
                logit(flat_cat_pct / 100.0)
            };
            let pop_base = if pop_w >= 0.999 {
                pop_loo
            } else if pop_w <= 0.001 {
                logit(flat_cat_pct / 100.0)
            } else {
                pop_w * pop_loo + (1.0 - pop_w) * logit(flat_cat_pct / 100.0)
            };

            let seq_tag_adj = if profile.subtag_weight > 0.0 && !o.tags.is_empty() && n_played >= 5
            {
                let mut sum_tag = 0.0;
                for tag in &o.tags {
                    let tc = tag_resid_cnt
                        .get(tag)
                        .copied()
                        .unwrap_or(0)
                        .saturating_sub(1);
                    let tsum = tag_resid_sum.get(tag).copied().unwrap_or(0.0)
                        - post_aim_resids[idx];
                    let prior = if tag.starts_with("bench_skill_") {
                        (profile.subtag_prior * 0.5).max(4.0)
                    } else {
                        profile.subtag_prior
                    };
                    sum_tag += tsum / (tc as f64 + prior);
                }
                profile.subtag_weight * (sum_tag / o.tags.len() as f64)
            } else {
                0.0
            };
            let seq_adj = if pop_w > 0.001 && n_played >= 3 {
                pop_w * aim_loos[idx] + seq_tag_adj
            } else {
                seq_tag_adj
            };

            let r_loo = ridge_loos.as_ref().map(|v| v[idx]);
            let resid_adj = if let Some(rl) = r_loo {
                (1.0 - rw) * seq_adj + rw * (pop_w * rl)
            } else {
                seq_adj
            };
            let base_loo = pop_base + resid_adj + o.custom_logit_bias;
            base_loos.push(base_loo);
            played_entries.insert(
                o.lid.to_string(),
                PlayedEntry {
                    actual_pct: o.pct,
                    actual_logit: o.logit_p,
                    pop_loo,
                    base_loo,
                },
            );
        }

        // Pass 3: Friend sufficient statistics for both legacy diff and empirical-Bayes residual slope.
        struct FriendAcc {
            count: usize,
            sum_diff: f64,
            sum_diff_sq: f64,
            sum_x: f64,
            sum_y: f64,
            sum_xx: f64,
            sum_xy: f64,
            sum_yy: f64,
        }
        let mut friend_acc: HashMap<String, FriendAcc> = HashMap::new();

        for (idx, o) in obs.iter().enumerate() {
            let base_i = base_loos[idx];
            let y_i = o.logit_p - base_i;
            for f in o.friends {
                if let Some(fpct) = calculate_rank_percentile(f.rank, o.entries) {
                    let fl = logit(fpct / 100.0);
                    let diff = o.logit_p - fl;
                    let x_i = fl - base_i;
                    let e = friend_acc.entry(f.friend.clone()).or_insert(FriendAcc {
                        count: 0,
                        sum_diff: 0.0,
                        sum_diff_sq: 0.0,
                        sum_x: 0.0,
                        sum_y: 0.0,
                        sum_xx: 0.0,
                        sum_xy: 0.0,
                        sum_yy: 0.0,
                    });
                    e.count += 1;
                    e.sum_diff += diff;
                    e.sum_diff_sq += diff * diff;
                    e.sum_x += x_i;
                    e.sum_y += y_i;
                    e.sum_xx += x_i * x_i;
                    e.sum_xy += x_i * y_i;
                    e.sum_yy += y_i * y_i;
                }
            }
        }

        let mut friend_stats = HashMap::with_capacity(friend_acc.len());
        let mut qualified_friends = 0usize;
        for (fname, a) in friend_acc {
            let cnt_f = a.count as f64;
            let var_diff = if a.count > 1 {
                let mean = a.sum_diff / cnt_f;
                ((a.sum_diff_sq - cnt_f * mean * mean) / (a.count - 1) as f64).max(0.05)
            } else {
                2.0
            };
            let resid_var = if a.count >= 3 {
                let mx = a.sum_x / cnt_f;
                let my = a.sum_y / cnt_f;
                let sxx = (a.sum_xx - cnt_f * mx * mx).max(0.0);
                let sxy = a.sum_xy - cnt_f * mx * my;
                let syy = (a.sum_yy - cnt_f * my * my).max(0.0);
                let beta = ((sxy + FRIEND_SLOPE_PRIOR_STRENGTH * FRIEND_SLOPE_PRIOR_MEAN)
                    / (sxx + FRIEND_SLOPE_PRIOR_STRENGTH))
                    .clamp(0.0, 1.15);
                let sse = (syy - 2.0 * beta * sxy + beta * beta * sxx).max(0.0);
                (sse / (a.count - 2) as f64).max(0.05)
            } else {
                var_diff
            };
            if a.count >= profile.min_friend_overlap {
                qualified_friends += 1;
            }
            friend_stats.insert(
                fname,
                FriendStats {
                    count: a.count,
                    sum_diff_logit: a.sum_diff,
                    var_diff_logit: var_diff,
                    sum_x: a.sum_x,
                    sum_y: a.sum_y,
                    sum_xx: a.sum_xx,
                    sum_xy: a.sum_xy,
                    resid_var,
                },
            );
        }

        // Pass 3b: Strict-LOO empirical sensitivity-mismatch statistics (user cm/360 vs Top-100 IQR).
        let mut sens_stats = SensMismatchStats::default();
        let mut sens_obs_by_lid: HashMap<String, (f64, f64)> = HashMap::new();
        for (idx, o) in obs.iter().enumerate() {
            let u_cm = local_stats
                .and_then(|m| m.get(o.name))
                .and_then(|ls| ls.recent_cm360)
                .or(user_median_cm360);
            if let (Some(u_cm), Some([_, q1, p50, q3, _])) = (u_cm, o.top_cm) {
                let iqr = (q3 - q1).max(4.0);
                let z = (u_cm - p50) / iqr;
                let excess = (z.abs() - 0.5).clamp(0.0, 3.5);
                let resid = o.logit_p - base_loos[idx];
                sens_stats.count += 1;
                sens_stats.sum_x += excess;
                sens_stats.sum_y += resid;
                sens_stats.sum_xx += excess * excess;
                sens_stats.sum_xy += excess * resid;
                sens_obs_by_lid.insert(o.lid.to_string(), (excess, resid));
            }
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

        let mut model = Self {
            profile,
            curve,
            formula,
            rules,
            taxonomy,
            reference_date: Local::now().date_naive(),
            n_played,
            global_pct_sum,
            aim_pct_sum,
            aim_pct_cnt,
            aim_resid_sum,
            aim_resid_cnt,
            tag_resid_sum,
            tag_resid_cnt,
            token_ridge,
            friend_stats,
            played_entries,
            user_median_cm360,
            sens_stats,
            sens_obs_by_lid,
            loo_var_with_friends: 0.90,
            loo_var_no_friends: 1.15,
        };

        // Pass 4: Measure strict LOO residual variance (with vs without friend anchors)
        // for calibrated Jensen expectation `E[sigmoid(Z)]`.
        if n_played >= 10 {
            let mut sse_f = 0.0;
            let mut cnt_f = 0usize;
            let mut sse_0 = 0.0;
            let mut cnt_0 = 0usize;
            for (idx, o) in obs.iter().enumerate() {
                let pe = model.played_entries.get(o.lid).copied();
                let (pred_l, anchor_cnt, _, _) =
                    model.eval_friend_consensus(o.friends, o.entries, base_loos[idx], pe);
                let err = pred_l - o.logit_p;
                if anchor_cnt > 0 {
                    sse_f += err * err;
                    cnt_f += 1;
                } else {
                    sse_0 += err * err;
                    cnt_0 += 1;
                }
            }
            model.loo_var_with_friends =
                ((sse_f + 10.0 * 0.90) / (cnt_f as f64 + 10.0)).clamp(0.04, 2.5);
            model.loo_var_no_friends =
                ((sse_0 + 10.0 * 1.15) / (cnt_0 as f64 + 10.0)).clamp(0.04, 2.5);
        }

        model
    }

    fn eval_friend_consensus(
        &self,
        friends: &[FriendScore],
        entries: i64,
        base_logit: f64,
        own_entry: Option<PlayedEntry>,
    ) -> (f64, u16, Option<f64>, Option<f64>) {
        let own_cnt = usize::from(own_entry.is_some());
        let ss = self.profile.friend_slope_shrinkage;
        let mut nw = 0.0;
        let mut dw = 0.0;
        let mut nw_sq = 0.0;
        let mut anchor_cnt = 0u16;

        if self.profile.friend_anchor_weight > 0.0 && !friends.is_empty() {
            for f in friends {
                let Some(fpct) = calculate_rank_percentile(f.rank, entries) else {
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
                let n_f = n_other as f64;

                // Legacy fixed-slope (1.0) LOO estimate:
                let sum_diff_other = match own_entry {
                    Some(pe) => st.sum_diff_logit - (pe.actual_logit - fl),
                    None => st.sum_diff_logit,
                };
                let est_legacy = fl + sum_diff_other / n_f;

                // Empirical-Bayes shrunk residual-slope LOO estimate:
                let est_slope = if ss > 1e-6 && n_other >= 3 {
                    let (sx_loo, sy_loo, sxx_loo_raw, sxy_loo_raw) = match own_entry {
                        Some(pe) => {
                            let x_own = fl - pe.base_loo;
                            let y_own = pe.actual_logit - pe.base_loo;
                            (
                                st.sum_x - x_own,
                                st.sum_y - y_own,
                                st.sum_xx - x_own * x_own,
                                st.sum_xy - x_own * y_own,
                            )
                        }
                        None => (st.sum_x, st.sum_y, st.sum_xx, st.sum_xy),
                    };
                    let mx_loo = sx_loo / n_f;
                    let my_loo = sy_loo / n_f;
                    let sxx_loo = (sxx_loo_raw - n_f * mx_loo * mx_loo).max(0.0);
                    let sxy_loo = sxy_loo_raw - n_f * mx_loo * my_loo;
                    let beta_loo = ((sxy_loo
                        + FRIEND_SLOPE_PRIOR_STRENGTH * FRIEND_SLOPE_PRIOR_MEAN)
                        / (sxx_loo + FRIEND_SLOPE_PRIOR_STRENGTH))
                        .clamp(0.0, 1.15);
                    let x_cur = fl - base_logit;
                    base_logit + my_loo + beta_loo * (x_cur - mx_loo)
                } else {
                    est_legacy
                };

                let est_l = (1.0 - ss) * est_legacy + ss * est_slope;
                let eff_var = (1.0 - ss) * st.var_diff_logit + ss * st.resid_var;
                let w = (n_f / (n_f + self.profile.friend_overlap_prior))
                    / (eff_var + self.profile.friend_var_floor);
                nw += w * est_l;
                nw_sq += w * est_l * est_l;
                dw += w;
                anchor_cnt = anchor_cnt.saturating_add(1);
            }
        }

        if dw > 0.0 {
            let mean_l = nw / dw;
            let anchor_pct = Some(sigmoid(mean_l) * 100.0);
            let disp = if anchor_cnt >= 2 {
                let var_l = (nw_sq / dw - mean_l * mean_l).max(0.0);
                Some(var_l.sqrt())
            } else {
                None
            };
            let damp = 1.0
                + self.profile.friend_corr_damping * (anchor_cnt.saturating_sub(1) as f64);
            let eff_dw = dw / damp;
            let fw = self.profile.friend_anchor_weight;
            let final_logit = (fw * eff_dw * mean_l + self.profile.friend_prior_precision * base_logit)
                / (fw * eff_dw + self.profile.friend_prior_precision);
            (final_logit, anchor_cnt, anchor_pct, disp)
        } else {
            (base_logit, 0, None, None)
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
            effort_factor: 1.0,
            pb_age_factor: 1.0,
            abort_factor: 1.0,
            popularity_factor: 1.0,
            benchmark_boost_factor: 1.0,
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
        // Exact KovaaK's points formula (`entries - rank + 1`):
        // unplayed max points = `entries` (rank #1), played max gain = `rank - 1`.
        let headroom = if unplayed { population } else { position - 1.0 };
        bd.current_pct = valid_user.and_then(|u| calculate_rank_percentile(u.rank, sc.entries));
        if headroom <= 0.0 {
            bd.expected_pct = 100.0;
            bd.expected_logit = logit(1.0);
            bd.target_rank = 1;
            return bd;
        }

        let aim = clean_aim_type(sc.aim_type.as_deref(), &sc.name);
        let custom_rules = collect_custom_rules(&self.profile, self.rules.as_deref());
        let (mut tags, custom_logit_bias, custom_tag_mult) =
            extract_all_subtags(&sc.name, sc.aim_type.as_deref(), &custom_rules);
        if let Some(ref tax) = self.taxonomy {
            for bt in tax.tags_for(&sc.lid, &sc.name) {
                if !tags.iter().any(|t| t == bt) {
                    tags.push(bt.clone());
                }
            }
        }
        bd.matched_subtags = tags.clone();

        // 1. Flat category Bayesian average (used when population_curve_weight < 1.0 or N < 2).
        let own_info = self.played_entries.get(&sc.lid).copied();
        let own_cnt = usize::from(own_info.is_some());
        let own_pct = own_info.map(|pe| pe.actual_pct).unwrap_or(0.0);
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
                .map(|pe| pe.pop_loo)
                .unwrap_or_else(|| self.curve.intercept + self.curve.slope * log_e)
        } else {
            logit(flat_cat_pct / 100.0)
        };
        let pop_pct = sigmoid(pop_logit) * 100.0;
        bd.pop_curve_pct = pop_pct;

        // Blend population curve with flat category baseline per profile weight.
        let pop_w = self.profile.population_curve_weight;
        let pop_base_logit = if pop_w >= 0.999 {
            pop_logit
        } else if pop_w <= 0.001 {
            logit(flat_cat_pct / 100.0)
        } else {
            pop_w * pop_logit + (1.0 - pop_w) * logit(flat_cat_pct / 100.0)
        };

        // 3. Joint auto-token ridge + sequential post-aim sub-tag residuals (strict LOO, zero double-counting).
        let base_logit = if let Some(pe) = own_info {
            pe.base_loo
        } else {
            let aim_adj = if pop_w > 0.001 && self.n_played >= 3 {
                let ac = self.aim_resid_cnt.get(aim).copied().unwrap_or(0);
                let asum = self.aim_resid_sum.get(aim).copied().unwrap_or(0.0);
                pop_w * (asum / (ac as f64 + self.profile.aim_resid_prior))
            } else {
                0.0
            };
            let tag_adj = if self.profile.subtag_weight > 0.0 && !tags.is_empty() && self.n_played >= 5
            {
                let mut sum_tag_adj = 0.0;
                for tag in &tags {
                    let tc = self.tag_resid_cnt.get(tag).copied().unwrap_or(0);
                    let tsum = self.tag_resid_sum.get(tag).copied().unwrap_or(0.0);
                    let prior = if tag.starts_with("bench_skill_") {
                        (self.profile.subtag_prior * 0.5).max(4.0)
                    } else {
                        self.profile.subtag_prior
                    };
                    sum_tag_adj += tsum / (tc as f64 + prior);
                }
                self.profile.subtag_weight * (sum_tag_adj / tags.len() as f64)
            } else {
                0.0
            };
            let seq_adj = aim_adj + tag_adj;

            let resid_adj = if let Some(ref ridge) = self.token_ridge {
                let rw = self.profile.token_ridge_weight;
                let feats = extract_ridge_features(&sc.name, aim, &tags);
                let r_pred = pop_w * ridge.predict_unplayed(log_e, &feats);
                (1.0 - rw) * seq_adj + rw * r_pred
            } else {
                seq_adj
            };
            pop_base_logit + resid_adj + custom_logit_bias
        };
        bd.aim_subtag_pct = sigmoid(base_logit) * 100.0;

        // 4. Friend-anchored collaborative filtering in logit space (strict LOO) + dispersion.
        let (mut final_logit, anchor_cnt, friend_anchor_pct, friend_dispersion) =
            self.eval_friend_consensus(friends, sc.entries, base_logit, own_info);
        bd.friend_anchor_count = anchor_cnt;
        bd.friend_anchor_pct = friend_anchor_pct;
        bd.friend_dispersion = friend_dispersion;

        // 4a. Empirical strict-LOO cm/360 alignment against Top-100 IQR (self-zeroing when no drag).
        let user_cm = lstats
            .and_then(|ls| ls.recent_cm360)
            .or(self.user_median_cm360);
        bd.user_cm360 = user_cm;
        if let Some(ref tm) = sc.top_meta {
            bd.top100_score_spread = tm.robust_top100_spread();
            if let Some([_, q1, p50, q3, _]) = tm.cm {
                let iqr = (q3 - q1).max(0.0);
                bd.top100_cm360_p50 = Some(p50);
                bd.top100_cm360_iqr = Some(iqr);
                if let Some(ucm) = user_cm {
                    let z = (ucm - p50) / iqr.max(4.0);
                    bd.cm360_mismatch_z = Some(z);
                    let excess = (z.abs() - 0.5).clamp(0.0, 3.5);
                    if self.profile.sens_alignment_weight > 0.0 && excess > 0.0 {
                        let own_sens = self.sens_obs_by_lid.get(&sc.lid).copied();
                        let slope = self.sens_stats.slope_excluding(own_sens);
                        let adj = (self.profile.sens_alignment_weight * slope * excess).clamp(-0.65, 0.0);
                        if adj.abs() > 1e-4 {
                            bd.sens_logit_adj = adj;
                            final_logit += adj;
                        }
                    }
                }
            }
        }
        if let Some(ref tax) = self.taxonomy
            && let Some(bmeta) = tax.scenario_meta_for(&sc.lid, &sc.name)
        {
            bd.bench_peer_tier = bmeta.peer_tier_ratio;
        }
        bd.expected_logit = final_logit;

        // 4b. Calibrated Jensen expectation `E[sigmoid(Z)]` via empirical LOO variance.
        let pred_var = if anchor_cnt > 0 {
            self.loo_var_with_friends
        } else {
            self.loo_var_no_friends
        };
        bd.pred_logit_std = pred_var.sqrt();
        let jensen_ramp = if self.n_played >= 20 {
            ((self.n_played as f64 - 19.0) / 20.0).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let jw = self.profile.jensen_correction_weight * jensen_ramp;
        let jensen_denom = (1.0 + std::f64::consts::FRAC_PI_8 * jw * pred_var).sqrt();
        let target_pct = (sigmoid(final_logit / jensen_denom) * 100.0).clamp(0.0, 100.0);
        bd.expected_pct = target_pct;

        // 5. Base rank-point opportunity (keeping unplayed priority multiplier separate from headroom cap!).
        let target_rank = (population * ((100.0 - target_pct) / 100.0) - 1e-9)
            .ceil()
            .max(1.0);
        bd.target_rank = target_rank as i64;

        let raw_gap = if unplayed {
            (population + 1.0 - target_rank).clamp(0.0, population)
        } else {
            (position - target_rank).max(0.0)
        };
        let mut base_potential = if unplayed {
            raw_gap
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

        // If your leaderboard PB is higher than every local CSV run (e.g., set before
        // local tracking or on another install), every clean local attempt counts as a
        // run without beating your real PB.
        let effective_runs_since_pb = if let Some(ls) = lstats {
            let local_never_reached_api_pb = match (local_best, api_pb_score) {
                (Some(lb), Some(ap)) => ap > lb + 1e-4,
                (None, Some(_)) => true,
                _ => false,
            };
            if !unplayed && local_never_reached_api_pb {
                ls.pb_observations
            } else {
                ls.runs_since_pb
                    .min(ls.pb_observations.saturating_sub(1))
            }
        } else {
            0
        };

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

        let pre_capture_base = base_potential;
        let cap_w = self.profile.played_capture_weight;
        let raw_cap = if unplayed {
            self.profile.unplayed_capture_rate
        } else if let Some(cur_pct) = bd.current_pct {
            let d_logit = final_logit - logit(cur_pct / 100.0);
            bd.logit_gap = Some(d_logit);
            let mut rc = played_capture_probability_curved(
                d_logit,
                self.profile.capture_logit_center,
                self.profile.capture_floor,
                self.profile.capture_span,
                self.profile.capture_scale,
            );
            if self.profile.score_prob_weight > 0.0
                && let Some(emp_prob) = bd.empirical_pb_prob
            {
                let clean_n = lstats
                    .map(|ls| ls.pb_observations.max(ls.clean_recent_scores.len() as u32))
                    .unwrap_or(3);
                rc = blend_capture_with_empirical_prob(
                    rc,
                    emp_prob,
                    clean_n,
                    self.profile.score_prob_weight,
                );
            } else if effective_runs_since_pb > 0 {
                rc = apply_early_dry_run_decay(rc, effective_runs_since_pb);
            }
            rc
        } else {
            1.0
        };
        bd.raw_capture_prob = raw_cap;
        bd.capture_factor = 1.0 - cap_w + cap_w * raw_cap;
        base_potential *= bd.capture_factor;
        let mut phys_base_potential = pre_capture_base * raw_cap;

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

            // Friend-free exact leaderboard ladder anchors from published/live Top-100 `sc`!
            if let Some(ref tm) = sc.top_meta
                && let Some([_s1, s10, s25, s50, s100]) = tm.sc
            {
                if s100 > 1e-6 && s100.is_finite() {
                    bd.score_to_top100_ratio = Some((user_score_num / s100).clamp(0.0, 2.5));
                }
                for (anchor_rank, anchor_score) in
                    [(10i64, s10), (25, s25), (50, s50), (100, s100)]
                {
                    if anchor_score.is_finite()
                        && anchor_score > user_score_num
                        && anchor_rank < u.rank
                        && anchor_rank <= sc.entries
                    {
                        let gap_pct = (anchor_score - user_score_num) / user_score_num * 100.0;
                        if gap_pct >= self.profile.leverage_min_gap_pct
                            && gap_pct <= self.profile.leverage_max_gap_pct
                        {
                            let pts_per_1pct = (u.rank - anchor_rank) as f64 / gap_pct;
                            above_slopes.push((gap_pct, pts_per_1pct));
                        }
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
                phys_base_potential =
                    phys_base_potential.max((effective_tie_span as f64 * raw_cap).min(headroom));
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

        // Friend-free compression hint when neither friends nor top-100 anchors bracket the user:
        // tight top-100 score spreads (small `(s10 - s100) / s100`) indicate denser rank ladders.
        if bd.leverage_pts_per_1pct.is_none()
            && self.profile.leverage_weight > 0.0
            && self.profile.top_meta_leverage_weight > 0.0
            && let Some(spread) = bd.top100_score_spread
            && spread > 0.005
            && spread < 0.80
        {
            // Reference median KovaaK's top-100 spread is ~0.12 (12%); tighter ladders get a
            // gentle boost, ultra-wide tails stay neutral.
            let tightness = ((0.12 / spread).ln()).clamp(-0.5, 1.0).max(0.0);
            bd.leverage_factor = 1.0
                + self.profile.leverage_weight
                    * self.profile.top_meta_leverage_weight
                    * tightness
                    * (self.profile.leverage_max_boost * 0.5);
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

        // 6c. Popularity growth signal (log-scaled daily entries + relative daily growth rate).
        if self.profile.popularity_growth_weight > 0.0
            && (sc.popularity_trend > 0.0 || sc.new_entries_24h > 0)
        {
            let pop_daily = sc.popularity_trend.max(0.0);
            // Protect against stale multi-week `new_entries_24h` snapshots by bounding against pop_trend
            // whenever pop_trend is already substantial (>2 entries/day).
            let daily_24h = if pop_daily > 2.0 {
                (sc.new_entries_24h.max(0) as f64).min(pop_daily * 3.0)
            } else {
                sc.new_entries_24h.max(0) as f64
            };
            let eff_daily = pop_daily.max(daily_24h);
            let abs_signal = ((eff_daily + 1.0).log10() / 3.0).clamp(0.0, 1.0);
            let rel_rate = eff_daily / (sc.entries.max(100) as f64);
            let rel_signal = ((rel_rate * 200.0).ln_1p() / 2.5).clamp(0.0, 1.0);
            let growth = (0.55 * abs_signal + 0.45 * rel_signal).clamp(0.0, 1.0);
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

        // 7. Clean local stats modifiers (plateau, prior effort, PB readiness, trend, abort friction, duration).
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

                // Prior-effort modifier: cold 1–2 run played maps get a follow-up boost ONLY when
                // the latest local run actually set/matched the true PB (`effective_runs_since_pb == 0`,
                // e.g. right after Run 1 on an unplayed map where Run 2 beats Run 1 ~90% of the time),
                // never after a dry opener below an older leaderboard PB. Freshly grinded PBs (`>= 5`
                // runs) decay via order statistics.
                if self.profile.prior_effort_weight > 0.0 && ls.pb_observations > 0 {
                    let pe_w = self.profile.prior_effort_weight;
                    bd.effort_factor = match ls.pb_observations {
                        1 if effective_runs_since_pb == 0 => (1.0 + pe_w * 0.80).clamp(1.0, 1.40),
                        2 if effective_runs_since_pb == 0 => (1.0 + pe_w * 0.30).clamp(1.0, 1.20),
                        1..=4 => 1.0,
                        runs => {
                            let freshness = bd
                                .pb_age_days
                                .map(|d| (-d / 180.0).exp())
                                .unwrap_or(1.0);
                            let log_excess = ((runs as f64 / 4.0).ln() / 2.0).clamp(0.0, 1.5);
                            (1.0 - pe_w * freshness * log_excess).clamp(0.65, 1.0)
                        }
                    };
                }

                // PB Readiness: clean recent median / true PB.
                // Full weight at >= 3 clean runs; on 1–2 dry runs below an existing leaderboard PB
                // (`effective_runs_since_pb > 0`), apply confidence-scaled early readiness so a 71%
                // rusty opener is penalized immediately instead of waiting for Run 3.
                let readiness_active = ls.recent_sample_count >= 3
                    || (ls.recent_sample_count >= 1 && effective_runs_since_pb > 0);
                if readiness_active
                    && let (Some(med), Some(best)) = (ls.recent_median_score, true_pb)
                    && best > 0.0
                    && med.is_finite()
                {
                    let ratio = (med / best).clamp(0.0, 1.2);
                    bd.readiness_ratio = Some(ratio);
                    bd.readiness_factor =
                        compute_readiness_factor(ratio, ls.recent_sample_count, &self.profile);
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

        // Wall-clock overhead-aware duration normalization:
        // `(ref_secs + overhead) / (dur + overhead)` reflects true pts/wall-minute.
        if self.profile.duration_normalize
            && let Some(dur) = bd.duration_secs
            && dur >= 3.0
            && dur.is_finite()
        {
            let ovh = self.profile.duration_overhead_secs.max(0.0);
            bd.duration_factor = ((self.profile.reference_duration_secs + ovh) / (dur + ovh))
                .clamp(self.profile.duration_min_factor, self.profile.duration_max_factor);
        }

        // 8. Final priority score (with strategic unplayed_multiplier applied AFTER physical headroom cap
        //    so `unplayed_multiplier > 1.0` scales priority instead of saturating scenarios flat at `E`).
        let unplayed_prio = if unplayed {
            self.profile.unplayed_multiplier
        } else {
            1.0
        };
        let override_mult = lookup_scenario_override(&self.profile, self.rules.as_deref(), sc)
            * custom_tag_mult;
        bd.expected_pts_per_run = (phys_base_potential
            * bd.leverage_factor
            * bd.plateau_factor
            * bd.effort_factor
            * bd.readiness_factor
            * bd.trend_factor
            * bd.pb_age_factor)
            .clamp(0.0, headroom);
        let adjusted_pts = (base_potential
            * bd.leverage_factor
            * bd.plateau_factor
            * bd.effort_factor
            * bd.readiness_factor
            * bd.trend_factor
            * bd.pb_age_factor
            * bd.popularity_factor
            * bd.abort_factor)
            .min(headroom);
        let bench_sig = self
            .taxonomy
            .as_deref()
            .and_then(|t| t.active_signal_for(&sc.lid, &sc.name));
        if self.profile.benchmark_boost > 0.0
            && let Some(sig) = bench_sig
            && sig.in_active_benchmark
        {
            let bp_norm = (sig.bench_potential.max(0) as f64 / 400.0).clamp(0.0, 1.0);
            let unblock_term = if sig.unblocks_rank { 0.35 } else { 0.0 };
            bd.benchmark_boost_factor =
                (1.0 + self.profile.benchmark_boost * (0.20 + 0.55 * bp_norm + unblock_term))
                    .clamp(1.0, 3.0);
        }

        let default_final_val = adjusted_pts
            * bd.duration_factor
            * unplayed_prio
            * override_mult
            * bd.benchmark_boost_factor;

        let effective_val = if let Some(ref formula) = self.formula {
            let features = build_formula_features(
                sc,
                &bd,
                check_rank,
                headroom,
                raw_gap,
                default_final_val,
                self.profile.duration_overhead_secs,
                bench_sig,
            );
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
            let max_cap = (headroom
                * bd.duration_factor.max(1.0)
                * unplayed_prio.max(1.0)
                * override_mult.max(1.0)
                * bd.benchmark_boost_factor.max(1.0))
            .ceil() as i64;
            (effective_val.round_ties_even() as i64).clamp(1, max_cap.max(1))
        } else {
            0
        };

        bd
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_formula_features(
    sc: &ScenarioRecord,
    bd: &PotentialBreakdown,
    rank: i64,
    headroom: f64,
    raw_gap: f64,
    default_potential: f64,
    duration_overhead_secs: f64,
    bench_sig: Option<&ActiveBenchmarkScenarioSignal>,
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
    f.set(var_idx::PRED_LOGIT_STD, bd.pred_logit_std);
    f.set(var_idx::EFFORT_FACTOR, bd.effort_factor);
    f.set(var_idx::DURATION_OVERHEAD_SECS, duration_overhead_secs);
    if let Some(sig) = bench_sig {
        f.set(
            var_idx::IN_ACTIVE_BENCHMARK,
            if sig.in_active_benchmark { 1.0 } else { 0.0 },
        );
        f.set(var_idx::BENCH_PROGRESS_PCT, sig.progress_pct);
        f.set(var_idx::BENCH_POTENTIAL, sig.bench_potential as f64);
        f.set(
            var_idx::BENCH_UNBLOCKS_RANK,
            if sig.unblocks_rank { 1.0 } else { 0.0 },
        );
    }
    let has_top_meta = sc.top_meta.as_ref().is_some_and(|tm| tm.is_useful());
    f.set(var_idx::HAS_TOP_META, if has_top_meta { 1.0 } else { 0.0 });
    f.set(var_idx::USER_CM360, bd.user_cm360.unwrap_or(0.0));
    f.set(var_idx::TOP100_CM360_P50, bd.top100_cm360_p50.unwrap_or(0.0));
    f.set(var_idx::TOP100_CM360_IQR, bd.top100_cm360_iqr.unwrap_or(0.0));
    f.set(var_idx::CM360_MISMATCH_Z, bd.cm360_mismatch_z.unwrap_or(0.0));
    f.set(
        var_idx::TOP100_SCORE_SPREAD,
        bd.top100_score_spread.unwrap_or(0.0),
    );
    f.set(
        var_idx::SCORE_TO_TOP100_RATIO,
        bd.score_to_top100_ratio.unwrap_or(0.0),
    );
    f.set(var_idx::BENCH_PEER_TIER, bd.bench_peer_tier.unwrap_or(0.0));
    f.tags = bd.matched_subtags.clone();
    f
}

/// Extract deduplicated sparse indicator features for joint token/aim/subtag ridge regression.
fn extract_ridge_features(name: &str, aim: &'static str, tags: &[String]) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::with_capacity(12);
    let aim_feat = format!("__aim_{}", aim.to_ascii_lowercase().replace([' ', '/'], "_"));
    seen.insert(aim_feat);
    for tag in tags {
        seen.insert(format!("__tag_{tag}"));
    }
    for tok in name.split(|c: char| !c.is_ascii_alphanumeric()) {
        if tok.len() >= 2 {
            seen.insert(tok.to_ascii_lowercase());
        }
    }
    seen.into_iter().collect()
}

/// Fit exact joint ridge regression `(X^T X + Lambda) w = X^T y` via Cholesky factorization
/// and return `(model, exact_loo_predictions)` in ~5–12 ms on 7k+ scenarios with zero dependencies.
fn fit_token_ridge_loo(
    log_es: &[f64],
    mean_log_e: f64,
    feat_rows: &[&[String]],
    y: &[f64],
    lambda: f64,
) -> Option<(TokenRidgeModel, Vec<f64>)> {
    let n = y.len();
    if n < MIN_RIDGE_PLAYED_SCENARIOS || log_es.len() != n || feat_rows.len() != n {
        return None;
    }

    let mut counts: HashMap<&str, usize> = HashMap::new();
    for row in feat_rows {
        for f in *row {
            *counts.entry(f.as_str()).or_insert(0) += 1;
        }
    }
    let mut kept: Vec<(&str, usize)> = counts
        .into_iter()
        .filter(|&(tok, c)| {
            let min_c = if tok.starts_with("__tag_bench_") {
                MIN_RIDGE_CURATED_BENCH_COUNT
            } else {
                MIN_RIDGE_TOKEN_COUNT
            };
            c >= min_c && c < n
        })
        .collect();
    if kept.is_empty() {
        return None;
    }
    kept.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    kept.truncate(MAX_RIDGE_TOKENS);

    let mut vocab: HashMap<String, usize> = HashMap::with_capacity(kept.len());
    for (idx, (tok, _)) in kept.iter().enumerate() {
        vocab.insert((*tok).to_string(), idx + 3);
    }
    let d = kept.len() + 3;

    // Encode each row's active column indices once.
    let mut row_cols: Vec<Vec<usize>> = Vec::with_capacity(n);
    for row in feat_rows {
        let mut cols = Vec::with_capacity(row.len());
        for f in *row {
            if let Some(&col) = vocab.get(f.as_str()) {
                cols.push(col);
            }
        }
        cols.sort_unstable();
        cols.dedup();
        row_cols.push(cols);
    }

    // Build symmetric normal matrix A = X^T X + Lambda and RHS b = X^T y.
    let mut a = vec![0.0f64; d * d];
    let mut b = vec![0.0f64; d];
    let mut active: Vec<(usize, f64)> = Vec::with_capacity(24);
    for i in 0..n {
        let dl = log_es[i] - mean_log_e;
        let yi = y[i];
        active.clear();
        active.push((0, 1.0));
        active.push((1, dl));
        active.push((2, dl * dl));
        for &col in &row_cols[i] {
            active.push((col, 1.0));
        }
        for p in 0..active.len() {
            let (cp, vp) = active[p];
            b[cp] += vp * yi;
            let row_off = cp * d;
            for &(cq, vq) in &active[..=p] {
                a[row_off + cq] += vp * vq;
            }
        }
    }
    // Diagonal ridge penalties.
    a[0] += 0.01;
    a[d + 1] += 2.0;
    a[2 * d + 2] += 5.0;
    for j in 3..d {
        a[j * d + j] += lambda;
    }

    // Cholesky factorization: A = L * L^T (lower triangle).
    let mut l = vec![0.0f64; d * d];
    for j in 0..d {
        let mut sum = a[j * d + j];
        let j_off = j * d;
        for k in 0..j {
            let ljk = l[j_off + k];
            sum -= ljk * ljk;
        }
        if sum <= 1e-12 || !sum.is_finite() {
            return None;
        }
        let diag = sum.sqrt();
        l[j_off + j] = diag;
        let inv_diag = 1.0 / diag;
        for i in (j + 1)..d {
            let i_off = i * d;
            let mut s = a[i_off + j];
            for k in 0..j {
                s -= l[i_off + k] * l[j_off + k];
            }
            l[i_off + j] = s * inv_diag;
        }
    }

    // Solve L u = b, then L^T w = u.
    let mut u = vec![0.0f64; d];
    for i in 0..d {
        let mut s = b[i];
        let i_off = i * d;
        for k in 0..i {
            s -= l[i_off + k] * u[k];
        }
        u[i] = s / l[i_off + i];
    }
    let mut w = vec![0.0f64; d];
    for i in (0..d).rev() {
        let mut s = u[i];
        for k in (i + 1)..d {
            s -= l[k * d + i] * w[k];
        }
        w[i] = s / l[i * d + i];
    }

    // Invert lower-triangular L into transposed layout `linv_t[j * d + k] = (L^-1)_{k, j}`
    // so `A^-1[i, j] = dot(linv_t[i][i..d], linv_t[j][i..d])` streams contiguously!
    let mut linv_t = vec![0.0f64; d * d];
    for j in 0..d {
        let j_row = j * d;
        linv_t[j_row + j] = 1.0 / l[j * d + j];
        for i in (j + 1)..d {
            let i_off = i * d;
            let mut s = 0.0;
            for k in j..i {
                s += l[i_off + k] * linv_t[j_row + k];
            }
            linv_t[j_row + i] = -s / l[i_off + i];
        }
    }

    let mut ainv = vec![0.0f64; d * d];
    for i in 0..d {
        let ri = &linv_t[i * d..i * d + d];
        for j in 0..=i {
            let rj = &linv_t[j * d..j * d + d];
            let mut s = 0.0;
            for k in i..d {
                s += ri[k] * rj[k];
            }
            ainv[i * d + j] = s;
            ainv[j * d + i] = s;
        }
    }

    // Exact LOO predictions via Hat matrix diagonal h_ii = x_i^T A^-1 x_i.
    let mut loo_preds = Vec::with_capacity(n);
    for i in 0..n {
        let dl = log_es[i] - mean_log_e;
        active.clear();
        active.push((0, 1.0));
        active.push((1, dl));
        active.push((2, dl * dl));
        for &col in &row_cols[i] {
            active.push((col, 1.0));
        }
        let mut yhat = 0.0;
        let mut h_ii = 0.0;
        for p in 0..active.len() {
            let (cp, vp) = active[p];
            yhat += vp * w[cp];
            let row_off = cp * d;
            h_ii += vp * vp * ainv[row_off + cp];
            for &(cq, vq) in &active[..p] {
                h_ii += 2.0 * vp * vq * ainv[row_off + cq];
            }
        }
        let h_clamped = h_ii.clamp(0.0, 0.90);
        let loo = y[i] - (y[i] - yhat) / (1.0 - h_clamped);
        loo_preds.push(if loo.is_finite() { loo } else { yhat });
    }

    Some((
        TokenRidgeModel {
            mean_log_entries: mean_log_e,
            vocab,
            weights: w,
        },
        loo_preds,
    ))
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
/// Detects strong upward learning ramps (`n >= 4`, linear `R^2 > 0.65`, positive slope) so an
/// improving sequence like `[70, 85, 95, 100]` projects forward instead of assuming stationarity.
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

    // Trend-aware next-run center when >= 4 clean runs show a clear monotonic learning curve.
    let mut next_center = mean;
    if vals.len() >= 4 {
        let mx = (n - 1.0) * 0.5;
        let mut sxx = 0.0;
        let mut sxy = 0.0;
        let mut syy = 0.0;
        for (i, &y) in vals.iter().enumerate() {
            let dx = i as f64 - mx;
            let dy = y - mean;
            sxx += dx * dx;
            sxy += dx * dy;
            syy += dy * dy;
        }
        if sxx > 1e-12 && syy > 1e-12 {
            let slope = sxy / sxx;
            let r2 = (sxy * sxy) / (sxx * syy);
            if slope > 0.0 && r2 > 0.65 {
                let ramp_weight = ((r2 - 0.65) / 0.30).clamp(0.0, 1.0) * (n / (n + 3.0));
                let projected = mean + slope * (n - mx);
                let lift = (projected - mean).clamp(0.0, std * 1.25);
                next_center = mean + ramp_weight * lift;
            }
        }
    }

    let z = ((true_pb - next_center) / std).clamp(-4.0, 6.0);
    let prob = (1.0 - normal_cdf(z)).clamp(0.01, 0.95);
    Some((mean, std, z, prob))
}

/// Infer scenario duration in seconds from explicit duration tokens in its name
/// (e.g., `"30s"`, `"15sec"`, `"2 min"`, `"3m"`, `"endurance"`), avoiding false positives
/// like `"1w6ts"`, `"S5"`, `"50cm"`, `"5m"`/`"10m"` (distance in meters), `"180"`, or `"360"`.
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
                    // Restrict bare `m` to 1..=3 so distance-in-meters drills (`5m`, `10m`) aren't misread as 300s/600s.
                    "m" if !had_space && (1.0..=3.0).contains(&val) => Some(val * 60.0),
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
        || combo.contains("1wall")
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
        || has_word("smoothness")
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
    if has_word("dodge") {
        out.push("dodge");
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
        || has_camel_ts_token(scenario_name)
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
    if has_word("entry")
        || has_word("initiate")
        || has_word("novice")
        || has_word("beginner")
        || has_word("bronze")
        || has_word("iron")
    {
        out.push("tier_entry");
    }
    if has_word("intermediate")
        || has_word("adept")
        || has_word("platinum")
        || has_word("diamond")
    {
        out.push("tier_inter");
    }
    if has_word("advanced")
        || has_word("master")
        || has_word("grandmaster")
        || has_word("nova")
        || has_word("astra")
        || has_word("celestial")
        || has_word("elite")
    {
        out.push("tier_adv");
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
        // Distance-in-meters drills must not be misread as 300s/600s minutes.
        assert_eq!(
            infer_duration_secs_from_name("Valorant Strafe Guardian 10m - AD spam MBS (boON's)"),
            None
        );
        assert_eq!(infer_duration_secs_from_name("Val Track Short Strafes - 5m"), None);
    }

    #[test]
    fn subtags_avoid_ts_false_positives_and_detect_benchmark_tiers() {
        let t1 = extract_subtags("1wall 6targets small", Some("Clicking"));
        assert!(t1.contains(&"static_1w"));
        assert!(!t1.contains(&"ts_switch"), "targets must not trigger ts_switch: {t1:?}");

        let t2 = extract_subtags("1wall6targets TE", Some("Clicking"));
        assert!(t2.contains(&"static_1w"));
        assert!(!t2.contains(&"ts_switch"));

        let t3 = extract_subtags("Close Fast Colosseum Robots", None);
        assert!(!t3.contains(&"ts_switch"), "robots must not trigger ts_switch: {t3:?}");

        let t4 = extract_subtags("1w6ts reload v2", Some("Clicking"));
        assert!(t4.contains(&"static_1w"));
        assert!(!t4.contains(&"ts_switch"), "1w6ts is static clicking, not ts_switch");

        let t5 = extract_subtags("Amare beanTS Smooth 30s", Some("Target Switching"));
        assert!(t5.contains(&"ts_switch"));
        assert!(t5.contains(&"smooth"));

        let t6 = extract_subtags("Smoothness Training 60", None);
        assert!(t6.contains(&"smooth"));

        assert!(extract_subtags("VT Pasu Dodge Novice", None).contains(&"tier_entry"));
        assert!(extract_subtags("VT Pasu Dodge Novice", None).contains(&"dodge"));
        assert!(extract_subtags("VT voxTS Intermediate S5", None).contains(&"tier_inter"));
        assert!(extract_subtags("VT Smoothbot Advanced S5", None).contains(&"tier_adv"));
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

        // Strong upward learning ramp yields much higher PB odds than stationary average.
        let (_, _, z_ramp, prob_ramp) =
            compute_score_distribution(&[70.0, 82.0, 92.0, 100.0], 100.0).unwrap();
        assert!(z_ramp < 0.6, "ramp z should project forward, got {z_ramp}");
        assert!(prob_ramp > 0.25, "ramp prob should be high, got {prob_ramp}");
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

    #[test]
    fn empirical_prob_pooling_and_asymmetric_readiness_break_dry_traps() {
        // Weight = 0 leaves prior capture untouched.
        assert!((blend_capture_with_empirical_prob(0.32, 0.01, 5, 0.0) - 0.32).abs() < 1e-9);

        // Deep-cold 1% empirical PB chance sharply dampens prior 32% capture and intensifies with runs.
        let p3 = blend_capture_with_empirical_prob(0.32, 0.01, 3, 0.35);
        let p7 = blend_capture_with_empirical_prob(0.32, 0.01, 7, 0.35);
        assert!(p3 < 0.12, "3-run 1% empirical PB odds should drop 32% capture below 12%, got {p3}");
        assert!(p7 < p3 * 0.5, "7-run 1% odds should dampen much harder than 3-run ({p7} vs {p3})");

        // Near-PB runs (~25% empirical PB chance) remain viable so genuine retries are preserved.
        let p_near = blend_capture_with_empirical_prob(0.32, 0.25, 3, 0.35);
        assert!(p_near > 0.27, "near-PB 25% odds should remain viable, got {p_near}");

        // Asymmetric readiness distinguishes 70%-of-PB cold openers from mild 83% warm-up misses
        // while keeping hot boosts bounded.
        let prof = PotentialProfile::default();
        let rf_hot = compute_readiness_factor(1.05, 3, &prof);
        let rf_mild = compute_readiness_factor(0.83, 1, &prof);
        let rf_cold = compute_readiness_factor(0.70, 1, &prof);
        assert!(rf_hot <= 1.0 + prof.readiness_weight + 1e-9);
        assert!(rf_cold < rf_mild - 0.10, "70% cold miss ({rf_cold}) must penalize more than 83% ({rf_mild})");
        assert!(rf_cold >= 0.75 && rf_cold <= 0.85, "single cold run stays recoverable: {rf_cold}");
    }

    #[test]
    fn early_dry_run_decay_and_strategy_calibration_separation() {
        // 1. Beta-Bernoulli early dry-run decay dampens Run 1-2 misses cleanly.
        assert!((apply_early_dry_run_decay(0.32, 0) - 0.32).abs() < 1e-9);
        let d1 = apply_early_dry_run_decay(0.32, 1);
        let d2 = apply_early_dry_run_decay(0.32, 2);
        assert!((d1 - 0.32 * 0.8).abs() < 1e-9);
        assert!((d2 - 0.32 * (4.0 / 6.0)).abs() < 1e-9);
        assert!(d2 < d1 && d1 < 0.32);

        // 2. Switching strategy presets preserves all empirical calibration parameters & metadata,
        //    and `matching_preset()` remains active while empirically calibrated.
        let mut cal_vel = ClimbPreset::MaxVelocity.to_profile();
        cal_vel.token_ridge_lambda = 5.0;
        cal_vel.friend_prior_precision = 0.10;
        cal_vel.unplayed_capture_rate = 0.82;
        cal_vel.capture_logit_center = 2.05;
        cal_vel.capture_scale = 0.30;
        cal_vel.duration_overhead_secs = 31.0;
        cal_vel.benchmark_boost = 0.50;
        cal_vel.calibration = Some(CalibrationMeta {
            tuned_at_unix: 1_760_000_000,
            loo_scenarios: 7_300,
            replay_runs: 120,
            replay_played_scenarios: 22,
            loo_logit_rmse: Some(0.946),
            cv_replay_rmse: Some(940.0),
            cv_spearman_rho: Some(0.73),
        });
        assert_eq!(cal_vel.matching_preset(), Some(ClimbPreset::MaxVelocity));
        assert!(cal_vel.calibration_summary().unwrap().contains("7,300 LOO"));

        let switched_pb = ClimbPreset::PbPush.apply_to(&cal_vel);
        assert_eq!(switched_pb.matching_preset(), Some(ClimbPreset::PbPush));
        assert_eq!(switched_pb.name, "PB Push");
        assert!((switched_pb.played_capture_weight - 0.35).abs() < 1e-9);
        assert!((switched_pb.unplayed_multiplier - 0.65).abs() < 1e-9);
        // Empirical layer + benchmark boost + metadata preserved untouched!
        assert!((switched_pb.token_ridge_lambda - 5.0).abs() < 1e-9);
        assert!((switched_pb.friend_prior_precision - 0.10).abs() < 1e-9);
        assert!((switched_pb.unplayed_capture_rate - 0.82).abs() < 1e-9);
        assert!((switched_pb.capture_logit_center - 2.05).abs() < 1e-9);
        assert!((switched_pb.capture_scale - 0.30).abs() < 1e-9);
        assert!((switched_pb.duration_overhead_secs - 31.0).abs() < 1e-9);
        assert!((switched_pb.benchmark_boost - 0.50).abs() < 1e-9);
        assert_eq!(switched_pb.calibration, cal_vel.calibration);

        // 3. Merging a background auto-tune result started from Balanced onto a live PbPush
        //    profile never clobbers the live strategy layer.
        let mut tuned_from_bal = ClimbPreset::Balanced.to_profile();
        tuned_from_bal.capture_logit_center = 2.15;
        tuned_from_bal.duration_overhead_secs = 28.5;
        let mut live_pb = switched_pb.clone();
        live_pb.merge_empirical_calibration_from(&tuned_from_bal, false);
        assert_eq!(live_pb.matching_preset(), Some(ClimbPreset::PbPush));
        assert_eq!(live_pb.name, "PB Push");
        assert!((live_pb.played_capture_weight - 0.35).abs() < 1e-9);
        assert!((live_pb.capture_logit_center - 2.15).abs() < 1e-9);
        assert!((live_pb.duration_overhead_secs - 28.5).abs() < 1e-9);

        // 4. Calibration metadata changes alone do not split `content_hash`.
        let mut same_params = cal_vel.clone();
        same_params.calibration = None;
        assert_eq!(
            cal_vel.content_hash(None, None),
            same_params.content_hash(None, None)
        );
    }
}
