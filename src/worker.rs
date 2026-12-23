//! Background workers: startup loading, full dataset/score fetch, CSV file watcher,
//! local score auto-sync, next-rank lookup, and zombie verification.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{Local, TimeZone};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};

use crate::api::{
    ApiError, DatasetDownload, TotalPlayCandidateRow, download_and_merge_history_to_db,
    download_scenarios_to_db, evxl_fetch_benchmark_catalog, fetch_all_scenarios_fallback,
    get_next_leaderboard_position_points, is_cancelled, is_scenario_downloaded, is_scenario_zombie,
    kovaaks_discover_user_played, kovaaks_fetch_benchmark_catalog,
    kovaaks_fetch_benchmark_definition, kovaaks_fetch_scenario_top_meta,
    kovaaks_get_friends_scores_parsed, kovaaks_get_friends_scores_parsed_with_epoch,
    kovaaks_get_global_leaderboard_page,
    kovaaks_get_user_played_total, kovaaks_get_user_total_play_top, kovaaks_login,
    kovaaks_probe_friends_list_access, kovaaks_resolve_steam_id,
    kovaaks_search_global_leaderboard_user, shared_http_client, shared_pacer,
};
use crate::benchmarks::{
    BenchmarkDefinition, BenchmarkTaxonomy, KovaaksCatalogBenchmark, ProfileBenchmark,
    ScenarioTopMeta, load_all_benchmark_profiles, load_kovaaks_catalog_cache,
    save_evxl_catalog_profiles, save_kovaaks_catalog_cache,
};
use crate::config::{AppConfig, save_config};
use crate::constants::API_FETCH_WORKERS;
use crate::credentials::{CredentialStorage, CredentialStore, NativeCredentialStore};
use crate::db::{
    CacheDb, CachedLeaderboardScore, CachedNextRank, ProfileSnapshotRecord, ScenarioRecord,
    ScoreCheck, ScoreCheckBatchItem, ScoreEventContext, ScoreEventRecord, ScoreRecord,
    UserActionRecord, UserScore,
};
use crate::formula_expr::{CompiledFormula, POTENTIAL_FORMULA_FILENAME, load_formula_file};
use crate::logging::{log_memory, release_unused_memory};
use crate::paths::expand_user_path;
use crate::potential::{
    AutoplayPolicy, CalibrationMeta, FittedCurveSummary, POTENTIAL_RULES_FILENAME,
    PotentialBreakdown, PotentialProfile, PotentialRules, load_potential_profile,
    load_potential_rules,
};
use crate::scoring::{format_with_commas, normalize_scenario_name};
use crate::stats::{
    LocalScenarioStats, RunHistoryRow, is_aborted_run, list_stats_files,
    parse_local_stats_incremental_with_dpi, parse_stats_filename, read_run_metrics_from_csv,
    read_score_from_csv,
};
use crate::twin::{
    BroadPairInput, CORE_SUBTAGS, GlobalHuntMode, GlobalLeaderboardRow, GlobalTwinReport,
    VerifiedPairInput, compute_broad_subtag_cosine, evaluate_verified_global_candidate,
    rank_to_logit, select_anchor_scenarios, tie_adjusted_ranks,
};

pub const LIVE_STATE_FILENAME: &str = "live_state.json";
pub const EXPERIMENTS_LEDGER_FILENAME: &str = "experiments.jsonl";

/// Pre-play feature & attribution snapshot captured per `lid` for passive ground-truth logging.
#[derive(Debug, Clone)]
pub struct PrePlaySnapshot {
    pub potential_before: i64,
    pub expected_pct_before: f64,
    pub queue_rank: Option<u32>,
    pub profile_hash: String,
    pub breakdown: PotentialBreakdown,
}

/// Shared O(1) snapshot of pre-play breakdowns & queue rank per `lid`.
pub type SharedPotentialSnapshot = Arc<RwLock<HashMap<String, PrePlaySnapshot>>>;

/// Tracks recently launched scenarios & timestamps keyed by scenario name so `local_run`
/// telemetry captures wall-clock overhead (launch/load/restarts) and selection mode even when
/// `EveryRun` Autoplay or the user launches the next scenario before the previous run finishes syncing.
#[derive(Debug, Clone, Default)]
pub struct LaunchContext {
    pub scenario_name: String,
    pub launched_at_unix: i64,
    pub selection_mode: String,
}

pub type SharedLaunchTracker = Arc<RwLock<HashMap<String, LaunchContext>>>;

const MAX_TRACKED_LAUNCHES: usize = 32;

/// Record a scenario launch in `tracker`, keeping the map bounded to `MAX_TRACKED_LAUNCHES`.
pub fn record_launch_context(tracker: &SharedLaunchTracker, ctx: LaunchContext) {
    if let Ok(mut guard) = tracker.write() {
        guard.insert(ctx.scenario_name.clone(), ctx);
        while guard.len() > MAX_TRACKED_LAUNCHES {
            if let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, v)| v.launched_at_unix)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            } else {
                break;
            }
        }
    }
}

/// Resolve `(overhead_secs, selection_mode)` for a completed run from a pre-notification launch
/// snapshot, and advance the scenario's stored timestamp for back-to-back runs on the same map.
pub fn resolve_and_advance_launch(
    tracker: &SharedLaunchTracker,
    launch_snap: &HashMap<String, LaunchContext>,
    scenario_name: &str,
    detected_unix: i64,
    run_duration_secs: Option<f64>,
) -> (Option<f64>, Option<String>) {
    let matched = launch_snap.get(scenario_name);
    let overhead_secs = matched.and_then(|l| {
        let wall = (detected_unix - l.launched_at_unix) as f64;
        if (1.0..=1800.0).contains(&wall) {
            let run_d = run_duration_secs.unwrap_or(60.0);
            Some((wall - run_d).max(0.0))
        } else {
            None
        }
    });
    let selection_mode = matched
        .map(|l| l.selection_mode.clone())
        .or_else(|| Some("external".to_string()));

    // Advance launch timestamp for back-to-back runs on the same map without clobbering
    // a newer explicit re-launch or another scenario launched concurrently (e.g. EveryRun mode).
    if let Some(prev) = matched
        && let Ok(mut guard) = tracker.write()
        && let Some(cur) = guard.get_mut(scenario_name)
        && cur.launched_at_unix == prev.launched_at_unix
    {
        cur.launched_at_unix = detected_unix;
        if matches!(
            cur.selection_mode.as_str(),
            "auto_top" | "auto_every" | "explore"
        ) {
            cur.selection_mode = "auto_stay".to_string();
        }
    }

    (overhead_secs, selection_mode)
}

/// Compact representation of a top-ranked row exported in `data/live_state.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveTopScenario {
    pub queue_rank: usize,
    pub lid: String,
    pub scenario_name: String,
    pub entries: i64,
    pub my_rank: Option<i64>,
    pub potential: i64,
    pub breakdown: PotentialBreakdown,
}

/// Active filter snapshot exported in `data/live_state.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveFiltersSnapshot {
    pub search: String,
    pub losing: bool,
    pub played: bool,
    pub unplayed: bool,
    pub zombies: bool,
    pub hidden: bool,
}

/// Active Autoplay state exported in `data/live_state.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveAutoplaySnapshot {
    pub active: bool,
    pub mode: String,
    pub current_scenario: Option<String>,
    pub runs_on_current: u32,
    pub dry_runs_on_current: u32,
    pub effective_max_dry_runs: u32,
    pub recently_finished: Vec<String>,
    pub last_decision: Option<String>,
    pub policy: AutoplayPolicy,
}

/// Atomic live GUI state bridge (`data/live_state.json`) for external agents / scripts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveStateSnapshot {
    pub updated_at: i64,
    pub profile_hash: String,
    pub profile_name: String,
    pub profile_note: Option<String>,
    pub has_custom_formula: bool,
    pub formula_error: Option<String>,
    pub custom_rules_count: usize,
    pub sort_col: String,
    pub sort_asc: bool,
    pub filters: LiveFiltersSnapshot,
    pub autoplay: LiveAutoplaySnapshot,
    pub fitted_curve: FittedCurveSummary,
    pub total_visible_rows: usize,
    pub global_points: i64,
    pub top_scenarios: Vec<LiveTopScenario>,
}

/// Append-only entry recorded to `data/experiments.jsonl` on profile/formula reloads or reverts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExperimentLedgerEntry {
    pub timestamp: i64,
    pub event: String,
    pub profile_hash: String,
    pub profile_name: String,
    pub note: Option<String>,
    pub has_custom_formula: bool,
    pub detail: Option<String>,
}

enum TelemetryCmd {
    WriteLiveState(Box<LiveStateSnapshot>),
    UpsertProfileSnapshot(ProfileSnapshotRecord),
    LogUserAction(UserActionRecord),
    AppendExperiment(ExperimentLedgerEntry),
    Shutdown(Option<Sender<()>>),
}

/// Single serialized background telemetry/state writer so GUI actions never block on disk/SQLite.
#[derive(Clone)]
pub struct TelemetryWorker {
    tx: Sender<TelemetryCmd>,
}

impl TelemetryWorker {
    pub fn spawn(db: CacheDb, data_dir: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel::<TelemetryCmd>();
        let live_path = data_dir.join(LIVE_STATE_FILENAME);
        let ledger_path = data_dir.join(EXPERIMENTS_LEDGER_FILENAME);
        let _ = std::thread::Builder::new()
            .name("kovaaks-telemetry".to_string())
            .spawn(move || {
                while let Ok(first) = rx.recv() {
                    let mut batch = vec![first];
                    while let Ok(more) = rx.try_recv() {
                        batch.push(more);
                    }
                    let mut latest_live: Option<Box<LiveStateSnapshot>> = None;
                    let mut should_exit = false;
                    let mut ack_txs: Vec<Sender<()>> = Vec::new();
                    for cmd in batch {
                        match cmd {
                            TelemetryCmd::WriteLiveState(snap) => {
                                latest_live = Some(snap);
                            }
                            TelemetryCmd::UpsertProfileSnapshot(rec) => {
                                if let Err(err) = db.upsert_profile_snapshot(&rec) {
                                    log::debug!("Could not persist profile_snapshot: {err}");
                                }
                            }
                            TelemetryCmd::LogUserAction(rec) => {
                                if let Err(err) = db.log_user_action(&rec) {
                                    log::debug!("Could not log user_action: {err}");
                                }
                            }
                            TelemetryCmd::AppendExperiment(entry) => {
                                if let Err(err) = append_experiment_ledger(&ledger_path, &entry) {
                                    log::debug!("Could not append experiments.jsonl: {err}");
                                }
                            }
                            TelemetryCmd::Shutdown(ack) => {
                                should_exit = true;
                                if let Some(tx) = ack {
                                    ack_txs.push(tx);
                                }
                            }
                        }
                    }
                    if let Some(snap) = latest_live
                        && let Err(err) = write_live_state_atomic(&live_path, &snap)
                    {
                        log::debug!("Could not write live_state.json: {err}");
                    }
                    for tx in ack_txs {
                        let _ = tx.send(());
                    }
                    if should_exit {
                        break;
                    }
                }
            });
        Self { tx }
    }

    pub fn write_live_state(&self, snap: LiveStateSnapshot) {
        let _ = self.tx.send(TelemetryCmd::WriteLiveState(Box::new(snap)));
    }

    pub fn upsert_profile_snapshot(&self, rec: ProfileSnapshotRecord) {
        let _ = self.tx.send(TelemetryCmd::UpsertProfileSnapshot(rec));
    }

    pub fn log_user_action(&self, rec: UserActionRecord) {
        let _ = self.tx.send(TelemetryCmd::LogUserAction(rec));
    }

    pub fn append_experiment(&self, entry: ExperimentLedgerEntry) {
        let _ = self.tx.send(TelemetryCmd::AppendExperiment(entry));
    }

    pub fn shutdown(&self) {
        let _ = self.tx.send(TelemetryCmd::Shutdown(None));
    }

    /// Request shutdown and block until all previously queued writes have flushed to disk.
    pub fn shutdown_and_wait(&self) {
        let (ack_tx, ack_rx) = mpsc::channel();
        if self.tx.send(TelemetryCmd::Shutdown(Some(ack_tx))).is_ok() {
            let _ = ack_rx.recv();
        }
    }
}

pub fn write_live_state_atomic(path: &Path, snap: &LiveStateSnapshot) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(".{LIVE_STATE_FILENAME}.{}.tmp", std::process::id()));
    let serialized = serde_json::to_string_pretty(snap)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let write_res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)?;
        f.write_all(serialized.as_bytes())?;
        f.write_all(b"\n")?;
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

pub fn append_experiment_ledger(path: &Path, entry: &ExperimentLedgerEntry) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let line = serde_json::to_string(entry)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(f, "{line}")?;
    Ok(())
}

/// Background-loaded snapshot of local-run telemetry for the Analytics & Calibration tab.
#[derive(Debug, Clone, Default)]
pub struct AnalyticsSnapshot {
    pub local_run_events: Vec<ScoreEventRecord>,
    pub session_runs_24h: u32,
    pub session_duration_secs_24h: f64,
}

/// Classification of a newly finished local KovaaK's run against the cached leaderboard PB.
#[derive(Debug, Clone, PartialEq)]
pub enum LocalRunClassification {
    /// Local CSV score is strictly below the cached synced leaderboard PB;
    /// Autoplay can decide Stay / Rotate immediately without waiting on KovaaK's API.
    KnownDryRun {
        achieved_score: f64,
        cached_pb: f64,
        cached_rank: i64,
    },
    /// Local CSV beat/tied the cached PB, scenario is unplayed on the leaderboard,
    /// or score units/polarity could not be compared safely; must poll KovaaK's API.
    NeedsApiSync {
        achieved_score: Option<f64>,
        cached_pb: Option<f64>,
        expect_score_increase: bool,
    },
}

/// Live lifecycle stage of a completed local run's Autoplay sync.
#[derive(Debug, Clone, PartialEq)]
pub enum RunSyncStage {
    /// Aborted/restarted run detected and ignored by Autoplay.
    IgnoredAborted,
    /// Local PB (or first-time score) detected; waiting for KovaaK's API to reflect the new rank.
    SyncingPb {
        achieved_score: Option<f64>,
        prev_pb: Option<f64>,
        attempt: u32,
        max_attempts: u32,
    },
    /// PB upload exceeded the auto-rotation deadline; continuing background sync without
    /// interrupting any follow-up run or miscounting the PB as a dry run.
    UploadDelayed {
        achieved_score: Option<f64>,
        prev_pb: Option<f64>,
        expect_pb: bool,
    },
    /// Background sync could not verify the PB with KovaaK's API (timeout, 429, offline, or
    /// not logged in) — kept distinct from a dry run so Autoplay never falsely rotates off a PB.
    SyncUnavailable {
        reason: String,
        expect_pb: bool,
    },
}

/// Classify a newly completed local run against the scenario's cached leaderboard PB so obvious
/// non-PB dry runs resolve immediately (~150ms) without waiting on KovaaK's API.
pub fn classify_local_run(
    achieved_score: Option<f64>,
    cached: Option<&CachedLeaderboardScore>,
) -> LocalRunClassification {
    let cached_pb = cached
        .and_then(|c| c.score.as_deref())
        .and_then(parse_comparable_score);
    let Some(achieved) = achieved_score.filter(|v| v.is_finite()) else {
        return LocalRunClassification::NeedsApiSync {
            achieved_score: None,
            cached_pb,
            expect_score_increase: false,
        };
    };
    let Some(c) = cached else {
        return LocalRunClassification::NeedsApiSync {
            achieved_score: Some(achieved),
            cached_pb: None,
            expect_score_increase: true,
        };
    };
    let (Some(rank), Some(score_raw), Some(pb)) = (c.rank, c.score.as_deref(), cached_pb) else {
        return LocalRunClassification::NeedsApiSync {
            achieved_score: Some(achieved),
            cached_pb,
            expect_score_increase: true,
        };
    };
    // Guard against unranked/invalid rows, negative/zero scores (possible time/inverted scoring),
    // or `%`-formatted API scores where the CSV might be a 0..1 ratio instead of 0..100 percent.
    let pct_scale_ambiguous = score_raw.trim().ends_with('%') && achieved <= 1.0 && pb > 1.0;
    if rank >= 1 && pb > 0.0 && achieved > 0.0 && !pct_scale_ambiguous {
        if achieved < pb - 0.001 {
            return LocalRunClassification::KnownDryRun {
                achieved_score: achieved,
                cached_pb: pb,
                cached_rank: rank,
            };
        }
        return LocalRunClassification::NeedsApiSync {
            achieved_score: Some(achieved),
            cached_pb: Some(pb),
            expect_score_increase: true,
        };
    }
    LocalRunClassification::NeedsApiSync {
        achieved_score: Some(achieved),
        cached_pb: Some(pb),
        expect_score_increase: achieved >= pb - 0.001,
    }
}

/// Determine whether a `/leaderboard/scores/friends` response confirms that KovaaK's backend
/// reflects the newly finished run (either via matching/exceeding score or a fresh server epoch).
pub fn api_score_confirms_run(
    user: Option<&UserScore>,
    user_epoch_ms: Option<i64>,
    expected_score: f64,
    expect_score_increase: bool,
    detected_unix: i64,
) -> bool {
    let Some(u) = user else {
        return !expect_score_increase && expected_score <= -999_999.0;
    };
    if let Some(raw_epoch) = user_epoch_ms
        && raw_epoch > 0
    {
        let epoch_secs = if raw_epoch >= 1_000_000_000_000 {
            raw_epoch / 1000
        } else {
            raw_epoch
        };
        if epoch_secs >= detected_unix.saturating_sub(120) {
            return true;
        }
    }
    if expected_score > -999_999.0 {
        if let Some(api_score) = parse_comparable_score(&u.score) {
            return api_score >= expected_score - 0.001;
        }
        return !expect_score_increase;
    }
    true
}

/// Whether a PB sync finished early enough to still trigger an automatic KovaaK's rotation
/// without risking yanking the player out of a follow-up run (`0` disables the deadline).
pub fn within_rotation_deadline(elapsed: Duration, deadline_secs: u32) -> bool {
    deadline_secs == 0 || elapsed <= Duration::from_secs(deadline_secs as u64)
}

#[derive(Debug)]
pub enum WorkerEvent {
    StartupComplete {
        scenarios: Vec<ScenarioRecord>,
        scores: HashMap<String, ScoreRecord>,
        local_stats: HashMap<String, LocalScenarioStats>,
        zombies: HashSet<String>,
        user_played_lids: HashSet<String>,
        global_points: i64,
        next_rank: Option<CachedNextRank>,
        password: String,
        cred_storage: CredentialStorage,
        cred_message: String,
        cred_warning: bool,
        legacy_migration_pending: bool,
        status_msg: String,
    },
    DataReloaded {
        scenarios: Vec<ScenarioRecord>,
        scores: HashMap<String, ScoreRecord>,
        local_stats: HashMap<String, LocalScenarioStats>,
        zombies: HashSet<String>,
        user_played_lids: HashSet<String>,
        global_points: i64,
    },
    PotentialProfileReloaded {
        profile: PotentialProfile,
        message: String,
    },
    PotentialFormulaReloaded {
        formula: Option<Arc<CompiledFormula>>,
        message: String,
        error: Option<String>,
    },
    PotentialRulesReloaded {
        rules: PotentialRules,
        message: String,
    },
    PotentialAutoTuned {
        profile: PotentialProfile,
        summary: String,
        is_manual: bool,
        params_changed: bool,
        metadata_changed: bool,
        changed_fields: Vec<String>,
    },
    AnalyticsUpdated(AnalyticsSnapshot),
    ScenarioHistoryLoaded {
        lid: String,
        points: Vec<(String, u32)>,
    },
    RunSyncedFeedback {
        event: ScoreEventRecord,
        analytics: AnalyticsSnapshot,
        /// False when the sync finished past the rotation deadline or was superseded by a newer run
        /// on the same scenario (still updates DB/UI, never yanks KovaaK's mid-run).
        allow_auto_rotate: bool,
        /// True when resolved immediately from the local CSV against the cached leaderboard PB.
        was_local_dry_fast_path: bool,
    },
    RunSyncStatus {
        scenario_name: String,
        run_filename: String,
        run_seq: u64,
        stage: RunSyncStage,
    },
    ScoresBatchUpdated {
        updates: Vec<(String, Option<ScoreRecord>)>,
        global_points: i64,
    },
    CredentialsActionResult {
        ok: bool,
        generation: u64,
        username: String,
        password: String,
        storage: CredentialStorage,
        message: String,
        warning: bool,
        legacy_migration_pending: bool,
        start_fetch_after: bool,
        close_modal: bool,
        reload_data: bool,
    },
    StatusText(String),
    Progress {
        current: f32,
        total: f32,
        indeterminate: bool,
    },
    FetchFinished {
        cancelled: bool,
        session_expired: bool,
        jwt_token: Option<String>,
        status_msg: String,
        updated_etags: HashMap<String, String>,
    },
    NextRankUpdated {
        generation: u64,
        username: String,
        display: String,
        target_points: Option<f64>,
    },
    LocalScoreDetected {
        scenario_name: String,
    },
    ZombieDetected {
        scenario_name: String,
        norm_name: String,
    },
    GlobalTwinProgress {
        generation: u64,
        stage: String,
        current: usize,
        total: usize,
    },
    GlobalTwinFinished {
        generation: u64,
        cancelled: bool,
        report: Option<GlobalTwinReport>,
        error: Option<String>,
    },
    BenchmarksCacheLoaded {
        profiles: Vec<ProfileBenchmark>,
        definitions: HashMap<u64, BenchmarkDefinition>,
        catalog: Option<Vec<KovaaksCatalogBenchmark>>,
    },
    BenchmarkDefinitionSynced {
        benchmark_id: u64,
        definition: Option<BenchmarkDefinition>,
        error: Option<String>,
        resolved_steam_id: Option<String>,
    },
    BenchmarkCatalogLoaded {
        catalog: Result<Vec<KovaaksCatalogBenchmark>, String>,
    },
    EvxlCatalogLoaded {
        profiles: Result<Vec<ProfileBenchmark>, String>,
        evxl_count: usize,
    },
    BenchmarkTopMetaPrefetchDone {
        fetched: usize,
        skipped: usize,
        total: usize,
    },
    BenchmarkRankHistoryLoaded {
        benchmark_id: u64,
        runs: Vec<RunHistoryRow>,
    },
    ScenarioTopMetaLoaded {
        lid: String,
        meta: Option<ScenarioTopMeta>,
        error: Option<String>,
    },
}

#[derive(Debug)]
enum QueuedEvent {
    Single(Box<WorkerEvent>),
    ScoresBatch {
        updates: HashMap<String, Option<ScoreRecord>>,
        global_points: i64,
    },
}

#[derive(Default)]
struct CoalescedQueueState {
    events: VecDeque<QueuedEvent>,
}

impl CoalescedQueueState {
    fn push(&mut self, event: WorkerEvent) {
        match event {
            WorkerEvent::ScoresBatchUpdated {
                updates,
                global_points,
            } => {
                // Merge into an existing pending batch only if no full snapshot arrived after it.
                for item in self.events.iter_mut().rev() {
                    match item {
                        QueuedEvent::ScoresBatch {
                            updates: pending,
                            global_points: pending_pts,
                        } => {
                            for (lid, rec) in updates {
                                pending.insert(lid, rec);
                            }
                            *pending_pts = global_points;
                            return;
                        }
                        QueuedEvent::Single(ev)
                            if matches!(
                                ev.as_ref(),
                                WorkerEvent::DataReloaded { .. }
                                    | WorkerEvent::StartupComplete { .. }
                            ) =>
                        {
                            break;
                        }
                        _ => {}
                    }
                }
                let mut map = HashMap::with_capacity(updates.len());
                for (lid, rec) in updates {
                    map.insert(lid, rec);
                }
                self.events.push_back(QueuedEvent::ScoresBatch {
                    updates: map,
                    global_points,
                });
            }
            WorkerEvent::DataReloaded { .. } => {
                // A fresh full SQLite snapshot supersedes older queued reloads and score deltas.
                self.events.retain(|e| {
                    !matches!(e, QueuedEvent::ScoresBatch { .. })
                        && !matches!(
                            e,
                            QueuedEvent::Single(ev)
                                if matches!(ev.as_ref(), WorkerEvent::DataReloaded { .. })
                        )
                });
                self.events.push_back(QueuedEvent::Single(Box::new(event)));
            }
            WorkerEvent::StatusText(_) => {
                self.events.retain(|e| {
                    !matches!(
                        e,
                        QueuedEvent::Single(ev) if matches!(ev.as_ref(), WorkerEvent::StatusText(_))
                    )
                });
                self.events.push_back(QueuedEvent::Single(Box::new(event)));
            }
            WorkerEvent::Progress { .. } => {
                self.events.retain(|e| {
                    !matches!(
                        e,
                        QueuedEvent::Single(ev)
                            if matches!(ev.as_ref(), WorkerEvent::Progress { .. })
                    )
                });
                self.events.push_back(QueuedEvent::Single(Box::new(event)));
            }
            WorkerEvent::GlobalTwinProgress { .. } => {
                self.events.retain(|e| {
                    !matches!(
                        e,
                        QueuedEvent::Single(ev)
                            if matches!(ev.as_ref(), WorkerEvent::GlobalTwinProgress { .. })
                    )
                });
                self.events.push_back(QueuedEvent::Single(Box::new(event)));
            }
            WorkerEvent::PotentialProfileReloaded { .. } => {
                self.events.retain(|e| {
                    !matches!(
                        e,
                        QueuedEvent::Single(ev)
                            if matches!(ev.as_ref(), WorkerEvent::PotentialProfileReloaded { .. })
                    )
                });
                self.events.push_back(QueuedEvent::Single(Box::new(event)));
            }
            WorkerEvent::PotentialFormulaReloaded { .. } => {
                self.events.retain(|e| {
                    !matches!(
                        e,
                        QueuedEvent::Single(ev)
                            if matches!(ev.as_ref(), WorkerEvent::PotentialFormulaReloaded { .. })
                    )
                });
                self.events.push_back(QueuedEvent::Single(Box::new(event)));
            }
            WorkerEvent::PotentialRulesReloaded { .. } => {
                self.events.retain(|e| {
                    !matches!(
                        e,
                        QueuedEvent::Single(ev)
                            if matches!(ev.as_ref(), WorkerEvent::PotentialRulesReloaded { .. })
                    )
                });
                self.events.push_back(QueuedEvent::Single(Box::new(event)));
            }
            WorkerEvent::PotentialAutoTuned { .. } => {
                self.events.retain(|e| {
                    !matches!(
                        e,
                        QueuedEvent::Single(ev)
                            if matches!(ev.as_ref(), WorkerEvent::PotentialAutoTuned { .. })
                    )
                });
                self.events.push_back(QueuedEvent::Single(Box::new(event)));
            }
            WorkerEvent::AnalyticsUpdated(_) => {
                self.events.retain(|e| {
                    !matches!(
                        e,
                        QueuedEvent::Single(ev)
                            if matches!(ev.as_ref(), WorkerEvent::AnalyticsUpdated(_))
                    )
                });
                self.events.push_back(QueuedEvent::Single(Box::new(event)));
            }
            WorkerEvent::ScenarioHistoryLoaded { .. } => {
                self.events.retain(|e| {
                    !matches!(
                        e,
                        QueuedEvent::Single(ev)
                            if matches!(ev.as_ref(), WorkerEvent::ScenarioHistoryLoaded { .. })
                    )
                });
                self.events.push_back(QueuedEvent::Single(Box::new(event)));
            }
            WorkerEvent::ScenarioTopMetaLoaded { .. } => {
                self.events.retain(|e| {
                    !matches!(
                        e,
                        QueuedEvent::Single(ev)
                            if matches!(ev.as_ref(), WorkerEvent::ScenarioTopMetaLoaded { .. })
                    )
                });
                self.events.push_back(QueuedEvent::Single(Box::new(event)));
            }
            WorkerEvent::BenchmarkRankHistoryLoaded { .. } => {
                self.events.retain(|e| {
                    !matches!(
                        e,
                        QueuedEvent::Single(ev)
                            if matches!(ev.as_ref(), WorkerEvent::BenchmarkRankHistoryLoaded { .. })
                    )
                });
                self.events.push_back(QueuedEvent::Single(Box::new(event)));
            }
            WorkerEvent::RunSyncedFeedback { .. } => {
                // Keep distinct post-run feedback events in order (especially when the window is
                // minimized and frames batch), while still superseding redundant AnalyticsUpdated.
                self.events.retain(|e| {
                    !matches!(
                        e,
                        QueuedEvent::Single(ev)
                            if matches!(ev.as_ref(), WorkerEvent::AnalyticsUpdated(_))
                    )
                });
                self.events.push_back(QueuedEvent::Single(Box::new(event)));
            }
            WorkerEvent::RunSyncStatus {
                ref scenario_name, ..
            } => {
                let target_name = scenario_name.clone();
                self.events.retain(|e| {
                    !matches!(
                        e,
                        QueuedEvent::Single(ev)
                            if matches!(
                                ev.as_ref(),
                                WorkerEvent::RunSyncStatus { scenario_name: s, .. }
                                    if s == &target_name
                            )
                    )
                });
                self.events.push_back(QueuedEvent::Single(Box::new(event)));
            }
            other => {
                self.events.push_back(QueuedEvent::Single(Box::new(other)));
            }
        }
    }

    fn drain_all(&mut self) -> Vec<WorkerEvent> {
        self.events
            .drain(..)
            .map(|item| match item {
                QueuedEvent::Single(ev) => *ev,
                QueuedEvent::ScoresBatch {
                    updates,
                    global_points,
                } => WorkerEvent::ScoresBatchUpdated {
                    updates: updates.into_iter().collect(),
                    global_points,
                },
            })
            .collect()
    }
}

#[derive(Clone)]
enum UiEventSink {
    Channel(Sender<WorkerEvent>),
    Coalesced(Arc<Mutex<CoalescedQueueState>>),
}

/// Coalescing receiver paired with [`UiNotifier::coalescing`].
pub struct UiEventReceiver {
    queue: Arc<Mutex<CoalescedQueueState>>,
}

impl UiEventReceiver {
    /// Drain all currently queued (coalesced) worker events without blocking.
    pub fn drain(&self) -> Vec<WorkerEvent> {
        let mut guard = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        guard.drain_all()
    }

    /// Number of coalesced event slots currently buffered.
    pub fn pending_len(&self) -> usize {
        let guard = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        guard.events.len()
    }
}

#[derive(Clone)]
pub struct UiNotifier {
    sink: UiEventSink,
    repaint: Arc<dyn Fn() + Send + Sync>,
}

impl UiNotifier {
    pub fn new(tx: Sender<WorkerEvent>, repaint: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            sink: UiEventSink::Channel(tx),
            repaint,
        }
    }

    /// Create a notifier + coalescing receiver pair so prolonged UI repaint pauses
    /// (e.g., Wayland frame-callback suppression while occluded/minimized/screen-off)
    /// cannot accumulate unbounded score-batch, reload, status, or progress backlogs.
    pub fn coalescing(repaint: Arc<dyn Fn() + Send + Sync>) -> (Self, UiEventReceiver) {
        let queue = Arc::new(Mutex::new(CoalescedQueueState::default()));
        let notifier = Self {
            sink: UiEventSink::Coalesced(Arc::clone(&queue)),
            repaint,
        };
        (notifier, UiEventReceiver { queue })
    }

    pub fn send(&self, event: WorkerEvent) {
        match &self.sink {
            UiEventSink::Channel(tx) => {
                let _ = tx.send(event);
            }
            UiEventSink::Coalesced(queue) => {
                let mut guard = queue.lock().unwrap_or_else(|e| e.into_inner());
                guard.push(event);
            }
        }
        (self.repaint)();
    }

    pub fn status(&self, msg: impl Into<String>) {
        let s = msg.into();
        log::info!("{s}");
        self.send(WorkerEvent::StatusText(s));
    }

    pub fn progress(&self, current: f32, total: f32, indeterminate: bool) {
        self.send(WorkerEvent::Progress {
            current,
            total,
            indeterminate,
        });
    }
}

/// Shared helper to load local stats incrementally and persist any newly parsed CSV files & runs.
pub fn refresh_local_stats_in_db(
    db: &CacheDb,
    stats_dir: &Path,
) -> HashMap<String, LocalScenarioStats> {
    let mouse_dpi = db
        .get_meta("mouse_dpi")
        .ok()
        .flatten()
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|&d| (100..=32_000).contains(&d))
        .unwrap_or(800);
    let (mut records, mut known_files) = db.load_local_stats_cache().unwrap_or_default();
    let update = parse_local_stats_incremental_with_dpi(
        stats_dir,
        &mut records,
        &mut known_files,
        None,
        mouse_dpi,
    );
    if (!update.updated_records.is_empty()
        || !update.newly_parsed_files.is_empty()
        || !update.new_run_rows.is_empty())
        && let Err(err) = db.save_local_stats_delta_with_runs(
            &update.updated_records,
            &update.newly_parsed_files,
            &update.new_run_rows,
        )
    {
        log::warn!("Could not persist local stats delta: {err}");
    }
    update.stats
}

fn load_user_played_lid_set(db: &CacheDb) -> HashSet<String> {
    db.load_unverified_user_played_lids()
        .map(|map| map.into_keys().collect())
        .unwrap_or_default()
}

/// Load local-run `score_events` and non-overlapping 24h session duration off the GUI thread.
pub fn load_analytics_snapshot(db: &CacheDb) -> AnalyticsSnapshot {
    let since_24h = (Local::now().naive_local() - chrono::Duration::hours(24))
        .format("%Y-%m-%dT%H:%M:%S")
        .to_string();
    let local_run_events = db.load_local_run_score_events(300).unwrap_or_default();
    let (session_runs_24h, session_duration_secs_24h) = db
        .summarize_session_run_time(&since_24h)
        .unwrap_or((0, 0.0));
    AnalyticsSnapshot {
        local_run_events,
        session_runs_24h,
        session_duration_secs_24h,
    }
}

/// Load 7-day popularity history points for a single selected scenario off the GUI thread.
pub fn spawn_load_scenario_history(db: CacheDb, lid: String, notifier: UiNotifier) {
    std::thread::Builder::new()
        .name("kovaaks-scen-history".to_string())
        .spawn(move || {
            let points = db.load_scenario_history(&lid).unwrap_or_default();
            notifier.send(WorkerEvent::ScenarioHistoryLoaded { lid, points });
        })
        .ok();
}

/// Load bundled + custom `data/benchmarks/*.json` profiles and cached KovaaK's benchmark definitions
/// from SQLite off the GUI thread.
pub fn spawn_load_benchmarks_cache(db: CacheDb, data_dir: PathBuf, notifier: UiNotifier) {
    std::thread::Builder::new()
        .name("kovaaks-bench-cache".to_string())
        .spawn(move || {
            let profiles = load_all_benchmark_profiles(&data_dir);
            let definitions = db.load_all_benchmark_definitions().unwrap_or_default();
            let catalog = load_kovaaks_catalog_cache(&data_dir);
            notifier.send(WorkerEvent::BenchmarksCacheLoaded {
                profiles,
                definitions,
                catalog,
            });
        })
        .ok();
}

/// Sync one or more `kovaaksBenchmarkId` difficulties from KovaaK's public
/// `/webapp-backend/benchmarks/player-progress-rank-benchmark` endpoint, optionally
/// auto-resolving the user's Steam ID first, and persist each definition in SQLite.
#[allow(clippy::too_many_arguments)]
pub fn spawn_sync_benchmark_difficulties(
    db: CacheDb,
    benchmark_ids: Vec<u64>,
    username: String,
    existing_steam_id: Option<String>,
    sample_lids: Vec<String>,
    cancel: Arc<AtomicBool>,
    notifier: UiNotifier,
) {
    std::thread::Builder::new()
        .name("kovaaks-bench-sync".to_string())
        .spawn(move || {
            let client = match shared_http_client() {
                Ok(c) => c,
                Err(err) => {
                    if let Some(&first_bid) = benchmark_ids.first() {
                        notifier.send(WorkerEvent::BenchmarkDefinitionSynced {
                            benchmark_id: first_bid,
                            definition: None,
                            error: Some(err.to_string()),
                            resolved_steam_id: None,
                        });
                    }
                    return;
                }
            };
            let mut steam_id = existing_steam_id
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let mut newly_resolved: Option<String> = None;

            if steam_id.is_none() && !username.trim().is_empty() && !sample_lids.is_empty() {
                if let Ok(Some(found)) =
                    kovaaks_resolve_steam_id(client, &username, &sample_lids, &cancel)
                {
                    log::info!("Auto-resolved Steam ID for '{}': {found}", username.trim());
                    steam_id = Some(found.clone());
                    newly_resolved = Some(found);
                }
            }

            for (idx, bid) in benchmark_ids.into_iter().enumerate() {
                if is_cancelled(&cancel) {
                    break;
                }
                match kovaaks_fetch_benchmark_definition(
                    client,
                    bid,
                    steam_id.as_deref(),
                    &cancel,
                ) {
                    Ok(def) => {
                        if let Err(err) = db.save_benchmark_definition(&def) {
                            log::warn!("Could not cache benchmark {bid}: {err}");
                        }
                        notifier.send(WorkerEvent::BenchmarkDefinitionSynced {
                            benchmark_id: bid,
                            definition: Some(def),
                            error: None,
                            resolved_steam_id: if idx == 0 {
                                newly_resolved.clone()
                            } else {
                                None
                            },
                        });
                    }
                    Err(ApiError::Cancelled) => break,
                    Err(err) => {
                        notifier.send(WorkerEvent::BenchmarkDefinitionSynced {
                            benchmark_id: bid,
                            definition: None,
                            error: Some(err.to_string()),
                            resolved_steam_id: if idx == 0 {
                                newly_resolved.clone()
                            } else {
                                None
                            },
                        });
                    }
                }
            }
            release_unused_memory();
        })
        .ok();
}

/// Fetch KovaaK's full public benchmark list (`/webapp-backend/benchmarks/benchmark-list`)
/// and cache it in `<data_dir>/benchmarks/_kovaaks_catalog.json` for offline Total Potential scoring.
pub fn spawn_fetch_benchmark_catalog(
    data_dir: PathBuf,
    cancel: Arc<AtomicBool>,
    notifier: UiNotifier,
) {
    std::thread::Builder::new()
        .name("kovaaks-bench-catalog".to_string())
        .spawn(move || {
            let res = match shared_http_client() {
                Ok(client) => kovaaks_fetch_benchmark_catalog(client, &cancel).map_err(|e| e.to_string()),
                Err(err) => Err(err.to_string()),
            };
            if let Ok(ref list) = res
                && let Err(err) = save_kovaaks_catalog_cache(&data_dir, list)
            {
                log::warn!("Could not cache KovaaK's benchmark catalog to disk: {err}");
            }
            notifier.send(WorkerEvent::BenchmarkCatalogLoaded { catalog: res });
            release_unused_memory();
        })
        .ok();
}

/// Live-load all ~151 public KovaaK's `ProfileBenchmark` definitions from `evxl.app`'s static
/// SvelteKit chunks, cache them in `<data_dir>/benchmarks/_evxl_catalog.json`, and emit the
/// merged profile list back to the UI thread.
pub fn spawn_fetch_evxl_catalog(
    data_dir: PathBuf,
    cancel: Arc<AtomicBool>,
    notifier: UiNotifier,
) {
    std::thread::Builder::new()
        .name("evxl-bench-catalog".to_string())
        .spawn(move || {
            let client = match shared_http_client() {
                Ok(c) => c,
                Err(err) => {
                    notifier.send(WorkerEvent::EvxlCatalogLoaded {
                        profiles: Err(err.to_string()),
                        evxl_count: 0,
                    });
                    return;
                }
            };
            match evxl_fetch_benchmark_catalog(client, &cancel) {
                Ok(fetched) => {
                    let count = fetched.len();
                    if let Err(err) = save_evxl_catalog_profiles(&data_dir, &fetched) {
                        log::warn!("Could not cache evxl.app catalog to disk: {err}");
                    }
                    let merged = load_all_benchmark_profiles(&data_dir);
                    notifier.send(WorkerEvent::EvxlCatalogLoaded {
                        profiles: Ok(merged),
                        evxl_count: count,
                    });
                }
                Err(ApiError::Cancelled) => {}
                Err(err) => {
                    notifier.send(WorkerEvent::EvxlCatalogLoaded {
                        profiles: Err(err.to_string()),
                        evxl_count: 0,
                    });
                }
            }
            release_unused_memory();
        })
        .ok();
}

/// Prefetch missing Top-100 sensitivity & score telemetry for all scenarios in a benchmark difficulty.
pub fn spawn_prefetch_benchmark_top_meta(
    db: CacheDb,
    lids: Vec<String>,
    cancel: Arc<AtomicBool>,
    notifier: UiNotifier,
) {
    std::thread::Builder::new()
        .name("kovaaks-bench-top-meta".to_string())
        .spawn(move || {
            let total = lids.len();
            let client = match shared_http_client() {
                Ok(c) => c,
                Err(_) => {
                    notifier.send(WorkerEvent::BenchmarkTopMetaPrefetchDone {
                        fetched: 0,
                        skipped: 0,
                        total,
                    });
                    return;
                }
            };
            let mut fetched = 0usize;
            let mut skipped = 0usize;
            for lid in lids {
                if is_cancelled(&cancel) {
                    break;
                }
                if lid.trim().is_empty() {
                    continue;
                }
                if db.load_scenario_top_meta(&lid).ok().flatten().is_some() {
                    skipped += 1;
                    continue;
                }
                match kovaaks_fetch_scenario_top_meta(client, &lid, &cancel) {
                    Ok(meta) => {
                        let _ = db.save_scenario_top_meta(&meta);
                        fetched += 1;
                        notifier.send(WorkerEvent::ScenarioTopMetaLoaded {
                            lid,
                            meta: Some(meta),
                            error: None,
                        });
                    }
                    Err(ApiError::Cancelled) => break,
                    Err(err) => {
                        log::debug!("Prefetch top meta failed for {lid}: {err}");
                    }
                }
            }
            notifier.send(WorkerEvent::BenchmarkTopMetaPrefetchDone {
                fetched,
                skipped,
                total,
            });
            release_unused_memory();
        })
        .ok();
}

/// Load chronological local `run_history` rows for a benchmark difficulty's scenarios off the GUI thread.
pub fn spawn_load_benchmark_rank_history(
    db: CacheDb,
    benchmark_id: u64,
    scenario_names: Vec<String>,
    notifier: UiNotifier,
) {
    std::thread::Builder::new()
        .name("kovaaks-bench-history".to_string())
        .spawn(move || {
            let runs = db
                .load_run_history_for_scenarios(&scenario_names)
                .unwrap_or_default();
            notifier.send(WorkerEvent::BenchmarkRankHistoryLoaded { benchmark_id, runs });
        })
        .ok();
}

/// Load cached top-100 sensitivity/FOV/FPS telemetry for a scenario from SQLite,
/// or fetch live from KovaaK's `/leaderboard/scores/global` when `fetch_if_missing` is true.
pub fn spawn_load_scenario_top_meta(
    db: CacheDb,
    lid: String,
    fetch_if_missing: bool,
    force_refresh: bool,
    cancel: Arc<AtomicBool>,
    notifier: UiNotifier,
) {
    std::thread::Builder::new()
        .name("kovaaks-top-meta".to_string())
        .spawn(move || {
            if !force_refresh
                && let Ok(Some(cached)) = db.load_scenario_top_meta(&lid)
            {
                notifier.send(WorkerEvent::ScenarioTopMetaLoaded {
                    lid,
                    meta: Some(cached),
                    error: None,
                });
                return;
            }
            if !fetch_if_missing && !force_refresh {
                notifier.send(WorkerEvent::ScenarioTopMetaLoaded {
                    lid,
                    meta: None,
                    error: None,
                });
                return;
            }
            let client = match shared_http_client() {
                Ok(c) => c,
                Err(err) => {
                    notifier.send(WorkerEvent::ScenarioTopMetaLoaded {
                        lid,
                        meta: None,
                        error: Some(err.to_string()),
                    });
                    return;
                }
            };
            match kovaaks_fetch_scenario_top_meta(client, &lid, &cancel) {
                Ok(meta) => {
                    if let Err(err) = db.save_scenario_top_meta(&meta) {
                        log::debug!("Could not cache top meta for {lid}: {err}");
                    }
                    notifier.send(WorkerEvent::ScenarioTopMetaLoaded {
                        lid,
                        meta: Some(meta),
                        error: None,
                    });
                }
                Err(ApiError::Cancelled) => {}
                Err(err) => {
                    notifier.send(WorkerEvent::ScenarioTopMetaLoaded {
                        lid,
                        meta: None,
                        error: Some(err.to_string()),
                    });
                }
            }
        })
        .ok();
}

/// Load SQLite cache, refresh local stats, and unlock OS credentials off the GUI thread.
pub fn spawn_startup_load(
    db: CacheDb,
    config: AppConfig,
    config_path: PathBuf,
    legacy_password: Option<String>,
    notifier: UiNotifier,
) {
    std::thread::Builder::new()
        .name("kovaaks-startup".to_string())
        .spawn(move || {
            let t0 = Instant::now();
            log::info!("Starting background cache load...");

            let _ = db.set_meta("mouse_dpi", &config.mouse_dpi.to_string());
            let stats_dir = expand_user_path(&config.effective_stats_dir());
            let local_stats = refresh_local_stats_in_db(&db, &stats_dir);

            let (scenarios, scores) = db
                .load_filtered_scenarios_and_scores(config.min_entries)
                .unwrap_or_default();
            let zombies = db.load_zombies().unwrap_or_default();
            let user_played_lids = load_user_played_lid_set(&db);
            let global_points = db.compute_global_points().unwrap_or(0);
            let next_rank = db.load_next_rank().ok().flatten();

            // Unlock or migrate credentials off the GUI thread.
            let store = NativeCredentialStore;
            let username = config.username.trim().to_string();
            let mut password = String::new();
            let mut cred_storage = CredentialStorage::Empty;
            let mut cred_message = CredentialStorage::Empty.default_message().to_string();
            let mut cred_warning = false;
            let mut legacy_migration_pending = legacy_password.is_some();

            if let Some(legacy_pw) = legacy_password {
                password = legacy_pw.clone();
                if !username.is_empty() {
                    match store.set_password(&username, &legacy_pw) {
                        Ok(()) => {
                            legacy_migration_pending = false;
                            cred_storage = CredentialStorage::Saved;
                            cred_message = CredentialStorage::Saved.default_message().to_string();
                            if save_config(&config_path, &config).is_err() {
                                cred_warning = true;
                                cred_message = "Password saved securely, but the old password could not be removed from the settings file. Save settings to retry.".to_string();
                            }
                        }
                        Err(_) => {
                            cred_storage = CredentialStorage::Session;
                            cred_message = "Secure storage is unavailable or locked. Your password will be used for this session only. The old settings file is unchanged until you save or forget the password.".to_string();
                        }
                    }
                }
            } else if !username.is_empty() {
                match store.get_password(&username) {
                    Ok(Some(pw)) if !pw.is_empty() => {
                        password = pw;
                        cred_storage = CredentialStorage::Saved;
                        cred_message = CredentialStorage::Saved.default_message().to_string();
                    }
                    Ok(_) => {}
                    Err(_) => {
                        cred_storage = CredentialStorage::Unavailable;
                        cred_message = "Secure storage is unavailable or locked. Enter your password to continue.".to_string();
                    }
                }
            }

            release_unused_memory();
            log_memory("cache loaded");
            let status_msg = format!("Loaded cache - {} scenarios", scenarios.len());
            log::info!(
                "Background cache load completed in {:.2}s ({} scenarios)",
                t0.elapsed().as_secs_f64(),
                scenarios.len()
            );

            let analytics = load_analytics_snapshot(&db);
            notifier.send(WorkerEvent::StartupComplete {
                scenarios,
                scores,
                local_stats,
                zombies,
                user_played_lids,
                global_points,
                next_rank,
                password,
                cred_storage,
                cred_message,
                cred_warning,
                legacy_migration_pending,
                status_msg,
            });
            notifier.send(WorkerEvent::AnalyticsUpdated(analytics));
        })
        .ok();
}

/// Reload filtered rows and stats from SQLite off the GUI thread (e.g. after min_entries change).
pub fn spawn_reload_data(db: CacheDb, min_entries: u32, stats_dir: PathBuf, notifier: UiNotifier) {
    std::thread::Builder::new()
        .name("kovaaks-reload".to_string())
        .spawn(move || {
            let local_stats = refresh_local_stats_in_db(&db, &stats_dir);
            let (scenarios, scores) = db
                .load_filtered_scenarios_and_scores(min_entries)
                .unwrap_or_default();
            let zombies = db.load_zombies().unwrap_or_default();
            let user_played_lids = load_user_played_lid_set(&db);
            let global_points = db.compute_global_points().unwrap_or(0);
            let analytics = load_analytics_snapshot(&db);
            notifier.send(WorkerEvent::DataReloaded {
                scenarios,
                scores,
                local_stats,
                zombies,
                user_played_lids,
                global_points,
            });
            notifier.send(WorkerEvent::AnalyticsUpdated(analytics));
        })
        .ok();
}

/// Backward-compatible wrapper watching `potential_profile.json` (plus sibling formula & rules).
pub fn spawn_profile_watcher(
    profile_path: PathBuf,
    initial: PotentialProfile,
    stop: Arc<AtomicBool>,
    notifier: UiNotifier,
) {
    let parent = profile_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    spawn_live_config_watcher(
        profile_path,
        parent.join(POTENTIAL_FORMULA_FILENAME),
        parent.join(POTENTIAL_RULES_FILENAME),
        initial,
        None,
        PotentialRules::default(),
        stop,
        notifier,
    );
}

/// Watch `potential_profile.json`, `potential_formula.expr`, and `potential_rules.json` in `data/`
/// and emit coalesced hot-reload events after compiling/validating off the GUI thread.
#[allow(clippy::too_many_arguments)]
pub fn spawn_live_config_watcher(
    profile_path: PathBuf,
    formula_path: PathBuf,
    rules_path: PathBuf,
    initial_profile: PotentialProfile,
    initial_formula: Option<Arc<CompiledFormula>>,
    initial_rules: PotentialRules,
    stop: Arc<AtomicBool>,
    notifier: UiNotifier,
) {
    std::thread::Builder::new()
        .name("kovaaks-profile-watcher".to_string())
        .spawn(move || {
            let mut last_profile = initial_profile;
            let mut last_formula = initial_formula;
            let mut last_rules = initial_rules;
            let profile_name = profile_path
                .file_name()
                .map(|n| n.to_os_string())
                .unwrap_or_default();
            let formula_name = formula_path
                .file_name()
                .map(|n| n.to_os_string())
                .unwrap_or_default();
            let rules_name = rules_path
                .file_name()
                .map(|n| n.to_os_string())
                .unwrap_or_default();

            let try_reload_profile = |last: &mut PotentialProfile| {
                std::thread::sleep(Duration::from_millis(80));
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                match load_potential_profile(&profile_path) {
                    Ok(loaded) => {
                        if loaded != *last {
                            let msg = match loaded.note.as_deref() {
                                Some(note) => {
                                    format!("Reloaded {} — {note}", loaded.name)
                                }
                                None => {
                                    format!("Reloaded potential_profile.json ({})", loaded.name)
                                }
                            };
                            log::info!("{msg}");
                            *last = loaded.clone();
                            notifier.send(WorkerEvent::PotentialProfileReloaded {
                                profile: loaded,
                                message: msg,
                            });
                        }
                    }
                    Err(err) => {
                        log::warn!("{err}");
                        notifier.status(
                            "potential_profile.json parse error - keeping previous profile",
                        );
                    }
                }
            };

            let try_reload_formula = |last: &mut Option<Arc<CompiledFormula>>| {
                std::thread::sleep(Duration::from_millis(80));
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                match load_formula_file(&formula_path) {
                    Ok(loaded_opt) => {
                        let new_arc = loaded_opt.map(Arc::new);
                        let changed = match (&new_arc, &*last) {
                            (Some(a), Some(b)) => a.source() != b.source(),
                            (None, None) => false,
                            _ => true,
                        };
                        if changed {
                            let msg = if new_arc.is_some() {
                                "Reloaded custom potential_formula.expr".to_string()
                            } else {
                                "Cleared custom potential_formula.expr (using built-in engine)"
                                    .to_string()
                            };
                            log::info!("{msg}");
                            *last = new_arc.clone();
                            notifier.send(WorkerEvent::PotentialFormulaReloaded {
                                formula: new_arc,
                                message: msg,
                                error: None,
                            });
                        }
                    }
                    Err(err) => {
                        log::warn!("{err}");
                        notifier.send(WorkerEvent::PotentialFormulaReloaded {
                            formula: last.clone(),
                            message: "potential_formula.expr error - keeping previous formula"
                                .to_string(),
                            error: Some(err),
                        });
                    }
                }
            };

            let try_reload_rules = |last: &mut PotentialRules| {
                std::thread::sleep(Duration::from_millis(80));
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                match load_potential_rules(&rules_path) {
                    Ok(loaded) => {
                        if loaded != *last {
                            let msg = format!(
                                "Reloaded potential_rules.json ({} subtags, {} overrides)",
                                loaded.custom_subtags.len(),
                                loaded.scenario_overrides.len()
                            );
                            log::info!("{msg}");
                            *last = loaded.clone();
                            notifier.send(WorkerEvent::PotentialRulesReloaded {
                                rules: loaded,
                                message: msg,
                            });
                        }
                    }
                    Err(err) => {
                        log::warn!("{err}");
                        notifier.status(
                            "potential_rules.json parse error - keeping previous rules",
                        );
                    }
                }
            };

            if let Some(parent) = profile_path.parent()
                && parent.exists()
            {
                let (ev_tx, ev_rx) = std::sync::mpsc::channel::<notify::Result<Event>>();
                if let Ok(mut watcher) = RecommendedWatcher::new(
                    move |res| {
                        let _ = ev_tx.send(res);
                    },
                    notify::Config::default(),
                ) && watcher.watch(parent, RecursiveMode::NonRecursive).is_ok()
                {
                    log::info!(
                        "Live config watcher: watching '{}' (profile, formula, rules)",
                        parent.display()
                    );
                    while !stop.load(Ordering::Relaxed) {
                        match ev_rx.recv_timeout(Duration::from_millis(250)) {
                            Ok(Ok(first_event)) => {
                                let mut hit_profile = false;
                                let mut hit_formula = false;
                                let mut hit_rules = false;
                                let mut check_event = |ev: Event| {
                                    for p in ev.paths {
                                        if let Some(n) = p.file_name() {
                                            if n == profile_name {
                                                hit_profile = true;
                                            } else if n == formula_name {
                                                hit_formula = true;
                                            } else if n == rules_name {
                                                hit_rules = true;
                                            }
                                        }
                                    }
                                };
                                check_event(first_event);
                                while let Ok(Ok(more)) = ev_rx.try_recv() {
                                    check_event(more);
                                }
                                if hit_profile {
                                    try_reload_profile(&mut last_profile);
                                }
                                if hit_formula {
                                    try_reload_formula(&mut last_formula);
                                }
                                if hit_rules {
                                    try_reload_rules(&mut last_rules);
                                }
                            }
                            Ok(Err(_)) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                    return;
                }
            }

            // Fallback: 500ms mtime polling loop across all three files.
            let mtime_of = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
            let mut last_p_mt = mtime_of(&profile_path);
            let mut last_f_mt = mtime_of(&formula_path);
            let mut last_r_mt = mtime_of(&rules_path);
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(500));
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let p_mt = mtime_of(&profile_path);
                if p_mt != last_p_mt {
                    last_p_mt = p_mt;
                    try_reload_profile(&mut last_profile);
                }
                let f_mt = mtime_of(&formula_path);
                if f_mt != last_f_mt {
                    last_f_mt = f_mt;
                    try_reload_formula(&mut last_formula);
                }
                let r_mt = mtime_of(&rules_path);
                if r_mt != last_r_mt {
                    last_r_mt = r_mt;
                    try_reload_rules(&mut last_rules);
                }
            }
        })
        .ok();
}

/// Which stages of background empirical auto-tuning need to refresh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoTunePlan {
    pub run_stage1: bool,
    pub run_stage2: bool,
}

/// Pure trigger policy for background auto-tuning:
/// - Stage 1 (LOO target-percentile hyperparams): runs once `played_scenarios >= 30` and either
///   never calibrated or `|played_scenarios - prev_loo| >= 50`.
/// - Stage 2 (CV-guarded capture curve & overhead): runs once `local_runs >= 10` and either
///   never calibrated or `local_runs >= prev_runs + 10`.
pub fn plan_background_auto_tune(
    played_scenarios: usize,
    local_runs: usize,
    cal: Option<&CalibrationMeta>,
) -> Option<AutoTunePlan> {
    let prev_loo = cal.map(|c| c.loo_scenarios).unwrap_or(0);
    let prev_runs = cal.map(|c| c.replay_runs).unwrap_or(0);

    let need_stage1 =
        played_scenarios >= 30 && (prev_loo == 0 || played_scenarios.abs_diff(prev_loo) >= 50);
    let need_stage2 =
        local_runs >= 10 && (prev_runs == 0 || local_runs.saturating_sub(prev_runs) >= 10);

    (need_stage1 || need_stage2).then_some(AutoTunePlan {
        run_stage1: need_stage1,
        run_stage2: need_stage2,
    })
}

/// Snapshot passed to the background empirical auto-tuner thread (zero GUI-thread blocking).
pub struct AutoTuneRequest {
    pub scenarios: Vec<ScenarioRecord>,
    pub scores: HashMap<String, ScoreRecord>,
    pub local_stats: HashMap<String, LocalScenarioStats>,
    pub user_played_lids: HashSet<String>,
    pub local_run_events: Vec<ScoreEventRecord>,
    pub benchmark_taxonomy: Option<Arc<BenchmarkTaxonomy>>,
    pub base_profile: PotentialProfile,
    pub run_stage1: bool,
    pub is_manual: bool,
}

/// Spawn a cancellable background thread running unified Stage-1 LOO + CV-guarded Stage-2
/// empirical calibration without touching SQLite or stalling the egui event loop.
pub fn spawn_auto_tune_potential(
    req: AutoTuneRequest,
    cancel: Arc<AtomicBool>,
    notifier: UiNotifier,
) {
    let _ = std::thread::Builder::new()
        .name("kovaaks-auto-tune".to_string())
        .spawn(move || {
            let dataset = crate::eval::EvalDataset {
                scenarios: req.scenarios,
                scores: req.scores,
                local_stats: req.local_stats,
                zombies: HashSet::new(),
                user_played_lids: req.user_played_lids,
                hidden_lids: HashSet::new(),
                local_run_events: req.local_run_events,
                profile_snapshots: Vec::new(),
                recent_user_actions: Vec::new(),
                reference_date: Local::now().date_naive(),
                benchmark_taxonomy: req.benchmark_taxonomy,
            };

            let Some(outcome) = crate::eval::auto_tune_profile(
                &dataset,
                &req.base_profile,
                req.run_stage1,
                Some(cancel.as_ref()),
            ) else {
                release_unused_memory();
                return;
            };

            let params_changed = !outcome.changed_fields.is_empty();
            let metadata_changed = outcome.profile.calibration != req.base_profile.calibration;

            let mut detail_parts = Vec::new();
            if outcome.stage1_ran
                && let (Some(b), Some(a)) = (outcome.loo_rmse_before, outcome.loo_rmse_after)
            {
                detail_parts.push(format!(
                    "{} LOO {b:.3}->{a:.3}",
                    format_with_commas(outcome.loo_scenarios as i64)
                ));
            }
            if outcome.stage2_ran {
                let rho_txt = outcome
                    .cv_spearman_rho
                    .map(|r| format!(", ρ {r:+.2}"))
                    .unwrap_or_default();
                let guard_txt = if outcome.cv_guarded_capture {
                    " [CV-held]"
                } else {
                    ""
                };
                detail_parts.push(format!(
                    "{} runs (unpl {:.0}%, +{:.2} dL, sc {:.2}, ovh {:.0}s{rho_txt}{guard_txt})",
                    outcome.replay_runs,
                    outcome.profile.unplayed_capture_rate * 100.0,
                    outcome.profile.capture_logit_center,
                    outcome.profile.capture_scale,
                    outcome.profile.duration_overhead_secs,
                ));
            }

            let summary = if !outcome.stage1_ran && !outcome.stage2_ran {
                "Auto-tune needs >= 20 played scenarios or >= 10 logged runs.".to_string()
            } else if params_changed {
                format!("Auto-tuned · {}", detail_parts.join(" · "))
            } else {
                format!(
                    "Auto-tune confirmed parameters optimal ({})",
                    detail_parts.join(" · ")
                )
            };

            notifier.send(WorkerEvent::PotentialAutoTuned {
                profile: outcome.profile,
                summary,
                is_manual: req.is_manual,
                params_changed,
                metadata_changed,
                changed_fields: outcome.changed_fields,
            });
            release_unused_memory();
        });
}

/// Save credentials/settings or forget password off the GUI thread so OS keychain prompts never block UI.
#[allow(clippy::too_many_arguments)]
pub fn spawn_save_credentials_and_settings(
    new_config: AppConfig,
    config_path: PathBuf,
    new_password: String,
    changed_account: bool,
    generation: u64,
    legacy_migration_pending: bool,
    start_fetch_after: bool,
    notifier: UiNotifier,
) {
    std::thread::Builder::new()
        .name("kovaaks-creds".to_string())
        .spawn(move || {
            let store = NativeCredentialStore;
            let username = new_config.username.trim().to_string();
            let mut password = String::new();
            let mut storage = CredentialStorage::Empty;
            let mut message = CredentialStorage::Empty.default_message().to_string();
            let mut warning = false;
            let mut pending = legacy_migration_pending;

            if !new_password.is_empty() {
                password = new_password.clone();
                match store.set_password(&username, &new_password) {
                    Ok(()) => {
                        pending = false;
                        storage = CredentialStorage::Saved;
                        message = CredentialStorage::Saved.default_message().to_string();
                    }
                    Err(_) => {
                        storage = CredentialStorage::Session;
                        message = if pending {
                            "Secure storage is unavailable or locked. Your password will be used for this session only. The old settings file is unchanged until you save or forget the password.".to_string()
                        } else {
                            "Secure storage is unavailable or locked. Your password will be used for this session only.".to_string()
                        };
                    }
                }
            } else if changed_account {
                if !username.is_empty() {
                    match store.get_password(&username) {
                        Ok(Some(pw)) if !pw.is_empty() => {
                            password = pw;
                            storage = CredentialStorage::Saved;
                            message = CredentialStorage::Saved.default_message().to_string();
                        }
                        Ok(_) => {}
                        Err(_) => {
                            storage = CredentialStorage::Unavailable;
                            message = "Secure storage is unavailable or locked. Enter your password to continue.".to_string();
                        }
                    }
                }
            } else if !username.is_empty() {
                // Keep existing stored credential status.
                match store.get_password(&username) {
                    Ok(Some(pw)) if !pw.is_empty() => {
                        password = pw;
                        storage = CredentialStorage::Saved;
                        message = CredentialStorage::Saved.default_message().to_string();
                    }
                    Ok(_) => {}
                    Err(_) => {
                        storage = CredentialStorage::Unavailable;
                        message = "Secure storage is unavailable or locked. Enter your password to continue.".to_string();
                    }
                }
            }

            if !pending && save_config(&config_path, &new_config).is_err() {
                warning = true;
                notifier.send(WorkerEvent::CredentialsActionResult {
                    ok: false,
                    generation,
                    username,
                    password,
                    storage,
                    message: "Could not save settings. Check file permissions and try again."
                        .to_string(),
                    warning,
                    legacy_migration_pending: pending,
                    start_fetch_after: false,
                    close_modal: false,
                    reload_data: false,
                });
                return;
            }

            notifier.send(WorkerEvent::CredentialsActionResult {
                ok: true,
                generation,
                username,
                password,
                storage,
                message,
                warning,
                legacy_migration_pending: pending,
                start_fetch_after,
                close_modal: true,
                reload_data: !start_fetch_after,
            });
        })
        .ok();
}

pub fn spawn_forget_credentials(
    config: AppConfig,
    config_path: PathBuf,
    username: String,
    generation: u64,
    notifier: UiNotifier,
) {
    std::thread::Builder::new()
        .name("kovaaks-forget-creds".to_string())
        .spawn(move || {
            let store = NativeCredentialStore;
            let deletion_failed = !username.is_empty() && store.delete_password(&username).is_err();
            if save_config(&config_path, &config).is_err() {
                notifier.send(WorkerEvent::CredentialsActionResult {
                    ok: false,
                    generation,
                    username,
                    password: String::new(),
                    storage: CredentialStorage::Empty,
                    message: "Session cleared, but stored credentials may remain. Check file permissions and secure storage, then try forgetting again.".to_string(),
                    warning: true,
                    legacy_migration_pending: false,
                    start_fetch_after: false,
                    close_modal: false,
                    reload_data: false,
                });
                return;
            }
            if deletion_failed {
                notifier.send(WorkerEvent::CredentialsActionResult {
                    ok: false,
                    generation,
                    username,
                    password: String::new(),
                    storage: CredentialStorage::Unavailable,
                    message: "Session cleared, but a saved password may remain in secure storage. Unlock it and try forgetting again.".to_string(),
                    warning: false,
                    legacy_migration_pending: false,
                    start_fetch_after: false,
                    close_modal: false,
                    reload_data: false,
                });
                return;
            }
            notifier.send(WorkerEvent::CredentialsActionResult {
                ok: true,
                generation,
                username,
                password: String::new(),
                storage: CredentialStorage::Empty,
                message: "Password forgotten.".to_string(),
                warning: false,
                legacy_migration_pending: false,
                start_fetch_after: false,
                close_modal: false,
                reload_data: false,
            });
        })
        .ok();
}

/// Controls how aggressively cached score-check timestamps can skip unchanged scenarios.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchMode {
    /// Automatic fetch on app launch: skips unchanged played (<24h) and unchanged empty (<48h)
    /// scenarios while still immediately fetching local runs, PBs, and scenarios with new entries.
    Startup,
    /// Periodic background auto-refresh: honors `auto_refresh_github_only` and same TTLs as Startup.
    AutoRefresh,
    /// Explicit Refresh click: always refreshes local runs, PBs, active scenarios with entry
    /// growth, and unchecked scenarios; skips unchanged played (<24h) and unchanged empty (<48h).
    ManualRefresh,
    /// Explicit Force Full Refresh: ignores all score-check caches and sweeps every scenario.
    ForceFull,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchTarget {
    pub lid: String,
    pub entries: i64,
    pub tier: u8,
}

/// Played/friend scenarios whose `entries` count, local CSVs, and `total-play` score did not
/// change are re-swept every 24h (or immediately whenever `entries` grows or Force Full Refresh).
pub const PLAYED_UNCHANGED_TTL_SECS: i64 = 24 * 60 * 60;

/// Empty scenarios whose unique-player `entries` count did not increase since the last check
/// cannot gain a first-time score from any existing friend; re-sweep them every 48h to catch
/// newly added friends or rare 1-for-1 ban/join swaps.
pub const EMPTY_UNCHANGED_TTL_SECS: i64 = 48 * 60 * 60;

/// Human-readable status label for a priority tier in `plan_score_fetch_queue`.
pub fn fetch_tier_label(tier: u8) -> &'static str {
    match tier {
        0 => "Fetching played/updated",
        1 => "Refreshing active played",
        2 => "Checking active scenarios",
        3 => "Sweeping unchecked",
        4 => "Refreshing stale played",
        _ => "Sweeping stale unplayed",
    }
}

fn now_unix_secs_i64() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn local_dt_to_unix(dt: chrono::NaiveDateTime) -> Option<i64> {
    Local
        .from_local_datetime(&dt)
        .earliest()
        .map(|ldt| ldt.timestamp())
}

fn parse_comparable_score(s: &str) -> Option<f64> {
    let clean = s.trim().replace(',', "");
    let clean = clean.trim_end_matches('%');
    clean.parse::<f64>().ok().filter(|v| v.is_finite())
}

/// Compare two display score strings tolerating formatting differences like `"100"` vs `"100.0"`.
pub fn scores_equivalent(a: &str, b: &str) -> bool {
    let ta = a.trim();
    let tb = b.trim();
    if ta == tb {
        return true;
    }
    match (parse_comparable_score(ta), parse_comparable_score(tb)) {
        (Some(fa), Some(fb)) => (fa - fb).abs() <= 1e-4,
        _ => false,
    }
}

/// Build a prioritized, resumable score-fetch queue without sacrificing `/leaderboard/scores/friends`
/// accuracy. When the friends list is private (`friends_available == false`), skip unplayed
/// scenarios since the global self-lookup fallback cannot discover friend scores.
/// Returns `(targets_in_priority_order, cached_skipped_count)`.
pub fn plan_score_fetch_queue(
    scenarios: &[ScenarioRecord],
    cached_scores: &HashMap<String, ScoreRecord>,
    score_checks: &HashMap<String, ScoreCheck>,
    local_stats: &HashMap<String, LocalScenarioStats>,
    discovered_played: &HashMap<String, String>,
    friends_available: bool,
    mode: FetchMode,
    now_unix: i64,
) -> (Vec<FetchTarget>, usize) {
    let mut queued: Vec<(u8, i64, Reverse<i64>, String, i64)> = Vec::new();
    let mut cached_skipped = 0usize;

    for sc in scenarios {
        let cached_score = cached_scores.get(&sc.lid);
        let check = score_checks.get(&sc.lid);
        let local = local_stats.get(&sc.name);
        let discovered_score = discovered_played.get(&sc.lid);

        let has_cached_scores =
            cached_score.is_some_and(|s| s.user.is_some() || !s.friends.is_empty());
        let has_any_scores = has_cached_scores || check.is_some_and(|c| c.has_scores);
        let user_played = discovered_score.is_some()
            || local.is_some_and(|l| l.count > 0)
            || cached_score.is_some_and(|s| s.user.is_some());
        if !friends_available && !user_played {
            continue;
        }

        let local_newer = local.is_some_and(|l| {
            l.count > 0
                && match check {
                    None => true,
                    Some(c) => local_dt_to_unix(l.last_played).is_some_and(|ts| ts > c.checked_at),
                }
        });

        let discovered_urgent = match discovered_score {
            Some(disc) => match cached_score.and_then(|s| s.user.as_ref()) {
                None => true,
                Some(u) => !scores_equivalent(&u.score, disc),
            },
            None => false,
        };

        let entries_grew = check.is_some_and(|c| sc.entries > c.checked_entries);
        let age_secs = check.map(|c| now_unix.saturating_sub(c.checked_at));

        // Tier 0: Urgent — locally played since last check or total-play discovered a missing/changed PB.
        if local_newer || discovered_urgent {
            queued.push((0, 0, Reverse(sc.entries), sc.lid.clone(), sc.entries));
            continue;
        }

        // Tier 1: Played/friend scenario with population growth or no check timestamp yet.
        if has_any_scores && (entries_grew || check.is_none()) {
            let order_key = if let Some(c) = check {
                -(sc.entries - c.checked_entries)
            } else {
                0
            };
            queued.push((1, order_key, Reverse(sc.entries), sc.lid.clone(), sc.entries));
            continue;
        }

        // Tier 2: Previously empty scenario whose unique-player entry count increased since last check.
        if entries_grew {
            let delta = sc.entries - check.map(|c| c.checked_entries).unwrap_or(0);
            queued.push((2, -delta, Reverse(sc.entries), sc.lid.clone(), sc.entries));
            continue;
        }

        // Tier 3: Never checked before.
        if check.is_none() {
            queued.push((3, 0, Reverse(sc.entries), sc.lid.clone(), sc.entries));
            continue;
        }

        // Tier 4: Played/friend scenario whose score & entries count did not change since last check.
        let c = check.unwrap();
        if has_any_scores {
            if mode != FetchMode::ForceFull
                && age_secs.is_some_and(|age| age < PLAYED_UNCHANGED_TTL_SECS)
            {
                cached_skipped += 1;
                continue;
            }
            queued.push((4, c.checked_at, Reverse(sc.entries), sc.lid.clone(), sc.entries));
            continue;
        }

        // Tier 5: Previously empty and entries did not increase.
        if mode != FetchMode::ForceFull
            && age_secs.is_some_and(|age| age < EMPTY_UNCHANGED_TTL_SECS)
        {
            cached_skipped += 1;
            continue;
        }
        queued.push((5, c.checked_at, Reverse(sc.entries), sc.lid.clone(), sc.entries));
    }

    queued.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.3.cmp(&b.3))
    });

    let targets = queued
        .into_iter()
        .map(|(tier, _, _, lid, entries)| FetchTarget { lid, entries, tier })
        .collect();
    (targets, cached_skipped)
}

/// Filter startup-pending CSV filenames so permanently scoreless/aborted old CSVs do not
/// trigger redundant startup auto-syncs and duplicate logins on every app launch.
pub fn filter_startup_pending_stats_files(
    stats_dir: &Path,
    candidates: &[String],
    now: SystemTime,
) -> Vec<String> {
    let mut kept = Vec::new();
    for fname in candidates {
        let fpath = stats_dir.join(fname);
        if read_score_from_csv(&fpath).is_some() {
            kept.push(fname.clone());
            continue;
        }
        // Only retry scoreless files if they were modified in the last 60s (in-progress write).
        let recently_modified = std::fs::metadata(&fpath)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|mtime| now.duration_since(mtime).ok())
            .is_some_and(|age| age <= Duration::from_secs(60));
        if recently_modified {
            kept.push(fname.clone());
        }
    }
    kept
}

/// Acquire a valid JWT from `SharedAuth`, serializing logins across concurrent workers so
/// startup fetch and local-score auto-sync never log in twice simultaneously.
fn acquire_jwt_token(
    client: &reqwest::blocking::Client,
    auth: &Arc<Mutex<SharedAuth>>,
    stale_token: Option<&str>,
    cancel: &AtomicBool,
) -> Result<Option<String>, ApiError> {
    let login_lock = {
        let guard = auth.lock().unwrap_or_else(|e| e.into_inner());
        if stale_token.is_none()
            && let Some(ref tok) = guard.jwt_token
            && !tok.is_empty()
        {
            return Ok(Some(tok.clone()));
        }
        Arc::clone(&guard.login_lock)
    };

    let _login_guard = login_lock.lock().unwrap_or_else(|e| e.into_inner());

    let (username, password) = {
        let guard = auth.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref tok) = guard.jwt_token
            && !tok.is_empty()
            && stale_token.is_none_or(|stale| stale != tok.as_str())
        {
            return Ok(Some(tok.clone()));
        }
        (guard.username.trim().to_string(), guard.password.clone())
    };

    if username.is_empty() || password.is_empty() {
        return Ok(None);
    }

    let tok = kovaaks_login(client, &username, &password, cancel)?;
    {
        let mut guard = auth.lock().unwrap_or_else(|e| e.into_inner());
        if guard.username.trim() == username {
            guard.jwt_token = Some(tok.clone());
        }
    }
    Ok(Some(tok))
}

/// Parse an HTTP `Last-Modified` header (RFC 2822, e.g. `"Sun, 06 Dec 2026 19:32:31 GMT"`)
/// into a naive UTC timestamp.
pub fn parse_http_last_modified(raw: &str) -> Option<chrono::NaiveDateTime> {
    chrono::DateTime::parse_from_rfc2822(raw.trim())
        .ok()
        .map(|dt| dt.naive_utc())
}

/// Decide whether local `record_history_points` should run after dataset sync, and at which
/// timestamp: `Some(None)` records at current UTC time (live API fallback), `Some(Some(dt))`
/// records at `scenarios.json.gz`'s `Last-Modified` (if history did not update), and `None`
/// skips local recording to avoid stamping fresh timestamps onto unchanged/stale counts (`304`)
/// or duplicating already-merged GitHub history.
pub fn decide_local_history_record_time(
    scenarios_updated: bool,
    history_updated: bool,
    used_api_fallback: bool,
    scenarios_last_modified: Option<&str>,
) -> Option<Option<chrono::NaiveDateTime>> {
    if used_api_fallback {
        Some(None)
    } else if scenarios_updated && !history_updated {
        Some(scenarios_last_modified.and_then(parse_http_last_modified))
    } else {
        None
    }
}

/// Full background refresh worker: GitHub scenarios + history (or API fallback), optional
/// `auto_refresh_github_only` skip, coordinated login, fast `total-play` discovery pass,
/// prioritized resumable score fetching, and dedicated persistent-connection SQLite writer.
#[allow(clippy::too_many_arguments)]
pub fn spawn_fetch_all(
    db: CacheDb,
    config: AppConfig,
    auth: Arc<Mutex<SharedAuth>>,
    mode: FetchMode,
    cancel: Arc<AtomicBool>,
    notifier: UiNotifier,
) {
    std::thread::Builder::new()
        .name("kovaaks-fetch-all".to_string())
        .spawn(move || {
            let mut updated_etags = config.last_etags.clone();
            let mut jwt_token: Option<String> = None;
            let mut session_expired = false;
            let mut skipped_unchanged_auto = false;
            let stats_dir = expand_user_path(&config.effective_stats_dir());

            let emit_reload = || {
                let local_stats = refresh_local_stats_in_db(&db, &stats_dir);
                let (scenarios, scores) = db
                    .load_filtered_scenarios_and_scores(config.min_entries)
                    .unwrap_or_default();
                let zombies = db.load_zombies().unwrap_or_default();
                let user_played_lids = load_user_played_lid_set(&db);
                let global_points = db.compute_global_points().unwrap_or(0);
                notifier.send(WorkerEvent::DataReloaded {
                    scenarios,
                    scores,
                    local_stats,
                    zombies,
                    user_played_lids,
                    global_points,
                });
            };

            let run = (|| -> Result<String, ApiError> {
                if is_cancelled(&cancel) {
                    return Err(ApiError::Cancelled);
                }
                notifier.progress(0.0, 1.0, false);
                notifier.status("Fetching all scenarios...");
                log_memory("fetch started");

                let client = shared_http_client()?;
                if let Ok(Some(saved_rpm)) = db.get_meta("pacer_rpm")
                    && let Ok(rpm) = saved_rpm.parse::<f64>()
                {
                    shared_pacer().seed_window_cap(rpm);
                }
                let etag_sc = db.get_meta("etag:scenarios.json.gz").ok().flatten();
                let lm_sc = db.get_meta("lm:scenarios.json.gz").ok().flatten();

                // 1. Stream scenarios.json.gz directly into SQLite (releases immediately).
                notifier.progress(0.01, 1.0, false);
                let mut have_scenarios = false;
                let mut scenarios_updated = false;
                let mut scenarios_last_modified: Option<String> = None;
                match download_scenarios_to_db(
                    client,
                    &db,
                    etag_sc.as_deref(),
                    lm_sc.as_deref(),
                    &cancel,
                ) {
                    Ok(DatasetDownload::Unchanged) => {
                        have_scenarios = db.scenario_count().unwrap_or(0) > 0;
                    }
                    Ok(DatasetDownload::Updated {
                        etag,
                        last_modified,
                        count,
                    }) => {
                        have_scenarios = count > 0;
                        scenarios_updated = true;
                        scenarios_last_modified = last_modified.clone();
                        if let Some(ref e) = etag {
                            let _ = db.set_meta("etag:scenarios.json.gz", e);
                            updated_etags.insert("scenarios.json.gz".to_string(), e.clone());
                        }
                        if let Some(ref lm) = last_modified {
                            let _ = db.set_meta("lm:scenarios.json.gz", lm);
                            if etag.is_none() {
                                updated_etags
                                    .insert("scenarios.json.gz".to_string(), lm.clone());
                            }
                        }
                        log::info!("Updated {count} scenarios from GitHub");
                    }
                    Err(ApiError::Cancelled) => return Err(ApiError::Cancelled),
                    Err(err) => {
                        log::warn!("Failed to fetch scenarios.json.gz from GitHub: {err}");
                    }
                }

                if is_cancelled(&cancel) {
                    return Err(ApiError::Cancelled);
                }

                // 2. Stream scenarios_history.json.gz directly into SQLite & merge.
                notifier.progress(0.05, 1.0, false);
                let etag_h = db.get_meta("etag:scenarios_history.json.gz").ok().flatten();
                let lm_h = db.get_meta("lm:scenarios_history.json.gz").ok().flatten();
                let mut history_updated = false;
                match download_and_merge_history_to_db(
                    client,
                    &db,
                    etag_h.as_deref(),
                    lm_h.as_deref(),
                    &cancel,
                ) {
                    Ok(DatasetDownload::Unchanged) => {}
                    Ok(DatasetDownload::Updated {
                        etag,
                        last_modified,
                        count,
                    }) => {
                        history_updated = true;
                        if let Some(ref e) = etag {
                            let _ = db.set_meta("etag:scenarios_history.json.gz", e);
                            updated_etags
                                .insert("scenarios_history.json.gz".to_string(), e.clone());
                        }
                        if let Some(ref lm) = last_modified {
                            let _ = db.set_meta("lm:scenarios_history.json.gz", lm);
                            if etag.is_none() {
                                updated_etags
                                    .insert("scenarios_history.json.gz".to_string(), lm.clone());
                            }
                        }
                        log::info!("Merged {count} history points from GitHub");
                    }
                    Err(ApiError::Cancelled) => return Err(ApiError::Cancelled),
                    Err(err) => {
                        log::warn!("Failed to fetch scenarios_history.json.gz from GitHub: {err}");
                    }
                }

                release_unused_memory();
                log_memory("fetch history merged");
                notifier.progress(0.10, 1.0, false);

                // Honor "Wait for scenario data update" on periodic auto-refresh when both
                // GitHub datasets returned 304 Not Modified.
                if mode == FetchMode::AutoRefresh
                    && config.auto_refresh_github_only
                    && !scenarios_updated
                    && !history_updated
                    && have_scenarios
                {
                    skipped_unchanged_auto = true;
                    log::info!("Auto-refresh skipped: GitHub scenario datasets up to date (304).");
                    return Ok("Ready (Scenario data up to date)".to_string());
                }

                // 3. API fallback if GitHub scenarios failed and cache is empty.
                let mut used_api_fallback = false;
                if !have_scenarios {
                    if is_cancelled(&cancel) {
                        return Err(ApiError::Cancelled);
                    }
                    notifier.status("Fetching scenarios (API fallback)...");
                    let fallback = fetch_all_scenarios_fallback(
                        client,
                        config.min_entries,
                        &cancel,
                        |done, total, msg| {
                            notifier.status(msg);
                            let frac = if total > 0 {
                                (done as f32 / total as f32).min(1.0)
                            } else {
                                0.0
                            };
                            notifier.progress(0.01 + 0.09 * frac, 1.0, false);
                        },
                    )?;
                    if fallback.is_empty() {
                        return Err(ApiError::Transport(
                            "No scenarios available; keeping the previous cache".to_string(),
                        ));
                    }
                    db.replace_scenarios(&fallback)?;
                    used_api_fallback = true;
                }

                let (username, has_password) = {
                    let guard = auth.lock().unwrap_or_else(|e| e.into_inner());
                    (
                        guard.username.trim().to_string(),
                        !guard.password.is_empty(),
                    )
                };

                if !username.is_empty()
                    && let Ok(true) = db.reset_score_checks_if_account_changed(&username)
                {
                    log::info!("Account changed to '{username}'; cleared cached score checks.");
                }

                // 4. Record local hourly history points only when live API fallback ran or
                // scenarios.json.gz updated without a companion history update (using Last-Modified).
                // Never stamp wall-clock time onto stale 304 counts.
                let (filtered, cached_scores) =
                    db.load_filtered_scenarios_and_scores(config.min_entries)?;
                if let Some(record_ts) = decide_local_history_record_time(
                    scenarios_updated,
                    history_updated,
                    used_api_fallback,
                    scenarios_last_modified.as_deref(),
                ) {
                    let history_inputs: Vec<(String, i64)> =
                        filtered.iter().map(|s| (s.lid.clone(), s.entries)).collect();
                    let _ = db.record_history_points(&history_inputs, record_ts);
                }
                let total_matching = filtered.len();
                notifier.progress(0.18, 1.0, false);

                if is_cancelled(&cancel) {
                    return Err(ApiError::Cancelled);
                }

                // 5. Coordinated login to KovaaKs (reuses active token when available).
                if has_password && !username.is_empty() {
                    let already_logged_in = auth
                        .lock()
                        .ok()
                        .and_then(|g| g.jwt_token.as_ref().map(|t| !t.is_empty()))
                        .unwrap_or(false);
                    if !already_logged_in {
                        notifier.status("Logging in to KovaaKs...");
                    }
                    match acquire_jwt_token(client, &auth, None, &cancel) {
                        Ok(Some(tok)) => {
                            jwt_token = Some(tok);
                            notifier.progress(0.20, 1.0, false);
                        }
                        Ok(None) => {}
                        Err(ApiError::Cancelled) => return Err(ApiError::Cancelled),
                        Err(err) => {
                            log::warn!("Login failed, skipping score fetch: {err}");
                            notifier.status("Login failed - showing scenario list only.");
                            notifier.progress(0.20, 1.0, false);
                        }
                    }
                }

                if jwt_token.is_none() {
                    emit_reload();
                    return Ok(format!(
                        "Done (Scenario list updated) - {total_matching} scenarios."
                    ));
                }

                if total_matching == 0 {
                    emit_reload();
                    return Ok("Done - 0 scenarios matching filter.".to_string());
                }

                // 6. Lightweight `/user/scenario/total-play` discovery pass (for queue priority
                // and PB change detection ONLY — authoritative ranks always come from
                // `/leaderboard/scores/friends`).
                let (cached_total_play, all_discovered_played) =
                    db.load_user_played_lids().unwrap_or_default();
                let live_total = kovaaks_get_user_played_total(client, &username, &cancel)?;
                let need_discovery = match (live_total, cached_total_play) {
                    (Some(live), Some(prev)) => {
                        live != prev || (live > 0 && all_discovered_played.is_empty())
                    }
                    (Some(live), None) => live > 0,
                    (None, _) => false,
                };
                drop(all_discovered_played);
                if need_discovery {
                    notifier.status("Discovering played scenarios...");
                    if let Some((new_total, items)) =
                        kovaaks_discover_user_played(client, &username, &cancel, |done, total| {
                            notifier.status(format!(
                                "Discovering played scenarios... page {done}/{total}"
                            ));
                            if total > 0 {
                                notifier.progress(
                                    0.20 + 0.05 * (done as f32 / total as f32),
                                    1.0,
                                    false,
                                );
                            }
                        })?
                    {
                        let save_total = (new_total > 0).then_some(new_total);
                        let _ = db.replace_user_played_lids(save_total, &items);
                        log::info!(
                            "Discovered {} played scenarios via total-play (total={new_total})",
                            items.len()
                        );
                    }
                }
                let discovered_played = db.load_unverified_user_played_lids().unwrap_or_default();
                notifier.progress(0.25, 1.0, false);

                if is_cancelled(&cancel) {
                    return Err(ApiError::Cancelled);
                }

                // 6b. Private friends lists (HTTP 412) still allow global self-lookup, but
                // cannot discover friend scores in unplayed scenarios; skip the huge unplayed
                // sweep.
                let friends_available = if let Some(probe_lid) = filtered.first() {
                    let token = jwt_token.as_deref().unwrap_or_default();
                    match kovaaks_probe_friends_list_access(
                        client,
                        token,
                        &probe_lid.lid,
                        &cancel,
                    ) {
                        Ok(available) => available,
                        Err(ApiError::Cancelled) => return Err(ApiError::Cancelled),
                        Err(err) => {
                            log::warn!("Could not probe friends list access: {err}");
                            false
                        }
                    }
                } else {
                    true
                };
                if !friends_available {
                    log::info!(
                        "Friends leaderboard private; using global self-lookup for played scenarios"
                    );
                }

                // 7. Plan prioritized, resumable score-fetch queue.
                let local_stats = refresh_local_stats_in_db(&db, &stats_dir);
                let score_checks = db.load_score_checks().unwrap_or_default();
                let (targets, cached_count) = plan_score_fetch_queue(
                    &filtered,
                    &cached_scores,
                    &score_checks,
                    &local_stats,
                    &discovered_played,
                    friends_available,
                    mode,
                    now_unix_secs_i64(),
                );
                let total_to_fetch = targets.len();
                drop(filtered);
                drop(cached_scores);
                drop(score_checks);
                drop(local_stats);
                drop(discovered_played);

                if total_to_fetch == 0 {
                    return Ok(format!(
                        "Up to date ({cached_count} cached scenarios skipped)."
                    ));
                }

                // Precompute per-tier spans so the status bar clearly shows active phase progress
                // (e.g. missing played scores vs one-time unplayed sweep).
                let mut tier_counts = [0usize; 6];
                let mut tier_starts = [0usize; 6];
                for (i, t) in targets.iter().enumerate() {
                    let ti = (t.tier as usize).min(5);
                    if tier_counts[ti] == 0 {
                        tier_starts[ti] = i;
                    }
                    tier_counts[ti] += 1;
                }
                let active_tiers = tier_counts.iter().filter(|&&c| c > 0).count();
                log::info!(
                    "Score fetch plan: {total_to_fetch} to fetch ({cached_count} cached) | played/updated={}, active_played={}, active_empty={}, unchecked={}, stale_played={}, stale_empty={}",
                    tier_counts[0],
                    tier_counts[1],
                    tier_counts[2],
                    tier_counts[3],
                    tier_counts[4],
                    tier_counts[5],
                );
                notifier.status(format!(
                    "Fetching scores for {total_to_fetch} scenarios ({cached_count} cached)..."
                ));
                emit_reload();

                // 8. Parallel HTTP/2 score fetch + dedicated single-connection SQLite writer
                // emitting incremental UI score deltas (no worker stalls or stats-dir rescans).
                let active_token = RwLock::new(jwt_token.clone().unwrap_or_default());
                let cursor = AtomicUsize::new(0);
                let completed = AtomicUsize::new(0);
                let errors = AtomicUsize::new(0);
                let expired = AtomicBool::new(false);
                struct EtaTracker {
                    started: Instant,
                    window: Vec<(usize, Instant)>,
                }
                let eta_state = Mutex::new(EtaTracker {
                    started: Instant::now(),
                    window: Vec::new(),
                });

                let (db_tx, db_rx) = std::sync::mpsc::channel::<ScoreCheckBatchItem>();

                std::thread::scope(|scope| {
                    // Dedicated DB writer thread reusing a single SQLite WAL connection.
                    let db_ref = &db;
                    let notifier_ref = &notifier;
                    let cancel_ref = &cancel;
                    scope.spawn(move || {
                        let mut conn = match db_ref.connect() {
                            Ok(c) => Some(c),
                            Err(err) => {
                                log::warn!("Could not open score writer connection: {err}");
                                None
                            }
                        };
                        let mut db_buf: Vec<ScoreCheckBatchItem> = Vec::with_capacity(32);
                        let mut ui_buf: Vec<(String, Option<ScoreRecord>)> = Vec::with_capacity(64);
                        let mut last_db_flush = Instant::now();
                        let mut last_ui_flush = Instant::now();

                        let flush_db = |conn_opt: &mut Option<rusqlite::Connection>,
                                        buf: &mut Vec<ScoreCheckBatchItem>|
                         -> Option<i64> {
                            if buf.is_empty() {
                                return None;
                            }
                            if conn_opt.is_none() {
                                *conn_opt = db_ref.connect().ok();
                            }
                            let res = if let Some(c) = conn_opt.as_mut() {
                                CacheDb::upsert_scores_and_checks_on_conn(c, buf)
                            } else {
                                db_ref.upsert_scores_and_checks_batch(buf)
                            };
                            if let Err(err) = res {
                                log::warn!("Could not save score batch: {err}");
                                *conn_opt = None;
                            }
                            buf.clear();
                            conn_opt
                                .as_ref()
                                .and_then(|c| CacheDb::compute_global_points_on_conn(c).ok())
                        };

                        let mut latest_global_points: Option<i64> = None;

                        loop {
                            match db_rx.recv_timeout(Duration::from_millis(500)) {
                                Ok(item) => {
                                    let ui_rec = if item.2.is_some() || !item.3.is_empty() {
                                        Some(ScoreRecord {
                                            user: item.2.clone(),
                                            friends: item.3.clone(),
                                        })
                                    } else {
                                        None
                                    };
                                    ui_buf.push((item.0.clone(), ui_rec));
                                    db_buf.push(item);

                                    if db_buf.len() >= 25
                                        || last_db_flush.elapsed() >= Duration::from_secs(2)
                                    {
                                        if let Some(pts) = flush_db(&mut conn, &mut db_buf) {
                                            latest_global_points = Some(pts);
                                        }
                                        last_db_flush = Instant::now();
                                    }

                                    if !cancel_ref.load(Ordering::Relaxed)
                                        && (ui_buf.len() >= 50
                                            || last_ui_flush.elapsed() >= Duration::from_secs(3))
                                    {
                                        if !db_buf.is_empty() {
                                            if let Some(pts) = flush_db(&mut conn, &mut db_buf) {
                                                latest_global_points = Some(pts);
                                            }
                                            last_db_flush = Instant::now();
                                        }
                                        let global_points = latest_global_points.unwrap_or_else(
                                            || db_ref.compute_global_points().unwrap_or(0),
                                        );
                                        notifier_ref.send(WorkerEvent::ScoresBatchUpdated {
                                            updates: std::mem::take(&mut ui_buf),
                                            global_points,
                                        });
                                        last_ui_flush = Instant::now();
                                    }
                                }
                                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                                    if !db_buf.is_empty()
                                        && last_db_flush.elapsed() >= Duration::from_secs(2)
                                    {
                                        if let Some(pts) = flush_db(&mut conn, &mut db_buf) {
                                            latest_global_points = Some(pts);
                                        }
                                        last_db_flush = Instant::now();
                                    }
                                    if !ui_buf.is_empty()
                                        && !cancel_ref.load(Ordering::Relaxed)
                                        && last_ui_flush.elapsed() >= Duration::from_secs(3)
                                    {
                                        let global_points = latest_global_points.unwrap_or_else(
                                            || db_ref.compute_global_points().unwrap_or(0),
                                        );
                                        notifier_ref.send(WorkerEvent::ScoresBatchUpdated {
                                            updates: std::mem::take(&mut ui_buf),
                                            global_points,
                                        });
                                        last_ui_flush = Instant::now();
                                    }
                                }
                                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                                    let _ = flush_db(&mut conn, &mut db_buf);
                                    break;
                                }
                            }
                        }
                    });

                    for _ in 0..API_FETCH_WORKERS {
                        let tx = db_tx.clone();
                        let auth_ref = &auth;
                        let active_token_ref = &active_token;
                        let username_ref = &username;
                        let targets_ref = &targets;
                        let cursor_ref = &cursor;
                        let completed_ref = &completed;
                        let errors_ref = &errors;
                        let expired_ref = &expired;
                        let eta_ref = &eta_state;
                        let cancel_ref = &cancel;
                        let notifier_ref = &notifier;

                        scope.spawn(move || loop {
                            if is_cancelled(cancel_ref) || expired_ref.load(Ordering::Relaxed) {
                                break;
                            }
                            let idx = cursor_ref.fetch_add(1, Ordering::Relaxed);
                            if idx >= targets_ref.len() {
                                break;
                            }
                            let target = &targets_ref[idx];

                            // Attempt fetch, transparently re-logging in once on 401.
                            let mut fetch_result = None;
                            for auth_try in 0..2 {
                                let tok = active_token_ref
                                    .read()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .clone();
                                match kovaaks_get_friends_scores_parsed(
                                    client,
                                    &tok,
                                    username_ref,
                                    &target.lid,
                                    Duration::from_secs(30),
                                    2,
                                    cancel_ref,
                                    false,
                                    friends_available,
                                ) {
                                    Ok(parsed) => {
                                        fetch_result = Some(Ok(parsed));
                                        break;
                                    }
                                    Err(ApiError::HttpStatus { status: 401, .. })
                                        if auth_try == 0 =>
                                    {
                                        log::warn!(
                                            "Session expired mid-fetch (401); attempting automatic re-login..."
                                        );
                                        match acquire_jwt_token(
                                            client,
                                            auth_ref,
                                            Some(&tok),
                                            cancel_ref,
                                        ) {
                                            Ok(Some(new_tok)) => {
                                                let mut w = active_token_ref
                                                    .write()
                                                    .unwrap_or_else(|e| e.into_inner());
                                                *w = new_tok;
                                                continue;
                                            }
                                            Err(ApiError::Cancelled) => {
                                                fetch_result = Some(Err(ApiError::Cancelled));
                                                break;
                                            }
                                            _ => {
                                                expired_ref.store(true, Ordering::Relaxed);
                                                break;
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        fetch_result = Some(Err(err));
                                        break;
                                    }
                                }
                            }

                            match fetch_result {
                                Some(Ok((user, friends))) => {
                                    if is_cancelled(cancel_ref) {
                                        break;
                                    }
                                    let _ = tx.send((
                                        target.lid.clone(),
                                        target.entries,
                                        user,
                                        friends,
                                        now_unix_secs_i64(),
                                    ));

                                    let done = completed_ref.fetch_add(1, Ordering::Relaxed) + 1;
                                    if (done.is_multiple_of(20) || done == total_to_fetch)
                                        && !is_cancelled(cancel_ref)
                                    {
                                        let errs = errors_ref.load(Ordering::Relaxed);
                                        let eta_str = {
                                            let mut st = eta_ref
                                                .lock()
                                                .unwrap_or_else(|e| e.into_inner());
                                            let now = Instant::now();
                                            st.window.push((done, now));
                                            if st.window.len() > 10 {
                                                st.window.remove(0);
                                            }
                                            let rate = if st.window.len() >= 2 {
                                                let dt = now
                                                    .duration_since(st.window[0].1)
                                                    .as_secs_f64();
                                                if dt > 0.0 {
                                                    (done - st.window[0].0) as f64 / dt
                                                } else {
                                                    0.0
                                                }
                                            } else {
                                                let dt =
                                                    now.duration_since(st.started).as_secs_f64();
                                                if dt > 0.0 { done as f64 / dt } else { 0.0 }
                                            };
                                            let rem = if rate > 0.0 {
                                                ((total_to_fetch.saturating_sub(done)) as f64
                                                    / rate)
                                                    as u64
                                            } else {
                                                0
                                            };
                                            let (m, s) = (rem / 60, rem % 60);
                                            if m > 0 {
                                                format!("{m}m{s:02}s")
                                            } else {
                                                format!("{s}s")
                                            }
                                        };
                                        let ti = (target.tier as usize).min(5);
                                        let label = fetch_tier_label(target.tier);
                                        let status_msg = if active_tiers > 1 && tier_counts[ti] > 0 {
                                            let t_done = done
                                                .saturating_sub(tier_starts[ti])
                                                .min(tier_counts[ti]);
                                            format!(
                                                "{label} {t_done}/{} | Total {done}/{total_to_fetch} ({cached_count} cached, {errs} errors) - ETA {eta_str}",
                                                tier_counts[ti]
                                            )
                                        } else {
                                            format!(
                                                "{label}... {done}/{total_to_fetch} ({cached_count} cached, {errs} errors) - ETA {eta_str}"
                                            )
                                        };
                                        notifier_ref.status(status_msg);
                                        notifier_ref.progress(
                                            (0.25
                                                + 0.75 * (done as f32 / total_to_fetch as f32))
                                                .min(1.0),
                                            1.0,
                                            false,
                                        );
                                    }
                                }
                                Some(Err(ApiError::Cancelled)) => break,
                                Some(Err(ApiError::HttpStatus { status: 401, .. })) => {
                                    expired_ref.store(true, Ordering::Relaxed);
                                    break;
                                }
                                Some(Err(err)) => {
                                    let n = errors_ref.fetch_add(1, Ordering::Relaxed);
                                    log::debug!("Score fetch failed for lid={}: {err}", target.lid);
                                    if n == 0 {
                                        log::warn!(
                                            "Score fetch errors starting with lid={}: {err}",
                                            target.lid
                                        );
                                    }
                                }
                                None => break,
                            }
                        });
                    }
                    // Close writer channel once all worker senders drop at scope end.
                    drop(db_tx);
                });

                // Persist learned rolling-window rate cap across restarts.
                if let Some(rpm) = shared_pacer().current_window_cap() {
                    let _ = db.set_meta("pacer_rpm", &format!("{rpm:.1}"));
                }

                // Keep final active token (may have been refreshed after a mid-fetch 401).
                let final_tok = active_token
                    .into_inner()
                    .unwrap_or_default();
                if !final_tok.is_empty() {
                    jwt_token = Some(final_tok);
                }

                if is_cancelled(&cancel) {
                    return Err(ApiError::Cancelled);
                }
                if expired.load(Ordering::Relaxed) {
                    session_expired = true;
                    jwt_token = None;
                    if let Ok(mut guard) = auth.lock() {
                        guard.jwt_token = None;
                    }
                    return Ok("Session expired - progress saved. Try again.".to_string());
                }

                Ok(format!(
                    "Fetch complete ({cached_count} cached, {} errors).",
                    errors.load(Ordering::Relaxed)
                ))
            })();

            release_unused_memory();
            log_memory("fetch finished");
            if !skipped_unchanged_auto {
                emit_reload();
            }

            match run {
                Ok(msg) => {
                    notifier.progress(1.0, 1.0, false);
                    notifier.send(WorkerEvent::FetchFinished {
                        cancelled: false,
                        session_expired,
                        jwt_token,
                        status_msg: msg,
                        updated_etags,
                    });
                }
                Err(ApiError::Cancelled) => {
                    notifier.progress(0.0, 1.0, false);
                    notifier.send(WorkerEvent::FetchFinished {
                        cancelled: true,
                        session_expired: false,
                        jwt_token,
                        status_msg: "Fetch cancelled.".to_string(),
                        updated_etags,
                    });
                }
                Err(err) => {
                    log::error!("Error in fetch thread: {err}");
                    notifier.progress(0.0, 1.0, false);
                    notifier.send(WorkerEvent::FetchFinished {
                        cancelled: false,
                        session_expired: false,
                        jwt_token,
                        status_msg: format!("Error: {err}"),
                        updated_etags,
                    });
                }
            }
        })
        .ok();
}

/// Look up next leaderboard position points with 1-hour SQLite cache & stale-while-revalidate.
#[allow(clippy::too_many_arguments)]
pub fn spawn_next_rank_lookup(
    db: CacheDb,
    username: String,
    current_points: i64,
    generation: u64,
    cancel: Arc<AtomicBool>,
    notifier: UiNotifier,
) {
    std::thread::Builder::new()
        .name("kovaaks-next-rank".to_string())
        .spawn(move || {
            if current_points <= 0 {
                notifier.send(WorkerEvent::NextRankUpdated {
                    generation,
                    username,
                    display: "N/A".to_string(),
                    target_points: None,
                });
                return;
            }
            let username = username.trim().to_string();
            if username.is_empty() {
                notifier.send(WorkerEvent::NextRankUpdated {
                    generation,
                    username,
                    display: "N/A (No Username)".to_string(),
                    target_points: None,
                });
                return;
            }

            let format_display = |next_pts: f64, official: Option<f64>| {
                let base = official.unwrap_or(current_points as f64);
                let diff = (next_pts - base) as i64;
                if diff > 0 {
                    format!("+{}", format_with_commas(diff))
                } else {
                    "Rank 1!".to_string()
                }
            };

            let now_unix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);

            if let Ok(Some(cached)) = db.load_next_rank()
                && cached.username == username
            {
                let disp = format_display(cached.points, cached.user_official_points);
                notifier.send(WorkerEvent::NextRankUpdated {
                    generation,
                    username: username.clone(),
                    display: disp,
                    target_points: Some(cached.points),
                });
                if now_unix - cached.timestamp <= 3600.0 {
                    return;
                }
            }

            let Ok(client) = shared_http_client() else {
                return;
            };
            match get_next_leaderboard_position_points(
                client,
                &username,
                current_points as f64,
                &cancel,
            ) {
                Ok(res) => {
                    if is_cancelled(&cancel) {
                        return;
                    }
                    let cached = CachedNextRank {
                        username: username.clone(),
                        points: res.next_points,
                        user_official_points: res.user_official_points,
                        timestamp: now_unix,
                    };
                    let _ = db.save_next_rank(&cached);
                    let display = format_display(res.next_points, res.user_official_points);
                    notifier.send(WorkerEvent::NextRankUpdated {
                        generation,
                        username,
                        display,
                        target_points: Some(res.next_points),
                    });
                }
                Err(ApiError::Cancelled) => {}
                Err(err) => {
                    log::warn!("Error fetching next rank points: {err}");
                    notifier.send(WorkerEvent::NextRankUpdated {
                        generation,
                        username,
                        display: "Error".to_string(),
                        target_points: None,
                    });
                }
            }
        })
        .ok();
}

/// Optimistically verify whether a launched scenario is a zombie (or failed to download in 60s).
pub fn spawn_zombie_check(
    db: CacheDb,
    scenario_name: String,
    stats_dir: PathBuf,
    cached_zombies: HashSet<String>,
    shutdown: Arc<AtomicBool>,
    notifier: UiNotifier,
) {
    std::thread::Builder::new()
        .name("kovaaks-zombie-check".to_string())
        .spawn(move || {
            let Ok(client) = shared_http_client() else {
                return;
            };
            let norm = normalize_scenario_name(&scenario_name);
            let mut zombie = is_scenario_zombie(client, &scenario_name, &stats_dir, &cached_zombies);
            let mut download_failed = false;

            if zombie && is_scenario_downloaded(&scenario_name, &stats_dir) {
                log::info!(
                    "Scenario '{scenario_name}' was flagged as zombie, but was found locally. Clearing zombie flag."
                );
                zombie = false;
            }

            if !zombie && !is_scenario_downloaded(&scenario_name, &stats_dir) {
                let mut downloaded = false;
                for _ in 0..60 {
                    if shutdown.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(Duration::from_secs(1));
                    if is_scenario_downloaded(&scenario_name, &stats_dir) {
                        downloaded = true;
                        break;
                    }
                }
                if !downloaded {
                    log::warn!(
                        "Scenario '{scenario_name}' failed to download locally within 60s. Skipping."
                    );
                    download_failed = true;
                }
            }

            if zombie || download_failed {
                let _ = db.add_zombie(&norm);
                let reason = if zombie {
                    "deleted from Steam Workshop"
                } else {
                    "download failed or timed out"
                };
                notifier.status(format!("Error: '{scenario_name}' has {reason}."));
                notifier.send(WorkerEvent::ZombieDetected {
                    scenario_name,
                    norm_name: norm,
                });
            }
        })
        .ok();
}

/// Shared credential snapshot read by the background fetch and local-score auto-sync workers.
#[derive(Clone)]
pub struct SharedAuth {
    pub username: String,
    pub password: String,
    pub jwt_token: Option<String>,
    pub min_entries: u32,
    pub autoplay_rotation_deadline_secs: u32,
    pub login_lock: Arc<Mutex<()>>,
}

impl Default for SharedAuth {
    fn default() -> Self {
        Self {
            username: String::new(),
            password: String::new(),
            jwt_token: None,
            min_entries: crate::constants::MIN_ENTRIES,
            autoplay_rotation_deadline_secs: 5,
            login_lock: Arc::new(Mutex::new(())),
        }
    }
}

#[derive(Default)]
struct ActiveLidSync {
    latest_seq: u64,
    pb_poll: Option<(u64, Arc<AtomicBool>, f64)>,
}

/// Coordinates concurrent `kovaaks-local-sync` threads per `lid` so newer runs prevent stale
/// rotations from earlier runs and newer PBs cleanly supersede older in-flight PB polls.
#[derive(Default)]
struct RunSyncCoordinator {
    next_seq: AtomicU64,
    by_lid: Mutex<HashMap<String, ActiveLidSync>>,
}

impl RunSyncCoordinator {
    fn register_run(
        &self,
        lid: &str,
        needs_api_sync: bool,
        expected_score: f64,
    ) -> (u64, Arc<AtomicBool>) {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let cancel = Arc::new(AtomicBool::new(false));
        let mut map = self.by_lid.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(lid.to_string()).or_default();
        entry.latest_seq = seq;
        if needs_api_sync {
            // Supersede an older in-flight PB poll when this run expects an equal or higher score;
            // keep an older higher-PB poll alive (non-rotating) if this run had a lower score.
            if let Some((_, ref old_cancel, old_expected)) = entry.pb_poll
                && expected_score >= old_expected - 0.001
            {
                old_cancel.store(true, Ordering::Relaxed);
                entry.pb_poll = Some((seq, Arc::clone(&cancel), expected_score));
            } else if entry.pb_poll.is_none() {
                entry.pb_poll = Some((seq, Arc::clone(&cancel), expected_score));
            }
        }
        (seq, cancel)
    }

    fn is_latest(&self, lid: &str, seq: u64) -> bool {
        self.by_lid
            .lock()
            .ok()
            .and_then(|map| map.get(lid).map(|e| e.latest_seq == seq))
            .unwrap_or(false)
    }

    fn finish_pb_poll(&self, lid: &str, seq: u64) {
        if let Ok(mut map) = self.by_lid.lock()
            && let Some(entry) = map.get_mut(lid)
            && entry.pb_poll.as_ref().is_some_and(|(s, _, _)| *s == seq)
        {
            entry.pb_poll = None;
        }
    }
}

/// Start a native OS file watcher (`notify`: inotify / ReadDirectoryChangesW) with 250ms polling fallback.
/// Returns a one-shot receiver signaled once the watcher is armed and initial startup-catchup setup finishes.
#[allow(clippy::too_many_arguments)]
pub fn spawn_stats_watcher(
    db: CacheDb,
    stats_dir: PathBuf,
    auth: Arc<Mutex<SharedAuth>>,
    potential_snapshot: SharedPotentialSnapshot,
    launch_tracker: SharedLaunchTracker,
    stop: Arc<AtomicBool>,
    notifier: UiNotifier,
) -> std::sync::mpsc::Receiver<()> {
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
    std::thread::Builder::new()
        .name("kovaaks-stats-watcher".to_string())
        .spawn(move || {
            let sync_coord = Arc::new(RunSyncCoordinator::default());

            // Arm the native OS watcher BEFORE snapshotting the directory and running
            // SQLite startup catchup so CSVs written during initialization are queued
            // instead of falling into a TOCTOU gap.
            let native_watcher = if stats_dir.exists() {
                let (ev_tx, ev_rx) = std::sync::mpsc::channel::<notify::Result<Event>>();
                if let Ok(mut watcher) = RecommendedWatcher::new(
                    move |res| {
                        let _ = ev_tx.send(res);
                    },
                    notify::Config::default(),
                ) && watcher.watch(&stats_dir, RecursiveMode::NonRecursive).is_ok()
                {
                    Some((watcher, ev_rx))
                } else {
                    None
                }
            } else {
                None
            };

            let mut last_mtime = std::fs::metadata(&stats_dir).and_then(|m| m.modified()).ok();
            let mut known_observed = list_stats_files(&stats_dir).unwrap_or_default();

            // Check if any newly valid or actively-written files exist on disk that weren't parsed yet.
            let (_, cached_known) = db.load_local_stats_cache().unwrap_or_default();
            let raw_initial_new: Vec<String> = known_observed
                .difference(&cached_known)
                .cloned()
                .collect();
            let initial_new =
                filter_startup_pending_stats_files(&stats_dir, &raw_initial_new, SystemTime::now());
            if !initial_new.is_empty() {
                spawn_handle_new_stats_files(
                    db.clone(),
                    stats_dir.clone(),
                    initial_new,
                    Arc::clone(&auth),
                    Arc::clone(&potential_snapshot),
                    Arc::clone(&launch_tracker),
                    Arc::clone(&sync_coord),
                    true,
                    Arc::clone(&stop),
                    notifier.clone(),
                );
            }

            let _ = ready_tx.send(());

            if let Some((_watcher, ev_rx)) = native_watcher {
                log::info!(
                    "Stats watcher: using native OS watcher on '{}'",
                    stats_dir.display()
                );
                while !stop.load(Ordering::Relaxed) {
                    match ev_rx.recv_timeout(Duration::from_millis(250)) {
                        Ok(Ok(event)) => {
                            let mut newly_seen = Vec::new();
                            for path in event.paths {
                                let Some(fname) = path
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .filter(|s| s.ends_with(" Stats.csv"))
                                else {
                                    continue;
                                };
                                if known_observed.insert(fname.to_string()) {
                                    newly_seen.push(fname.to_string());
                                }
                            }
                            if !newly_seen.is_empty() {
                                spawn_handle_new_stats_files(
                                    db.clone(),
                                    stats_dir.clone(),
                                    newly_seen,
                                    Arc::clone(&auth),
                                    Arc::clone(&potential_snapshot),
                                    Arc::clone(&launch_tracker),
                                    Arc::clone(&sync_coord),
                                    false,
                                    Arc::clone(&stop),
                                    notifier.clone(),
                                );
                            }
                        }
                        Ok(Err(_)) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                return;
            }

            // Fallback: 250ms mtime polling loop.
            log::info!(
                "Stats watcher: using mtime polling (250ms) on '{}'",
                stats_dir.display()
            );
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(250));
                if stop.load(Ordering::Relaxed) || !stats_dir.exists() {
                    continue;
                }
                let mtime = std::fs::metadata(&stats_dir).and_then(|m| m.modified()).ok();
                if mtime != last_mtime {
                    last_mtime = mtime;
                    if let Ok(current) = list_stats_files(&stats_dir) {
                        let new_files: Vec<String> =
                            current.difference(&known_observed).cloned().collect();
                        if !new_files.is_empty() {
                            for f in &new_files {
                                known_observed.insert(f.clone());
                            }
                            spawn_handle_new_stats_files(
                                db.clone(),
                                stats_dir.clone(),
                                new_files,
                                Arc::clone(&auth),
                                Arc::clone(&potential_snapshot),
                                Arc::clone(&launch_tracker),
                                Arc::clone(&sync_coord),
                                false,
                                Arc::clone(&stop),
                                notifier.clone(),
                            );
                        }
                    }
                }
            }
        })
        .ok();
    ready_rx
}

/// Sleep up to `total`, checking cancellation every 100ms and invoking `on_deadline` promptly
/// once `detected_instant` crosses `deadline_secs`. Returns `false` if cancelled.
fn sleep_interruptible_with_deadline(
    total: Duration,
    detected_instant: Instant,
    deadline_secs: u32,
    delayed_notified: &mut bool,
    stop: &AtomicBool,
    pb_cancel: &AtomicBool,
    mut on_deadline: impl FnMut(),
) -> bool {
    let end = Instant::now() + total;
    loop {
        if stop.load(Ordering::Relaxed) || pb_cancel.load(Ordering::Relaxed) {
            return false;
        }
        if !*delayed_notified && !within_rotation_deadline(detected_instant.elapsed(), deadline_secs) {
            *delayed_notified = true;
            on_deadline();
        }
        let now = Instant::now();
        if now >= end {
            return true;
        }
        let chunk = (end - now).min(Duration::from_millis(100));
        std::thread::sleep(chunk);
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_handle_new_stats_files(
    db: CacheDb,
    stats_dir: PathBuf,
    new_files: Vec<String>,
    auth: Arc<Mutex<SharedAuth>>,
    potential_snapshot: SharedPotentialSnapshot,
    launch_tracker: SharedLaunchTracker,
    sync_coord: Arc<RunSyncCoordinator>,
    is_startup_catchup: bool,
    stop: Arc<AtomicBool>,
    notifier: UiNotifier,
) {
    std::thread::Builder::new()
        .name("kovaaks-local-sync".to_string())
        .spawn(move || {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let detected_instant = Instant::now();
            let detected_unix = now_unix_secs_i64();
            // Snapshot launch contexts BEFORE notifying GUI (`LocalScoreDetected`), because
            // `EveryRun` Autoplay immediately launches the next scenario upon receiving that event.
            let launch_snap: HashMap<String, LaunchContext> = launch_tracker
                .read()
                .map(|g| g.clone())
                .unwrap_or_default();
            // 1. Latency-critical autoplay notification directly from filenames (zero file I/O).
            let mut snames = HashSet::new();
            for fname in &new_files {
                if let Some((sname, _, _)) = parse_stats_filename(fname) {
                    snames.insert(sname);
                }
            }
            for sname in &snames {
                notifier.send(WorkerEvent::LocalScoreDetected {
                    scenario_name: sname.clone(),
                });
            }

            // 2. Parse metrics from new CSVs with short retries for in-progress writes
            //    so `refresh_local_stats_in_db` sees complete files, then filter out
            //    aborted restarts before classifying dry runs vs API PB syncs.
            struct ParsedNewRun {
                lid: String,
                sname: String,
                entries: i64,
                fname: String,
                dt: chrono::NaiveDateTime,
                metrics: Option<crate::stats::CsvRunMetrics>,
            }
            let mut parsed_new: Vec<ParsedNewRun> = Vec::new();
            for fname in &new_files {
                let Some((sname, _, dt)) = parse_stats_filename(fname) else {
                    continue;
                };
                let Ok(Some((lid, entries))) = db.find_lid_and_entries_by_name(&sname) else {
                    continue;
                };
                let fpath = stats_dir.join(fname);
                let mut metrics_opt = None;
                const MAX_CSV_READ_ATTEMPTS: usize = 20;
                for attempt in 0..MAX_CSV_READ_ATTEMPTS {
                    if let Some(m) = read_run_metrics_from_csv(&fpath) {
                        metrics_opt = Some(m);
                        break;
                    }
                    if attempt + 1 < MAX_CSV_READ_ATTEMPTS {
                        if stop.load(Ordering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
                parsed_new.push(ParsedNewRun {
                    lid,
                    sname,
                    entries,
                    fname: fname.clone(),
                    dt,
                    metrics: metrics_opt,
                });
            }

            let (min_entries, deadline_secs) = auth
                .lock()
                .map(|a| (a.min_entries, a.autoplay_rotation_deadline_secs))
                .unwrap_or((crate::constants::MIN_ENTRIES, 5));
            let local_stats = refresh_local_stats_in_db(&db, &stats_dir);

            struct PendingSyncTarget {
                sname: String,
                entries: i64,
                expected_score: f64,
                run_filename: String,
                achieved_score: Option<f64>,
                run_duration_secs: Option<f64>,
            }
            let mut lids_to_update: HashMap<String, PendingSyncTarget> = HashMap::new();
            let mut aborted_by_sname: HashMap<String, String> = HashMap::new();
            for item in parsed_new {
                if let Some(ref metrics) = item.metrics {
                    let known_best = local_stats.get(&item.sname).and_then(|s| s.best_score);
                    if is_aborted_run(metrics, None, item.dt, known_best) {
                        log::debug!("Auto-sync: skipping aborted restart for '{}'", item.sname);
                        aborted_by_sname.insert(item.sname.clone(), item.fname.clone());
                        continue;
                    }
                }
                let expected = item.metrics.as_ref().map(|m| m.score).unwrap_or(-999_999.0);
                let achieved = item
                    .metrics
                    .as_ref()
                    .map(|m| m.score)
                    .filter(|v| v.is_finite());
                let run_dur = item.metrics.as_ref().and_then(|m| m.duration_secs);
                lids_to_update
                    .entry(item.lid)
                    .and_modify(|prev| {
                        if expected >= prev.expected_score {
                            prev.expected_score = expected;
                            prev.run_filename = item.fname.clone();
                            prev.achieved_score = achieved;
                            prev.run_duration_secs = run_dur;
                        }
                    })
                    .or_insert(PendingSyncTarget {
                        sname: item.sname,
                        entries: item.entries,
                        expected_score: expected,
                        run_filename: item.fname,
                        achieved_score: achieved,
                        run_duration_secs: run_dur,
                    });
            }

            // Capture pre-update Potential & breakdown snapshot before pushing DataReloaded.
            let pre_play_map: HashMap<String, PrePlaySnapshot> = potential_snapshot
                .read()
                .map(|snap| {
                    lids_to_update
                        .keys()
                        .filter_map(|lid| snap.get(lid).cloned().map(|v| (lid.clone(), v)))
                        .collect()
                })
                .unwrap_or_default();

            let burst_since = (Local::now().naive_local() - chrono::Duration::minutes(30))
                .format("%Y-%m-%dT%H:%M:%S")
                .to_string();

            let build_event_ctx = |lid: &str, target: &PendingSyncTarget| -> ScoreEventContext {
                let (burst_runs, burst_dur) = db
                    .summarize_recent_burst(&target.sname, &burst_since)
                    .unwrap_or((1, None));
                let pre = pre_play_map.get(lid);
                let (overhead_secs, selection_mode) = resolve_and_advance_launch(
                    &launch_tracker,
                    &launch_snap,
                    &target.sname,
                    detected_unix,
                    target.run_duration_secs,
                );
                ScoreEventContext {
                    potential_before: pre.map(|p| p.potential_before),
                    expected_pct_before: pre.map(|p| p.expected_pct_before),
                    recent_runs_count: burst_runs.max(1),
                    recent_duration_secs: burst_dur,
                    profile_hash: pre.map(|p| p.profile_hash.clone()),
                    breakdown_before_json: pre
                        .and_then(|p| serde_json::to_string(&p.breakdown).ok()),
                    run_filename: Some(target.run_filename.clone()),
                    achieved_score: target.achieved_score,
                    run_duration_secs: target.run_duration_secs,
                    overhead_secs,
                    queue_rank_before: pre.and_then(|p| p.queue_rank),
                    selection_mode,
                }
            };

            // 3. Classify each valid run against SQLite's cached leaderboard PB:
            //    - Known non-PB dry runs resolve immediately (~150ms, zero API wait).
            //    - Expected PBs / first-time runs poll KovaaK's API with a rotation deadline
            //      and never fall through into fake dry runs if the server lags.
            struct ApiSyncJob {
                lid: String,
                target: PendingSyncTarget,
                run_seq: u64,
                pb_cancel: Arc<AtomicBool>,
                cached_pb: Option<f64>,
                expect_score_increase: bool,
            }
            let mut fast_dry_events: Vec<(ScoreEventRecord, bool)> = Vec::new();
            let mut api_jobs: Vec<ApiSyncJob> = Vec::new();
            let mut valid_snames: HashSet<String> = HashSet::new();

            for (lid, target) in lids_to_update {
                valid_snames.insert(target.sname.clone());
                let cached = db.load_cached_leaderboard_score(&lid).ok().flatten();
                match classify_local_run(target.achieved_score, cached.as_ref()) {
                    LocalRunClassification::KnownDryRun {
                        achieved_score,
                        cached_pb,
                        ..
                    } => {
                        let (run_seq, _) = sync_coord.register_run(&lid, false, target.expected_score);
                        let ctx = build_event_ctx(&lid, &target);
                        if let Ok(Some(ev)) = db.record_local_dry_run_event(
                            &lid,
                            target.entries,
                            detected_unix,
                            &ctx,
                        ) {
                            log::info!(
                                "Auto-sync (local fast path): dry run on {} ({achieved_score:.2} < PB {cached_pb:.2})",
                                target.sname
                            );
                            let allow_rotate =
                                !is_startup_catchup && sync_coord.is_latest(&lid, run_seq);
                            fast_dry_events.push((ev, allow_rotate));
                        }
                    }
                    LocalRunClassification::NeedsApiSync {
                        cached_pb,
                        expect_score_increase,
                        ..
                    } => {
                        let (run_seq, pb_cancel) =
                            sync_coord.register_run(&lid, true, target.expected_score);
                        api_jobs.push(ApiSyncJob {
                            lid,
                            target,
                            run_seq,
                            pb_cancel,
                            cached_pb,
                            expect_score_increase,
                        });
                    }
                }
            }

            // Always publish DataReloaded BEFORE RunSyncedFeedback / RunSyncStatus so the GUI has
            // fresh local_stats and rebuilt Potential rows before deciding Stay vs Rotate.
            let (scenarios, scores) = db
                .load_filtered_scenarios_and_scores(min_entries)
                .unwrap_or_default();
            let zombies = db.load_zombies().unwrap_or_default();
            let user_played_lids = load_user_played_lid_set(&db);
            let global_points = db.compute_global_points().unwrap_or(0);
            notifier.send(WorkerEvent::DataReloaded {
                scenarios,
                scores,
                local_stats,
                zombies,
                user_played_lids,
                global_points,
            });

            if !is_startup_catchup {
                for (sname, fname) in aborted_by_sname {
                    if !valid_snames.contains(&sname) {
                        notifier.send(WorkerEvent::RunSyncStatus {
                            scenario_name: sname,
                            run_filename: fname,
                            run_seq: 0,
                            stage: RunSyncStage::IgnoredAborted,
                        });
                    }
                }
            }

            if !fast_dry_events.is_empty() && !stop.load(Ordering::Relaxed) {
                let analytics = load_analytics_snapshot(&db);
                for (ev, allow_auto_rotate) in fast_dry_events {
                    notifier.send(WorkerEvent::RunSyncedFeedback {
                        event: ev,
                        analytics: analytics.clone(),
                        allow_auto_rotate,
                        was_local_dry_fast_path: true,
                    });
                }
            }

            if api_jobs.is_empty() || stop.load(Ordering::Relaxed) {
                return;
            }

            // Polling schedule: fast checks inside the rotation window, then lazy background
            // retries up to ~31s total so delayed KovaaK's uploads still land in SQLite cleanly.
            const RETRY_DELAYS_MS: &[u64] = &[800, 1200, 1500, 2000, 3000, 5000, 7000, 10000];
            let max_attempts = (RETRY_DELAYS_MS.len() + 1) as u32;

            if !is_startup_catchup {
                for job in &api_jobs {
                    notifier.send(WorkerEvent::RunSyncStatus {
                        scenario_name: job.target.sname.clone(),
                        run_filename: job.target.run_filename.clone(),
                        run_seq: job.run_seq,
                        stage: RunSyncStage::SyncingPb {
                            achieved_score: job.target.achieved_score,
                            prev_pb: job.cached_pb,
                            attempt: 1,
                            max_attempts,
                        },
                    });
                }
            }

            // Brief initial wait (~700ms) for KovaaK's client to finish uploading the PB score.
            let initial_cancel = AtomicBool::new(false);
            let mut initial_delayed = false;
            if !sleep_interruptible_with_deadline(
                Duration::from_millis(700),
                detected_instant,
                0,
                &mut initial_delayed,
                &stop,
                &initial_cancel,
                || {},
            ) {
                for job in &api_jobs {
                    sync_coord.finish_pb_poll(&job.lid, job.run_seq);
                }
                return;
            }

            let username = {
                let guard = auth.lock().unwrap_or_else(|e| e.into_inner());
                guard.username.trim().to_string()
            };

            let Ok(client) = shared_http_client() else {
                for job in &api_jobs {
                    sync_coord.finish_pb_poll(&job.lid, job.run_seq);
                }
                return;
            };

            let mut token = match acquire_jwt_token(client, &auth, None, &stop) {
                Ok(Some(tok)) => Some(tok),
                Ok(None) => {
                    log::info!(
                        "Auto-sync: Local PB/unplayed run detected, but cannot fetch API scores (not logged in)."
                    );
                    if !is_startup_catchup {
                        for job in &api_jobs {
                            notifier.send(WorkerEvent::RunSyncStatus {
                                scenario_name: job.target.sname.clone(),
                                run_filename: job.target.run_filename.clone(),
                                run_seq: job.run_seq,
                                stage: RunSyncStage::SyncUnavailable {
                                    reason: "Not logged in to KovaaK's".to_string(),
                                    expect_pb: job.expect_score_increase,
                                },
                            });
                        }
                    }
                    for job in &api_jobs {
                        sync_coord.finish_pb_poll(&job.lid, job.run_seq);
                    }
                    return;
                }
                Err(ApiError::Cancelled) => {
                    for job in &api_jobs {
                        sync_coord.finish_pb_poll(&job.lid, job.run_seq);
                    }
                    return;
                }
                Err(err) => {
                    log::debug!("Failed silent login during stats sync: {err}");
                    if !is_startup_catchup {
                        for job in &api_jobs {
                            notifier.send(WorkerEvent::RunSyncStatus {
                                scenario_name: job.target.sname.clone(),
                                run_filename: job.target.run_filename.clone(),
                                run_seq: job.run_seq,
                                stage: RunSyncStage::SyncUnavailable {
                                    reason: format!("KovaaK's login failed: {err}"),
                                    expect_pb: job.expect_score_increase,
                                },
                            });
                        }
                    }
                    for job in &api_jobs {
                        sync_coord.finish_pb_poll(&job.lid, job.run_seq);
                    }
                    return;
                }
            };

            for job in api_jobs {
                let lid = job.lid;
                let target = job.target;
                let sname = target.sname.clone();
                let entries = target.entries;
                let expected_score = target.expected_score;
                let run_seq = job.run_seq;
                let pb_cancel = job.pb_cancel;
                let cached_pb = job.cached_pb;
                let expect_pb = job.expect_score_increase;
                let mut delayed_notified = false;
                let mut confirmed_event: Option<ScoreEventRecord> = None;
                let mut unavailable_reason: Option<String> = None;

                let notify_delayed = |notifier: &UiNotifier| {
                    if !is_startup_catchup && sync_coord.is_latest(&lid, run_seq) {
                        notifier.send(WorkerEvent::RunSyncStatus {
                            scenario_name: sname.clone(),
                            run_filename: target.run_filename.clone(),
                            run_seq,
                            stage: RunSyncStage::UploadDelayed {
                                achieved_score: target.achieved_score,
                                prev_pb: cached_pb,
                                expect_pb,
                            },
                        });
                    }
                };

                for attempt in 0..max_attempts {
                    if stop.load(Ordering::Relaxed) || pb_cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    if !delayed_notified
                        && !within_rotation_deadline(detected_instant.elapsed(), deadline_secs)
                    {
                        delayed_notified = true;
                        notify_delayed(&notifier);
                    }
                    if attempt > 0
                        && !is_startup_catchup
                        && !delayed_notified
                        && sync_coord.is_latest(&lid, run_seq)
                    {
                        notifier.send(WorkerEvent::RunSyncStatus {
                            scenario_name: sname.clone(),
                            run_filename: target.run_filename.clone(),
                            run_seq,
                            stage: RunSyncStage::SyncingPb {
                                achieved_score: target.achieved_score,
                                prev_pb: cached_pb,
                                attempt: attempt + 1,
                                max_attempts,
                            },
                        });
                    }

                    let Some(ref tok) = token else {
                        unavailable_reason = Some("Session expired".to_string());
                        break;
                    };
                    let req_timeout = if delayed_notified || deadline_secs == 0 {
                        Duration::from_secs(10)
                    } else {
                        Duration::from_secs(4)
                    };
                    let req_retries = if delayed_notified { 2 } else { 1 };

                    match kovaaks_get_friends_scores_parsed_with_epoch(
                        client,
                        tok,
                        &username,
                        &lid,
                        req_timeout,
                        req_retries,
                        &stop,
                        true,
                        true,
                    ) {
                        Ok((user, friends, user_epoch_ms)) => {
                            if pb_cancel.load(Ordering::Relaxed) {
                                break;
                            }
                            let target_met = api_score_confirms_run(
                                user.as_ref(),
                                user_epoch_ms,
                                expected_score,
                                expect_pb,
                                detected_unix,
                            );
                            if target_met {
                                let ctx = build_event_ctx(&lid, &target);
                                let mut ctx_map = HashMap::with_capacity(1);
                                ctx_map.insert(lid.clone(), ctx);
                                if let Ok(recorded) = db.upsert_scores_and_checks_batch_logged(
                                    &[(
                                        lid.clone(),
                                        entries,
                                        user,
                                        friends,
                                        now_unix_secs_i64(),
                                    )],
                                    "local_run",
                                    Some(&ctx_map),
                                ) {
                                    log::info!("Auto-updated score for {sname}");
                                    confirmed_event = recorded.into_iter().last();
                                }
                                break;
                            }
                            if let Some(&delay_ms) = RETRY_DELAYS_MS.get(attempt as usize) {
                                if !sleep_interruptible_with_deadline(
                                    Duration::from_millis(delay_ms),
                                    detected_instant,
                                    deadline_secs,
                                    &mut delayed_notified,
                                    &stop,
                                    &pb_cancel,
                                    || notify_delayed(&notifier),
                                ) {
                                    break;
                                }
                            } else {
                                unavailable_reason = Some(
                                    "KovaaK's leaderboard still hasn't updated this score"
                                        .to_string(),
                                );
                            }
                        }
                        Err(ApiError::Cancelled) => break,
                        Err(ApiError::HttpStatus { status: 429, .. }) => {
                            log::info!(
                                "Auto-sync deferred for lid={lid} after rate limiting; cached scores kept."
                            );
                            unavailable_reason =
                                Some("KovaaK's API rate-limited (429)".to_string());
                            break;
                        }
                        Err(ApiError::HttpStatus { status: 401, .. }) => {
                            log::warn!("Session expired during auto-update. Attempting re-login.");
                            if let Ok(Some(new_tok)) =
                                acquire_jwt_token(client, &auth, Some(tok), &stop)
                            {
                                token = Some(new_tok);
                                continue;
                            }
                            unavailable_reason = Some("KovaaK's session expired".to_string());
                            break;
                        }
                        Err(err) => {
                            log::debug!(
                                "Failed auto-update for lid={lid} on attempt {}/{max_attempts}: {err}",
                                attempt + 1
                            );
                            if let Some(&delay_ms) = RETRY_DELAYS_MS.get(attempt as usize) {
                                if !sleep_interruptible_with_deadline(
                                    Duration::from_millis(delay_ms),
                                    detected_instant,
                                    deadline_secs,
                                    &mut delayed_notified,
                                    &stop,
                                    &pb_cancel,
                                    || notify_delayed(&notifier),
                                ) {
                                    break;
                                }
                            } else {
                                unavailable_reason = Some(format!("API error: {err}"));
                            }
                        }
                    }
                }

                sync_coord.finish_pb_poll(&lid, run_seq);
                if stop.load(Ordering::Relaxed) || pb_cancel.load(Ordering::Relaxed) {
                    continue;
                }

                if let Some(ev) = confirmed_event {
                    let local_stats = refresh_local_stats_in_db(&db, &stats_dir);
                    let (scenarios, scores) = db
                        .load_filtered_scenarios_and_scores(min_entries)
                        .unwrap_or_default();
                    let zombies = db.load_zombies().unwrap_or_default();
                    let user_played_lids = load_user_played_lid_set(&db);
                    let global_points = db.compute_global_points().unwrap_or(0);
                    notifier.send(WorkerEvent::DataReloaded {
                        scenarios,
                        scores,
                        local_stats,
                        zombies,
                        user_played_lids,
                        global_points,
                    });
                    let allow_auto_rotate = !is_startup_catchup
                        && !delayed_notified
                        && within_rotation_deadline(detected_instant.elapsed(), deadline_secs)
                        && sync_coord.is_latest(&lid, run_seq);
                    let analytics = load_analytics_snapshot(&db);
                    notifier.send(WorkerEvent::RunSyncedFeedback {
                        event: ev,
                        analytics,
                        allow_auto_rotate,
                        was_local_dry_fast_path: false,
                    });
                } else if let Some(reason) = unavailable_reason
                    && !is_startup_catchup
                    && sync_coord.is_latest(&lid, run_seq)
                {
                    log::info!(
                        "Auto-sync: PB/unplayed run on '{sname}' not confirmed by API ({reason}); not counting as dry run."
                    );
                    notifier.send(WorkerEvent::RunSyncStatus {
                        scenario_name: sname,
                        run_filename: target.run_filename,
                        run_seq,
                        stage: RunSyncStage::SyncUnavailable { reason, expect_pb },
                    });
                }
            }
        })
        .ok();
}

/// Spawn a 2-stage global KovaaK's Aimer Twin hunt on a background worker thread.
///
/// Stage 1 scans leaderboard neighborhoods around the user's rank (or logit-shifted target rank)
/// across diverse anchor scenarios. Stage 2A screens the top candidates via `/user/scenario/total-play`
/// and Stage 2B verifies live ground-truth ranks for the top finalists via
/// `/leaderboard/scores/global?usernameSearch=...`.
#[allow(clippy::too_many_arguments)]
pub fn spawn_global_twin_hunt(
    generation: u64,
    username: String,
    mode: GlobalHuntMode,
    strangers_only: bool,
    scenarios: Vec<ScenarioRecord>,
    scores: HashMap<String, ScoreRecord>,
    local_stats: HashMap<String, LocalScenarioStats>,
    cancel: Arc<AtomicBool>,
    notifier: UiNotifier,
) {
    let _ = std::thread::Builder::new()
        .name("global-twin-hunt".to_string())
        .spawn(move || {
            let result = run_global_twin_hunt_inner(
                generation,
                &username,
                mode,
                strangers_only,
                &scenarios,
                &scores,
                &local_stats,
                &cancel,
                &notifier,
            );
            release_unused_memory();
            match result {
                Ok(report) => notifier.send(WorkerEvent::GlobalTwinFinished {
                    generation,
                    cancelled: false,
                    report: Some(report),
                    error: None,
                }),
                Err(ApiError::Cancelled) => notifier.send(WorkerEvent::GlobalTwinFinished {
                    generation,
                    cancelled: true,
                    report: None,
                    error: None,
                }),
                Err(err) => notifier.send(WorkerEvent::GlobalTwinFinished {
                    generation,
                    cancelled: false,
                    report: None,
                    error: Some(err.to_string()),
                }),
            }
        });
}

#[allow(clippy::too_many_arguments)]
fn run_global_twin_hunt_inner(
    generation: u64,
    username: &str,
    mode: GlobalHuntMode,
    strangers_only: bool,
    scenarios: &[ScenarioRecord],
    scores: &HashMap<String, ScoreRecord>,
    local_stats: &HashMap<String, LocalScenarioStats>,
    cancel: &AtomicBool,
    notifier: &UiNotifier,
) -> Result<GlobalTwinReport, ApiError> {
    if is_cancelled(cancel) {
        return Err(ApiError::Cancelled);
    }
    let client = shared_http_client()?;
    let shift = mode.logit_shift();

    let anchors = select_anchor_scenarios(scenarios, scores, local_stats, 2, 2, shift);
    if anchors.is_empty() {
        return Err(ApiError::Parse(
            "Not enough played scenarios (need played scenarios with >= 2,000 entries) to run a global twin hunt."
                .to_string(),
        ));
    }

    let sc_by_lid: HashMap<&str, &ScenarioRecord> = scenarios
        .iter()
        .filter(|s| !s.lid.is_empty())
        .map(|s| (s.lid.as_str(), s))
        .collect();

    let mut known_friends: HashSet<String> = HashSet::new();
    let mut user_logits: HashMap<&str, f64> = HashMap::new();
    for (lid, rec) in scores {
        for f in &rec.friends {
            let trimmed = f.friend.trim();
            if !trimmed.is_empty() {
                known_friends.insert(trimmed.to_ascii_lowercase());
            }
        }
        if let (Some(user), Some(sc)) = (&rec.user, sc_by_lid.get(lid.as_str()))
            && user.rank >= 1
            && user.rank <= sc.entries
            && let Some(z) = rank_to_logit(user.rank as f64, sc.entries)
        {
            user_logits.insert(lid.as_str(), z);
        }
    }

    let user_lower = username.trim().to_ascii_lowercase();

    // ---------------- Stage 1: Leaderboard Neighborhood Co-occurrence ----------------
    let page_jobs: Vec<(usize, usize)> = anchors
        .iter()
        .enumerate()
        .flat_map(|(ai, a)| a.pages.iter().copied().map(move |p| (ai, p)))
        .collect();
    let total_s1 = page_jobs.len();
    notifier.send(WorkerEvent::GlobalTwinProgress {
        generation,
        stage: format!(
            "Stage 1/3: Scanning {} leaderboard pages across {} anchors...",
            total_s1,
            anchors.len()
        ),
        current: 0,
        total: total_s1,
    });

    type Stage1PageResult = (usize, Option<(i64, Vec<GlobalLeaderboardRow>)>);
    let s1_idx = AtomicUsize::new(0);
    let s1_done = AtomicUsize::new(0);
    let s1_results: Mutex<Vec<Stage1PageResult>> = Mutex::new(Vec::with_capacity(total_s1));
    let worker_count = 4usize.min(total_s1.max(1));

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                while !is_cancelled(cancel) {
                    let i = s1_idx.fetch_add(1, Ordering::Relaxed);
                    if i >= total_s1 {
                        break;
                    }
                    let (ai, page) = page_jobs[i];
                    let res = kovaaks_get_global_leaderboard_page(
                        client,
                        &anchors[ai].lid,
                        page,
                        100,
                        cancel,
                    );
                    match res {
                        Ok(opt) => {
                            if let Ok(mut guard) = s1_results.lock() {
                                guard.push((ai, opt));
                            }
                        }
                        Err(ApiError::Cancelled) => break,
                        Err(_) => {}
                    }
                    let done = s1_done.fetch_add(1, Ordering::Relaxed) + 1;
                    if done == total_s1 || done.is_multiple_of(3) {
                        notifier.send(WorkerEvent::GlobalTwinProgress {
                            generation,
                            stage: format!(
                                "Stage 1/3: Scanning leaderboard neighborhoods ({done}/{total_s1} pages)..."
                            ),
                            current: done,
                            total: total_s1,
                        });
                    }
                }
            });
        }
    });

    if is_cancelled(cancel) {
        return Err(ApiError::Cancelled);
    }

    let mut anchor_rows: HashMap<usize, Vec<GlobalLeaderboardRow>> = HashMap::new();
    let mut anchor_live_totals: HashMap<String, i64> = HashMap::new();
    if let Ok(mut guard) = s1_results.lock() {
        for (ai, opt) in guard.drain(..) {
            if let Some((total, rows)) = opt {
                if total > 0 {
                    anchor_live_totals.insert(anchors[ai].lid.clone(), total);
                }
                anchor_rows.entry(ai).or_default().extend(rows);
            }
        }
    }

    struct S1Candidate {
        key: String,
        webapp_username: String,
        display_name: String,
        is_friend: bool,
        // lid -> (exact_rank, mid_rank, cand_logit, score_str)
        hits: HashMap<String, (i64, f64, f64, String)>,
        hit_subtags: HashSet<&'static str>,
        stage1_score: f64,
    }

    let mut candidates: HashMap<String, S1Candidate> = HashMap::new();
    for (ai, rows) in anchor_rows {
        let anchor = &anchors[ai];
        let live_entries = anchor_live_totals
            .get(&anchor.lid)
            .copied()
            .filter(|&e| e > 0)
            .unwrap_or(anchor.entries);
        for row in tie_adjusted_ranks(&rows) {
            let wu_low = row.webapp_username.to_ascii_lowercase();
            let dn_low = row.display_name.to_ascii_lowercase();
            if !user_lower.is_empty() && (wu_low == user_lower || dn_low == user_lower) {
                continue;
            }
            let Some(cand_logit) = rank_to_logit(row.mid_rank, live_entries) else {
                continue;
            };
            let key = if !wu_low.is_empty() {
                wu_low.clone()
            } else {
                format!("steam:{dn_low}")
            };
            let is_friend =
                (!wu_low.is_empty() && known_friends.contains(&wu_low))
                    || known_friends.contains(&dn_low);
            if strangers_only && is_friend {
                continue;
            }
            let entry = candidates.entry(key.clone()).or_insert_with(|| S1Candidate {
                key,
                webapp_username: row.webapp_username.clone(),
                display_name: row.display_name.clone(),
                is_friend,
                hits: HashMap::new(),
                hit_subtags: HashSet::new(),
                stage1_score: 0.0,
            });
            if !row.webapp_username.is_empty() && entry.webapp_username.is_empty() {
                entry.webapp_username = row.webapp_username.clone();
                entry.display_name = row.webapp_username.clone();
            }
            let replace = match entry.hits.get(&anchor.lid) {
                None => true,
                Some(&(_, _, prev_z, _)) => {
                    (cand_logit - anchor.target_logit).abs() < (prev_z - anchor.target_logit).abs()
                }
            };
            if replace {
                entry.hits.insert(
                    anchor.lid.clone(),
                    (row.exact_rank, row.mid_rank, cand_logit, row.score),
                );
            }
            entry.hit_subtags.insert(anchor.primary_subtag);
        }
    }

    let unique_players_seen = candidates.len();
    if unique_players_seen == 0 {
        return Err(ApiError::Transport(
            "No leaderboard players were returned by KovaaK's API (check network or try again)."
                .to_string(),
        ));
    }

    let anchor_target_logit: HashMap<&str, f64> = anchors
        .iter()
        .map(|a| (a.lid.as_str(), a.target_logit))
        .collect();
    for cand in candidates.values_mut() {
        let mut closeness_sum = 0.0;
        for (lid, &(_, _, clogit, _)) in &cand.hits {
            if let Some(&tlogit) = anchor_target_logit.get(lid.as_str()) {
                closeness_sum += (-1.5 * (clogit - tlogit).abs()).exp();
            }
        }
        cand.stage1_score = closeness_sum * (1.0 + 0.55 * cand.hit_subtags.len() as f64);
    }

    let mut ranked_s1: Vec<S1Candidate> = candidates.into_values().collect();
    ranked_s1.sort_by(|a, b| b.stage1_score.total_cmp(&a.stage1_score));

    // Select up to 16 candidates with a webappUsername for Stage 2A total-play screening.
    let mut s2_pool: Vec<S1Candidate> = ranked_s1
        .into_iter()
        .filter(|c| !c.webapp_username.is_empty())
        .take(16)
        .collect();
    let s2_count = s2_pool.len();
    if s2_count == 0 {
        return Ok(GlobalTwinReport {
            mode,
            anchors_scanned: anchors.len(),
            unique_players_seen,
            candidates_screened: 0,
            live_verified_count: 0,
            results: Vec::new(),
        });
    }

    // ---------------- Stage 2A: Broad total-play screening ----------------
    notifier.send(WorkerEvent::GlobalTwinProgress {
        generation,
        stage: format!(
            "Stage 2/3: Screening top {s2_count} global candidates via total-play..."
        ),
        current: 0,
        total: s2_count,
    });

    let s2_idx = AtomicUsize::new(0);
    let s2_done = AtomicUsize::new(0);
    let tp_results: Mutex<HashMap<String, (usize, Vec<TotalPlayCandidateRow>)>> =
        Mutex::new(HashMap::with_capacity(s2_count));

    std::thread::scope(|scope| {
        for _ in 0..4usize.min(s2_count) {
            scope.spawn(|| {
                while !is_cancelled(cancel) {
                    let i = s2_idx.fetch_add(1, Ordering::Relaxed);
                    if i >= s2_count {
                        break;
                    }
                    let c = &s2_pool[i];
                    match kovaaks_get_user_total_play_top(client, &c.webapp_username, 3, cancel) {
                        Ok(Some((total_rep, rows))) => {
                            if let Ok(mut guard) = tp_results.lock() {
                                guard.insert(c.key.clone(), (total_rep, rows));
                            }
                        }
                        Ok(None) => {}
                        Err(ApiError::Cancelled) => break,
                        Err(_) => {}
                    }
                    let done = s2_done.fetch_add(1, Ordering::Relaxed) + 1;
                    notifier.send(WorkerEvent::GlobalTwinProgress {
                        generation,
                        stage: format!(
                            "Stage 2/3: Screening global candidates ({done}/{s2_count})..."
                        ),
                        current: done,
                        total: s2_count,
                    });
                }
            });
        }
    });

    if is_cancelled(cancel) {
        return Err(ApiError::Cancelled);
    }

    let tp_map = tp_results.into_inner().unwrap_or_default();

    // Rank Stage 2A candidates to choose top finalists for live verification.
    struct ScreenedInfo {
        pool_idx: usize,
        prelim: f64,
        tp_shared: usize,
        tp_dna_cos: Option<f64>,
    }
    let mut screened: Vec<ScreenedInfo> = Vec::with_capacity(s2_count);
    for (idx, c) in s2_pool.iter().enumerate() {
        let mut tp_pairs: Vec<BroadPairInput> = Vec::new();
        let mut seen_lids: HashSet<String> = HashSet::new();
        if let Some((_, rows)) = tp_map.get(&c.key) {
            for r in rows {
                if let (Some(&ul), Some(sc)) =
                    (user_logits.get(r.lid.as_str()), sc_by_lid.get(r.lid.as_str()))
                    && r.rank >= 1
                    && r.rank <= sc.entries
                    && let Some(cl) = rank_to_logit(r.rank as f64, sc.entries)
                {
                    seen_lids.insert(r.lid.clone());
                    tp_pairs.push(BroadPairInput {
                        lid: r.lid.clone(),
                        scenario_name: sc.name.clone(),
                        aim_type: sc.aim_type.clone(),
                        entries: sc.entries,
                        user_logit: ul,
                        cand_logit: cl,
                    });
                }
            }
        }
        for (lid, &(_, _, cl, _)) in &c.hits {
            if !seen_lids.contains(lid)
                && let (Some(&ul), Some(sc)) =
                    (user_logits.get(lid.as_str()), sc_by_lid.get(lid.as_str()))
            {
                let eff_e = anchor_live_totals.get(lid).copied().unwrap_or(sc.entries);
                tp_pairs.push(BroadPairInput {
                    lid: lid.clone(),
                    scenario_name: sc.name.clone(),
                    aim_type: sc.aim_type.clone(),
                    entries: eff_e,
                    user_logit: ul,
                    cand_logit: cl,
                });
            }
        }

        let (_, tp_rmse, tp_rc, tp_cos) = compute_broad_subtag_cosine(&tp_pairs);
        let rel = tp_pairs.len() as f64 / (tp_pairs.len() as f64 + 25.0);
        let closeness = (-0.7 * tp_rmse.unwrap_or(2.5)).exp();
        let corr_sig = (0.5 * tp_rc.unwrap_or(0.0) + 0.5 * tp_cos.or(tp_rc).unwrap_or(0.0)).max(0.0);
        let prelim = c.stage1_score * 0.35
            + 20.0 * closeness * (0.45 + 0.55 * corr_sig) * (0.4 + 0.6 * rel);

        screened.push(ScreenedInfo {
            pool_idx: idx,
            prelim,
            tp_shared: tp_pairs.len(),
            tp_dna_cos: tp_cos,
        });
    }
    screened.sort_by(|a, b| b.prelim.total_cmp(&a.prelim));

    let mut finalist_indices: Vec<usize> = Vec::new();
    let mut picked_set: HashSet<usize> = HashSet::new();
    for s in &screened {
        if finalist_indices.len() < 8 && picked_set.insert(s.pool_idx) {
            finalist_indices.push(s.pool_idx);
        }
    }
    // Guarantee up to 3 total strangers if all top 8 happened to be friends.
    let mut extra_strangers = 0usize;
    for s in &screened {
        if extra_strangers >= 3 {
            break;
        }
        if !s2_pool[s.pool_idx].is_friend && picked_set.insert(s.pool_idx) {
            finalist_indices.push(s.pool_idx);
            extra_strangers += 1;
        }
    }
    let screened_by_idx: HashMap<usize, (usize, Option<f64>)> = screened
        .iter()
        .map(|s| (s.pool_idx, (s.tp_shared, s.tp_dna_cos)))
        .collect();

    // ---------------- Stage 2B: Live Ground-Truth Verification ----------------
    let verify_cap = 22usize;
    let mut cand_target_lids: HashMap<usize, Vec<String>> = HashMap::new();
    let mut verify_jobs: Vec<(usize, String)> = Vec::new();

    for &pidx in &finalist_indices {
        let c = &s2_pool[pidx];
        let mut by_tag: HashMap<&'static str, Vec<(String, f64)>> = HashMap::new();
        let mut shared_all: Vec<(String, i64)> = Vec::new();
        if let Some((_, rows)) = tp_map.get(&c.key) {
            for r in rows {
                if let Some(sc) = sc_by_lid.get(r.lid.as_str())
                    && user_logits.contains_key(r.lid.as_str())
                    && sc.entries >= 500
                {
                    shared_all.push((r.lid.clone(), r.plays));
                    let weight = (r.plays.max(1) as f64) * (sc.entries as f64).log10();
                    for tag in crate::potential::extract_subtags(&sc.name, sc.aim_type.as_deref()) {
                        if CORE_SUBTAGS.contains(&tag) {
                            by_tag.entry(tag).or_default().push((r.lid.clone(), weight));
                        }
                    }
                }
            }
        }
        for bucket in by_tag.values_mut() {
            bucket.sort_by(|a, b| b.1.total_cmp(&a.1));
        }

        let mut selected: Vec<String> = c.hits.keys().cloned().collect();
        let mut sel_set: HashSet<String> = selected.iter().cloned().collect();
        let mut round = 0usize;
        while selected.len() < verify_cap {
            let mut added = false;
            for &tag in CORE_SUBTAGS {
                if let Some(bucket) = by_tag.get(&tag)
                    && let Some((lid, _)) = bucket.get(round)
                    && sel_set.insert(lid.clone())
                {
                    selected.push(lid.clone());
                    added = true;
                    if selected.len() >= verify_cap {
                        break;
                    }
                }
            }
            if !added {
                break;
            }
            round += 1;
        }
        if selected.len() < verify_cap {
            shared_all.sort_by_key(|a| Reverse(a.1));
            for (lid, _) in shared_all {
                if sel_set.insert(lid.clone()) {
                    selected.push(lid);
                    if selected.len() >= verify_cap {
                        break;
                    }
                }
            }
        }
        for lid in &selected {
            if !c.hits.contains_key(lid) {
                verify_jobs.push((pidx, lid.clone()));
            }
        }
        cand_target_lids.insert(pidx, selected);
    }

    let total_v = verify_jobs.len();
    notifier.send(WorkerEvent::GlobalTwinProgress {
        generation,
        stage: format!(
            "Stage 3/3: Verifying live ranks for {} finalists ({total_v} lookups)...",
            finalist_indices.len()
        ),
        current: 0,
        total: total_v.max(1),
    });

    type LiveRankLookupMap = HashMap<(usize, String), (i64, i64, String)>;
    let v_idx = AtomicUsize::new(0);
    let v_done = AtomicUsize::new(0);
    let live_lookup_map: Mutex<LiveRankLookupMap> = Mutex::new(HashMap::with_capacity(total_v));

    if total_v > 0 {
        std::thread::scope(|scope| {
            for _ in 0..4usize.min(total_v) {
                scope.spawn(|| {
                    while !is_cancelled(cancel) {
                        let i = v_idx.fetch_add(1, Ordering::Relaxed);
                        if i >= total_v {
                            break;
                        }
                        let (pidx, ref lid) = verify_jobs[i];
                        let uname = &s2_pool[pidx].webapp_username;
                        match kovaaks_search_global_leaderboard_user(client, lid, uname, cancel) {
                            Ok(Some(found)) => {
                                if let Ok(mut guard) = live_lookup_map.lock() {
                                    guard.insert((pidx, lid.clone()), found);
                                }
                            }
                            Ok(None) => {}
                            Err(ApiError::Cancelled) => break,
                            Err(_) => {}
                        }
                        let done = v_done.fetch_add(1, Ordering::Relaxed) + 1;
                        if done == total_v || done.is_multiple_of(4) {
                            notifier.send(WorkerEvent::GlobalTwinProgress {
                                generation,
                                stage: format!(
                                    "Stage 3/3: Verifying live ranks ({done}/{total_v})..."
                                ),
                                current: done,
                                total: total_v,
                            });
                        }
                    }
                });
            }
        });
    }

    if is_cancelled(cancel) {
        return Err(ApiError::Cancelled);
    }

    let live_map = live_lookup_map.into_inner().unwrap_or_default();
    let mut final_rows = Vec::with_capacity(finalist_indices.len());

    for &pidx in &finalist_indices {
        let c = &s2_pool[pidx];
        let total_played_reported = tp_map.get(&c.key).map(|(t, _)| *t).unwrap_or(0);
        let (tp_shared, tp_dna_cos) = screened_by_idx.get(&pidx).copied().unwrap_or((0, None));

        let mut verified_inputs: Vec<VerifiedPairInput> = Vec::new();
        for lid in cand_target_lids.get(&pidx).into_iter().flatten() {
            let Some(sc) = sc_by_lid.get(lid.as_str()) else {
                continue;
            };
            let Some(user) = scores.get(lid).and_then(|r| r.user.as_ref()) else {
                continue;
            };
            if let Some(&(er, mr, _, ref other_score)) = c.hits.get(lid) {
                let eff_e = anchor_live_totals
                    .get(lid)
                    .copied()
                    .filter(|&e| e >= er.max(user.rank))
                    .unwrap_or(sc.entries);
                verified_inputs.push(VerifiedPairInput {
                    lid: lid.clone(),
                    scenario_name: sc.name.clone(),
                    aim_type: sc.aim_type.clone(),
                    entries: eff_e,
                    user_rank: user.rank,
                    other_rank: er,
                    other_mid_rank: mr,
                    user_score: user.score.clone(),
                    other_score: other_score.clone(),
                });
            } else if let Some(&(er, live_e, ref other_score)) =
                live_map.get(&(pidx, lid.clone()))
            {
                let eff_e = if live_e >= er.max(user.rank) {
                    live_e
                } else {
                    sc.entries
                };
                verified_inputs.push(VerifiedPairInput {
                    lid: lid.clone(),
                    scenario_name: sc.name.clone(),
                    aim_type: sc.aim_type.clone(),
                    entries: eff_e,
                    user_rank: user.rank,
                    other_rank: er,
                    other_mid_rank: er as f64,
                    user_score: user.score.clone(),
                    other_score: other_score.clone(),
                });
            }
        }

        let row = evaluate_verified_global_candidate(
            c.webapp_username.clone(),
            c.display_name.clone(),
            c.is_friend,
            c.hits.len(),
            c.hit_subtags.len(),
            total_played_reported,
            tp_shared,
            tp_dna_cos,
            &verified_inputs,
            shift,
        );
        final_rows.push(row);
    }

    final_rows.sort_by(|a, b| b.live_exact_score.total_cmp(&a.live_exact_score));
    let live_verified_count = final_rows.len();

    // Avoid retaining huge candidate pool longer than needed.
    s2_pool.clear();

    Ok(GlobalTwinReport {
        mode,
        anchors_scanned: anchors.len(),
        unique_players_seen,
        candidates_screened: s2_count,
        live_verified_count,
        results: final_rows,
    })
}
