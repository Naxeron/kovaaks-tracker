//! Pure table row model, global statistics, filtering, and natural sorting.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::constants::ALL_COLUMNS;
use crate::db::{ScenarioRecord, ScoreRecord};
use crate::formula_expr::CompiledFormula;
use crate::potential::{
    FittedCurveSummary, PotentialBreakdown, PotentialModel, PotentialProfile, PotentialRules,
};
use crate::scoring::{
    NaturalSortKey, calculate_rank_percentile, competition_multiplier, format_with_commas,
    normalize_scenario_name,
};
use crate::stats::LocalScenarioStats;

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

#[derive(Debug, Clone, Default)]
pub struct GlobalStats {
    pub points: i64,
    pub potential_points: i64,
    pub projected_gain: i64,
    pub global_avg_pct: f64,
    pub scenarios_expected_gains: Vec<i64>,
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
}

impl Default for NextRankBreakdown {
    fn default() -> Self {
        Self {
            scenarios_left: "N/A".to_string(),
            live_gap: "N/A".to_string(),
            global_avg_pct: "N/A".to_string(),
            required_avg_pct: "N/A".to_string(),
        }
    }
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
    let mut stats = GlobalStats {
        points: global_points_sum,
        ..Default::default()
    };

    // Pass 1: fit the self-calibrating Potential v2 model & compute global average percentile.
    let model = PotentialModel::fit_with_extras(scenarios, scores, profile.clone(), formula, rules);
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

        // Global potential points & projected gains for "Scenarios to Next".
        let expected_pct = if breakdown.expected_pct > 0.0 {
            breakdown.expected_pct
        } else {
            global_avg_pct
        };
        let expected_rank = ((sc.entries as f64 * (1.0 - expected_pct / 100.0)) as i64).max(1);
        if let Some(u) = user {
            stats.potential_points += (u.rank - 1).max(0);
            let gain = u.rank - expected_rank;
            if gain > 0 {
                stats.projected_gain += gain;
                stats.scenarios_expected_gains.push(gain);
                stats.candidate_sum_entries += sc.entries;
                stats.candidate_sum_current_pts += (sc.entries - u.rank + 1).max(0);
            }
        } else if sc.entries > 0 {
            stats.potential_points += sc.entries;
            if !breakdown.is_unsynced_played {
                let gain = sc.entries - expected_rank + 1;
                if gain > 0 {
                    stats.projected_gain += gain;
                    stats.scenarios_expected_gains.push(gain);
                    stats.candidate_sum_entries += sc.entries;
                }
            }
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

/// Compute the "Next Rank" tooltip breakdown (live gap, scenarios left, current/required avg %).
pub fn compute_next_rank_breakdown(
    stats: &GlobalStats,
    target_next_points: Option<f64>,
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
        };
    }

    if stats.scenarios_expected_gains.is_empty() {
        return NextRankBreakdown {
            scenarios_left: "N/A".to_string(),
            live_gap,
            global_avg_pct,
            required_avg_pct: "N/A".to_string(),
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
    }
}
