//! Headless offline evaluation, diffing, coordinate optimization, and live status inspection
//! for the Potential v2 formula and sandboxed `potential_formula.expr` scripts.
//!
//! Opens `data/cache.sqlite` strictly read-only (safe while the native GUI is running in WAL mode)
//! so an agent or developer can validate candidate profiles/formulas across all played scenarios
//! (strict LOO) and historical `local_run` score events before pushing a live hot-reload.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{Local, NaiveDate, NaiveDateTime};
use serde::{Deserialize, Serialize};

use crate::benchmarks::{
    BenchmarkTaxonomy, build_benchmark_taxonomy, load_all_benchmark_profiles,
};
use crate::config::load_config;
use crate::db::{
    CacheDb, ProfileSnapshotRecord, ScenarioRecord, ScoreEventRecord, ScoreRecord, UserActionRecord,
    UserScore,
};
use crate::formula_expr::{CompiledFormula, POTENTIAL_FORMULA_FILENAME, load_formula_file};
use crate::potential::{
    CalibrationMeta, POTENTIAL_PROFILE_FILENAME, POTENTIAL_RULES_FILENAME, PotentialBreakdown,
    PotentialModel, PotentialProfile, PotentialRules, apply_early_dry_run_decay,
    blend_capture_with_empirical_prob, build_formula_features, calibrate_profile_from_events,
    compute_readiness_factor, load_potential_profile, load_potential_rules, logit,
    played_capture_probability_curved, save_potential_profile, spearman_correlation,
};
use crate::scoring::{calculate_rank_percentile, clean_aim_type, format_with_commas, normalize_scenario_name};
use crate::stats::{LocalScenarioStats, LocalStatRecord, median_f64};
use crate::worker::{
    EXPERIMENTS_LEDGER_FILENAME, ExperimentLedgerEntry, LIVE_STATE_FILENAME, LiveStateSnapshot,
};

/// Read-only in-memory dataset loaded from `cache.sqlite` for fast repeated evaluation.
#[derive(Debug, Clone)]
pub struct EvalDataset {
    pub scenarios: Vec<ScenarioRecord>,
    pub scores: HashMap<String, ScoreRecord>,
    pub local_stats: HashMap<String, LocalScenarioStats>,
    pub zombies: HashSet<String>,
    pub user_played_lids: HashSet<String>,
    pub hidden_lids: HashSet<String>,
    pub local_run_events: Vec<ScoreEventRecord>,
    pub profile_snapshots: Vec<ProfileSnapshotRecord>,
    pub recent_user_actions: Vec<UserActionRecord>,
    pub reference_date: NaiveDate,
    pub benchmark_taxonomy: Option<Arc<BenchmarkTaxonomy>>,
}

impl EvalDataset {
    /// Load a snapshot strictly read-only from `db_path` (safe alongside a live GUI).
    pub fn load_readonly(
        db_path: &Path,
        min_entries: u32,
        hidden_lids: HashSet<String>,
    ) -> Result<Self, String> {
        if !db_path.exists() {
            return Err(format!("SQLite cache not found at {}", db_path.display()));
        }
        let db = CacheDb::open_readonly(db_path);
        let (scenarios, scores) = db
            .load_filtered_scenarios_and_scores_readonly(min_entries)
            .map_err(|e| format!("Failed reading scenarios/scores: {e}"))?;
        let raw_local = db
            .load_local_stats_readonly()
            .map_err(|e| format!("Failed reading local_stats: {e}"))?;
        let (zombies, user_played_lids) = db
            .load_zombies_and_unverified_played_readonly()
            .map_err(|e| format!("Failed reading zombies/played lids: {e}"))?;
        let local_run_events = db
            .load_local_run_score_events_readonly(5_000)
            .map_err(|e| format!("Failed reading score_events: {e}"))?;
        let profile_snapshots = db.load_profile_snapshots_readonly().unwrap_or_default();
        let recent_user_actions = db.load_recent_user_actions_readonly(500).unwrap_or_default();

        let now_dt = Local::now().naive_local();
        let local_stats = convert_local_stat_records(&raw_local, now_dt);

        let benchmark_taxonomy = db_path
            .parent()
            .map(|data_dir| {
                let profiles = load_all_benchmark_profiles(data_dir);
                let defs = db
                    .load_all_benchmark_definitions_readonly()
                    .unwrap_or_default();
                let tax = build_benchmark_taxonomy(&profiles, &defs, None, &scores, &local_stats);
                (!tax.is_empty()).then(|| Arc::new(tax))
            })
            .flatten();

        Ok(Self {
            scenarios,
            scores,
            local_stats,
            zombies,
            user_played_lids,
            hidden_lids,
            local_run_events,
            profile_snapshots,
            recent_user_actions,
            reference_date: now_dt.date(),
            benchmark_taxonomy,
        })
    }
}

fn convert_local_stat_records(
    raw: &HashMap<String, LocalStatRecord>,
    now_dt: NaiveDateTime,
) -> HashMap<String, LocalScenarioStats> {
    let mut out = HashMap::with_capacity(raw.len());
    for (sname, entry) in raw {
        let last_played = NaiveDateTime::parse_from_str(&entry.last_played, "%Y-%m-%dT%H:%M:%S")
            .unwrap_or(now_dt);
        let clean_vals: Vec<f64> = entry.recent_scores.iter().map(|(_, v)| *v).collect();
        let recent_median_score = entry
            .recent_median_score
            .or_else(|| median_f64(&clean_vals));
        let median_duration_secs = median_f64(&entry.recent_durations);
        out.insert(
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
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BucketAccuracy {
    pub label: String,
    pub count: usize,
    pub pct_mae: f64,
    pub logit_rmse: f64,
    pub bias_pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LooAccuracySummary {
    pub sample_count: usize,
    pub pct_mae: f64,
    pub pct_rmse: f64,
    pub logit_mae: f64,
    pub logit_rmse: f64,
    pub r2_logit: f64,
    pub bias_pct: f64,
    pub friend_anchored_count: usize,
    pub friend_anchored_logit_rmse: Option<f64>,
    pub baseline_only_logit_rmse: Option<f64>,
    pub by_population: Vec<BucketAccuracy>,
    pub by_aim_type: Vec<BucketAccuracy>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileAttributionRow {
    pub profile_hash: String,
    pub profile_name: Option<String>,
    pub runs: usize,
    pub hits: usize,
    pub total_climb_pts: i64,
    pub logged_mae: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplaySummary {
    pub total_runs: usize,
    pub unplayed_runs: usize,
    pub played_runs: usize,
    pub played_hits: usize,
    pub played_hit_rate_pct: Option<f64>,
    pub total_climb_pts: i64,
    pub avg_pts_per_run: f64,
    pub realized_pts_per_hour: Option<f64>,
    pub logged_pred_mae: Option<f64>,
    pub candidate_replay_mae: Option<f64>,
    #[serde(default)]
    pub candidate_replay_rmse: Option<f64>,
    pub candidate_spearman_rho: Option<f64>,
    pub candidate_ndcg_at_10: Option<f64>,
    pub top_half_avg_gain: Option<f64>,
    pub bottom_half_avg_gain: Option<f64>,
    pub unplayed_realization_pct: Option<f64>,
    pub by_profile: Vec<ProfileAttributionRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RankedScenarioRow {
    pub rank: usize,
    pub lid: String,
    pub name: String,
    pub entries: i64,
    pub my_rank: Option<i64>,
    pub current_pct: Option<f64>,
    pub expected_pct: f64,
    pub capture_pct: f64,
    pub duration_secs: Option<f64>,
    pub duration_inferred: bool,
    pub pb_age_days: Option<f64>,
    pub empirical_pb_prob: Option<f64>,
    pub final_potential: i64,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeedbackSummary {
    pub total_actions: usize,
    pub counts_by_action: HashMap<String, usize>,
    pub top_skipped_scenarios: Vec<(String, usize)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalReport {
    pub profile_name: String,
    pub profile_hash: String,
    pub profile_note: Option<String>,
    pub has_custom_formula: bool,
    pub scenario_count: usize,
    pub loo: LooAccuracySummary,
    pub replay: ReplaySummary,
    pub feedback: FeedbackSummary,
    pub top_queue: Vec<RankedScenarioRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueMover {
    pub lid: String,
    pub name: String,
    pub base_rank: Option<usize>,
    pub cand_rank: Option<usize>,
    pub base_potential: i64,
    pub cand_potential: i64,
    pub delta_potential: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffReport {
    pub base_hash: String,
    pub cand_hash: String,
    pub base_name: String,
    pub cand_name: String,
    pub delta_loo_pct_mae: f64,
    pub delta_loo_logit_rmse: f64,
    pub delta_replay_mae: Option<f64>,
    #[serde(default)]
    pub delta_replay_rmse: Option<f64>,
    pub delta_spearman_rho: Option<f64>,
    pub delta_ndcg_at_10: Option<f64>,
    pub top_n: usize,
    pub top_n_overlap: usize,
    pub base_report: EvalReport,
    pub cand_report: EvalReport,
    pub risers: Vec<QueueMover>,
    pub fallers: Vec<QueueMover>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OptimizeReport {
    pub optimized_profile: PotentialProfile,
    pub diff: DiffReport,
    pub changed_fields: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cv_replay_rmse: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cv_base_rmse: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cv_spearman_rho: Option<f64>,
    #[serde(default)]
    pub cv_guarded_capture: bool,
}

/// Result of a unified, cancellable empirical auto-tune pass (Stage 1 LOO + CV-guarded Stage 2).
#[derive(Debug, Clone)]
pub struct AutoTuneOutcome {
    pub profile: PotentialProfile,
    pub changed_fields: Vec<String>,
    pub stage1_ran: bool,
    pub stage2_ran: bool,
    pub loo_scenarios: usize,
    pub loo_rmse_before: Option<f64>,
    pub loo_rmse_after: Option<f64>,
    pub replay_runs: usize,
    pub replay_played_scenarios: usize,
    pub cv_replay_rmse: Option<f64>,
    pub cv_base_rmse: Option<f64>,
    pub cv_spearman_rho: Option<f64>,
    pub cv_guarded_capture: bool,
}

/// Evaluate a profile + optional formula script + optional rules against `EvalDataset`.
pub fn evaluate_model(
    dataset: &EvalDataset,
    profile: &PotentialProfile,
    formula: Option<Arc<CompiledFormula>>,
    rules: Option<Arc<PotentialRules>>,
    top_n: usize,
) -> EvalReport {
    let sanitized = profile.clone().sanitized();
    let hash = sanitized.content_hash(
        formula.as_deref().map(CompiledFormula::source),
        rules.as_deref().filter(|r| !r.is_empty()),
    );
    let model = PotentialModel::fit_with_context(
        &dataset.scenarios,
        &dataset.scores,
        sanitized.clone(),
        formula.clone(),
        rules.clone(),
        dataset.benchmark_taxonomy.clone(),
        Some(&dataset.local_stats),
    )
    .with_reference_date(dataset.reference_date);

    // 1. Strict LOO accuracy across all played scenarios + full ranking evaluation.
    let mut loo_n = 0usize;
    let mut pct_ae = 0.0;
    let mut pct_se = 0.0;
    let mut logit_ae = 0.0;
    let mut logit_se = 0.0;
    let mut bias_sum = 0.0;
    let mut actual_logits: Vec<f64> = Vec::new();
    let mut friend_n = 0usize;
    let mut friend_lse = 0.0;
    let mut base_n = 0usize;
    let mut base_lse = 0.0;

    // Pop buckets: (n, pct_ae, logit_se, bias)
    let mut pop_acc: [(&str, usize, f64, f64, f64); 4] = [
        ("<1k", 0, 0.0, 0.0, 0.0),
        ("1k-10k", 0, 0.0, 0.0, 0.0),
        ("10k-100k", 0, 0.0, 0.0, 0.0),
        ("100k+", 0, 0.0, 0.0, 0.0),
    ];
    let mut aim_acc: HashMap<&'static str, (usize, f64, f64, f64)> = HashMap::new();

    let mut ranked: Vec<(&ScenarioRecord, Option<i64>, PotentialBreakdown)> =
        Vec::with_capacity(dataset.scenarios.len());

    for sc in &dataset.scenarios {
        let score_rec = dataset.scores.get(&sc.lid);
        let lstats = dataset.local_stats.get(&sc.name);
        let bd = model.evaluate_scenario(sc, score_rec, lstats, &dataset.user_played_lids);

        if let Some(u) = score_rec.and_then(|r| r.user.as_ref())
            && let Some(actual_pct) = calculate_rank_percentile(u.rank, sc.entries)
            && bd.expected_pct > 0.0
            && bd.expected_pct < 100.0
        {
            let ep = bd.expected_pct;
            let pe = ep - actual_pct;
            let al = logit(actual_pct / 100.0);
            let el = if bd.expected_logit.is_finite() && bd.expected_logit != 0.0 {
                bd.expected_logit
            } else {
                logit(ep / 100.0)
            };
            let le = el - al;

            loo_n += 1;
            pct_ae += pe.abs();
            pct_se += pe * pe;
            logit_ae += le.abs();
            logit_se += le * le;
            bias_sum += pe;
            actual_logits.push(al);

            if bd.friend_anchor_count > 0 {
                friend_n += 1;
                friend_lse += le * le;
            } else {
                base_n += 1;
                base_lse += le * le;
            }

            let b_idx = if sc.entries < 1_000 {
                0
            } else if sc.entries < 10_000 {
                1
            } else if sc.entries < 100_000 {
                2
            } else {
                3
            };
            pop_acc[b_idx].1 += 1;
            pop_acc[b_idx].2 += pe.abs();
            pop_acc[b_idx].3 += le * le;
            pop_acc[b_idx].4 += pe;

            let aim = clean_aim_type(sc.aim_type.as_deref(), &sc.name);
            let e = aim_acc.entry(aim).or_insert((0, 0.0, 0.0, 0.0));
            e.0 += 1;
            e.1 += pe.abs();
            e.2 += le * le;
            e.3 += pe;
        }

        let norm = normalize_scenario_name(&sc.name);
        let is_zombie = dataset.zombies.contains(&norm);
        let is_hidden = dataset.hidden_lids.contains(&sc.lid);
        if !is_zombie && !is_hidden && !bd.is_unsynced_played && bd.final_potential > 0 {
            let my_rank = score_rec.and_then(|r| r.user.as_ref()).map(|u| u.rank);
            ranked.push((sc, my_rank, bd));
        }
    }

    let r2_logit = if loo_n >= 2 {
        let mean_l = actual_logits.iter().sum::<f64>() / loo_n as f64;
        let sst: f64 = actual_logits.iter().map(|l| (l - mean_l).powi(2)).sum();
        if sst > 1e-9 {
            1.0 - logit_se / sst
        } else {
            0.0
        }
    } else {
        0.0
    };

    let by_population = pop_acc
        .iter()
        .filter(|b| b.1 > 0)
        .map(|&(label, cnt, pae, lse, bs)| BucketAccuracy {
            label: label.to_string(),
            count: cnt,
            pct_mae: pae / cnt as f64,
            logit_rmse: (lse / cnt as f64).sqrt(),
            bias_pct: bs / cnt as f64,
        })
        .collect();

    let mut by_aim_type: Vec<BucketAccuracy> = aim_acc
        .into_iter()
        .filter(|(_, (cnt, _, _, _))| *cnt >= 5)
        .map(|(aim, (cnt, pae, lse, bs))| BucketAccuracy {
            label: aim.to_string(),
            count: cnt,
            pct_mae: pae / cnt as f64,
            logit_rmse: (lse / cnt as f64).sqrt(),
            bias_pct: bs / cnt as f64,
        })
        .collect();
    by_aim_type.sort_by_key(|a| std::cmp::Reverse(a.count));

    let loo = LooAccuracySummary {
        sample_count: loo_n,
        pct_mae: if loo_n > 0 { pct_ae / loo_n as f64 } else { 0.0 },
        pct_rmse: if loo_n > 0 {
            (pct_se / loo_n as f64).sqrt()
        } else {
            0.0
        },
        logit_mae: if loo_n > 0 {
            logit_ae / loo_n as f64
        } else {
            0.0
        },
        logit_rmse: if loo_n > 0 {
            (logit_se / loo_n as f64).sqrt()
        } else {
            0.0
        },
        r2_logit,
        bias_pct: if loo_n > 0 {
            bias_sum / loo_n as f64
        } else {
            0.0
        },
        friend_anchored_count: friend_n,
        friend_anchored_logit_rmse: (friend_n > 0).then(|| (friend_lse / friend_n as f64).sqrt()),
        baseline_only_logit_rmse: (base_n > 0).then(|| (base_lse / base_n as f64).sqrt()),
        by_population,
        by_aim_type,
    };

    // 2. Historical local_run replay (honoring custom `.expr` formula & full pre-run features).
    let replay = evaluate_historical_replay(dataset, &model, &sanitized, formula.as_deref());

    // 3. Sort ranked queue descending by final_potential (tie-break by entries desc).
    ranked.sort_by(|a, b| {
        b.2.final_potential
            .cmp(&a.2.final_potential)
            .then_with(|| b.0.entries.cmp(&a.0.entries))
            .then_with(|| a.0.name.cmp(&b.0.name))
    });

    let top_queue: Vec<RankedScenarioRow> = ranked
        .iter()
        .take(top_n)
        .enumerate()
        .map(|(i, (sc, my_rank, bd))| RankedScenarioRow {
            rank: i + 1,
            lid: sc.lid.clone(),
            name: sc.name.clone(),
            entries: sc.entries,
            my_rank: *my_rank,
            current_pct: bd.current_pct,
            expected_pct: bd.expected_pct,
            capture_pct: bd.capture_factor * 100.0,
            duration_secs: bd.duration_secs,
            duration_inferred: bd.duration_inferred,
            pb_age_days: bd.pb_age_days,
            empirical_pb_prob: bd.empirical_pb_prob,
            final_potential: bd.final_potential,
            summary: bd.short_summary(),
        })
        .collect();

    let feedback = summarize_user_actions(&dataset.recent_user_actions);

    EvalReport {
        profile_name: sanitized.name,
        profile_hash: hash,
        profile_note: sanitized.note,
        has_custom_formula: formula.is_some(),
        scenario_count: dataset.scenarios.len(),
        loo,
        replay,
        feedback,
        top_queue,
    }
}

fn evaluate_historical_replay(
    dataset: &EvalDataset,
    model: &PotentialModel,
    profile: &PotentialProfile,
    formula: Option<&CompiledFormula>,
) -> ReplaySummary {
    let sc_by_lid: HashMap<&str, &ScenarioRecord> = dataset
        .scenarios
        .iter()
        .map(|s| (s.lid.as_str(), s))
        .collect();
    let snap_names: HashMap<&str, &str> = dataset
        .profile_snapshots
        .iter()
        .map(|s| (s.profile_hash.as_str(), s.name.as_str()))
        .collect();

    let mut total_runs = 0usize;
    let mut unplayed_runs = 0usize;
    let mut played_runs = 0usize;
    let mut played_hits = 0usize;
    let mut total_climb = 0i64;
    let mut total_wall_secs = 0.0f64;

    let mut logged_ae_sum = 0.0;
    let mut logged_ae_cnt = 0usize;
    let mut cal_pairs: Vec<(f64, f64)> = Vec::new(); // (pred_pts_per_run, actual_gain)
    let mut rank_pairs: Vec<(f64, f64)> = Vec::new(); // (pred_priority, actual_rate_gain)
    let mut unpl_pred_sum = 0.0;
    let mut unpl_act_sum = 0.0;

    // Per-profile attribution: (runs, hits, climb, logged_ae_sum, logged_ae_cnt)
    let mut by_prof: HashMap<String, (usize, usize, i64, f64, usize)> = HashMap::new();

    for ev in &dataset.local_run_events {
        if ev.trigger != "local_run" || ev.entries_after <= 0 {
            continue;
        }
        total_runs += 1;
        let gain = ev.climb_points_delta.max(0);
        total_climb += ev.climb_points_delta;

        let run_d = ev.run_duration_secs.unwrap_or(60.0).clamp(5.0, 600.0);
        let ovh = ev.overhead_secs.unwrap_or(0.0).clamp(0.0, 300.0);
        total_wall_secs += run_d + ovh;

        let is_unpl = ev.rank_before.is_none();
        if is_unpl {
            unplayed_runs += 1;
        } else {
            played_runs += 1;
            if gain > 0 {
                played_hits += 1;
            }
        }

        if let Some(lp) = ev.potential_before {
            logged_ae_sum += (gain as f64 - lp.max(0) as f64).abs();
            logged_ae_cnt += 1;
        }

        let pkey = ev
            .profile_hash
            .clone()
            .unwrap_or_else(|| "legacy".to_string());
        let pe = by_prof.entry(pkey).or_insert((0, 0, 0, 0.0, 0));
        pe.0 += 1;
        if gain > 0 {
            pe.1 += 1;
        }
        pe.2 += ev.climb_points_delta;
        if let Some(lp) = ev.potential_before {
            pe.3 += (gain as f64 - lp.max(0) as f64).abs();
            pe.4 += 1;
        }

        // Re-score this historical run under the candidate profile/model/formula!
        if let Some((pred_per_run, pred_priority)) = replay_event_prediction(
            ev,
            sc_by_lid.get(ev.lid.as_str()).copied(),
            dataset.scores.get(&ev.lid),
            model,
            profile,
            formula,
        ) {
            // If a custom `.expr` formula is active, compare its direct output for both MAE and ranking;
            // otherwise calibrate MAE on physical pts/run and ranking on overhead-normalized pts/min.
            let mae_pred = if formula.is_some() {
                pred_priority
            } else {
                pred_per_run
            };
            cal_pairs.push((mae_pred, gain as f64));
            let actual_rate = if let Some(dur) = ev.run_duration_secs
                && dur >= 3.0
                && dur.is_finite()
                && profile.duration_normalize
            {
                let eff_ovh = ev
                    .overhead_secs
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .unwrap_or(profile.duration_overhead_secs)
                    .clamp(0.0, 120.0);
                gain as f64 * (profile.reference_duration_secs + eff_ovh) / (dur + eff_ovh)
            } else {
                gain as f64
            };
            rank_pairs.push((pred_priority, actual_rate));
            if is_unpl && pred_per_run > 0.0 {
                unpl_pred_sum += pred_per_run;
                unpl_act_sum += gain as f64;
            }
        }
    }

    let candidate_replay_mae = (!cal_pairs.is_empty()).then(|| {
        cal_pairs
            .iter()
            .map(|(p, a)| (a - p).abs())
            .sum::<f64>()
            / cal_pairs.len() as f64
    });

    let candidate_replay_rmse = (!cal_pairs.is_empty()).then(|| {
        (cal_pairs
            .iter()
            .map(|(p, a)| (a - p).powi(2))
            .sum::<f64>()
            / cal_pairs.len() as f64)
            .sqrt()
    });

    let candidate_spearman_rho = if rank_pairs.len() >= 4 {
        spearman_correlation(&rank_pairs)
    } else {
        None
    };

    let candidate_ndcg_at_10 = if rank_pairs.len() >= 4 {
        ndcg_at_k(&rank_pairs, 10)
    } else {
        None
    };

    let (top_half_avg_gain, bottom_half_avg_gain) = if rank_pairs.len() >= 4 {
        let mut sorted = rank_pairs.clone();
        sorted.sort_by(|a, b| b.0.total_cmp(&a.0));
        let half = sorted.len() / 2;
        let top_avg = sorted[..half].iter().map(|(_, a)| *a).sum::<f64>() / half as f64;
        let bot_avg =
            sorted[half..].iter().map(|(_, a)| *a).sum::<f64>() / (sorted.len() - half) as f64;
        (Some(top_avg), Some(bot_avg))
    } else {
        (None, None)
    };

    let mut by_profile: Vec<ProfileAttributionRow> = by_prof
        .into_iter()
        .map(|(hash, (runs, hits, climb, ae, aec))| ProfileAttributionRow {
            profile_name: snap_names.get(hash.as_str()).map(|s| (*s).to_string()),
            profile_hash: hash,
            runs,
            hits,
            total_climb_pts: climb,
            logged_mae: (aec > 0).then(|| ae / aec as f64),
        })
        .collect();
    by_profile.sort_by_key(|a| std::cmp::Reverse(a.runs));

    ReplaySummary {
        total_runs,
        unplayed_runs,
        played_runs,
        played_hits,
        played_hit_rate_pct: (played_runs > 0)
            .then(|| played_hits as f64 / played_runs as f64 * 100.0),
        total_climb_pts: total_climb,
        avg_pts_per_run: if total_runs > 0 {
            total_climb as f64 / total_runs as f64
        } else {
            0.0
        },
        realized_pts_per_hour: (total_wall_secs >= 60.0)
            .then(|| total_climb as f64 / (total_wall_secs / 3600.0)),
        logged_pred_mae: (logged_ae_cnt > 0).then(|| logged_ae_sum / logged_ae_cnt as f64),
        candidate_replay_mae,
        candidate_replay_rmse,
        candidate_spearman_rho,
        candidate_ndcg_at_10,
        top_half_avg_gain,
        bottom_half_avg_gain,
        unplayed_realization_pct: (unpl_pred_sum > 0.0).then(|| unpl_act_sum / unpl_pred_sum * 100.0),
        by_profile,
    }
}

/// Re-evaluate a logged `local_run` event under `model` / `profile` / optional custom `formula`.
/// Returns `(expected_pts_per_run, final_priority_potential)`.
fn replay_event_prediction(
    ev: &ScoreEventRecord,
    sc_opt: Option<&ScenarioRecord>,
    cached_score: Option<&ScoreRecord>,
    model: &PotentialModel,
    profile: &PotentialProfile,
    formula: Option<&CompiledFormula>,
) -> Option<(f64, f64)> {
    let entries = ev.entries_after;
    if entries <= 0 {
        return None;
    }

    // Prefer re-scoring from the exact pre-play breakdown if present (captures pre-run PB age,
    // empirical PB prob, readiness, plateau, tie walls, leverage, duration, effort!).
    if let Some(raw_bd) = ev.breakdown_before_json.as_deref()
        && let Ok(bd) = serde_json::from_str::<PotentialBreakdown>(raw_bd)
        && bd.expected_pct > 0.0
        && bd.expected_pct < 100.0
    {
        return Some(rescore_from_pre_breakdown(ev, &bd, sc_opt, profile, formula));
    }

    // Fallback for legacy events logged before `breakdown_before_json` existed:
    // reconstruct pre-run ScoreRecord WITH cached friends (so friend CF, tie walls & leverage
    // are preserved instead of stripped!).
    if let Some(sc) = sc_opt {
        let pre_user = ev.rank_before.map(|rb| UserScore {
            rank: rb,
            score: ev.score_before.clone().unwrap_or_default(),
            date: cached_score
                .and_then(|s| s.user.as_ref())
                .map(|u| u.date.clone())
                .unwrap_or_default(),
        });
        let pre_rec = ScoreRecord {
            user: pre_user,
            friends: cached_score.map(|s| s.friends.clone()).unwrap_or_default(),
        };
        let mut sc_at_event = sc.clone();
        sc_at_event.entries = entries;
        let eval_bd = model.evaluate_scenario(&sc_at_event, Some(&pre_rec), None, &HashSet::new());
        if eval_bd.expected_pct > 0.0 && eval_bd.expected_pct < 100.0 {
            return Some(rescore_from_pre_breakdown(
                ev,
                &eval_bd,
                Some(&sc_at_event),
                profile,
                formula,
            ));
        }
    }

    // Last-resort fallback when scenario is absent from the catalog.
    let exp_pct = ev.expected_pct_before?;
    if !exp_pct.is_finite() || exp_pct <= 0.0 || exp_pct >= 100.0 {
        return None;
    }
    let synthetic_bd = PotentialBreakdown {
        is_unplayed: ev.rank_before.is_none(),
        current_pct: ev
            .rank_before
            .and_then(|rb| calculate_rank_percentile(rb, entries)),
        expected_pct: exp_pct,
        expected_logit: logit(exp_pct / 100.0),
        logit_gap: ev
            .rank_before
            .and_then(|rb| calculate_rank_percentile(rb, entries))
            .map(|cp| logit(exp_pct / 100.0) - logit(cp / 100.0)),
        duration_secs: ev.run_duration_secs,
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
        ..Default::default()
    };
    Some(rescore_from_pre_breakdown(
        ev,
        &synthetic_bd,
        sc_opt,
        profile,
        formula,
    ))
}

fn rescore_from_pre_breakdown(
    ev: &ScoreEventRecord,
    bd: &PotentialBreakdown,
    sc_opt: Option<&ScenarioRecord>,
    profile: &PotentialProfile,
    formula: Option<&CompiledFormula>,
) -> (f64, f64) {
    let ent = ev.entries_after as f64;
    let target_rank = (ent * ((100.0 - bd.expected_pct) / 100.0) - 1e-9)
        .ceil()
        .max(1.0);
    let cap_w = profile.played_capture_weight;
    let mut updated = bd.clone();
    updated.target_rank = target_rank as i64;

    let (check_rank, headroom, raw_gap, mut phys_pts, adjusted_pts, unplayed_prio) =
        if let Some(rb) = ev.rank_before {
            let headroom = (rb - 1).max(0) as f64;
            let raw_gap = (rb as f64 - target_rank).max(0.0);
            let pre_cap_base = raw_gap.max(headroom * profile.stretch_floor);
            let mut base = pre_cap_base;
            updated.base_gain_pts = base.round_ties_even() as i64;
            let dl = bd.logit_gap.unwrap_or_else(|| {
                let cur_p = calculate_rank_percentile(rb, ev.entries_after).unwrap_or(50.0);
                let el = if bd.expected_logit.is_finite() && bd.expected_logit != 0.0 {
                    bd.expected_logit
                } else {
                    logit(bd.expected_pct / 100.0)
                };
                el - logit(cur_p / 100.0)
            });
            updated.logit_gap = Some(dl);
            let mut raw_cap = played_capture_probability_curved(
                dl,
                profile.capture_logit_center,
                profile.capture_floor,
                profile.capture_span,
                profile.capture_scale,
            );
            if profile.score_prob_weight > 0.0
                && let Some(emp_p) = bd.empirical_pb_prob
            {
                raw_cap = blend_capture_with_empirical_prob(
                    raw_cap,
                    emp_p,
                    bd.clean_runs.max(3),
                    profile.score_prob_weight,
                );
            } else if bd.runs_since_pb > 0 {
                raw_cap = apply_early_dry_run_decay(raw_cap, bd.runs_since_pb);
            }
            let cap = 1.0 - cap_w + cap_w * raw_cap;
            updated.raw_capture_prob = raw_cap;
            updated.capture_factor = cap;
            base *= cap;
            let mut phys_base = pre_cap_base * raw_cap;

            // Tie-wall bonus.
            if bd.tie_wall_ranks >= profile.tie_wall_min_ahead && profile.tie_wall_weight > 0.0 {
                let tie_floor = (bd.tie_wall_ranks as f64 * profile.tie_wall_weight).min(headroom);
                let boosted = (base + tie_floor * profile.tie_wall_add_scale)
                    .max(tie_floor)
                    .min(headroom);
                updated.tie_wall_bonus = (boosted - base).round_ties_even().max(0.0) as i64;
                base = boosted;
                phys_base = phys_base.max((bd.tie_wall_ranks as f64 * raw_cap).min(headroom));
            }

            let lev_f = if let Some(ppl) = bd.leverage_pts_per_1pct
                && profile.leverage_weight > 0.0
            {
                let norm = ((ppl / profile.leverage_scale_pts).ln_1p() / 1.2).clamp(0.0, 1.0);
                1.0 + profile.leverage_weight * norm * profile.leverage_max_boost
            } else {
                1.0
            };
            updated.leverage_factor = lev_f;

            let pb_age_f = if let Some(age) = bd.pb_age_days
                && age > 1.0
                && profile.pb_age_weight > 0.0
            {
                (1.0 + profile.pb_age_weight * (1.0 - (-age / profile.pb_age_half_life_days).exp()))
                    .clamp(1.0, 2.0)
            } else {
                1.0
            };
            updated.pb_age_factor = pb_age_f;

            let plateau_f = if (bd.runs_since_pb as f64) > profile.plateau_start_runs as f64
                && profile.plateau_max_penalty > 0.0
            {
                let decay = 1.0
                    - (-((bd.runs_since_pb as f64) - profile.plateau_start_runs as f64)
                        / profile.plateau_decay_runs)
                        .exp();
                (1.0 - profile.plateau_max_penalty * decay).clamp(0.15, 1.0)
            } else {
                1.0
            };
            updated.plateau_factor = plateau_f;

            let effort_f = if profile.prior_effort_weight > 0.0 && bd.clean_runs > 0 {
                let pe_w = profile.prior_effort_weight;
                match bd.clean_runs {
                    1 if bd.runs_since_pb == 0 => (1.0 + pe_w * 0.80).clamp(1.0, 1.40),
                    2 if bd.runs_since_pb == 0 => (1.0 + pe_w * 0.30).clamp(1.0, 1.20),
                    1..=4 => 1.0,
                    runs => {
                        let freshness = bd
                            .pb_age_days
                            .map(|d| (-d / 180.0).exp())
                            .unwrap_or(1.0);
                        let log_excess = ((runs as f64 / 4.0).ln() / 2.0).clamp(0.0, 1.5);
                        (1.0 - pe_w * freshness * log_excess).clamp(0.65, 1.0)
                    }
                }
            } else {
                1.0
            };
            updated.effort_factor = effort_f;

            let readiness_f = if let Some(ratio) = bd.readiness_ratio {
                compute_readiness_factor(ratio, bd.clean_runs, profile)
            } else {
                1.0
            };
            updated.readiness_factor = readiness_f;

            let abort_f = if let Some(ar) = bd.abort_rate
                && profile.abort_friction_weight > 0.0
            {
                (1.0 - profile.abort_friction_weight * ar).clamp(0.4, 1.0)
            } else {
                1.0
            };
            updated.abort_factor = abort_f;

            let phys = (phys_base
                * lev_f
                * pb_age_f
                * plateau_f
                * effort_f
                * readiness_f
                * bd.trend_factor)
                .clamp(0.0, headroom);
            let adj = (base
                * lev_f
                * pb_age_f
                * plateau_f
                * effort_f
                * readiness_f
                * bd.trend_factor
                * bd.popularity_factor
                * abort_f)
                .min(headroom);
            updated.expected_pts_per_run = phys;
            (rb, headroom, raw_gap, phys, adj, 1.0)
        } else {
            let headroom = ent;
            let raw_gap = (ent + 1.0 - target_rank).clamp(0.0, ent);
            updated.base_gain_pts = raw_gap.round_ties_even() as i64;
            let raw_cap = profile.unplayed_capture_rate;
            let cap = 1.0 - cap_w + cap_w * raw_cap;
            updated.raw_capture_prob = raw_cap;
            updated.capture_factor = cap;
            let phys = (raw_gap * raw_cap).clamp(0.0, headroom);
            let adj = (raw_gap * cap * bd.popularity_factor).min(headroom);
            updated.expected_pts_per_run = phys;
            (ev.entries_after, headroom, raw_gap, phys, adj, profile.unplayed_multiplier)
        };

    let dur_opt = bd.duration_secs.or(ev.run_duration_secs);
    let dur_f = if profile.duration_normalize
        && let Some(dur) = dur_opt
        && dur >= 3.0
        && dur.is_finite()
    {
        let ovh = profile.duration_overhead_secs.max(0.0);
        ((profile.reference_duration_secs + ovh) / (dur + ovh))
            .clamp(profile.duration_min_factor, profile.duration_max_factor)
    } else {
        1.0
    };
    updated.duration_secs = dur_opt;
    updated.duration_factor = dur_f;

    let default_priority = adjusted_pts * dur_f * unplayed_prio;
    let final_priority = if let Some(f) = formula {
        let fallback_sc = ScenarioRecord {
            lid: ev.lid.clone(),
            name: ev.scenario_name.clone(),
            entries: ev.entries_after,
            aim_type: None,
            popularity_trend: 0.0,
            new_entries_24h: 0,
            plays: 0,
            top_meta: None,
        };
        let sc = sc_opt.unwrap_or(&fallback_sc);
        let feats = build_formula_features(
            sc,
            &updated,
            check_rank,
            headroom,
            raw_gap,
            default_priority,
            profile.duration_overhead_secs,
            None,
        );
        match f.eval(&feats) {
            Ok(v) if v.is_finite() => v.max(0.0),
            _ => default_priority,
        }
    } else {
        default_priority
    };

    if !phys_pts.is_finite() {
        phys_pts = 0.0;
    }
    (phys_pts.max(0.0), final_priority.max(0.0))
}

fn summarize_user_actions(actions: &[UserActionRecord]) -> FeedbackSummary {
    let mut counts_by_action: HashMap<String, usize> = HashMap::new();
    let mut skip_counts: HashMap<String, usize> = HashMap::new();
    for a in actions {
        *counts_by_action.entry(a.action.clone()).or_insert(0) += 1;
        if a.action == "skip"
            && let Some(ref sname) = a.scenario_name
        {
            *skip_counts.entry(sname.clone()).or_insert(0) += 1;
        }
    }
    let mut top_skipped: Vec<(String, usize)> = skip_counts.into_iter().collect();
    top_skipped.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top_skipped.truncate(10);
    FeedbackSummary {
        total_actions: actions.len(),
        counts_by_action,
        top_skipped_scenarios: top_skipped,
    }
}

/// Compare two profiles/formulas side-by-side on LOO accuracy, historical replay, and Top-N queue diff.
#[allow(clippy::too_many_arguments)]
pub fn diff_models(
    dataset: &EvalDataset,
    base_profile: &PotentialProfile,
    base_formula: Option<Arc<CompiledFormula>>,
    base_rules: Option<Arc<PotentialRules>>,
    cand_profile: &PotentialProfile,
    cand_formula: Option<Arc<CompiledFormula>>,
    cand_rules: Option<Arc<PotentialRules>>,
    top_n: usize,
) -> DiffReport {
    let inspect_n = top_n.max(20);
    let base_report = evaluate_model(dataset, base_profile, base_formula, base_rules, inspect_n * 3);
    let cand_report = evaluate_model(dataset, cand_profile, cand_formula, cand_rules, inspect_n * 3);

    let base_top: HashMap<&str, (usize, i64, &str)> = base_report
        .top_queue
        .iter()
        .map(|r| (r.lid.as_str(), (r.rank, r.final_potential, r.name.as_str())))
        .collect();
    let cand_top: HashMap<&str, (usize, i64, &str)> = cand_report
        .top_queue
        .iter()
        .map(|r| (r.lid.as_str(), (r.rank, r.final_potential, r.name.as_str())))
        .collect();

    let base_set: HashSet<&str> = base_report
        .top_queue
        .iter()
        .take(top_n)
        .map(|r| r.lid.as_str())
        .collect();
    let top_n_overlap = cand_report
        .top_queue
        .iter()
        .take(top_n)
        .filter(|r| base_set.contains(r.lid.as_str()))
        .count();

    let mut all_lids: HashSet<&str> = HashSet::new();
    for r in base_report.top_queue.iter().take(top_n) {
        all_lids.insert(r.lid.as_str());
    }
    for r in cand_report.top_queue.iter().take(top_n) {
        all_lids.insert(r.lid.as_str());
    }

    let mut risers = Vec::new();
    let mut fallers = Vec::new();
    for lid in all_lids {
        let b = base_top.get(lid).copied();
        let c = cand_top.get(lid).copied();
        let name = c
            .map(|x| x.2)
            .or_else(|| b.map(|x| x.2))
            .unwrap_or(lid)
            .to_string();
        let base_rank = b.map(|x| x.0);
        let cand_rank = c.map(|x| x.0);
        let base_pot = b.map(|x| x.1).unwrap_or(0);
        let cand_pot = c.map(|x| x.1).unwrap_or(0);
        let mover = QueueMover {
            lid: lid.to_string(),
            name,
            base_rank,
            cand_rank,
            base_potential: base_pot,
            cand_potential: cand_pot,
            delta_potential: cand_pot - base_pot,
        };
        let rank_gain = (base_rank.unwrap_or(inspect_n * 3 + 1) as isize)
            - (cand_rank.unwrap_or(inspect_n * 3 + 1) as isize);
        if rank_gain > 0 {
            risers.push((rank_gain, mover));
        } else if rank_gain < 0 {
            fallers.push((-rank_gain, mover));
        }
    }
    risers.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.delta_potential.cmp(&a.1.delta_potential)));
    fallers.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.delta_potential.cmp(&b.1.delta_potential)));

    let mut base_trimmed = base_report;
    base_trimmed.top_queue.truncate(top_n);
    let mut cand_trimmed = cand_report;
    cand_trimmed.top_queue.truncate(top_n);

    DiffReport {
        base_hash: base_trimmed.profile_hash.clone(),
        cand_hash: cand_trimmed.profile_hash.clone(),
        base_name: base_trimmed.profile_name.clone(),
        cand_name: cand_trimmed.profile_name.clone(),
        delta_loo_pct_mae: cand_trimmed.loo.pct_mae - base_trimmed.loo.pct_mae,
        delta_loo_logit_rmse: cand_trimmed.loo.logit_rmse - base_trimmed.loo.logit_rmse,
        delta_replay_mae: match (
            cand_trimmed.replay.candidate_replay_mae,
            base_trimmed.replay.candidate_replay_mae,
        ) {
            (Some(c), Some(b)) => Some(c - b),
            _ => None,
        },
        delta_replay_rmse: match (
            cand_trimmed.replay.candidate_replay_rmse,
            base_trimmed.replay.candidate_replay_rmse,
        ) {
            (Some(c), Some(b)) => Some(c - b),
            _ => None,
        },
        delta_spearman_rho: match (
            cand_trimmed.replay.candidate_spearman_rho,
            base_trimmed.replay.candidate_spearman_rho,
        ) {
            (Some(c), Some(b)) => Some(c - b),
            _ => None,
        },
        delta_ndcg_at_10: match (
            cand_trimmed.replay.candidate_ndcg_at_10,
            base_trimmed.replay.candidate_ndcg_at_10,
        ) {
            (Some(c), Some(b)) => Some(c - b),
            _ => None,
        },
        top_n,
        top_n_overlap,
        base_report: base_trimmed,
        cand_report: cand_trimmed,
        risers: risers.into_iter().take(8).map(|(_, m)| m).collect(),
        fallers: fallers.into_iter().take(8).map(|(_, m)| m).collect(),
    }
}

/// Cancellable, two-stage empirical auto-tuner over `PotentialProfile`:
/// 1) Minimize strict LOO logit RMSE across all played scenarios (non-collinear ridge & friend
///    empirical-Bayes hyperparameters, safe at high N).
/// 2) Fit scenario-weighted, grouped-CV-guarded capture curve, unplayed capture rate, and
///    empirical turnaround overhead via `calibrate_profile_from_events`.
///
/// Strictly preserves the profile's strategy layer (`name`, `unplayed_multiplier`,
/// `played_capture_weight`, `tie_wall_weight`, `leverage_weight`, `plateau_*`, `autoplay`, etc.).
/// Returns `None` if cancelled via `cancel`.
pub fn auto_tune_profile(
    dataset: &EvalDataset,
    base: &PotentialProfile,
    run_stage1: bool,
    cancel: Option<&AtomicBool>,
) -> Option<AutoTuneOutcome> {
    let is_cancelled = || cancel.is_some_and(|c| c.load(Ordering::Relaxed));
    if is_cancelled() {
        return None;
    }

    let base_san = base.clone().sanitized();
    let mut best = base_san.clone();
    let mut changed_fields = Vec::new();
    let mut stage1_ran = false;
    let mut loo_scenarios = best
        .calibration
        .as_ref()
        .map(|c| c.loo_scenarios)
        .unwrap_or(0);
    let mut loo_rmse_before = None;
    let mut loo_rmse_after = best.calibration.as_ref().and_then(|c| c.loo_logit_rmse);

    // Stage 1: LOO logit RMSE on all played scenarios (with full benchmark taxonomy & cm/360 context).
    let eval_loo_metrics = |p: &PotentialProfile| -> (usize, f64, f64) {
        let model = PotentialModel::fit_with_context(
            &dataset.scenarios,
            &dataset.scores,
            p.clone(),
            None,
            None,
            dataset.benchmark_taxonomy.clone(),
            Some(&dataset.local_stats),
        )
        .with_reference_date(dataset.reference_date);
        let mut n = 0usize;
        let mut lse = 0.0;
        for sc in &dataset.scenarios {
            if let Some(rec) = dataset.scores.get(&sc.lid)
                && let Some(u) = &rec.user
                && let Some(act_pct) = calculate_rank_percentile(u.rank, sc.entries)
            {
                let lstats = dataset.local_stats.get(&sc.name);
                let bd =
                    model.evaluate_scenario(sc, Some(rec), lstats, &dataset.user_played_lids);
                if bd.expected_pct > 0.0 && bd.expected_pct < 100.0 {
                    let el = if bd.expected_logit.is_finite() && bd.expected_logit != 0.0 {
                        bd.expected_logit
                    } else {
                        logit(bd.expected_pct / 100.0)
                    };
                    let err = el - logit(act_pct / 100.0);
                    lse += err * err;
                    n += 1;
                }
            }
        }
        if n == 0 {
            return (0, f64::INFINITY, f64::INFINITY);
        }
        let rmse = (lse / n as f64).sqrt();
        // Tiny L2 shrinkage toward defaults prevents drifting on flat dimensions.
        let def = PotentialProfile::default();
        let reg = 0.0004
            * ((p.subtag_weight - def.subtag_weight).powi(2)
                + ((p.token_ridge_lambda - def.token_ridge_lambda) / 30.0).powi(2)
                + ((p.subtag_prior - def.subtag_prior) / 20.0).powi(2)
                + ((p.friend_prior_precision - def.friend_prior_precision) / 1.0).powi(2)
                + (p.friend_slope_shrinkage - def.friend_slope_shrinkage).powi(2)
                + ((p.friend_corr_damping - def.friend_corr_damping) / 0.15).powi(2));
        (n, rmse, rmse + reg)
    };

    if run_stage1 && dataset.scores.len() >= 20 {
        let (n_loo, rmse0, mut cur_loss) = eval_loo_metrics(&best);
        if n_loo >= 20 && cur_loss.is_finite() {
            stage1_ran = true;
            loo_scenarios = n_loo;
            loo_rmse_before = Some(rmse0);
            let mut cur_rmse = rmse0;

            // Tune `friend_prior_precision` directly (leaving `friend_anchor_weight` fixed so
            // the collinear ratio `prior / fw` never pegs both knobs on opposite boundaries).
            let mut stage1_grids: Vec<(&str, &[f64])> = vec![
                ("token_ridge_lambda", &[3.0, 5.0, 8.0, 12.0, 20.0, 35.0, 60.0]),
                ("friend_prior_precision", &[0.06, 0.10, 0.16, 0.25, 0.40, 0.65, 1.0, 1.6]),
                ("friend_slope_shrinkage", &[0.0, 0.4, 0.65, 0.8, 0.9, 1.0]),
                ("friend_corr_damping", &[0.0, 0.02, 0.05, 0.10, 0.18]),
                ("friend_var_floor", &[0.02, 0.04, 0.08, 0.15, 0.30]),
            ];
            if n_loo < 30 || best.token_ridge_weight < 0.999 {
                stage1_grids.push(("subtag_weight", &[0.0, 0.35, 0.65, 0.85, 1.0]));
                stage1_grids.push(("subtag_prior", &[5.0, 10.0, 15.0, 25.0, 40.0]));
                stage1_grids.push(("aim_resid_prior", &[3.0, 6.0, 8.0, 15.0, 30.0]));
            }
            for (field, grid) in stage1_grids {
                let current_val = match field {
                    "token_ridge_lambda" => best.token_ridge_lambda,
                    "friend_prior_precision" => best.friend_prior_precision,
                    "friend_slope_shrinkage" => best.friend_slope_shrinkage,
                    "friend_corr_damping" => best.friend_corr_damping,
                    "friend_var_floor" => best.friend_var_floor,
                    "subtag_weight" => best.subtag_weight,
                    "subtag_prior" => best.subtag_prior,
                    "aim_resid_prior" => best.aim_resid_prior,
                    _ => f64::NAN,
                };
                let mut best_val = None;
                for &val in grid {
                    if is_cancelled() {
                        return None;
                    }
                    if (val - current_val).abs() < 1e-9 {
                        continue;
                    }
                    let mut cand = best.clone();
                    match field {
                        "token_ridge_lambda" => cand.token_ridge_lambda = val,
                        "friend_prior_precision" => cand.friend_prior_precision = val,
                        "friend_slope_shrinkage" => cand.friend_slope_shrinkage = val,
                        "friend_corr_damping" => cand.friend_corr_damping = val,
                        "friend_var_floor" => cand.friend_var_floor = val,
                        "subtag_weight" => cand.subtag_weight = val,
                        "subtag_prior" => cand.subtag_prior = val,
                        "aim_resid_prior" => cand.aim_resid_prior = val,
                        _ => {}
                    }
                    let (_, rmse, loss) = eval_loo_metrics(&cand);
                    if loss + 1e-5 < cur_loss {
                        cur_loss = loss;
                        cur_rmse = rmse;
                        best_val = Some(val);
                    }
                }
                if let Some(v) = best_val {
                    match field {
                        "token_ridge_lambda" => best.token_ridge_lambda = v,
                        "friend_prior_precision" => best.friend_prior_precision = v,
                        "friend_slope_shrinkage" => best.friend_slope_shrinkage = v,
                        "friend_corr_damping" => best.friend_corr_damping = v,
                        "friend_var_floor" => best.friend_var_floor = v,
                        "subtag_weight" => best.subtag_weight = v,
                        "subtag_prior" => best.subtag_prior = v,
                        "aim_resid_prior" => best.aim_resid_prior = v,
                        _ => {}
                    }
                    changed_fields.push(format!("{field}={v}"));
                }
            }
            loo_rmse_after = Some(cur_rmse);
        }
    }

    if is_cancelled() {
        return None;
    }

    // Stage 2: Scenario-weighted, grouped-CV-guarded empirical calibration on logged `local_run`
    // events (unplayed capture, played capture curve, overhead, and optional score_prob_weight).
    let mut stage2_ran = false;
    let mut replay_runs = best.calibration.as_ref().map(|c| c.replay_runs).unwrap_or(0);
    let mut replay_played_scenarios = best
        .calibration
        .as_ref()
        .map(|c| c.replay_played_scenarios)
        .unwrap_or(0);
    let mut cv_replay_rmse = best.calibration.as_ref().and_then(|c| c.cv_replay_rmse);
    let mut cv_base_rmse = None;
    let mut cv_spearman_rho = best.calibration.as_ref().and_then(|c| c.cv_spearman_rho);
    let mut cv_guarded_capture = false;

    if let Ok(cal) = calibrate_profile_from_events(&best, &dataset.local_run_events) {
        stage2_ran = true;
        replay_runs = cal.total_runs;
        replay_played_scenarios = cal.distinct_played_scenarios;
        cv_replay_rmse = cal.cv_rmse;
        cv_base_rmse = cal.cv_base_rmse;
        cv_spearman_rho = cal.cv_spearman_rho;
        cv_guarded_capture = cal.cv_guarded_capture;

        let p = cal.profile;
        if (p.unplayed_capture_rate - best.unplayed_capture_rate).abs() > 1e-4 {
            changed_fields.push(format!("unplayed_capture_rate={:.3}", p.unplayed_capture_rate));
        }
        if (p.capture_logit_center - best.capture_logit_center).abs() > 1e-4 {
            changed_fields.push(format!("capture_logit_center={:.2}", p.capture_logit_center));
        }
        if (p.capture_floor - best.capture_floor).abs() > 1e-4 {
            changed_fields.push(format!("capture_floor={:.2}", p.capture_floor));
        }
        if (p.capture_scale - best.capture_scale).abs() > 1e-4 {
            changed_fields.push(format!("capture_scale={:.2}", p.capture_scale));
        }
        if (p.score_prob_weight - best.score_prob_weight).abs() > 1e-4 {
            changed_fields.push(format!("score_prob_weight={:.2}", p.score_prob_weight));
        }
        if (p.duration_overhead_secs - best.duration_overhead_secs).abs() > 1e-4 {
            changed_fields.push(format!(
                "duration_overhead_secs={:.1}",
                p.duration_overhead_secs
            ));
        }
        best = p;
    }

    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    if stage1_ran || stage2_ran {
        best.calibration = Some(CalibrationMeta {
            tuned_at_unix: now_unix,
            loo_scenarios,
            replay_runs,
            replay_played_scenarios,
            loo_logit_rmse: loo_rmse_after,
            cv_replay_rmse,
            cv_spearman_rho,
        });
    }

    let mut note_parts = Vec::new();
    if stage1_ran && loo_scenarios > 0 {
        note_parts.push(format!("{} LOO", format_with_commas(loo_scenarios as i64)));
    }
    if stage2_ran && replay_runs > 0 {
        note_parts.push(format!(
            "{replay_runs} runs · ovh {:.0}s · +{:.2} dL",
            best.duration_overhead_secs, best.capture_logit_center
        ));
    }
    best.note = Some(if changed_fields.is_empty() {
        "Auto-tune confirmed parameters optimal".to_string()
    } else if !note_parts.is_empty() {
        format!("Auto-tuned ({})", note_parts.join(" · "))
    } else {
        format!("Auto-tuned ({} params)", changed_fields.len())
    });
    best = best.sanitized();

    Some(AutoTuneOutcome {
        profile: best,
        changed_fields,
        stage1_ran,
        stage2_ran,
        loo_scenarios,
        loo_rmse_before,
        loo_rmse_after,
        replay_runs,
        replay_played_scenarios,
        cv_replay_rmse,
        cv_base_rmse,
        cv_spearman_rho,
        cv_guarded_capture,
    })
}

/// Two-stage empirical optimizer over `PotentialProfile` (Stage 1 LOO + CV-guarded Stage 2)
/// returning the full before/after `DiffReport`.
pub fn optimize_profile(dataset: &EvalDataset, base: &PotentialProfile) -> OptimizeReport {
    let base_san = base.clone().sanitized();
    let outcome = auto_tune_profile(dataset, &base_san, true, None)
        .expect("uncancellable auto_tune_profile always completes");
    let diff = diff_models(
        dataset,
        &base_san,
        None,
        None,
        &outcome.profile,
        None,
        None,
        20,
    );
    OptimizeReport {
        optimized_profile: outcome.profile,
        diff,
        changed_fields: outcome.changed_fields,
        cv_replay_rmse: outcome.cv_replay_rmse,
        cv_base_rmse: outcome.cv_base_rmse,
        cv_spearman_rho: outcome.cv_spearman_rho,
        cv_guarded_capture: outcome.cv_guarded_capture,
    }
}

fn ndcg_at_k(pairs: &[(f64, f64)], k: usize) -> Option<f64> {
    let n = pairs.len().min(k);
    if n == 0 {
        return None;
    }
    let mut by_pred = pairs.to_vec();
    by_pred.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut by_ideal = pairs.to_vec();
    by_ideal.sort_by(|a, b| b.1.total_cmp(&a.1));

    let dcg = |slice: &[(f64, f64)]| -> f64 {
        slice
            .iter()
            .take(n)
            .enumerate()
            .map(|(i, &(_, gain))| gain.max(0.0) / (i as f64 + 2.0).log2())
            .sum()
    };
    let ideal = dcg(&by_ideal);
    (ideal > 1e-9).then(|| (dcg(&by_pred) / ideal).clamp(0.0, 1.0))
}

// ---------------------------------------------------------------------------
// Headless CLI entry point (`kovaaks-tracker eval|diff|optimize|status`)
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct StatusSnapshot {
    live_state: Option<LiveStateSnapshot>,
    recent_local_runs: Vec<ScoreEventRecord>,
    recent_user_actions: Vec<UserActionRecord>,
    recent_experiments: Vec<ExperimentLedgerEntry>,
}

/// Dispatch CLI subcommands when present. Returns `Some(exit_code)` if handled headlessly,
/// or `None` when the app should launch the native desktop GUI.
pub fn try_run_cli(args: &[String], data_dir: &Path) -> Option<i32> {
    let cmd = args.get(1).map(String::as_str)?;
    match cmd {
        "eval" | "diff" | "optimize" | "status" | "help" | "--help" | "-h" => {}
        _ => return None,
    }

    if matches!(cmd, "help" | "--help" | "-h") {
        print_cli_help();
        return Some(0);
    }

    let rest = &args[2..];
    let res = match cmd {
        "eval" => run_eval_cmd(rest, data_dir),
        "diff" => run_diff_cmd(rest, data_dir),
        "optimize" => run_optimize_cmd(rest, data_dir),
        "status" => run_status_cmd(rest, data_dir),
        _ => unreachable!(),
    };

    match res {
        Ok(()) => Some(0),
        Err(err) => {
            eprintln!("Error: {err}");
            Some(1)
        }
    }
}

fn print_cli_help() {
    println!(
        "KovaaK's Tracker — Headless Potential Lab CLI\n\
         \n\
         USAGE:\n\
           kovaaks-tracker                         Launch native desktop GUI\n\
           kovaaks-tracker eval [OPTIONS]          Evaluate active or candidate profile/formula (read-only WAL)\n\
           kovaaks-tracker diff <CAND> [OPTIONS]   Compare candidate profile/formula vs active profile\n\
           kovaaks-tracker optimize [OPTIONS]      Regularized coordinate search over PotentialProfile\n\
           kovaaks-tracker status [OPTIONS]        Inspect live_state.json, recent runs, skips & ledger\n\
         \n\
         COMMON OPTIONS:\n\
           --profile <PATH>      Profile JSON (default: data/potential_profile.json)\n\
           --formula <PATH>      Custom formula script (default: data/potential_formula.expr if present)\n\
           --rules <PATH>        Custom rules JSON (default: data/potential_rules.json if present)\n\
           --db <PATH>           SQLite cache path (default: data/cache.sqlite)\n\
           --min-entries <N>     Minimum scenario entries filter (default: from config.json)\n\
           --top <N>             Number of Top-N scenarios to print (default: 20)\n\
           --out <PATH>          (optimize) Write optimized profile JSON to PATH\n\
           --apply               (optimize) Save optimized profile to data/potential_profile.json (hot-reloads GUI!)\n\
           --json                Emit machine-readable JSON output"
    );
}

fn flag_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].clone())
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn resolve_common_paths(args: &[String], data_dir: &Path) -> (std::path::PathBuf, u32, HashSet<String>) {
    let loaded_cfg = load_config(data_dir);
    let db_path = flag_value(args, "--db")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| data_dir.join("cache.sqlite"));
    let min_entries = flag_value(args, "--min-entries")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(loaded_cfg.config.min_entries);
    (db_path, min_entries, loaded_cfg.config.hidden_set())
}

fn run_eval_cmd(args: &[String], data_dir: &Path) -> Result<(), String> {
    let (db_path, min_entries, hidden) = resolve_common_paths(args, data_dir);
    let profile_path = flag_value(args, "--profile")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| data_dir.join(POTENTIAL_PROFILE_FILENAME));
    let formula_path = flag_value(args, "--formula")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| data_dir.join(POTENTIAL_FORMULA_FILENAME));
    let rules_path = flag_value(args, "--rules")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| data_dir.join(POTENTIAL_RULES_FILENAME));
    let top_n = flag_value(args, "--top")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(20);
    let as_json = has_flag(args, "--json");

    let profile = load_potential_profile(&profile_path)?;
    let formula = load_formula_file(&formula_path)?.map(Arc::new);
    let rules_val = load_potential_rules(&rules_path)?;
    let rules = (!rules_val.is_empty()).then(|| Arc::new(rules_val));
    let dataset = EvalDataset::load_readonly(&db_path, min_entries, hidden)?;
    let report = evaluate_model(&dataset, &profile, formula, rules, top_n);

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
        );
    } else {
        print_eval_report(&report);
    }
    Ok(())
}

fn run_diff_cmd(args: &[String], data_dir: &Path) -> Result<(), String> {
    let cand_arg = args
        .iter()
        .find(|a| !a.starts_with("--"))
        .ok_or_else(|| "Usage: kovaaks-tracker diff <candidate_profile.json> [OPTIONS]".to_string())?;
    let (db_path, min_entries, hidden) = resolve_common_paths(args, data_dir);
    let base_path = flag_value(args, "--base")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| data_dir.join(POTENTIAL_PROFILE_FILENAME));
    let base_formula_path = data_dir.join(POTENTIAL_FORMULA_FILENAME);
    let cand_formula_path = flag_value(args, "--formula")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| base_formula_path.clone());
    let rules_path = flag_value(args, "--rules")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| data_dir.join(POTENTIAL_RULES_FILENAME));
    let top_n = flag_value(args, "--top")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(20);
    let as_json = has_flag(args, "--json");

    let base_profile = load_potential_profile(&base_path)?;
    let cand_profile = load_potential_profile(Path::new(cand_arg))?;
    let base_formula = load_formula_file(&base_formula_path)?.map(Arc::new);
    let cand_formula = load_formula_file(&cand_formula_path)?.map(Arc::new);
    let rules_val = load_potential_rules(&rules_path)?;
    let rules = (!rules_val.is_empty()).then(|| Arc::new(rules_val));

    let dataset = EvalDataset::load_readonly(&db_path, min_entries, hidden)?;
    let report = diff_models(
        &dataset,
        &base_profile,
        base_formula,
        rules.clone(),
        &cand_profile,
        cand_formula,
        rules,
        top_n,
    );

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
        );
    } else {
        print_diff_report(&report);
    }
    Ok(())
}

fn run_optimize_cmd(args: &[String], data_dir: &Path) -> Result<(), String> {
    let (db_path, min_entries, hidden) = resolve_common_paths(args, data_dir);
    let base_path = flag_value(args, "--base")
        .or_else(|| flag_value(args, "--profile"))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| data_dir.join(POTENTIAL_PROFILE_FILENAME));
    let out_path = flag_value(args, "--out").map(std::path::PathBuf::from);
    let apply = has_flag(args, "--apply");
    let as_json = has_flag(args, "--json");

    let base_profile = load_potential_profile(&base_path)?;
    let dataset = EvalDataset::load_readonly(&db_path, min_entries, hidden)?;
    let opt = optimize_profile(&dataset, &base_profile);

    if let Some(ref dst) = out_path {
        save_potential_profile(dst, &opt.optimized_profile)
            .map_err(|e| format!("Failed writing {}: {e}", dst.display()))?;
    }
    if apply {
        let target = data_dir.join(POTENTIAL_PROFILE_FILENAME);
        save_potential_profile(&target, &opt.optimized_profile)
            .map_err(|e| format!("Failed saving {}: {e}", target.display()))?;
    }

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&opt).map_err(|e| e.to_string())?
        );
    } else {
        println!("=== Potential Profile Auto-Tuner (LOO + Grouped-CV Stage 2) ===");
        if opt.changed_fields.is_empty() {
            println!("No improving coordinate move found (current profile is locally optimal).");
        } else {
            println!("Updated parameters: {}", opt.changed_fields.join(", "));
        }
        if let Some(cv_rmse) = opt.cv_replay_rmse {
            let base_txt = opt
                .cv_base_rmse
                .map(|b| format!("{b:.0} -> "))
                .unwrap_or_default();
            let rho_txt = opt
                .cv_spearman_rho
                .map(|r| format!(" | OOS Spearman rho: {r:+.3}"))
                .unwrap_or_default();
            let guard_txt = if opt.cv_guarded_capture {
                " [CV guard held played capture]"
            } else {
                ""
            };
            println!(
                "  Scenario-Grouped CV RMSE: {base_txt}{cv_rmse:.0} pts{rho_txt}{guard_txt}"
            );
        }
        print_diff_report(&opt.diff);
        if let Some(dst) = out_path {
            println!("\nSaved candidate profile to {}", dst.display());
        }
        if apply {
            println!(
                "\nApplied to {} (running GUI will hot-reload automatically).",
                data_dir.join(POTENTIAL_PROFILE_FILENAME).display()
            );
        }
    }
    Ok(())
}

fn run_status_cmd(args: &[String], data_dir: &Path) -> Result<(), String> {
    let db_path = flag_value(args, "--db")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| data_dir.join("cache.sqlite"));
    let as_json = has_flag(args, "--json");

    let live_path = data_dir.join(LIVE_STATE_FILENAME);
    let live_state: Option<LiveStateSnapshot> = fs::read_to_string(&live_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());

    let db = CacheDb::open_readonly(&db_path);
    let recent_local_runs = db
        .load_local_run_score_events_readonly(20)
        .unwrap_or_default();
    let recent_user_actions = db
        .load_recent_user_actions_readonly(30)
        .unwrap_or_default();

    let ledger_path = data_dir.join(EXPERIMENTS_LEDGER_FILENAME);
    let recent_experiments: Vec<ExperimentLedgerEntry> = fs::read_to_string(&ledger_path)
        .ok()
        .map(|raw| {
            raw.lines()
                .rev()
                .take(15)
                .filter_map(|l| serde_json::from_str::<ExperimentLedgerEntry>(l).ok())
                .collect()
        })
        .unwrap_or_default();

    let status = StatusSnapshot {
        live_state,
        recent_local_runs,
        recent_user_actions,
        recent_experiments,
    };

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&status).map_err(|e| e.to_string())?
        );
        return Ok(());
    }

    println!("=== KovaaK's Tracker Live Status ===");
    if let Some(ref live) = status.live_state {
        println!(
            "Profile: {} [{}]{}",
            live.profile_name,
            live.profile_hash,
            if live.has_custom_formula { " + custom expr" } else { "" }
        );
        if let Some(ref err) = live.formula_error {
            println!("Formula Error: {err}");
        }
        println!(
            "Autoplay: {} ({}) | Current: {} | Runs: {} ({}/{} dry)",
            if live.autoplay.active { "ON" } else { "OFF" },
            live.autoplay.mode,
            live.autoplay
                .current_scenario
                .as_deref()
                .unwrap_or("none"),
            live.autoplay.runs_on_current,
            live.autoplay.dry_runs_on_current,
            live.autoplay.effective_max_dry_runs,
        );
        if let Some(ref dec) = live.autoplay.last_decision {
            println!("Last Decision: {dec}");
        }
        println!("\nLive Top 10 ({} visible rows):", live.total_visible_rows);
        for row in live.top_scenarios.iter().take(10) {
            println!(
                "  #{:>2}  {:>7} pot | {:<38} | {}",
                row.queue_rank,
                format_with_commas(row.potential),
                truncate_str(&row.scenario_name, 38),
                row.breakdown.short_summary(),
            );
        }
    } else {
        println!("No live_state.json yet (start the desktop app to export live state).");
    }

    println!("\nRecent local runs ({}):", status.recent_local_runs.len());
    for ev in status.recent_local_runs.iter().take(8) {
        let pred = ev
            .potential_before
            .map(format_with_commas)
            .unwrap_or_else(|| "-".to_string());
        let mode = ev.selection_mode.as_deref().unwrap_or("-");
        println!(
            "  {:<32} | climb {:>+7} | pred {:>7} | mode {:<8} | hash {}",
            truncate_str(&ev.scenario_name, 32),
            ev.climb_points_delta,
            pred,
            mode,
            ev.profile_hash.as_deref().unwrap_or("legacy"),
        );
    }

    if !status.recent_user_actions.is_empty() {
        println!("\nRecent user actions ({}):", status.recent_user_actions.len());
        for a in status.recent_user_actions.iter().take(8) {
            println!(
                "  {:<15} | {:<30} | rank {:?} | {}",
                a.action,
                truncate_str(a.scenario_name.as_deref().unwrap_or("-"), 30),
                a.queue_rank,
                a.detail.as_deref().unwrap_or(""),
            );
        }
    }
    Ok(())
}

fn print_eval_report(r: &EvalReport) {
    println!(
        "=== Potential Eval: {} [{}]{} ===",
        r.profile_name,
        r.profile_hash,
        if r.has_custom_formula { " + custom expr" } else { "" }
    );
    if let Some(ref note) = r.profile_note {
        println!("Note: {note}");
    }
    println!(
        "\n[1] Strict LOO Target-Percentile Accuracy ({} played scenarios)",
        format_with_commas(r.loo.sample_count as i64)
    );
    println!(
        "  Pct MAE: {:.3}% | Pct RMSE: {:.3}% | Bias: {:+.3}%",
        r.loo.pct_mae, r.loo.pct_rmse, r.loo.bias_pct
    );
    println!(
        "  Logit MAE: {:.4} | Logit RMSE: {:.4} | R^2(logit): {:.4}",
        r.loo.logit_mae, r.loo.logit_rmse, r.loo.r2_logit
    );
    if let (Some(fr), Some(bs)) = (
        r.loo.friend_anchored_logit_rmse,
        r.loo.baseline_only_logit_rmse,
    ) {
        println!(
            "  Friend-anchored ({}) Logit RMSE: {:.4} vs Baseline-only: {:.4}",
            r.loo.friend_anchored_count, fr, bs
        );
    }
    for b in &r.loo.by_population {
        println!(
            "    Pop {:<9} (n={:>4}): pct MAE {:.2}% | logit RMSE {:.4} | bias {:+.2}%",
            b.label, b.count, b.pct_mae, b.logit_rmse, b.bias_pct
        );
    }

    println!(
        "\n[2] Historical local_run Replay ({} runs: {} unplayed, {} played)",
        r.replay.total_runs, r.replay.unplayed_runs, r.replay.played_runs
    );
    println!(
        "  Total climb: +{} pts ({:.0} pts/run{})",
        format_with_commas(r.replay.total_climb_pts),
        r.replay.avg_pts_per_run,
        r.replay
            .realized_pts_per_hour
            .map(|p| format!(", ~{} pts/hr", format_with_commas(p.round() as i64)))
            .unwrap_or_default()
    );
    if let Some(hr) = r.replay.played_hit_rate_pct {
        println!(
            "  Played PB hit rate: {}/{} ({:.1}%)",
            r.replay.played_hits, r.replay.played_runs, hr
        );
    }
    println!(
        "  Logged pred MAE: {} | Replay MAE: {} | Replay RMSE: {} | Spearman rho: {} | NDCG@10: {}",
        r.replay
            .logged_pred_mae
            .map(|v| format!("{:.0}", v))
            .unwrap_or_else(|| "N/A".to_string()),
        r.replay
            .candidate_replay_mae
            .map(|v| format!("{:.0}", v))
            .unwrap_or_else(|| "N/A".to_string()),
        r.replay
            .candidate_replay_rmse
            .map(|v| format!("{:.0}", v))
            .unwrap_or_else(|| "N/A".to_string()),
        r.replay
            .candidate_spearman_rho
            .map(|v| format!("{v:+.3}"))
            .unwrap_or_else(|| "N/A".to_string()),
        r.replay
            .candidate_ndcg_at_10
            .map(|v| format!("{v:.3}"))
            .unwrap_or_else(|| "N/A".to_string()),
    );
    if let (Some(th), Some(bh)) = (r.replay.top_half_avg_gain, r.replay.bottom_half_avg_gain) {
        println!(
            "  Ranking lift: Top-half avg +{:.0} pts/run vs Bottom-half avg +{:.0} pts/run",
            th, bh
        );
    }

    println!("\n[3] Top {} Recommended Queue", r.top_queue.len());
    for row in &r.top_queue {
        let status = match row.my_rank {
            Some(rk) => format!("#{:<6} ({:.1}%)", rk, row.current_pct.unwrap_or(0.0)),
            None => "UNPLAYED       ".to_string(),
        };
        let dur = row
            .duration_secs
            .map(|d| format!("{}{:.0}s", if row.duration_inferred { "~" } else { "" }, d))
            .unwrap_or_else(|| "60s?".to_string());
        println!(
            "  {:>2}. {:>7} pot | {:<34} | {} | cap {:>3.0}% | {:<5} | {}",
            row.rank,
            format_with_commas(row.final_potential),
            truncate_str(&row.name, 34),
            status,
            row.capture_pct,
            dur,
            row.summary,
        );
    }
}

fn print_diff_report(d: &DiffReport) {
    println!(
        "=== Diff: {} [{}]  -->  {} [{}] ===",
        d.base_name, d.base_hash, d.cand_name, d.cand_hash
    );
    println!(
        "  LOO Pct MAE:    {:.3}% -> {:.3}% ({:+.4}%)",
        d.base_report.loo.pct_mae, d.cand_report.loo.pct_mae, d.delta_loo_pct_mae
    );
    println!(
        "  LOO Logit RMSE: {:.4} -> {:.4} ({:+.5})",
        d.base_report.loo.logit_rmse, d.cand_report.loo.logit_rmse, d.delta_loo_logit_rmse
    );
    if let (Some(b), Some(c), Some(delta)) = (
        d.base_report.replay.candidate_replay_mae,
        d.cand_report.replay.candidate_replay_mae,
        d.delta_replay_mae,
    ) {
        println!("  Replay MAE:     {b:.0} -> {c:.0} ({delta:+.0} pts)");
    }
    if let (Some(b), Some(c), Some(delta)) = (
        d.base_report.replay.candidate_replay_rmse,
        d.cand_report.replay.candidate_replay_rmse,
        d.delta_replay_rmse,
    ) {
        println!("  Replay RMSE:    {b:.0} -> {c:.0} ({delta:+.0} pts)");
    }
    if let (Some(b), Some(c), Some(delta)) = (
        d.base_report.replay.candidate_spearman_rho,
        d.cand_report.replay.candidate_spearman_rho,
        d.delta_spearman_rho,
    ) {
        println!("  Spearman rho:   {b:+.3} -> {c:+.3} ({delta:+.4})");
    }
    println!(
        "  Top-{} Overlap: {}/{} ({:.0}%)",
        d.top_n,
        d.top_n_overlap,
        d.top_n,
        if d.top_n > 0 {
            d.top_n_overlap as f64 / d.top_n as f64 * 100.0
        } else {
            100.0
        }
    );
    if !d.risers.is_empty() {
        println!("\n  Biggest Risers:");
        for m in &d.risers {
            println!(
                "    {:<34} | rank {:>4} -> {:>4} | {:>7} -> {:>7} ({:+})",
                truncate_str(&m.name, 34),
                fmt_opt_rank(m.base_rank),
                fmt_opt_rank(m.cand_rank),
                m.base_potential,
                m.cand_potential,
                m.delta_potential,
            );
        }
    }
    if !d.fallers.is_empty() {
        println!("\n  Biggest Fallers:");
        for m in &d.fallers {
            println!(
                "    {:<34} | rank {:>4} -> {:>4} | {:>7} -> {:>7} ({:+})",
                truncate_str(&m.name, 34),
                fmt_opt_rank(m.base_rank),
                fmt_opt_rank(m.cand_rank),
                m.base_potential,
                m.cand_potential,
                m.delta_potential,
            );
        }
    }
}

fn fmt_opt_rank(r: Option<usize>) -> String {
    r.map(|v| format!("#{v}")).unwrap_or_else(|| "-".to_string())
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars && max_chars > 1 {
        out.pop();
        out.push('…');
    }
    out
}
