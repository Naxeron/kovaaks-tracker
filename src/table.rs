//! Pure table row model, global statistics, filtering, and natural sorting.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::NaiveDate;

use crate::benchmarks::BenchmarkTaxonomy;
use crate::constants::ALL_COLUMNS;
use crate::db::{ScenarioRecord, ScoreEventRecord, ScoreRecord};
use crate::formula_expr::CompiledFormula;
use crate::potential::{
    FittedCurveSummary, PotentialBreakdown, PotentialModel, PotentialProfile, PotentialRules,
};
use crate::scoring::{
    NaturalSortKey, calculate_rank_percentile, competition_multiplier, format_with_commas,
    normalize_scenario_name,
};
use crate::stats::{LocalScenarioStats, median_f64};

#[derive(Debug, Clone, Default)]
pub struct FilterState {
    pub search: String,
    pub losing: bool,
    pub played: bool,
    pub unplayed: bool,
    pub zombies: bool,
    pub hidden: bool,
}

#[derive(Debug, Clone)]
pub struct TableRow {
    pub lid: String,
    pub scenario_name: String,
    pub entries: i64,
    pub my_rank: Option<i64>,
    pub has_friend: bool,
    pub rank_diff: Option<i64>,
    pub is_zombie: bool,
    pub potential_breakdown: PotentialBreakdown,
    pub cells: [String; 17],
}

/// Per-scenario single-run grind candidate used to simulate active grind time to next rank.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QueueGrindCandidate {
    /// Potential priority used to order the grind queue (matches Potential column sort order).
    pub priority: i64,
    /// Scenario total entries (tie-breaker matching Potential ranking).
    pub entries: i64,
    /// Physical expected global points gained on a single clean run (before duration/strategic multipliers).
    pub expected_pts_per_run: f64,
    /// Physical single-run capture probability in `(0, 1]`.
    pub capture_prob: f64,
    /// Clean scenario run duration in seconds (CSV median, name-inferred, or 60s default).
    pub duration_secs: f64,
    /// Local abort/restart rate in `[0.0, 0.80]`.
    pub abort_rate: f64,
    /// Whether the scenario is currently unplayed.
    pub is_unplayed: bool,
}

#[derive(Debug, Clone, Default)]
pub struct GlobalStats {
    pub points: i64,
    pub potential_points: i64,
    pub projected_gain: i64,
    pub global_avg_pct: f64,
    pub scenarios_expected_gains: Vec<i64>,
    pub queue_candidates: Vec<QueueGrindCandidate>,
    pub candidate_sum_entries: i64,
    pub candidate_sum_current_pts: i64,
    pub total_rows: usize,
    pub fitted_curve: FittedCurveSummary,
}

#[derive(Debug, Clone)]
pub struct NextRankBreakdown {
    pub scenarios_left: String,
    pub live_gap: String,
    pub global_avg_pct: String,
    pub required_avg_pct: String,
    /// Compact active grind time for inline header display (e.g. `"~45m"`, `"0m"`, `">3h 20m"`).
    pub grind_time_short: Option<String>,
    /// Detailed queue-walk active grind time for tooltip (e.g. `"~45m (36m - 58m) · 36 runs"`).
    pub grind_time_detail: String,
    /// Empirical velocity reality-check ETA (e.g. `"~52m (24h: 18,400/hr)"`), when enough runs exist.
    pub pace_eta: Option<String>,
    /// Subtle transparency note on queue calibration & run overhead.
    pub grind_calibration_note: Option<String>,
}

impl Default for NextRankBreakdown {
    fn default() -> Self {
        Self {
            scenarios_left: "N/A".to_string(),
            live_gap: "N/A".to_string(),
            global_avg_pct: "N/A".to_string(),
            required_avg_pct: "N/A".to_string(),
            grind_time_short: None,
            grind_time_detail: "N/A".to_string(),
            pace_eta: None,
            grind_calibration_note: None,
        }
    }
}

/// Optional empirical telemetry used to calibrate queue-walk grind time and show a pace check.
#[derive(Debug, Clone, Copy)]
pub struct NextRankPaceContext<'a> {
    /// Recent `local_run` score events (newest first) for empirical realization & overhead calibration.
    pub local_run_events: &'a [ScoreEventRecord],
    /// Default launch/transition overhead from the active `PotentialProfile`.
    pub default_overhead_secs: f64,
    /// Optional active-session or 24h pace `(label, pts_per_hour)` already displayed in the UI.
    pub recent_pace: Option<(&'static str, f64)>,
}

impl Default for NextRankPaceContext<'_> {
    fn default() -> Self {
        Self {
            local_run_events: &[],
            default_overhead_secs: 15.0,
            recent_pace: None,
        }
    }
}

/// Bayesian-shrunk empirical realization & turnaround overhead parameters from logged runs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GrindCalibration {
    pub unplayed_ratio: f64,
    pub played_ratio: f64,
    pub overhead_secs: f64,
    pub unplayed_samples: usize,
    pub played_samples: usize,
    pub overhead_samples: usize,
}

/// Output of walking the Potential-ordered grind queue until cumulative expected points meet `gap`.
#[derive(Debug, Clone, PartialEq)]
pub struct QueueGrindEstimate {
    pub expected_secs: f64,
    pub optimistic_secs: f64,
    pub conservative_secs: Option<f64>,
    pub runs: usize,
    pub exhausted: bool,
    pub shortfall_pts: i64,
}

/// Build display rows and global stats using the default Potential v2 profile.
pub fn build_table_rows(
    scenarios: &[ScenarioRecord],
    scores: &HashMap<String, ScoreRecord>,
    local_stats: &HashMap<String, LocalScenarioStats>,
    zombies: &HashSet<String>,
    hidden: &HashSet<String>,
    show_hidden: bool,
    global_points_sum: i64,
) -> (Vec<TableRow>, GlobalStats) {
    let default_profile = PotentialProfile::default();
    let empty_played = HashSet::new();
    build_table_rows_with_profile(
        scenarios,
        scores,
        local_stats,
        zombies,
        hidden,
        show_hidden,
        global_points_sum,
        &default_profile,
        &empty_played,
    )
}

/// Build display rows and global stats using a live-editable `PotentialProfile` and
/// `user_played_lids` guard set.
#[allow(clippy::too_many_arguments)]
pub fn build_table_rows_with_profile(
    scenarios: &[ScenarioRecord],
    scores: &HashMap<String, ScoreRecord>,
    local_stats: &HashMap<String, LocalScenarioStats>,
    zombies: &HashSet<String>,
    hidden: &HashSet<String>,
    show_hidden: bool,
    global_points_sum: i64,
    profile: &PotentialProfile,
    user_played_lids: &HashSet<String>,
) -> (Vec<TableRow>, GlobalStats) {
    build_table_rows_with_extras(
        scenarios,
        scores,
        local_stats,
        zombies,
        hidden,
        show_hidden,
        global_points_sum,
        profile,
        None,
        None,
        user_played_lids,
    )
}

/// Build display rows and global stats using a live-editable `PotentialProfile`, optional
/// hot-reloaded `CompiledFormula` script & `PotentialRules`, and `user_played_lids` guard set.
#[allow(clippy::too_many_arguments)]
pub fn build_table_rows_with_extras(
    scenarios: &[ScenarioRecord],
    scores: &HashMap<String, ScoreRecord>,
    local_stats: &HashMap<String, LocalScenarioStats>,
    zombies: &HashSet<String>,
    hidden: &HashSet<String>,
    show_hidden: bool,
    global_points_sum: i64,
    profile: &PotentialProfile,
    formula: Option<Arc<CompiledFormula>>,
    rules: Option<Arc<PotentialRules>>,
    user_played_lids: &HashSet<String>,
) -> (Vec<TableRow>, GlobalStats) {
    build_table_rows_with_taxonomy(
        scenarios,
        scores,
        local_stats,
        zombies,
        hidden,
        show_hidden,
        global_points_sum,
        profile,
        formula,
        rules,
        None,
        user_played_lids,
    )
}

/// Build display rows and global stats with optional [`BenchmarkTaxonomy`] injected into `PotentialModel`.
#[allow(clippy::too_many_arguments)]
pub fn build_table_rows_with_taxonomy(
    scenarios: &[ScenarioRecord],
    scores: &HashMap<String, ScoreRecord>,
    local_stats: &HashMap<String, LocalScenarioStats>,
    zombies: &HashSet<String>,
    hidden: &HashSet<String>,
    show_hidden: bool,
    global_points_sum: i64,
    profile: &PotentialProfile,
    formula: Option<Arc<CompiledFormula>>,
    rules: Option<Arc<PotentialRules>>,
    taxonomy: Option<Arc<BenchmarkTaxonomy>>,
    user_played_lids: &HashSet<String>,
) -> (Vec<TableRow>, GlobalStats) {
    build_table_rows_with_taxonomy_at(
        scenarios,
        scores,
        local_stats,
        zombies,
        hidden,
        show_hidden,
        global_points_sum,
        profile,
        formula,
        rules,
        taxonomy,
        user_played_lids,
        None,
    )
}

/// Build display rows and global stats with optional [`BenchmarkTaxonomy`] and an optional
/// deterministic `reference_date` for `PotentialModel` PB-age modifiers.
#[allow(clippy::too_many_arguments)]
pub fn build_table_rows_with_taxonomy_at(
    scenarios: &[ScenarioRecord],
    scores: &HashMap<String, ScoreRecord>,
    local_stats: &HashMap<String, LocalScenarioStats>,
    zombies: &HashSet<String>,
    hidden: &HashSet<String>,
    show_hidden: bool,
    global_points_sum: i64,
    profile: &PotentialProfile,
    formula: Option<Arc<CompiledFormula>>,
    rules: Option<Arc<PotentialRules>>,
    taxonomy: Option<Arc<BenchmarkTaxonomy>>,
    user_played_lids: &HashSet<String>,
    reference_date: Option<NaiveDate>,
) -> (Vec<TableRow>, GlobalStats) {
    let mut stats = GlobalStats {
        points: global_points_sum,
        ..Default::default()
    };

    // Pass 1: fit the self-calibrating Potential v3 model & compute global average percentile.
    let mut model = PotentialModel::fit_with_context(
        scenarios,
        scores,
        profile.clone(),
        formula,
        rules,
        taxonomy,
        Some(local_stats),
    );
    if let Some(date) = reference_date {
        model = model.with_reference_date(date);
    }
    stats.fitted_curve = model.curve.clone();

    let mut total_pct = 0.0f64;
    let mut total_pct_count = 0usize;
    for sc in scenarios {
        if let Some(score) = scores.get(&sc.lid)
            && let Some(user) = &score.user
            && let Some(pct) = calculate_rank_percentile(user.rank, sc.entries)
        {
            total_pct += pct;
            total_pct_count += 1;
        }
    }
    let global_avg_pct = if total_pct_count > 0 {
        total_pct / total_pct_count as f64
    } else {
        50.0
    };
    stats.global_avg_pct = global_avg_pct;

    let mut played_rows = Vec::new();
    let mut unplayed_rows = Vec::new();

    for sc in scenarios {
        let is_hidden = hidden.contains(&sc.lid);
        if show_hidden != is_hidden {
            continue;
        }

        let norm_name = normalize_scenario_name(&sc.name);
        let is_zombie = zombies.contains(&norm_name);

        let score_rec = scores.get(&sc.lid);
        let user = score_rec.and_then(|r| r.user.as_ref());
        let friends = score_rec.map(|r| r.friends.as_slice()).unwrap_or(&[]);
        let has_user = user.is_some();
        let has_friends = !friends.is_empty();

        let lstats = local_stats.get(&sc.name);
        let local_runs = lstats.map(|s| s.count).unwrap_or(0);

        let comp_mult = competition_multiplier(sc.popularity_trend);

        let breakdown = model.evaluate_scenario(sc, score_rec, lstats, user_played_lids);
        let potential_val = breakdown.final_potential;

        // Global potential points & projected gains for "Scenarios to Next" and active grind queue.
        let expected_pct = if breakdown.expected_pct > 0.0 {
            breakdown.expected_pct
        } else {
            global_avg_pct
        };
        let expected_rank = ((sc.entries as f64 * (1.0 - expected_pct / 100.0)) as i64).max(1);
        if let Some(u) = user {
            stats.potential_points += (u.rank - 1).max(0);
            let gain = u.rank - expected_rank;
            if gain > 0 && !is_zombie {
                stats.projected_gain += gain;
                stats.scenarios_expected_gains.push(gain);
                stats.candidate_sum_entries += sc.entries;
                stats.candidate_sum_current_pts += (sc.entries - u.rank + 1).max(0);
            }
        } else if sc.entries > 0 {
            stats.potential_points += sc.entries;
            if !breakdown.is_unsynced_played && !is_zombie {
                let gain = sc.entries - expected_rank + 1;
                if gain > 0 {
                    stats.projected_gain += gain;
                    stats.scenarios_expected_gains.push(gain);
                    stats.candidate_sum_entries += sc.entries;
                }
            }
        }
        if !is_zombie
            && !breakdown.is_unsynced_played
            && potential_val > 0
            && breakdown.expected_pts_per_run.is_finite()
            && breakdown.expected_pts_per_run > 0.0
        {
            let capture_prob = if breakdown.raw_capture_prob > 0.0 {
                breakdown.raw_capture_prob
            } else {
                breakdown.capture_factor
            };
            let duration_secs = breakdown
                .duration_secs
                .filter(|&d| d.is_finite() && d >= 3.0)
                .unwrap_or(60.0);
            stats.queue_candidates.push(QueueGrindCandidate {
                priority: potential_val,
                entries: sc.entries,
                expected_pts_per_run: breakdown.expected_pts_per_run,
                capture_prob: capture_prob.clamp(0.01, 1.0),
                duration_secs,
                abort_rate: breakdown.abort_rate.unwrap_or(0.0).clamp(0.0, 0.80),
                is_unplayed: breakdown.is_unplayed,
            });
        }

        // Top friend (lowest rank).
        let best_friend = friends.iter().min_by_key(|f| f.rank);

        let my_rank_str = user.map(|u| u.rank.to_string()).unwrap_or_default();
        let my_score_str = user.map(|u| u.score.clone()).unwrap_or_default();
        let score_date_str = user.map(|u| u.date.clone()).unwrap_or_default();

        let top_friend_str = best_friend.map(|f| f.friend.clone()).unwrap_or_default();
        let friend_rank_str = best_friend.map(|f| f.rank.to_string()).unwrap_or_default();
        let friend_score_str = best_friend.map(|f| f.score.clone()).unwrap_or_default();
        let friend_date_str = best_friend.map(|f| f.date.clone()).unwrap_or_default();

        let my_pct_val = user.and_then(|u| {
            (sc.entries > 0).then_some((1.0 - u.rank as f64 / sc.entries as f64) * 100.0)
        });
        let friend_pct_val = best_friend.and_then(|f| {
            (sc.entries > 0).then_some((1.0 - f.rank as f64 / sc.entries as f64) * 100.0)
        });

        let pct_str = my_pct_val.map(|p| format!("{p:.2}%")).unwrap_or_default();
        let friend_pct_str = friend_pct_val
            .map(|p| format!("{p:.2}%"))
            .unwrap_or_default();

        let rank_diff = match (user, best_friend) {
            (Some(u), Some(f)) => Some(u.rank - f.rank),
            _ => None,
        };
        let rank_diff_str = rank_diff.map(|d| d.to_string()).unwrap_or_default();

        let pctile_diff_str = match (my_pct_val, friend_pct_val) {
            (Some(my_p), Some(fr_p)) => {
                // Match JS/Python subtraction of rounded 2dp percentages.
                let my_r = (my_p * 100.0).round() / 100.0;
                let fr_r = (fr_p * 100.0).round() / 100.0;
                format!("{:+.2}%", my_r - fr_r)
            }
            _ => String::new(),
        };

        let new_24h_str = if sc.new_entries_24h > 0 {
            sc.new_entries_24h.to_string()
        } else {
            "0".to_string()
        };

        let row = TableRow {
            lid: sc.lid.clone(),
            scenario_name: sc.name.clone(),
            entries: sc.entries,
            my_rank: user.map(|u| u.rank),
            has_friend: best_friend.is_some(),
            rank_diff,
            is_zombie,
            potential_breakdown: breakdown,
            cells: [
                sc.name.clone(),
                sc.entries.to_string(),
                new_24h_str,
                format!("{comp_mult:.2}x"),
                local_runs.to_string(),
                potential_val.to_string(),
                my_rank_str,
                my_score_str,
                score_date_str,
                top_friend_str,
                friend_rank_str,
                friend_score_str,
                friend_date_str,
                pct_str,
                friend_pct_str,
                rank_diff_str,
                pctile_diff_str,
            ],
        };

        if has_user || has_friends {
            played_rows.push(row);
        } else {
            unplayed_rows.push(row);
        }
    }

    stats
        .scenarios_expected_gains
        .sort_unstable_by(|a, b| b.cmp(a));
    stats.queue_candidates.sort_unstable_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| b.entries.cmp(&a.entries))
    });
    played_rows.extend(unplayed_rows);
    stats.total_rows = played_rows.len();

    (played_rows, stats)
}

/// Filter and sort row indices into `all_rows` without cloning row data.
pub fn filter_and_sort_indices(
    all_rows: &[TableRow],
    filters: &FilterState,
    include_zombies: bool,
    sort_col: usize,
    sort_asc: bool,
) -> Vec<usize> {
    let search_lower = filters.search.to_lowercase();
    let any_status_filter = filters.losing || filters.played || filters.unplayed;

    let mut indices: Vec<usize> = all_rows
        .iter()
        .enumerate()
        .filter(|(_, row)| {
            if !search_lower.is_empty()
                && !row
                    .cells
                    .iter()
                    .any(|cell| cell.to_lowercase().contains(&search_lower))
            {
                return false;
            }
            if !include_zombies && !filters.zombies && row.is_zombie {
                return false;
            }
            if any_status_filter {
                let is_played = row.my_rank.is_some();
                let is_losing = is_played
                    && row.has_friend
                    && row.rank_diff.is_some_and(|d| d > 0);
                let is_unplayed = !is_played;
                let matches = (filters.losing && is_losing)
                    || (filters.played && is_played)
                    || (filters.unplayed && is_unplayed);
                if !matches {
                    return false;
                }
            }
            true
        })
        .map(|(i, _)| i)
        .collect();

    if sort_col < ALL_COLUMNS.len() {
        // Precompute sort keys once per filtered row (O(N) parses instead of O(N log N)).
        let keys: Vec<(usize, NaturalSortKey)> = indices
            .iter()
            .map(|&idx| (idx, NaturalSortKey::parse(&all_rows[idx].cells[sort_col])))
            .collect();
        let mut order: Vec<usize> = (0..keys.len()).collect();
        order.sort_by(|&a, &b| keys[a].1.cmp_directional(&keys[b].1, sort_asc));
        indices = order.into_iter().map(|i| keys[i].0).collect();
    }

    indices
}

/// Identify columns (other than `Scenario`) that are completely empty across `filtered_indices`.
pub fn compute_auto_hidden_columns(
    all_rows: &[TableRow],
    filtered_indices: &[usize],
) -> Vec<bool> {
    let mut hidden = vec![false; ALL_COLUMNS.len()];
    if filtered_indices.is_empty() {
        return hidden;
    }
    for (col_idx, slot) in hidden.iter_mut().enumerate().skip(1) {
        let is_empty = filtered_indices
            .iter()
            .all(|&row_idx| all_rows[row_idx].cells[col_idx].trim().is_empty());
        *slot = is_empty;
    }
    hidden
}

/// Compute filtered subtotal `(points, potential_points)` when `always_show_total_points == false`.
pub fn compute_filtered_point_totals(
    all_rows: &[TableRow],
    filtered_indices: &[usize],
) -> (i64, i64) {
    let mut pts = 0i64;
    let mut pot = 0i64;
    for &idx in filtered_indices {
        let row = &all_rows[idx];
        if let Some(rank) = row.my_rank {
            if row.entries >= 1 && rank >= 1 && rank <= row.entries {
                pts += row.entries - rank + 1;
            }
            pot += (rank - 1).max(0);
        } else if row.entries > 0 {
            pot += row.entries;
        }
    }
    (pts, pot)
}

/// Format active grind seconds concisely in play-time units (`s`, `m`, `h`, never calendar days).
pub fn format_duration_compact(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return "0m".to_string();
    }
    if secs < 59.5 {
        return format!("{}s", secs.round().max(1.0) as i64);
    }
    let total_mins = (secs / 60.0).round() as i64;
    if total_mins < 60 {
        return format!("{total_mins}m");
    }
    if total_mins < 6_000 {
        let hrs = total_mins / 60;
        let rem = total_mins % 60;
        if rem == 0 {
            format!("{hrs}h")
        } else {
            format!("{hrs}h {rem:02}m")
        }
    } else {
        let hrs = (secs / 3600.0).round() as i64;
        format!("{}h", format_with_commas(hrs))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EventPredTier {
    /// Modern event with explicit physical `expected_pts_per_run`.
    ExactEpr,
    /// Pre-`expected_pts_per_run` event with a structured `PotentialBreakdown`.
    BreakdownFallback,
    /// Legacy event with only `potential_before` (often uncalibrated priority points).
    LegacyPotential,
}

fn event_expected_pts_per_run(ev: &ScoreEventRecord) -> Option<(f64, EventPredTier)> {
    if let Some(raw_bd) = ev.breakdown_before_json.as_deref()
        && let Ok(bd) = serde_json::from_str::<PotentialBreakdown>(raw_bd)
    {
        if bd.expected_pts_per_run.is_finite() && bd.expected_pts_per_run > 0.0 {
            return Some((bd.expected_pts_per_run, EventPredTier::ExactEpr));
        }
        // Back-compatibility for historical events logged before `expected_pts_per_run` existed.
        let cap = if bd.raw_capture_prob.is_finite() && bd.raw_capture_prob > 0.0 {
            bd.raw_capture_prob.clamp(0.01, 1.25)
        } else {
            bd.capture_factor.clamp(0.01, 1.25)
        };
        let mut base = (bd.base_gain_pts.max(0) as f64) * cap;
        if bd.tie_wall_bonus > 0 {
            base += bd.tie_wall_bonus as f64;
        }
        let phys = base
            * bd.leverage_factor.clamp(0.5, 2.0)
            * bd.plateau_factor.clamp(0.1, 1.5)
            * bd.effort_factor.clamp(0.5, 1.5)
            * bd.readiness_factor.clamp(0.5, 1.5)
            * bd.trend_factor.clamp(0.5, 1.5)
            * bd.pb_age_factor.clamp(0.5, 2.0);
        if phys.is_finite() && phys > 0.0 {
            return Some((phys, EventPredTier::BreakdownFallback));
        }
    }
    ev.potential_before
        .filter(|&p| p > 0)
        .map(|p| (p as f64, EventPredTier::LegacyPotential))
}

#[derive(Default)]
struct TieredBucket {
    exact: (f64, f64, usize),    // (pred_sum, act_sum, count)
    breakdown: (f64, f64, usize),
    legacy: (f64, f64, usize),
}

impl TieredBucket {
    fn push(&mut self, pred: f64, act: f64, tier: EventPredTier) {
        let slot = match tier {
            EventPredTier::ExactEpr => &mut self.exact,
            EventPredTier::BreakdownFallback => &mut self.breakdown,
            EventPredTier::LegacyPotential => &mut self.legacy,
        };
        slot.0 += pred;
        slot.1 += act;
        slot.2 += 1;
    }

    /// Prefer exact modern `expected_pts_per_run` events once `>= 8` exist; otherwise
    /// prefer structured breakdowns (`>= 8`) over legacy `potential_before` fallbacks so
    /// uncalibrated historical runs do not poison realization ratios.
    fn select(&self) -> (f64, f64, usize) {
        const MIN_TIER_SAMPLES: usize = 8;
        if self.exact.2 >= MIN_TIER_SAMPLES {
            return self.exact;
        }
        let modern_n = self.exact.2 + self.breakdown.2;
        if modern_n >= MIN_TIER_SAMPLES {
            return (
                self.exact.0 + self.breakdown.0,
                self.exact.1 + self.breakdown.1,
                modern_n,
            );
        }
        (
            self.exact.0 + self.breakdown.0 + self.legacy.0,
            self.exact.1 + self.breakdown.1 + self.legacy.1,
            modern_n + self.legacy.2,
        )
    }
}

/// Derive Bayesian-shrunk realization ratios and empirical turnaround overhead from `local_run` events.
pub fn calibrate_grind_from_events(
    events: &[ScoreEventRecord],
    default_overhead_secs: f64,
) -> GrindCalibration {
    let base_ovh = if default_overhead_secs.is_finite() {
        default_overhead_secs.clamp(0.0, 60.0)
    } else {
        15.0
    };

    let mut unpl_bucket = TieredBucket::default();
    let mut play_bucket = TieredBucket::default();
    let mut overheads: Vec<f64> = Vec::new();

    for ev in events {
        if ev.trigger != "local_run" || ev.entries_after <= 0 {
            continue;
        }
        if let Some((pred, tier)) = event_expected_pts_per_run(ev)
            && pred > 0.0
        {
            let act = ev.climb_points_delta.max(0) as f64;
            if ev.rank_before.is_none() {
                unpl_bucket.push(pred, act, tier);
            } else {
                play_bucket.push(pred, act, tier);
            }
        }
        if let Some(ovh) = ev.overhead_secs
            && ovh.is_finite()
            && (0.0..=180.0).contains(&ovh)
        {
            overheads.push(ovh);
        }
    }

    let (unpl_pred, unpl_act, unpl_n) = unpl_bucket.select();
    let (play_pred, play_act, play_n) = play_bucket.select();

    const UNPL_PRIOR_RUNS: f64 = 8.0;
    const PLAY_PRIOR_RUNS: f64 = 10.0;
    const OVH_PRIOR_RUNS: f64 = 5.0;

    let unplayed_ratio = if unpl_n > 0 && unpl_pred > 0.0 {
        let emp = (unpl_act / unpl_pred).clamp(0.35, 1.50);
        let n = unpl_n as f64;
        ((n * emp + UNPL_PRIOR_RUNS) / (n + UNPL_PRIOR_RUNS)).clamp(0.45, 1.35)
    } else {
        1.0
    };
    let played_ratio = if play_n > 0 && play_pred > 0.0 {
        let emp = (play_act / play_pred).clamp(0.25, 1.60);
        let n = play_n as f64;
        ((n * emp + PLAY_PRIOR_RUNS) / (n + PLAY_PRIOR_RUNS)).clamp(0.35, 1.40)
    } else {
        1.0
    };
    let overhead_secs = if overheads.len() >= 5
        && let Some(med) = median_f64(&overheads)
    {
        let n = overheads.len() as f64;
        ((n * med + OVH_PRIOR_RUNS * base_ovh) / (n + OVH_PRIOR_RUNS)).clamp(0.0, 90.0)
    } else {
        base_ovh
    };

    GrindCalibration {
        unplayed_ratio,
        played_ratio,
        overhead_secs,
        unplayed_samples: unpl_n,
        played_samples: play_n,
        overhead_samples: overheads.len(),
    }
}

fn candidate_run_secs(c: &QueueGrindCandidate, overhead_secs: f64) -> f64 {
    let dur = c.duration_secs.clamp(3.0, 1800.0);
    let base = dur + overhead_secs;
    let a = c.abort_rate.clamp(0.0, 0.80);
    let abort_extra = if a > 0.0 {
        (a / (1.0 - a)) * (0.35 * dur + 0.5 * overhead_secs)
    } else {
        0.0
    };
    base + abort_extra
}

fn candidate_expected_gain(c: &QueueGrindCandidate, cal: GrindCalibration) -> f64 {
    let ratio = if c.is_unplayed {
        cal.unplayed_ratio
    } else {
        cal.played_ratio
    };
    (c.expected_pts_per_run * ratio).max(0.0)
}

fn walk_queue_scaled(
    candidates: &[QueueGrindCandidate],
    gap_f: f64,
    cal: GrindCalibration,
    gain_mult: f64,
) -> Option<f64> {
    let mut cum_pts = 0.0f64;
    let mut cum_secs = 0.0f64;
    for c in candidates {
        let gain = candidate_expected_gain(c, cal) * gain_mult;
        if gain <= 0.0 {
            continue;
        }
        cum_pts += gain;
        cum_secs += candidate_run_secs(c, cal.overhead_secs);
        if cum_pts >= gap_f {
            return Some(cum_secs);
        }
    }
    None
}

/// Simulate playing down the Potential-sorted grind queue until cumulative expected points
/// cover `gap_pts`, accounting for diminishing returns, scenario durations, overhead, abort
/// restarts, empirical calibration, and run-to-run + session-form uncertainty.
pub fn simulate_queue_grind_time(
    candidates: &[QueueGrindCandidate],
    gap_pts: i64,
    cal: GrindCalibration,
) -> QueueGrindEstimate {
    if gap_pts <= 0 {
        return QueueGrindEstimate {
            expected_secs: 0.0,
            optimistic_secs: 0.0,
            conservative_secs: Some(0.0),
            runs: 0,
            exhausted: false,
            shortfall_pts: 0,
        };
    }

    let gap_f = gap_pts as f64;
    let mut cum_pts = 0.0f64;
    let mut cum_secs = 0.0f64;
    let mut cum_var = 0.0f64;
    let mut runs = 0usize;

    for c in candidates {
        let mu = candidate_expected_gain(c, cal);
        if mu <= 0.0 {
            continue;
        }
        let run_secs = candidate_run_secs(c, cal.overhead_secs);
        let var_i = if c.is_unplayed {
            // Unplayed runs always score on Run 1; typical run-to-run CV ~0.30 around expected gain.
            (0.30 * mu).powi(2)
        } else {
            // Played runs are Bernoulli-like with single-run hit probability `capture_prob`.
            let p = c.capture_prob.clamp(0.05, 0.95);
            mu * mu * ((1.0 - p) / p).min(12.0)
        };
        cum_pts += mu;
        cum_secs += run_secs;
        cum_var += var_i;
        runs += 1;
        if cum_pts >= gap_f {
            let sigma_run = if cum_pts > 0.0 {
                cum_var.sqrt() / cum_pts
            } else {
                0.0
            };
            const SIGMA_SYS: f64 = 0.20;
            const Z_BAND: f64 = 0.85;
            let sigma_tot = (sigma_run * sigma_run + SIGMA_SYS * SIGMA_SYS).sqrt();
            let band_delta = (Z_BAND * sigma_tot).clamp(0.12, 1.0);
            let fast_mult = 1.0 + band_delta;
            let slow_mult = 1.0 / fast_mult;

            let optimistic_secs = walk_queue_scaled(candidates, gap_f, cal, fast_mult)
                .unwrap_or(cum_secs)
                .min(cum_secs);
            let conservative_secs = walk_queue_scaled(candidates, gap_f, cal, slow_mult)
                .map(|s| s.max(cum_secs));

            return QueueGrindEstimate {
                expected_secs: cum_secs,
                optimistic_secs,
                conservative_secs,
                runs,
                exhausted: false,
                shortfall_pts: 0,
            };
        }
    }

    QueueGrindEstimate {
        expected_secs: cum_secs,
        optimistic_secs: cum_secs,
        conservative_secs: None,
        runs,
        exhausted: true,
        shortfall_pts: (gap_f - cum_pts).ceil().max(1.0) as i64,
    }
}

fn fallback_logged_pace(
    events: &[ScoreEventRecord],
    overhead_secs: f64,
) -> Option<(&'static str, f64)> {
    let mut runs = 0usize;
    let mut total_climb = 0i64;
    let mut total_wall_secs = 0.0f64;
    for ev in events {
        if ev.trigger != "local_run" || ev.entries_after <= 0 {
            continue;
        }
        runs += 1;
        total_climb += ev.climb_points_delta;
        let dur = ev.run_duration_secs.unwrap_or(60.0).clamp(5.0, 600.0);
        let ovh = ev
            .overhead_secs
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(overhead_secs)
            .clamp(0.0, 180.0);
        total_wall_secs += dur + ovh;
    }
    if runs >= 5 && total_climb > 0 && total_wall_secs >= 60.0 {
        Some(("avg", total_climb as f64 / (total_wall_secs / 3600.0)))
    } else {
        None
    }
}

/// Compute the "Next Rank" tooltip breakdown (live gap, scenarios left, active grind time, pace check).
pub fn compute_next_rank_breakdown(
    stats: &GlobalStats,
    target_next_points: Option<f64>,
) -> NextRankBreakdown {
    compute_next_rank_breakdown_with_context(stats, target_next_points, NextRankPaceContext::default())
}

/// Compute the "Next Rank" breakdown with empirical `score_events` calibration & recent pace check.
pub fn compute_next_rank_breakdown_with_context(
    stats: &GlobalStats,
    target_next_points: Option<f64>,
    ctx: NextRankPaceContext<'_>,
) -> NextRankBreakdown {
    if stats.points <= 0 {
        return NextRankBreakdown::default();
    }
    let Some(target_pts) = target_next_points else {
        return NextRankBreakdown::default();
    };
    let diff = (target_pts - stats.points as f64) as i64;
    let live_gap = if diff > 0 {
        format!("+{}", format_with_commas(diff))
    } else {
        "+0".to_string()
    };
    let global_avg_pct = format!("{:.2}%", stats.global_avg_pct);

    if diff <= 0 {
        return NextRankBreakdown {
            scenarios_left: "0".to_string(),
            live_gap,
            global_avg_pct,
            required_avg_pct: "0.00%".to_string(),
            grind_time_short: Some("0m".to_string()),
            grind_time_detail: "0m (next daily sync)".to_string(),
            pace_eta: None,
            grind_calibration_note: None,
        };
    }

    let cal = calibrate_grind_from_events(ctx.local_run_events, ctx.default_overhead_secs);
    let cal_runs = cal.unplayed_samples + cal.played_samples;

    let (grind_time_short, grind_time_detail, grind_calibration_note) =
        if stats.queue_candidates.is_empty() {
            (None, "N/A".to_string(), None)
        } else {
            let sim = simulate_queue_grind_time(&stats.queue_candidates, diff, cal);
            let note = if cal_runs >= 5 {
                Some(format!(
                    "Queue model · calibrated on {} runs ({:.0}s ovh)",
                    format_with_commas(cal_runs as i64),
                    cal.overhead_secs
                ))
            } else {
                Some(format!(
                    "Queue model · {:.0}s run overhead",
                    cal.overhead_secs
                ))
            };
            if sim.exhausted {
                let base_str = format_duration_compact(sim.expected_secs);
                let runs_lbl = if sim.runs == 1 {
                    "1 run".to_string()
                } else {
                    format!("{} runs", format_with_commas(sim.runs as i64))
                };
                (
                    Some(format!(">{base_str}")),
                    format!(
                        ">{base_str} ({runs_lbl} · {} pts short)",
                        format_with_commas(sim.shortfall_pts)
                    ),
                    note,
                )
            } else {
                let mid_str = format_duration_compact(sim.expected_secs);
                let lo_str = format_duration_compact(sim.optimistic_secs);
                let hi_str = sim.conservative_secs.map(format_duration_compact);
                let runs_lbl = if sim.runs == 1 {
                    "1 run".to_string()
                } else {
                    format!("{} runs", format_with_commas(sim.runs as i64))
                };
                let detail = match hi_str {
                    Some(ref h) if lo_str == mid_str && h == &mid_str => {
                        format!("~{mid_str} · {runs_lbl}")
                    }
                    Some(ref h) => format!("~{mid_str} ({lo_str} - {h}) · {runs_lbl}"),
                    None => format!("~{mid_str} ({lo_str}+) · {runs_lbl}"),
                };
                (Some(format!("~{mid_str}")), detail, note)
            }
        };

    let pace_eta = ctx
        .recent_pace
        .filter(|&(_, pph)| pph.is_finite() && pph >= 1.0)
        .or_else(|| fallback_logged_pace(ctx.local_run_events, cal.overhead_secs))
        .map(|(lbl, pph)| {
            let secs = (diff as f64 / pph) * 3600.0;
            format!(
                "~{} ({lbl}: {}/hr)",
                format_duration_compact(secs),
                format_with_commas(pph.round() as i64)
            )
        });

    if stats.scenarios_expected_gains.is_empty() {
        return NextRankBreakdown {
            scenarios_left: "N/A".to_string(),
            live_gap,
            global_avg_pct,
            required_avg_pct: "N/A".to_string(),
            grind_time_short,
            grind_time_detail,
            pace_eta,
            grind_calibration_note,
        };
    }

    let mut sum_gains = 0i64;
    let mut count = 0usize;
    let mut scenarios_left = format!(">{}", stats.scenarios_expected_gains.len());
    for &gain in &stats.scenarios_expected_gains {
        sum_gains += gain;
        count += 1;
        if sum_gains >= diff {
            scenarios_left = count.to_string();
            break;
        }
    }

    let required_avg_pct = if stats.candidate_sum_entries > 0 {
        let req = 100.0 * (diff + stats.candidate_sum_current_pts) as f64
            / stats.candidate_sum_entries as f64;
        if req > 100.0 {
            ">100%".to_string()
        } else if req <= 0.0 {
            "0.00%".to_string()
        } else {
            format!("{req:.2}%")
        }
    } else {
        "N/A".to_string()
    };

    NextRankBreakdown {
        scenarios_left,
        live_gap,
        global_avg_pct,
        required_avg_pct,
        grind_time_short,
        grind_time_detail,
        pace_eta,
        grind_calibration_note,
    }
}
