//! Background workers: startup loading, full dataset/score fetch, CSV file watcher,
//! local score auto-sync, next-rank lookup, and zombie verification.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};

use crate::api::{
    ApiError, DatasetDownload, build_http_client, download_and_merge_history_to_db,
    download_scenarios_to_db, fetch_all_scenarios_fallback, get_next_leaderboard_position_points,
    is_cancelled, is_scenario_downloaded, is_scenario_zombie, kovaaks_get_friends_scores,
    kovaaks_login, parse_leaderboard_entries,
};
use crate::config::{AppConfig, save_config};
use crate::constants::API_FETCH_WORKERS;
use crate::credentials::{CredentialStorage, CredentialStore, NativeCredentialStore};
use crate::db::{CacheDb, CachedNextRank, FriendScore, ScenarioRecord, ScoreRecord, UserScore};
use crate::logging::{log_memory, release_unused_memory};
use crate::paths::expand_user_path;
use crate::scoring::{format_with_commas, normalize_scenario_name};
use crate::stats::{
    LocalScenarioStats, list_stats_files, parse_local_stats_incremental, parse_stats_filename,
    read_score_from_csv,
};

#[derive(Debug)]
pub enum WorkerEvent {
    StartupComplete {
        scenarios: Vec<ScenarioRecord>,
        scores: HashMap<String, ScoreRecord>,
        local_stats: HashMap<String, LocalScenarioStats>,
        zombies: HashSet<String>,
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

#[derive(Clone)]
pub struct UiNotifier {
    tx: Sender<WorkerEvent>,
    repaint: Arc<dyn Fn() + Send + Sync>,
}

impl UiNotifier {
    pub fn new(tx: Sender<WorkerEvent>, repaint: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self { tx, repaint }
    }

    pub fn send(&self, event: WorkerEvent) {
        let _ = self.tx.send(event);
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

/// Shared helper to load local stats incrementally and persist any newly parsed CSV files.
pub fn refresh_local_stats_in_db(
    db: &CacheDb,
    stats_dir: &Path,
) -> HashMap<String, LocalScenarioStats> {
    let (mut records, mut known_files) = db.load_local_stats_cache().unwrap_or_default();
    let update = parse_local_stats_incremental(stats_dir, &mut records, &mut known_files, None);
    if (!update.updated_records.is_empty() || !update.newly_parsed_files.is_empty())
        && let Err(err) =
            db.save_local_stats_delta(&update.updated_records, &update.newly_parsed_files)
    {
        log::warn!("Could not persist local stats delta: {err}");
    }
    update.stats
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

            notifier.send(WorkerEvent::StartupComplete {
                scenarios,
                scores,
                local_stats,
                zombies,
                global_points,
                next_rank,
                password,
                cred_storage,
                cred_message,
                cred_warning,
                legacy_migration_pending,
                status_msg,
            });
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
            let global_points = db.compute_global_points().unwrap_or(0);
            notifier.send(WorkerEvent::DataReloaded {
                scenarios,
                scores,
                local_stats,
                zombies,
                global_points,
            });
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

/// Full background refresh worker: GitHub scenarios + history (or API fallback), login,
/// and 4-worker friends score fetching with batched SQLite commits.
#[allow(clippy::too_many_arguments)]
pub fn spawn_fetch_all(
    db: CacheDb,
    config: AppConfig,
    username: String,
    password: String,
    cancel: Arc<AtomicBool>,
    notifier: UiNotifier,
) {
    std::thread::Builder::new()
        .name("kovaaks-fetch-all".to_string())
        .spawn(move || {
            let mut updated_etags = config.last_etags.clone();
            let mut jwt_token: Option<String> = None;
            let mut session_expired = false;
            let stats_dir = expand_user_path(&config.effective_stats_dir());

            let emit_reload = || {
                let local_stats = refresh_local_stats_in_db(&db, &stats_dir);
                let (scenarios, scores) = db
                    .load_filtered_scenarios_and_scores(config.min_entries)
                    .unwrap_or_default();
                let zombies = db.load_zombies().unwrap_or_default();
                let global_points = db.compute_global_points().unwrap_or(0);
                notifier.send(WorkerEvent::DataReloaded {
                    scenarios,
                    scores,
                    local_stats,
                    zombies,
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

                let client = build_http_client()?;
                let etag_sc = db.get_meta("etag:scenarios.json.gz").ok().flatten();
                let lm_sc = db.get_meta("lm:scenarios.json.gz").ok().flatten();

                // 1. Stream scenarios.json.gz directly into SQLite (releases immediately).
                notifier.progress(0.01, 1.0, false);
                let mut have_scenarios = false;
                match download_scenarios_to_db(
                    &client,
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
                match download_and_merge_history_to_db(
                    &client,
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

                // 3. API fallback if GitHub scenarios failed and cache is empty.
                if !have_scenarios {
                    if is_cancelled(&cancel) {
                        return Err(ApiError::Cancelled);
                    }
                    notifier.status("Fetching scenarios (API fallback)...");
                    let fallback = fetch_all_scenarios_fallback(
                        &client,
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
                }

                // 4. Record current hourly history points for filtered scenarios.
                let filtered = db.load_filtered_scenarios_and_scores(config.min_entries)?.0;
                let history_inputs: Vec<(String, i64)> =
                    filtered.iter().map(|s| (s.lid.clone(), s.entries)).collect();
                let _ = db.record_history_points(&history_inputs, None);
                let total_to_fetch = filtered.len();
                let lids_to_fetch: Vec<String> = filtered.into_iter().map(|s| s.lid).collect();
                notifier.progress(0.22, 1.0, false);

                if is_cancelled(&cancel) {
                    return Err(ApiError::Cancelled);
                }

                // 5. Login to KovaaKs.
                if !password.is_empty() && !username.is_empty() {
                    notifier.status("Logging in to KovaaKs...");
                    match kovaaks_login(&client, &username, &password, &cancel) {
                        Ok(tok) => {
                            jwt_token = Some(tok);
                            notifier.progress(0.25, 1.0, false);
                        }
                        Err(ApiError::Cancelled) => return Err(ApiError::Cancelled),
                        Err(err) => {
                            log::warn!("Login failed, skipping score fetch: {err}");
                            notifier.status("Login failed - showing scenario list only.");
                            notifier.progress(0.25, 1.0, false);
                        }
                    }
                }

                if jwt_token.is_none() {
                    emit_reload();
                    return Ok(format!(
                        "Done (Scenario list updated) - {total_to_fetch} scenarios."
                    ));
                }

                if total_to_fetch == 0 {
                    emit_reload();
                    return Ok("Done - 0 scenarios matching filter.".to_string());
                }

                notifier.status(format!(
                    "Fetching scores for {total_to_fetch} scenarios (0 cached)..."
                ));
                emit_reload();

                // 6. Parallel 4-worker score fetch with bounded cursor & batched SQLite commits.
                let token_str = jwt_token.as_deref().unwrap_or("");
                let cursor = AtomicUsize::new(0);
                let completed = AtomicUsize::new(0);
                let errors = AtomicUsize::new(0);
                let expired = AtomicBool::new(false);
                type ScoreBatchItem = (String, Option<UserScore>, Vec<FriendScore>);
                struct EtaTracker {
                    started: Instant,
                    window: Vec<(usize, Instant)>,
                    last_flush: Instant,
                }
                let pending_batch: Mutex<Vec<ScoreBatchItem>> = Mutex::new(Vec::new());
                let eta_state = Mutex::new(EtaTracker {
                    started: Instant::now(),
                    window: Vec::new(),
                    last_flush: Instant::now(),
                });

                std::thread::scope(|scope| {
                    for _ in 0..API_FETCH_WORKERS {
                        scope.spawn(|| loop {
                            if is_cancelled(&cancel) || expired.load(Ordering::Relaxed) {
                                break;
                            }
                            let idx = cursor.fetch_add(1, Ordering::Relaxed);
                            if idx >= lids_to_fetch.len() {
                                break;
                            }
                            let lid = &lids_to_fetch[idx];
                            match kovaaks_get_friends_scores(
                                &client,
                                token_str,
                                lid,
                                Duration::from_secs(30),
                                2,
                                &cancel,
                            ) {
                                Ok(entries) => {
                                    if is_cancelled(&cancel) {
                                        break;
                                    }
                                    let (user, friends) =
                                        parse_leaderboard_entries(&entries, &username);
                                    let flush_now = {
                                        let mut batch =
                                            pending_batch.lock().unwrap_or_else(|e| e.into_inner());
                                        batch.push((lid.clone(), user, friends));
                                        if batch.len() >= 25 {
                                            Some(std::mem::take(&mut *batch))
                                        } else {
                                            None
                                        }
                                    };
                                    if let Some(to_save) = flush_now
                                        && let Err(err) = db.upsert_scores_batch(&to_save)
                                    {
                                        log::warn!("Could not save score batch: {err}");
                                    }

                                    let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
                                    if (done.is_multiple_of(20) || done == total_to_fetch)
                                        && !is_cancelled(&cancel)
                                    {
                                        let errs = errors.load(Ordering::Relaxed);
                                        let (eta_str, should_flush_time) = {
                                            let mut st = eta_state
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
                                            let eta = if m > 0 {
                                                format!("{m}m{s:02}s")
                                            } else {
                                                format!("{s}s")
                                            };
                                            let flush_t = now.duration_since(st.last_flush)
                                                >= Duration::from_secs(5);
                                            if flush_t {
                                                st.last_flush = now;
                                            }
                                            (eta, flush_t)
                                        };
                                        if should_flush_time || done.is_multiple_of(100) {
                                            let to_save = {
                                                let mut batch = pending_batch
                                                    .lock()
                                                    .unwrap_or_else(|e| e.into_inner());
                                                std::mem::take(&mut *batch)
                                            };
                                            if !to_save.is_empty() {
                                                let _ = db.upsert_scores_batch(&to_save);
                                            }
                                            if done.is_multiple_of(100) && !is_cancelled(&cancel) {
                                                emit_reload();
                                            }
                                        }
                                        notifier.status(format!(
                                            "Fetching scores... {done}/{total_to_fetch} (0 cached, {errs} errors) - ETA {eta_str}"
                                        ));
                                        notifier.progress(
                                            (0.25
                                                + 0.75 * (done as f32 / total_to_fetch as f32))
                                                .min(1.0),
                                            1.0,
                                            false,
                                        );
                                    }
                                }
                                Err(ApiError::Cancelled) => break,
                                Err(ApiError::HttpStatus { status: 401, .. }) => {
                                    expired.store(true, Ordering::Relaxed);
                                    break;
                                }
                                Err(_) => {
                                    errors.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        });
                    }
                });

                // Always flush any remaining accepted scores before exiting.
                let leftover = pending_batch
                    .into_inner()
                    .unwrap_or_default();
                if !leftover.is_empty() {
                    let _ = db.upsert_scores_batch(&leftover);
                }

                if is_cancelled(&cancel) {
                    return Err(ApiError::Cancelled);
                }
                if expired.load(Ordering::Relaxed) {
                    session_expired = true;
                    jwt_token = None;
                    return Ok("Session expired - progress saved. Try again.".to_string());
                }

                Ok(format!(
                    "Fetch complete with {} errors.",
                    errors.load(Ordering::Relaxed)
                ))
            })();

            release_unused_memory();
            log_memory("fetch finished");
            emit_reload();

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

            let Ok(client) = build_http_client() else {
                return;
            };
            match get_next_leaderboard_position_points(
                &client,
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
            let Ok(client) = build_http_client() else {
                return;
            };
            let norm = normalize_scenario_name(&scenario_name);
            let mut zombie = is_scenario_zombie(&client, &scenario_name, &stats_dir, &cached_zombies);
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

/// Shared credential snapshot read by the background local-score auto-sync worker.
#[derive(Clone, Default)]
pub struct SharedAuth {
    pub username: String,
    pub password: String,
    pub jwt_token: Option<String>,
    pub min_entries: u32,
}

/// Start a native OS file watcher (`notify`: inotify / ReadDirectoryChangesW) with 250ms polling fallback.
pub fn spawn_stats_watcher(
    db: CacheDb,
    stats_dir: PathBuf,
    auth: Arc<Mutex<SharedAuth>>,
    stop: Arc<AtomicBool>,
    notifier: UiNotifier,
) {
    std::thread::Builder::new()
        .name("kovaaks-stats-watcher".to_string())
        .spawn(move || {
            let mut known_observed = list_stats_files(&stats_dir).unwrap_or_default();

            // Check if any files exist on disk that weren't parsed yet.
            let (_, cached_known) = db.load_local_stats_cache().unwrap_or_default();
            let initial_new: Vec<String> = known_observed
                .difference(&cached_known)
                .cloned()
                .collect();
            if !initial_new.is_empty() {
                spawn_handle_new_stats_files(
                    db.clone(),
                    stats_dir.clone(),
                    initial_new,
                    Arc::clone(&auth),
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

            // 2. Parse scores from new CSVs with short retries for in-progress writes.
            let mut lids_to_update: HashMap<String, (String, f64)> = HashMap::new();
            for fname in &new_files {
                let Some((sname, _, _)) = parse_stats_filename(fname) else {
                    continue;
                };
                let Ok(Some(lid)) = db.find_lid_by_name(&sname) else {
                    continue;
                };
                let fpath = stats_dir.join(fname);
                let mut score_val = None;
                for _ in 0..3 {
                    if let Some(v) = read_score_from_csv(&fpath) {
                        score_val = Some(v);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                let expected = score_val.unwrap_or(-999_999.0);
                lids_to_update
                    .entry(lid)
                    .and_modify(|(_, prev)| *prev = prev.max(expected))
                    .or_insert((sname, expected));
            }

            // Refresh local stats in SQLite & push immediate table update.
            let min_entries = auth
                .lock()
                .map(|a| a.min_entries)
                .unwrap_or(crate::constants::MIN_ENTRIES);
            let local_stats = refresh_local_stats_in_db(&db, &stats_dir);
            let (scenarios, scores) = db
                .load_filtered_scenarios_and_scores(min_entries)
                .unwrap_or_default();
            let zombies = db.load_zombies().unwrap_or_default();
            let global_points = db.compute_global_points().unwrap_or(0);
            notifier.send(WorkerEvent::DataReloaded {
                scenarios,
                scores,
                local_stats,
                zombies,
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

            let (username, password, mut token) = {
                let guard = auth.lock().unwrap_or_else(|e| e.into_inner());
                (
                    guard.username.trim().to_string(),
                    guard.password.clone(),
                    guard.jwt_token.clone(),
                )
            };

            let Ok(client) = build_http_client() else {
                return;
            };

            if token.is_none() {
                if username.is_empty() || password.is_empty() {
                    log::info!(
                        "Auto-sync: Local run detected, but cannot fetch API scores (not logged in)."
                    );
                    return;
                }
                match kovaaks_login(&client, &username, &password, &stop) {
                    Ok(tok) => {
                        if let Ok(mut guard) = auth.lock() {
                            guard.jwt_token = Some(tok.clone());
                        }
                        token = Some(tok);
                    }
                    Err(err) => {
                        log::debug!("Failed silent login during stats sync: {err}");
                        return;
                    }
                }
            }

            let mut updated = false;
            for (lid, (sname, expected_score)) in lids_to_update {
                let max_attempts = 5;
                for attempt in 0..max_attempts {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    let Some(ref tok) = token else { break };
                    match kovaaks_get_friends_scores(
                        &client,
                        tok,
                        &lid,
                        Duration::from_secs(10),
                        2,
                        &stop,
                    ) {
                        Ok(entries) => {
                            let (user, friends) = parse_leaderboard_entries(&entries, &username);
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
                                if db
                                    .upsert_scores_batch(&[(lid.clone(), user, friends)])
                                    .is_ok()
                                {
                                    updated = true;
                                    log::info!("Auto-updated score for {sname}");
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
                            if !username.is_empty() && !password.is_empty()
                                && let Ok(new_tok) =
                                    kovaaks_login(&client, &username, &password, &stop)
                            {
                                if let Ok(mut guard) = auth.lock() {
                                    guard.jwt_token = Some(new_tok.clone());
                                }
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
                let global_points = db.compute_global_points().unwrap_or(0);
                notifier.send(WorkerEvent::DataReloaded {
                    scenarios,
                    scores,
                    local_stats,
                    zombies,
                    global_points,
                });
            }
        })
        .ok();
}
