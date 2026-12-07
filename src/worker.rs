//! Background workers: startup loading, full dataset/score fetch, CSV file watcher,
//! local score auto-sync, next-rank lookup, and zombie verification.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{Local, TimeZone};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};

use crate::api::{
    ApiError, DatasetDownload, download_and_merge_history_to_db, download_scenarios_to_db,
    fetch_all_scenarios_fallback, get_next_leaderboard_position_points, is_cancelled,
    is_scenario_downloaded, is_scenario_zombie, kovaaks_discover_user_played,
    kovaaks_get_friends_scores_parsed, kovaaks_get_user_played_total, kovaaks_login,
    shared_http_client, shared_pacer,
};
use crate::config::{AppConfig, save_config};
use crate::constants::API_FETCH_WORKERS;
use crate::credentials::{CredentialStorage, CredentialStore, NativeCredentialStore};
use crate::db::{
    CacheDb, CachedNextRank, ScenarioRecord, ScoreCheck, ScoreCheckBatchItem, ScoreEventContext,
    ScoreEventRecord, ScoreRecord,
};
use crate::logging::{log_memory, release_unused_memory};
use crate::paths::expand_user_path;
use crate::potential::{PotentialProfile, load_potential_profile};
use crate::scoring::{format_with_commas, normalize_scenario_name};
use crate::stats::{
    LocalScenarioStats, is_aborted_run, list_stats_files, parse_local_stats_incremental,
    parse_stats_filename, read_run_metrics_from_csv, read_score_from_csv,
};

/// Shared O(1) snapshot of `(potential_before, expected_pct_before)` per `lid` for passive
/// ground-truth logging when local runs trigger score updates.
pub type SharedPotentialSnapshot = Arc<RwLock<HashMap<String, (i64, f64)>>>;

/// Background-loaded snapshot of local-run telemetry for the Analytics & Calibration tab.
#[derive(Debug, Clone, Default)]
pub struct AnalyticsSnapshot {
    pub local_run_events: Vec<ScoreEventRecord>,
    pub session_runs_24h: u32,
    pub session_duration_secs_24h: f64,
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
    AnalyticsUpdated(AnalyticsSnapshot),
    ScenarioHistoryLoaded {
        lid: String,
        points: Vec<(String, u32)>,
    },
    RunSyncedFeedback {
        event: ScoreEventRecord,
        analytics: AnalyticsSnapshot,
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
            WorkerEvent::RunSyncedFeedback { .. } => {
                self.events.retain(|e| {
                    !matches!(
                        e,
                        QueuedEvent::Single(ev)
                            if matches!(
                                ev.as_ref(),
                                WorkerEvent::RunSyncedFeedback { .. }
                                    | WorkerEvent::AnalyticsUpdated(_)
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
    let (mut records, mut known_files) = db.load_local_stats_cache().unwrap_or_default();
    let update = parse_local_stats_incremental(stats_dir, &mut records, &mut known_files, None);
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

/// Watch `data/potential_profile.json` and emit `PotentialProfileReloaded` on live edits.
pub fn spawn_profile_watcher(
    profile_path: PathBuf,
    initial: PotentialProfile,
    stop: Arc<AtomicBool>,
    notifier: UiNotifier,
) {
    std::thread::Builder::new()
        .name("kovaaks-profile-watcher".to_string())
        .spawn(move || {
            let mut last_profile = initial;
            let target_name = profile_path
                .file_name()
                .map(|n| n.to_os_string())
                .unwrap_or_default();

            let try_reload = |last: &mut PotentialProfile| {
                // Brief debounce so atomic renames / two-step editor saves finish flushing.
                std::thread::sleep(Duration::from_millis(80));
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                match load_potential_profile(&profile_path) {
                    Ok(loaded) => {
                        if loaded != *last {
                            let msg = format!(
                                "Reloaded potential_profile.json ({})",
                                loaded.name
                            );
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
                        "Profile watcher: watching '{}'",
                        profile_path.display()
                    );
                    while !stop.load(Ordering::Relaxed) {
                        match ev_rx.recv_timeout(Duration::from_millis(250)) {
                            Ok(Ok(event)) => {
                                let matches = event.paths.iter().any(|p| {
                                    p.file_name().is_some_and(|n| n == target_name)
                                });
                                if matches {
                                    // Drain burst events before reloading once.
                                    while ev_rx.try_recv().is_ok() {}
                                    try_reload(&mut last_profile);
                                }
                            }
                            Ok(Err(_)) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                    return;
                }
            }

            // Fallback: 500ms mtime polling loop.
            let mut last_mtime = std::fs::metadata(&profile_path)
                .and_then(|m| m.modified())
                .ok();
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(500));
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let mtime = std::fs::metadata(&profile_path)
                    .and_then(|m| m.modified())
                    .ok();
                if mtime != last_mtime {
                    last_mtime = mtime;
                    try_reload(&mut last_profile);
                }
            }
        })
        .ok();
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
/// accuracy. Returns `(targets_in_priority_order, cached_skipped_count)`.
pub fn plan_score_fetch_queue(
    scenarios: &[ScenarioRecord],
    cached_scores: &HashMap<String, ScoreRecord>,
    score_checks: &HashMap<String, ScoreCheck>,
    local_stats: &HashMap<String, LocalScenarioStats>,
    discovered_played: &HashMap<String, String>,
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

                // 7. Plan prioritized, resumable score-fetch queue.
                let local_stats = refresh_local_stats_in_db(&db, &stats_dir);
                let score_checks = db.load_score_checks().unwrap_or_default();
                let (targets, cached_count) = plan_score_fetch_queue(
                    &filtered,
                    &cached_scores,
                    &score_checks,
                    &local_stats,
                    &discovered_played,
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
                                Some(Err(_)) => {
                                    errors_ref.fetch_add(1, Ordering::Relaxed);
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
    pub login_lock: Arc<Mutex<()>>,
}

impl Default for SharedAuth {
    fn default() -> Self {
        Self {
            username: String::new(),
            password: String::new(),
            jwt_token: None,
            min_entries: crate::constants::MIN_ENTRIES,
            login_lock: Arc::new(Mutex::new(())),
        }
    }
}

/// Start a native OS file watcher (`notify`: inotify / ReadDirectoryChangesW) with 250ms polling fallback.
pub fn spawn_stats_watcher(
    db: CacheDb,
    stats_dir: PathBuf,
    auth: Arc<Mutex<SharedAuth>>,
    potential_snapshot: SharedPotentialSnapshot,
    stop: Arc<AtomicBool>,
    notifier: UiNotifier,
) {
    std::thread::Builder::new()
        .name("kovaaks-stats-watcher".to_string())
        .spawn(move || {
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
                    Arc::clone(&stop),
                    notifier.clone(),
                );
            }

            if stats_dir.exists() {
                let (ev_tx, ev_rx) = std::sync::mpsc::channel::<notify::Result<Event>>();
                if let Ok(mut watcher) = RecommendedWatcher::new(
                    move |res| {
                        let _ = ev_tx.send(res);
                    },
                    notify::Config::default(),
                ) && watcher.watch(&stats_dir, RecursiveMode::NonRecursive).is_ok()
                {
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
            }

            // Fallback: 250ms mtime polling loop.
            log::info!(
                "Stats watcher: using mtime polling (250ms) on '{}'",
                stats_dir.display()
            );
            let mut last_mtime = std::fs::metadata(&stats_dir).and_then(|m| m.modified()).ok();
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
                                Arc::clone(&stop),
                                notifier.clone(),
                            );
                        }
                    }
                }
            }
        })
        .ok();
}

fn spawn_handle_new_stats_files(
    db: CacheDb,
    stats_dir: PathBuf,
    new_files: Vec<String>,
    auth: Arc<Mutex<SharedAuth>>,
    potential_snapshot: SharedPotentialSnapshot,
    stop: Arc<AtomicBool>,
    notifier: UiNotifier,
) {
    std::thread::Builder::new()
        .name("kovaaks-local-sync".to_string())
        .spawn(move || {
            if stop.load(Ordering::Relaxed) {
                return;
            }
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
            //    aborted restarts before syncing scores to KovaaK's API.
            let mut parsed_new: Vec<(String, String, i64, chrono::NaiveDateTime, Option<crate::stats::CsvRunMetrics>)> =
                Vec::new();
            for fname in &new_files {
                let Some((sname, _, dt)) = parse_stats_filename(fname) else {
                    continue;
                };
                let Ok(Some((lid, entries))) = db.find_lid_and_entries_by_name(&sname) else {
                    continue;
                };
                let fpath = stats_dir.join(fname);
                let mut metrics_opt = None;
                for _ in 0..3 {
                    if let Some(m) = read_run_metrics_from_csv(&fpath) {
                        metrics_opt = Some(m);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                parsed_new.push((lid, sname, entries, dt, metrics_opt));
            }

            let min_entries = auth
                .lock()
                .map(|a| a.min_entries)
                .unwrap_or(crate::constants::MIN_ENTRIES);
            let local_stats = refresh_local_stats_in_db(&db, &stats_dir);

            let mut lids_to_update: HashMap<String, (String, i64, f64)> = HashMap::new();
            for (lid, sname, entries, dt, metrics_opt) in parsed_new {
                if let Some(ref metrics) = metrics_opt {
                    let known_best = local_stats.get(&sname).and_then(|s| s.best_score);
                    if is_aborted_run(metrics, None, dt, known_best) {
                        log::debug!("Auto-sync: skipping aborted restart for '{sname}'");
                        continue;
                    }
                }
                let expected = metrics_opt.map(|m| m.score).unwrap_or(-999_999.0);
                lids_to_update
                    .entry(lid)
                    .and_modify(|(_, _, prev)| *prev = prev.max(expected))
                    .or_insert((sname, entries, expected));
            }

            // Capture pre-update Potential & expected percentile snapshot before pushing DataReloaded.
            let pre_play_map: HashMap<String, (i64, f64)> = potential_snapshot
                .read()
                .map(|snap| {
                    lids_to_update
                        .keys()
                        .filter_map(|lid| snap.get(lid).copied().map(|v| (lid.clone(), v)))
                        .collect()
                })
                .unwrap_or_default();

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

            if lids_to_update.is_empty() || stop.load(Ordering::Relaxed) {
                return;
            }

            // Wait ~1s for KovaaK's client to upload the score to its leaderboard server.
            std::thread::sleep(Duration::from_secs(1));
            if stop.load(Ordering::Relaxed) {
                return;
            }

            let username = {
                let guard = auth.lock().unwrap_or_else(|e| e.into_inner());
                guard.username.trim().to_string()
            };

            let Ok(client) = shared_http_client() else {
                return;
            };

            let mut token = match acquire_jwt_token(client, &auth, None, &stop) {
                Ok(Some(tok)) => Some(tok),
                Ok(None) => {
                    log::info!(
                        "Auto-sync: Local run detected, but cannot fetch API scores (not logged in)."
                    );
                    return;
                }
                Err(ApiError::Cancelled) => return,
                Err(err) => {
                    log::debug!("Failed silent login during stats sync: {err}");
                    return;
                }
            };

            let burst_since = (Local::now().naive_local() - chrono::Duration::minutes(30))
                .format("%Y-%m-%dT%H:%M:%S")
                .to_string();

            let mut updated = false;
            let mut latest_feedback_event = None;
            for (lid, (sname, entries, expected_score)) in lids_to_update {
                let max_attempts = 5;
                for attempt in 0..max_attempts {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    let Some(ref tok) = token else { break };
                    match kovaaks_get_friends_scores_parsed(
                        client,
                        tok,
                        &username,
                        &lid,
                        Duration::from_secs(10),
                        2,
                        &stop,
                        true,
                    ) {
                        Ok((user, friends)) => {
                            let mut target_met = true;
                            if expected_score > -999_999.0 {
                                match &user {
                                    None => target_met = false,
                                    Some(u) => {
                                        let clean =
                                            u.score.replace(',', "").trim_end_matches('%').to_string();
                                        if let Ok(api_score) = clean.parse::<f64>()
                                            && api_score < expected_score - 0.001
                                        {
                                            target_met = false;
                                        }
                                    }
                                }
                            }
                            if target_met || attempt == max_attempts - 1 {
                                let (burst_runs, burst_dur) = db
                                    .summarize_recent_burst(&sname, &burst_since)
                                    .unwrap_or((1, None));
                                let pre = pre_play_map.get(&lid).copied();
                                let mut ctx_map = HashMap::with_capacity(1);
                                ctx_map.insert(
                                    lid.clone(),
                                    ScoreEventContext {
                                        potential_before: pre.map(|(p, _)| p),
                                        expected_pct_before: pre.map(|(_, e)| e),
                                        recent_runs_count: burst_runs.max(1),
                                        recent_duration_secs: burst_dur,
                                    },
                                );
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
                                    updated = true;
                                    log::info!("Auto-updated score for {sname}");
                                    if let Some(ev) = recorded.into_iter().last() {
                                        latest_feedback_event = Some(ev);
                                    }
                                }
                                break;
                            }
                            let wait = (attempt + 1).min(4) as u64;
                            std::thread::sleep(Duration::from_secs(wait));
                        }
                        Err(ApiError::Cancelled) => return,
                        Err(ApiError::HttpStatus { status: 429, .. }) => {
                            log::info!(
                                "Auto-sync deferred for lid={lid} after rate limiting; cached scores kept."
                            );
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
                            break;
                        }
                        Err(err) => {
                            log::debug!(
                                "Failed auto-update for lid={lid} on attempt {}/{max_attempts}: {err}",
                                attempt + 1
                            );
                            let wait = (attempt + 1).min(4) as u64;
                            std::thread::sleep(Duration::from_secs(wait));
                        }
                    }
                }
            }

            if updated && !stop.load(Ordering::Relaxed) {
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
                // Emit RunSyncedFeedback AFTER DataReloaded so the GUI has rebuilt
                // fresh Potential & rank rows before Smart Autoplay decides Stay vs Rotate.
                if let Some(ev) = latest_feedback_event {
                    let analytics = load_analytics_snapshot(&db);
                    notifier.send(WorkerEvent::RunSyncedFeedback {
                        event: ev,
                        analytics,
                    });
                }
            }
        })
        .ok();
}
