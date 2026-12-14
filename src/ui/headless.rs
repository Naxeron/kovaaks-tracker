//! Headless construction, rich demo fixtures, read-only data loading, and view presets
//! for rendering `KovaaksApp` without spawning an OS window (e.g. via `egui_kittest`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use chrono::{Duration as ChronoDuration, Local, NaiveDate, NaiveDateTime};

use super::{
    ActiveTab, AutoplayScope, KovaaksApp, LoginModalState, SettingsModalState, analytics,
    benchmarks, theme, twin,
};
use crate::audio::AudioCuePlayer;
use crate::benchmarks::{
    BenchmarkApiCategory, BenchmarkDefinition, BenchmarkOpportunityReport, BenchmarkRankHistory,
    BenchmarkRankMeta, BenchmarkScenarioDef, BenchmarkTaxonomy, KovaaksCatalogBenchmark,
    ScenarioTopMeta, bundled_starter_benchmarks, compute_sensitivity_distribution,
    load_all_benchmark_profiles, load_kovaaks_catalog_cache,
};
use crate::config::{AppConfig, load_config};
use crate::constants::ALL_COLUMNS;
use crate::credentials::CredentialStorage;
use crate::db::{
    CacheDb, FriendScore, ScenarioRecord, ScoreEventRecord, ScoreRecord, UserScore,
};
use crate::eval::EvalDataset;
use crate::formula_expr::{CompiledFormula, POTENTIAL_FORMULA_FILENAME, load_formula_file};
use crate::logging::log_revision;
use crate::potential::{
    POTENTIAL_PROFILE_FILENAME, POTENTIAL_RULES_FILENAME, PotentialProfile, PotentialRules,
    load_potential_profile, load_potential_rules,
};
use crate::scoring::format_with_commas;
use crate::stats::{LocalScenarioStats, RunHistoryRow};
use crate::table::{FilterState, GlobalStats, NextRankBreakdown};
use crate::twin::{
    GlobalHuntMode, GlobalTwinReport, GlobalTwinRow, HeadToHeadRow, SubtagComparison,
};
use crate::worker::{AnalyticsSnapshot, SharedAuth, TelemetryWorker, UiNotifier};

/// Deterministic anchor timestamp (`2026-12-08T19:44:00Z`) for headless demo snapshots.
///
/// Matches the hardcoded demo score dates (`2026-12-07`), 7-day popularity history
/// (`2026-12-02`..`2026-12-08`), benchmark run history (`2026-11-12`..`2026-12-08`), and
/// activity log timestamps (`19:42`), ensuring byte-identical screenshots across dates and timezones.
pub const DEMO_FIXED_NOW_UNIX: i64 = 1_796_759_040;

fn demo_fixed_now_dt() -> NaiveDateTime {
    NaiveDate::from_ymd_opt(2026, 12, 8)
        .expect("valid fixed demo date")
        .and_hms_opt(19, 44, 0)
        .expect("valid fixed demo time")
}

/// Modal / popup overlay to open in a headless snapshot.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HeadlessModal {
    Login,
    Settings,
    ColumnMenu(Option<egui::Pos2>),
}

/// Composable UI view options for deterministic headless rendering.
#[derive(Debug, Clone)]
pub struct HeadlessViewOptions {
    pub tab: ActiveTab,
    pub inspector_open: bool,
    pub log_open: bool,
    pub modal: Option<HeadlessModal>,
    pub twin_source: twin::TwinSourceTab,
    pub twin_archetype: twin::FriendArchetype,
    pub benchmark_sub_tab: benchmarks::BenchmarkSubTab,
    pub search_query: Option<String>,
    pub selected_scenario: Option<String>,
    pub autoplay_active: bool,
}

impl Default for HeadlessViewOptions {
    fn default() -> Self {
        Self {
            tab: ActiveTab::Tracker,
            inspector_open: false,
            log_open: false,
            modal: None,
            twin_source: twin::TwinSourceTab::Friends,
            twin_archetype: twin::FriendArchetype::Exact,
            benchmark_sub_tab: benchmarks::BenchmarkSubTab::Sheet,
            search_query: None,
            selected_scenario: None,
            autoplay_active: false,
        }
    }
}

impl KovaaksApp {
    /// Apply the application's dark theme and fonts to a headless `egui::Context`.
    ///
    /// Disables cursor blinking for deterministic PNG snapshots, and optionally turns on
    /// `egui`'s interactive-widget & resize layout debug overlays.
    pub fn apply_headless_theme(ctx: &egui::Context, debug_boxes: bool) {
        theme::apply_theme(ctx);
        #[cfg(not(debug_assertions))]
        let _ = debug_boxes;
        ctx.all_styles_mut(|style| {
            style.visuals.text_cursor.blink = false;
            #[cfg(debug_assertions)]
            if debug_boxes {
                style.debug.show_interactive_widgets = true;
                style.debug.show_expand_width = true;
                style.debug.show_expand_height = true;
                style.debug.show_resize = true;
            }
        });
    }

    /// Construct a deterministic, richly populated `KovaaksApp` backed solely by `scratch_dir`.
    ///
    /// Never reads `data/` or accesses the OS credential store.
    pub fn new_headless_demo(scratch_dir: &Path) -> Self {
        let mut config = AppConfig {
            username: "naxeron".to_string(),
            min_entries: 100,
            always_show_total_points: true,
            ..Default::default()
        };
        config.auto_refresh = false;

        let mut app = Self::new_headless_shell(
            scratch_dir,
            config,
            PotentialProfile::default(),
            None,
            None,
            PotentialRules::default(),
        );

        let now_dt = demo_fixed_now_dt();
        let now_unix = DEMO_FIXED_NOW_UNIX;
        app.fixed_now_unix = Some(now_unix);
        app.last_run_feedback_at = Some(now_unix - 120);

        let demo_scenarios = build_demo_scenarios();
        let demo_scores = build_demo_scores();
        let demo_local_stats = build_demo_local_stats(now_dt);
        let demo_events = build_demo_score_events(now_unix);
        let demo_global_twins = build_demo_global_twin_report();

        let global_points: i64 = demo_scenarios
            .iter()
            .filter_map(|s| {
                demo_scores.get(&s.lid).and_then(|sc| sc.user.as_ref()).map(|u| {
                    if s.entries >= 1 && u.rank >= 1 && u.rank <= s.entries {
                        s.entries - u.rank + 1
                    } else {
                        0
                    }
                })
            })
            .sum();

        app.scenarios = demo_scenarios;
        app.scores = demo_scores;
        app.local_stats = demo_local_stats;
        app.global_points_sum = global_points;
        app.cred_storage = CredentialStorage::Saved;
        app.cred_message = CredentialStorage::Saved.default_message().to_string();
        app.next_rank_target_points = Some((global_points + 1_840) as f64);
        app.next_rank_display = format!("+{} (#384)", format_with_commas(1_840));
        app.analytics = AnalyticsSnapshot {
            local_run_events: demo_events,
            session_runs_24h: 19,
            session_duration_secs_24h: 24.0 * 60.0,
        };
        app.global_twin_report = Some(demo_global_twins);
        app.twin_ui_state.selected_global = Some("viscose_aim".to_string());

        // Populate realistic Voltaic S5 Advanced (#460) & Intermediate (#458) definitions plus
        // sample catalog entries so Benchmarks (Sheet, Potential, Easy Wins, History, Radar) and
        // Inspector membership badges render rich synced + unsynced rankings with zero network calls.
        app.benchmark_definitions.insert(460, build_demo_vt_s5_advanced_def());
        app.benchmark_definitions.insert(458, build_demo_vt_s5_inter_def());
        app.benchmark_catalog = Some(build_demo_benchmark_catalog());
        app.benchmarks_ui_state.selected_benchmark_idx = 0; // Voltaic S5
        app.benchmarks_ui_state.selected_difficulty_idx = 2; // Advanced
        app.benchmarks_ui_state.compare_friend = Some("RiddBTW".to_string());
        app.benchmark_rank_history_bid = Some(460);
        app.benchmark_rank_history_runs = build_demo_benchmark_runs();

        app.status_text = format!("Loaded cache - {} scenarios (demo fixture)", app.scenarios.len());
        app.progress_current = 1.0;
        app.progress_total = 1.0;
        app.progress_indeterminate = false;
        app.log_cached_rev = log_revision();
        app.log_cached_text = [
            "[19:42:01] INFO  Loaded cache - 30 scenarios (demo fixture)",
            "[19:42:02] INFO  Computed Potential scores for 30 scenarios (curve R² = 0.89)",
            "[19:42:04] INFO  Local stats indexed: 14 scenarios, 19 clean runs in last 24h",
            "[19:42:09] INFO  Synced run: 1w4ts reload -> 114.0 (#312 / 84,500, +418 pts)",
            "[19:42:14] INFO  Autoplay policy ready (climb preset: Balanced)",
        ]
        .join("\n");

        app.rebuild_rows();
        app.ensure_friend_twin_report();

        // Pre-select the top-potential scenario with synthetic 7-day popularity history
        // so opening the Inspector immediately renders its history chart and breakdown.
        if let Some(&first_idx) = app.filtered_indices.first()
            && let Some(row) = app.all_rows.get(first_idx)
        {
            let name = row.scenario_name.clone();
            let lid = row.lid.clone();
            let entries = row.entries;
            app.selected_scenario = Some(name);
            app.populate_demo_inspector_metadata(&lid, entries);
        }

        app
    }

    fn populate_demo_inspector_metadata(&mut self, lid: &str, entries: i64) {
        let base = (entries.max(500) as u32).saturating_sub(240);
        let now_unix = self.fixed_now_unix.unwrap_or(DEMO_FIXED_NOW_UNIX);
        self.selected_history_lid = Some(lid.to_string());
        self.selected_history_points = vec![
            ("2026-12-02T00:00:00Z".to_string(), base),
            ("2026-12-03T00:00:00Z".to_string(), base + 34),
            ("2026-12-04T00:00:00Z".to_string(), base + 78),
            ("2026-12-05T00:00:00Z".to_string(), base + 115),
            ("2026-12-06T00:00:00Z".to_string(), base + 162),
            ("2026-12-07T00:00:00Z".to_string(), base + 205),
            ("2026-12-08T00:00:00Z".to_string(), base + 240),
        ];
        self.selected_top_meta_lid = Some(lid.to_string());
        self.selected_top_meta = Some(ScenarioTopMeta {
            lid: lid.to_string(),
            fetched_at: now_unix,
            total_entries: entries,
            sens: compute_sensitivity_distribution(
                &[
                    22.0, 25.5, 28.0, 30.2, 31.5, 33.0, 34.5, 36.0, 37.5, 39.0, 41.0, 44.0,
                    48.5, 52.0, 56.0, 62.0,
                ],
                &[103.0, 103.0, 106.0, 110.0],
                &[360.0, 480.0, 540.0, 620.0],
            ),
            top_players: Vec::new(),
            score_anchors: Some([168.0, 159.0, 154.0, 149.0, 144.0]),
        });
    }

    /// Polish demo-fixture presentation strings for public README screenshots.
    ///
    /// Removes the internal `(demo fixture)` status suffix, aligns the bottom-right last-run
    /// chip with the table's `#4,820` rank for `1w4ts reload`, and selects `1w4ts reload` so the
    /// Scenario Inspector showcases local run stats, benchmark tags, popularity, and sensitivity.
    pub fn apply_readme_polish(&mut self) {
        self.status_text = format!("Loaded cache - {} scenarios", self.scenarios.len());
        self.last_run_feedback = Some((
            "1w4ts reload: #4,820 (+418 pts)".to_string(),
            theme::AUTOPLAY_GREEN,
        ));
        self.last_run_feedback_scenario = Some("1w4ts reload".to_string());
        self.last_run_feedback_at = Some(self.effective_now_unix() - 120);
        if let Some((name, lid, entries)) = self
            .all_rows
            .iter()
            .find(|r| r.scenario_name.eq_ignore_ascii_case("1w4ts reload"))
            .map(|r| (r.scenario_name.clone(), r.lid.clone(), r.entries))
        {
            self.selected_scenario = Some(name);
            self.populate_demo_inspector_metadata(&lid, entries);
        }
    }

    /// Construct a headless `KovaaksApp` loaded **strictly read-only** from `source_data_dir`
    /// while isolating all writable state (scratch SQLite/config/telemetry) inside `scratch_dir`.
    ///
    /// Never modifies `source_data_dir` and never accesses the OS credential store.
    pub fn new_headless_from_data_dir(
        source_data_dir: &Path,
        scratch_dir: &Path,
    ) -> Result<Self, String> {
        let loaded = load_config(source_data_dir);
        let mut config = loaded.config;
        config.auto_refresh = false;
        let hidden_scenarios = config.hidden_set();

        let profile_path = source_data_dir.join(POTENTIAL_PROFILE_FILENAME);
        let formula_path = source_data_dir.join(POTENTIAL_FORMULA_FILENAME);
        let rules_path = source_data_dir.join(POTENTIAL_RULES_FILENAME);
        let potential_profile = load_potential_profile(&profile_path).unwrap_or_default();
        let (potential_formula, formula_error) = match load_formula_file(&formula_path) {
            Ok(opt) => (opt.map(Arc::new), None),
            Err(err) => (None, Some(err)),
        };
        let potential_rules = load_potential_rules(&rules_path).unwrap_or_default();

        let source_db_path = source_data_dir.join("cache.sqlite");
        let dataset = EvalDataset::load_readonly(
            &source_db_path,
            config.min_entries,
            hidden_scenarios.clone(),
        )?;
        let ro_db = CacheDb::open_readonly(&source_db_path);
        let global_points = ro_db.compute_global_points_readonly().unwrap_or(0);
        let next_rank = ro_db.load_next_rank_readonly().ok().flatten();
        let since_24h = (Local::now().naive_local() - ChronoDuration::hours(24))
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string();
        let (session_runs_24h, session_duration_secs_24h) = ro_db
            .summarize_session_run_time_readonly(&since_24h)
            .unwrap_or((0, 0.0));

        let mut app = Self::new_headless_shell(
            scratch_dir,
            config,
            potential_profile,
            potential_formula,
            formula_error,
            potential_rules,
        );
        app.hidden_scenarios = hidden_scenarios;
        app.scenarios = dataset.scenarios;
        app.scores = dataset.scores;
        app.local_stats = dataset.local_stats;
        app.zombies = dataset.zombies;
        app.user_played_lids = dataset.user_played_lids;
        app.global_points_sum = global_points;
        app.analytics = AnalyticsSnapshot {
            local_run_events: dataset.local_run_events,
            session_runs_24h,
            session_duration_secs_24h,
        };
        if let Some(nr) = next_rank
            && nr.username == app.config.username.trim()
        {
            let diff = (nr.points - global_points as f64).ceil().max(0.0) as i64;
            app.next_rank_target_points = Some(nr.points);
            app.next_rank_display = format!("+{}", format_with_commas(diff));
        } else {
            app.next_rank_display = "N/A".to_string();
        }
        app.status_text = format!(
            "Loaded cache - {} scenarios (read-only snapshot)",
            app.scenarios.len()
        );
        app.progress_current = 1.0;
        app.progress_total = 1.0;
        app.progress_indeterminate = false;
        app.log_cached_rev = log_revision();
        app.benchmark_profiles = load_all_benchmark_profiles(source_data_dir);
        app.benchmark_definitions = ro_db
            .load_all_benchmark_definitions_readonly()
            .unwrap_or_default();
        app.benchmark_catalog = load_kovaaks_catalog_cache(source_data_dir);
        app.restore_saved_benchmark_selection();
        if let Some((_, _, bid)) = app.active_benchmark_profile_and_diff()
            && let Some(def) = app.benchmark_definitions.get(&bid)
        {
            let names: Vec<String> = def
                .categories
                .iter()
                .flat_map(|c| c.scenarios.iter().map(|s| s.name.clone()))
                .collect();
            app.benchmark_rank_history_bid = Some(bid);
            app.benchmark_rank_history_runs = ro_db
                .load_run_history_for_scenarios_readonly(&names)
                .unwrap_or_default();
        }

        app.rebuild_rows();
        app.ensure_friend_twin_report();

        // Populate history synchronously for the top visible row using the read-only handle.
        if let Some(&first_idx) = app.filtered_indices.first()
            && let Some(row) = app.all_rows.get(first_idx)
        {
            let name = row.scenario_name.clone();
            let lid = row.lid.clone();
            app.selected_scenario = Some(name);
            app.selected_history_lid = Some(lid.clone());
            app.selected_history_points = ro_db
                .load_scenario_history_readonly(&lid)
                .unwrap_or_default();
            app.selected_top_meta_lid = Some(lid.clone());
            app.selected_top_meta = ro_db
                .load_scenario_top_meta_readonly(&lid)
                .ok()
                .flatten();
        }

        Ok(app)
    }

    /// Apply high-level view presets (tab, modals, inspector, search, twin sub-view, etc.).
    pub fn apply_headless_view(&mut self, opts: &HeadlessViewOptions) {
        self.active_tab = opts.tab;
        self.inspector_open = opts.inspector_open;
        self.log_open = opts.log_open;
        self.twin_ui_state.source = opts.twin_source;
        self.twin_ui_state.friend_archetype = opts.twin_archetype;
        self.benchmarks_ui_state.sub_tab = opts.benchmark_sub_tab;
        self.autoplay_active = opts.autoplay_active;
        if opts.autoplay_active && self.autoplay_current_scenario.is_none() {
            self.autoplay_current_scenario = self.selected_scenario.clone();
            self.autoplay_runs_on_current = 2;
            self.autoplay_dry_runs_on_current = 1;
            self.last_autoplay_decision = Some(
                "Autoplay: dry run 1/3 on current scenario — retry or Skip".to_string(),
            );
        }

        let next_search = opts.search_query.clone().unwrap_or_default();
        if self.filters.search != next_search {
            self.filters.search = next_search;
            self.reapply_filter_and_sort();
        }

        if let Some(ref name) = opts.selected_scenario {
            let matched = self
                .all_rows
                .iter()
                .find(|r| r.scenario_name.eq_ignore_ascii_case(name))
                .or_else(|| {
                    let needle = name.to_lowercase();
                    self.all_rows
                        .iter()
                        .find(|r| r.scenario_name.to_lowercase().contains(&needle))
                })
                .map(|r| (r.scenario_name.clone(), r.lid.clone(), r.entries));
            if let Some((exact_name, lid, entries)) = matched {
                self.selected_scenario = Some(exact_name);
                if self.fixed_now_unix.is_some() {
                    self.populate_demo_inspector_metadata(&lid, entries);
                } else {
                    self.selected_history_lid = Some(lid);
                }
            }
        }

        // Clear any previous modal state before applying requested modal.
        self.login_modal.open = false;
        self.settings_modal.open = false;
        self.column_menu_pos = None;
        if let Some(modal) = opts.modal {
            match modal {
                HeadlessModal::Login => self.open_login_modal(),
                HeadlessModal::Settings => self.open_settings_modal(),
                HeadlessModal::ColumnMenu(pos) => {
                    self.column_menu_pos = Some(pos.unwrap_or(egui::pos2(360.0, 210.0)));
                }
            }
        }

        if matches!(self.active_tab, ActiveTab::AimerTwin) {
            self.ensure_friend_twin_report();
        }
        if matches!(self.active_tab, ActiveTab::Benchmarks) {
            self.recompute_active_benchmark();
        }
    }

    fn new_headless_shell(
        scratch_dir: &Path,
        config: AppConfig,
        potential_profile: PotentialProfile,
        potential_formula: Option<Arc<CompiledFormula>>,
        formula_error: Option<String>,
        potential_rules: PotentialRules,
    ) -> Self {
        let db = CacheDb::open_at(scratch_dir.join("cache.sqlite"))
            .expect("Could not initialize scratch SQLite cache");
        let (notifier, rx) = UiNotifier::coalescing(Arc::new(|| {}));
        let shared_auth = Arc::new(Mutex::new(SharedAuth {
            username: config.username.clone(),
            password: String::new(),
            jwt_token: None,
            min_entries: config.min_entries,
            autoplay_rotation_deadline_secs: config.autoplay_rotation_deadline_secs,
            login_lock: Arc::new(Mutex::new(())),
        }));
        let telemetry = TelemetryWorker::spawn(db.clone(), scratch_dir.to_path_buf());
        let active_profile_hash = potential_profile.content_hash(
            potential_formula.as_deref().map(CompiledFormula::source),
            (!potential_rules.is_empty()).then_some(&potential_rules),
        );

        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        Self {
            db,
            data_dir: scratch_dir.to_path_buf(),
            config,
            config_path: scratch_dir.join("config.json"),
            profile_path: scratch_dir.join(POTENTIAL_PROFILE_FILENAME),
            formula_path: scratch_dir.join(POTENTIAL_FORMULA_FILENAME),
            potential_profile,
            potential_formula,
            formula_error,
            potential_rules,
            active_profile_hash,
            previous_profile_state: None,
            last_self_saved_profile: None,
            external_reload_banner: None,
            potential_snapshot: Arc::new(RwLock::new(HashMap::new())),
            launch_tracker: Arc::new(RwLock::new(HashMap::new())),
            telemetry,
            hidden_scenarios: HashSet::new(),
            password: String::new(),
            jwt_token: None,
            cred_storage: CredentialStorage::Empty,
            cred_message: String::new(),
            cred_warning: false,
            legacy_migration_pending: false,
            credential_generation: 0,
            shared_auth,
            scenarios: Vec::new(),
            scores: HashMap::new(),
            local_stats: HashMap::new(),
            zombies: HashSet::new(),
            user_played_lids: HashSet::new(),
            global_points_sum: 0,
            all_rows: Vec::new(),
            global_stats: GlobalStats::default(),
            filtered_indices: Vec::new(),
            auto_hidden_cols: vec![false; ALL_COLUMNS.len()],
            filters: FilterState::default(),
            sort_col: 1,
            sort_asc: false,
            selected_scenario: None,
            scroll_to_row_idx: None,
            autoplay_active: false,
            autoplay_scope: AutoplayScope::GlobalTracker,
            autoplay_current_scenario: None,
            autoplay_runs_on_current: 0,
            autoplay_dry_runs_on_current: 0,
            autoplay_recently_finished: VecDeque::new(),
            autoplay_rotation_count: 0,
            last_autoplay_decision: None,
            autoplay_sync_status: None,
            audio_player: AudioCuePlayer::disabled(),
            last_audio_cue: None,
            next_rank_display: String::new(),
            next_rank_target_points: None,
            next_rank_breakdown: NextRankBreakdown::default(),
            rx,
            notifier,
            shutdown: Arc::new(AtomicBool::new(false)),
            fetch_cancel: Arc::new(AtomicBool::new(false)),
            watcher_stop: Arc::new(AtomicBool::new(false)),
            startup_done: true,
            startup_analytics_loaded: true,
            initial_fetch_triggered: true,
            fetch_in_progress: false,
            auto_tune_in_flight: false,
            allow_background_auto_tune: false,
            last_auto_refresh: Instant::now(),
            active_tab: ActiveTab::Tracker,
            analytics: AnalyticsSnapshot::default(),
            opportunity_filter: analytics::OpportunityFilter::All,
            opportunity_logit_x: true,
            twin_cancel: Arc::new(AtomicBool::new(false)),
            twin_hunt_generation: 0,
            twin_ui_state: twin::TwinViewState::default(),
            friend_twin_report: None,
            friend_twin_dirty: true,
            global_twin_report: None,
            global_twin_status: twin::GlobalHuntUiStatus::default(),
            last_run_feedback: Some((
                "1w4ts reload: #312 (+418 pts)".to_string(),
                theme::AUTOPLAY_GREEN,
            )),
            last_run_feedback_scenario: Some("1w4ts reload".to_string()),
            last_run_feedback_at: Some(now_unix - 120),
            help_modal_open: false,
            selected_history_lid: None,
            selected_history_points: Vec::new(),
            selected_top_meta_lid: None,
            selected_top_meta: None,
            selected_top_meta_loading: false,
            selected_top_meta_error: None,
            selected_top_meta_auto_tried_lid: None,
            pending_top_meta_auto_fetch: None,
            allow_auto_network: false,
            benchmark_profiles: bundled_starter_benchmarks(),
            benchmark_definitions: HashMap::new(),
            benchmark_taxonomy: Arc::new(BenchmarkTaxonomy::default()),
            benchmarks_ui_state: benchmarks::BenchmarksViewState::default(),
            evaluated_benchmark: None,
            benchmark_opportunities: BenchmarkOpportunityReport::default(),
            benchmark_rank_history_bid: None,
            benchmark_rank_history_runs: Vec::new(),
            benchmark_rank_history: BenchmarkRankHistory::default(),
            benchmark_catalog: None,
            benchmark_catalog_loading: false,
            benchmark_catalog_auto_attempted: true,
            evxl_catalog_loading: false,
            evxl_catalog_auto_attempted: true,
            benchmark_sens_prefetch_in_progress: false,
            benchmark_sync_in_progress: false,
            benchmark_sync_error: None,
            status_text: String::new(),
            progress_current: 0.0,
            progress_total: 1.0,
            progress_indeterminate: false,
            log_open: false,
            inspector_open: false,
            inspector_model_details_open: false,
            log_cached_rev: 0,
            log_cached_text: String::new(),
            login_modal: LoginModalState::default(),
            settings_modal: SettingsModalState::default(),
            column_menu_pos: None,
            prev_header_widths: HashMap::new(),
            pending_width_save_at: None,
            fixed_now_unix: None,
        }
    }
}

fn build_demo_scenarios() -> Vec<ScenarioRecord> {
    let specs: &[(&str, &str, i64, &str, f64, i64, i64)] = &[
        ("101", "1w4ts reload", 84_500, "Clicking", 14.2, 412, 920_000),
        ("102", "ww3t Voltaic", 61_200, "Clicking", 9.6, 268, 540_000),
        ("103", "Pasu Voltaic Easy", 52_800, "Clicking", 18.4, 310, 610_000),
        ("104", "Popcorn Goated Tracking Invincible", 34_100, "Tracking", 6.1, 118, 290_000),
        ("105", "Pokeball Frenzy Auto 1w4ts", 29_400, "Clicking", 11.0, 145, 315_000),
        ("106", "Tile Frenzy 180", 96_000, "Clicking", 4.5, 290, 1_120_000),
        ("107", "Reflex Flick - Fair", 24_700, "Clicking", -1.4, 52, 188_000),
        ("108", "B180T Voltaic", 43_600, "Switching", 12.8, 215, 420_000),
        ("109", "Smoothbot Voltaic", 48_900, "Tracking", 16.5, 284, 510_000),
        ("110", "Air Angelic 4 Voltaic", 39_200, "Tracking", 8.9, 174, 395_000),
        ("111", "Close Fast Strafes Invincible", 71_400, "Tracking", 3.2, 195, 780_000),
        ("112", "PGTI Voltaic", 31_800, "Tracking", 7.4, 126, 275_000),
        ("113", "voxTargetSwitch Click", 46_300, "Switching", 13.7, 232, 465_000),
        ("114", "devTargetSwitch Goated", 22_900, "Switching", 21.3, 188, 240_000),
        ("115", "VT Smoothsphere Novice S5", 19_400, "Tracking", 26.8, 244, 195_000),
        ("116", "1w2ts smallflicks 60s", 16_200, "Clicking", 15.1, 134, 160_000),
        ("117", "ControlSphere Extra Small", 12_800, "Tracking", 19.2, 112, 132_000),
        ("118", "KinTS NR Extra Small", 9_650, "Switching", 22.0, 96, 98_000),
        ("119", "1w6ts reload v2", 55_400, "Clicking", 10.4, 218, 510_000),
        ("120", "1w5ts Pasu Reload", 33_600, "Clicking", 12.1, 152, 305_000),
        ("121", "VT Pasu Rasp Intermediate", 27_900, "Clicking", 14.8, 164, 280_000),
        ("122", "Smooth Thin Strafes Raspberry", 26_100, "Tracking", 11.7, 138, 248_000),
        ("123", "Centering I 180 no strafes", 41_200, "Tracking", 9.8, 176, 390_000),
        ("124", "Air Nun AIO", 28_500, "Tracking", 7.6, 119, 260_000),
        ("125", "Ground Plaza Voltaic", 44_800, "Tracking", 8.2, 182, 430_000),
        ("126", "patTargetSwitch Small No Reload", 38_400, "Switching", 11.5, 166, 355_000),
        ("127", "psalmTS Voltaic", 30_200, "Switching", 13.4, 148, 290_000),
        ("128", "VT Bounceshot Intermediate", 21_700, "Clicking", 9.1, 102, 198_000),
        ("129", "Pokeball Wide Wall 4t Small", 18_300, "Clicking", 8.4, 88, 172_000),
        ("130", "1wall 6targets small", 78_900, "Clicking", 5.2, 240, 860_000),
    ];

    specs
        .iter()
        .map(|&(lid, name, entries, aim_type, trend, new_24h, plays)| ScenarioRecord {
            lid: lid.to_string(),
            name: name.to_string(),
            entries,
            aim_type: Some(aim_type.to_string()),
            popularity_trend: trend,
            new_entries_24h: new_24h,
            plays,
            top_meta: None,
        })
        .collect()
}

fn build_demo_scores() -> HashMap<String, ScoreRecord> {
    // `(lid, user_rank_opt, user_score, [(friend, rank, score)])`
    // 27 played scenarios shared with 4 friends across diverse subtags so Friend Twins
    // (Exact, Aim-DNA, Nemesis) and Aiming DNA charts all populate richly.
    let rows: &[(&str, Option<(i64, &str)>, &[(&str, i64, &str)])] = &[
        ("101", Some((4_820, "114.0")), &[("MattyOW", 18, "148.0"), ("Viscose", 4_400, "115.0"), ("Bardoz", 2_100, "121.0"), ("RiddBTW", 9_100, "104.0")]),
        ("102", Some((1_920, "132.0")), &[("MattyOW", 22, "164.0"), ("Viscose", 2_050, "131.0"), ("Bardoz", 890, "139.0"), ("RiddBTW", 4_800, "121.0")]),
        ("103", Some((6_450, "76.0")), &[("MattyOW", 45, "106.0"), ("Viscose", 6_100, "77.0"), ("Bardoz", 1_650, "89.0"), ("RiddBTW", 1_900, "88.0")]),
        ("104", Some((890, "2840.5")), &[("MattyOW", 190, "3120.0"), ("Viscose", 960, "2815.0"), ("Bardoz", 5_400, "2190.0"), ("RiddBTW", 2_400, "2520.0")]),
        ("105", Some((2_140, "101.0")), &[("MattyOW", 31, "134.0"), ("Viscose", 2_280, "100.0"), ("Bardoz", 920, "108.0"), ("RiddBTW", 4_100, "93.0")]),
        ("106", Some((14_200, "128.0")), &[("MattyOW", 88, "161.0"), ("Viscose", 13_600, "129.0"), ("Bardoz", 4_800, "142.0"), ("RiddBTW", 6_400, "139.0")]),
        ("107", Some((1_380, "4920.0")), &[("MattyOW", 64, "5610.0"), ("Viscose", 1_510, "4880.0"), ("Bardoz", 620, "5190.0"), ("RiddBTW", 3_950, "4410.0")]),
        ("108", Some((3_850, "79.0")), &[("MattyOW", 112, "98.0"), ("Viscose", 3_620, "80.0"), ("Bardoz", 8_900, "69.0"), ("RiddBTW", 1_450, "86.0")]),
        ("109", Some((1_120, "3410.2")), &[("MattyOW", 95, "3980.0"), ("Viscose", 1_240, "3385.0"), ("Bardoz", 9_400, "2580.0"), ("RiddBTW", 8_200, "2650.0")]),
        ("110", Some((1_650, "884.5")), &[("MattyOW", 74, "942.0"), ("Viscose", 1_590, "886.0"), ("Bardoz", 7_800, "792.0"), ("RiddBTW", 6_800, "804.0")]),
        ("111", Some((2_950, "48.6")), &[("MattyOW", 140, "59.2"), ("Viscose", 3_120, "48.1"), ("Bardoz", 13_400, "40.2"), ("RiddBTW", 9_800, "42.9")]),
        ("112", Some((1_420, "1820.0")), &[("MattyOW", 81, "2340.0"), ("Viscose", 1_360, "1835.0"), ("Bardoz", 6_400, "1410.0"), ("RiddBTW", 3_600, "1595.0")]),
        ("113", Some((5_200, "94.0")), &[("MattyOW", 29, "124.0"), ("Viscose", 4_850, "95.0"), ("Bardoz", 1_900, "103.0"), ("RiddBTW", 1_320, "106.0")]),
        ("114", Some((2_740, "61.0")), &[("MattyOW", 52, "81.0"), ("Viscose", 2_590, "62.0"), ("Bardoz", 980, "68.0"), ("RiddBTW", 890, "69.0")]),
        ("115", None, &[("Viscose", 620, "3140.0"), ("Bardoz", 2_400, "2790.0")]),
        ("116", None, &[("MattyOW", 14, "126.0"), ("Viscose", 980, "94.0")]),
        ("117", Some((680, "74.2")), &[("MattyOW", 36, "87.1"), ("Viscose", 710, "73.9"), ("Bardoz", 3_150, "62.8"), ("RiddBTW", 3_100, "63.1")]),
        ("118", None, &[("Viscose", 540, "58.0"), ("RiddBTW", 410, "60.0")]),
        ("119", Some((3_210, "139.0")), &[("MattyOW", 25, "178.0"), ("Viscose", 3_080, "140.0"), ("Bardoz", 1_180, "149.0"), ("RiddBTW", 6_100, "129.0")]),
        ("120", Some((4_120, "82.0")), &[("MattyOW", 40, "114.0"), ("Viscose", 3_950, "83.0"), ("Bardoz", 1_120, "94.0"), ("RiddBTW", 1_450, "91.0")]),
        ("121", Some((3_640, "71.0")), &[("MattyOW", 33, "98.0"), ("Viscose", 3_490, "72.0"), ("Bardoz", 940, "82.0"), ("RiddBTW", 1_180, "80.0")]),
        ("122", Some((620, "3810.0")), &[("MattyOW", 62, "4420.0"), ("Viscose", 670, "3780.0"), ("Bardoz", 5_900, "2860.0"), ("RiddBTW", 4_400, "3040.0")]),
        ("123", Some((940, "54.8")), &[("MattyOW", 78, "63.1"), ("Viscose", 1_010, "54.4"), ("Bardoz", 8_200, "43.6"), ("RiddBTW", 6_900, "45.1")]),
        ("124", Some((1_080, "862.0")), &[("MattyOW", 69, "936.0"), ("Viscose", 1_140, "859.0"), ("Bardoz", 6_100, "780.0"), ("RiddBTW", 5_200, "794.0")]),
        ("125", Some((1_540, "841.2")), &[("MattyOW", 91, "920.5"), ("Viscose", 1_620, "838.0"), ("Bardoz", 8_900, "744.0"), ("RiddBTW", 7_100, "761.0")]),
        ("126", Some((4_250, "98.0")), &[("MattyOW", 48, "128.0"), ("Viscose", 4_010, "99.0"), ("Bardoz", 1_680, "107.0"), ("RiddBTW", 1_420, "109.0")]),
        ("127", Some((3_520, "87.0")), &[("MattyOW", 41, "115.0"), ("Viscose", 3_340, "88.0"), ("Bardoz", 1_310, "96.0"), ("RiddBTW", 1_090, "98.0")]),
        ("128", Some((2_380, "64.0")), &[("MattyOW", 56, "88.0"), ("Viscose", 2_250, "65.0"), ("Bardoz", 840, "73.0"), ("RiddBTW", 1_240, "70.0")]),
        ("129", Some((1_190, "109.0")), &[("MattyOW", 28, "141.0"), ("Viscose", 1_260, "108.0"), ("Bardoz", 610, "116.0"), ("RiddBTW", 2_890, "98.0")]),
        ("130", Some((4_980, "106.0")), &[("MattyOW", 19, "144.0"), ("Viscose", 4_720, "107.0"), ("Bardoz", 1_950, "116.0"), ("RiddBTW", 8_600, "98.0")]),
    ];

    let mut out = HashMap::with_capacity(rows.len());
    for &(lid, user_opt, friends) in rows {
        out.insert(
            lid.to_string(),
            ScoreRecord {
                user: user_opt.map(|(rank, score)| UserScore {
                    rank,
                    score: score.to_string(),
                    date: "2026-12-07T18:30:00Z".to_string(),
                }),
                friends: friends
                    .iter()
                    .map(|&(friend, rank, score)| FriendScore {
                        friend: friend.to_string(),
                        rank,
                        score: score.to_string(),
                        date: "2026-12-06T21:00:00Z".to_string(),
                    })
                    .collect(),
            },
        );
    }
    out
}

fn build_demo_local_stats(now_dt: chrono::NaiveDateTime) -> HashMap<String, LocalScenarioStats> {
    let entries: &[(&str, u32, i64, f64, u32, f64, u32)] = &[
        ("1w4ts reload", 24, 1, 2.4, 2, 114.0, 4),
        ("ww3t Voltaic", 18, 4, 1.8, 1, 132.0, 2),
        ("Pasu Voltaic Easy", 9, 2, 3.1, 0, 76.0, 3),
        ("Popcorn Goated Tracking Invincible", 15, 12, 0.9, 4, 2840.5, 0),
        ("Pokeball Frenzy Auto 1w4ts", 11, 20, 1.5, 3, 101.0, 1),
        ("Smoothbot Voltaic", 32, 3, 2.7, 1, 3410.2, 5),
        ("Air Angelic 4 Voltaic", 14, 18, -0.4, 5, 884.5, 0),
        ("B180T Voltaic", 7, 30, 1.9, 2, 79.0, 1),
        ("voxTargetSwitch Click", 6, 48, 2.2, 1, 94.0, 2),
        ("devTargetSwitch Goated", 5, 72, 3.4, 0, 61.0, 1),
    ];

    let mut map = HashMap::with_capacity(entries.len());
    for &(name, count, hours_ago, trend, runs_since_pb, best, runs_today) in entries {
        map.insert(
            name.to_string(),
            LocalScenarioStats {
                count,
                last_played: now_dt - ChronoDuration::hours(hours_ago),
                trend,
                runs_since_recent_pb: runs_since_pb,
                best_score: Some(best),
                runs_since_pb,
                pb_observations: count.min(6),
                recent_sample_count: count.min(10),
                runs_today,
                median_duration_secs: Some(60.0),
                recent_median_score: Some(best * 0.96),
                clean_recent_scores: vec![best * 0.93, best * 0.95, best * 0.97, best],
                aborted_count: 1,
                recent_cm360: Some(42.0),
            },
        );
    }
    map
}

fn build_demo_score_events(now_unix: i64) -> Vec<ScoreEventRecord> {
    let specs: &[(i64, &str, &str, i64, i64, i64, &str, &str, i64, i64)] = &[
        (120, "101", "1w4ts reload", 84_500, 5_238, 4_820, "111.0", "114.0", 418, 620),
        (540, "103", "Pasu Voltaic Easy", 52_800, 7_110, 6_450, "73.0", "76.0", 660, 790),
        (1_120, "109", "Smoothbot Voltaic", 48_900, 1_360, 1_120, "3342.0", "3410.2", 240, 380),
        (1_850, "113", "voxTargetSwitch Click", 46_300, 5_710, 5_200, "91.0", "94.0", 510, 540),
        (2_900, "102", "ww3t Voltaic", 61_200, 2_015, 1_920, "130.0", "132.0", 95, 290),
        (4_200, "114", "devTargetSwitch Goated", 22_900, 3_080, 2_740, "58.0", "61.0", 340, 410),
        (8_400, "108", "B180T Voltaic", 43_600, 4_040, 3_850, "77.0", "79.0", 190, 310),
        (14_400, "105", "Pokeball Frenzy Auto 1w4ts", 29_400, 2_140, 2_140, "101.0", "101.0", 0, 180),
        (28_800, "110", "Air Angelic 4 Voltaic", 39_200, 1_790, 1_650, "878.0", "884.5", 140, 260),
        (54_000, "107", "Reflex Flick - Fair", 24_700, 1_380, 1_380, "4920.0", "4920.0", 0, 150),
    ];

    specs
        .iter()
        .enumerate()
        .map(
            |(idx, &(secs_ago, lid, name, entries, r_before, r_after, s_before, s_after, delta, pot))| {
                ScoreEventRecord {
                    recorded_at: now_unix - secs_ago,
                    lid: lid.to_string(),
                    scenario_name: name.to_string(),
                    trigger: "local_run".to_string(),
                    entries_before: Some(entries - 12),
                    entries_after: entries,
                    rank_before: Some(r_before),
                    rank_after: r_after,
                    score_before: Some(s_before.to_string()),
                    score_after: s_after.to_string(),
                    climb_points_delta: delta,
                    net_points_delta: delta + 12,
                    potential_before: Some(pot),
                    expected_pct_before: Some((r_before as f64 / entries as f64) * 100.0),
                    recent_runs_count: 1,
                    recent_duration_secs: Some(60.0),
                    profile_hash: Some("demo-profile-v1".to_string()),
                    breakdown_before_json: None,
                    run_filename: Some(format!("demo_run_{idx:02}.csv")),
                    achieved_score: s_after.parse::<f64>().ok(),
                    run_duration_secs: Some(60.0),
                    overhead_secs: Some(9.5),
                    queue_rank_before: Some((idx as u32) + 1),
                    selection_mode: Some(if idx % 2 == 0 {
                        "auto_top".to_string()
                    } else {
                        "manual".to_string()
                    }),
                }
            },
        )
        .collect()
}

fn build_demo_global_twin_report() -> GlobalTwinReport {
    GlobalTwinReport {
        mode: GlobalHuntMode::Exact,
        anchors_scanned: 10,
        unique_players_seen: 428,
        candidates_screened: 24,
        live_verified_count: 6,
        results: vec![
            GlobalTwinRow {
                webapp_username: "viscose_aim".to_string(),
                display_name: "Viscose".to_string(),
                is_friend: true,
                stage1_hits: 9,
                stage1_subtags: 7,
                total_played_reported: 1_240,
                tp_shared: 14,
                tp_dna_cos: Some(0.94),
                live_shared: 12,
                live_subtags_covered: 8,
                live_mean_diff: Some(-0.04),
                live_rmse: Some(0.11),
                live_resid_corr: Some(0.91),
                live_dna_cos: Some(0.95),
                live_exact_score: 94.2,
                live_dna_score: 93.1,
                subtag_comparison: vec![
                    SubtagComparison {
                        tag: "smooth",
                        label: "Smooth / Center",
                        shared_count: 3,
                        user_resid: 0.72,
                        other_resid: 0.68,
                    },
                    SubtagComparison {
                        tag: "reactive",
                        label: "Reactive / Air",
                        shared_count: 2,
                        user_resid: 0.44,
                        other_resid: 0.41,
                    },
                    SubtagComparison {
                        tag: "static_1w",
                        label: "Static (1w/ww)",
                        shared_count: 3,
                        user_resid: -0.18,
                        other_resid: -0.14,
                    },
                    SubtagComparison {
                        tag: "pasu",
                        label: "Pasu / Dynamic",
                        shared_count: 2,
                        user_resid: -0.46,
                        other_resid: -0.42,
                    },
                    SubtagComparison {
                        tag: "ts_switch",
                        label: "Target Switch",
                        shared_count: 2,
                        user_resid: -0.22,
                        other_resid: -0.19,
                    },
                ],
                sample_live_pairs: vec![
                    HeadToHeadRow {
                        lid: "109".to_string(),
                        scenario_name: "Smoothbot Voltaic".to_string(),
                        entries: 48_900,
                        user_rank: 1_120,
                        other_rank: 1_240,
                        user_score: "3410.2".to_string(),
                        other_score: "3385.0".to_string(),
                        logit_gap: 0.11,
                    },
                    HeadToHeadRow {
                        lid: "101".to_string(),
                        scenario_name: "1w4ts reload".to_string(),
                        entries: 84_500,
                        user_rank: 4_820,
                        other_rank: 4_400,
                        user_score: "114.0".to_string(),
                        other_score: "115.0".to_string(),
                        logit_gap: -0.10,
                    },
                    HeadToHeadRow {
                        lid: "110".to_string(),
                        scenario_name: "Air Angelic 4 Voltaic".to_string(),
                        entries: 39_200,
                        user_rank: 1_650,
                        other_rank: 1_590,
                        user_score: "884.5".to_string(),
                        other_score: "886.0".to_string(),
                        logit_gap: -0.04,
                    },
                ],
            },
            GlobalTwinRow {
                webapp_username: "kairu_fps".to_string(),
                display_name: "Kairu".to_string(),
                is_friend: false,
                stage1_hits: 8,
                stage1_subtags: 6,
                total_played_reported: 890,
                tp_shared: 11,
                tp_dna_cos: Some(0.88),
                live_shared: 10,
                live_subtags_covered: 7,
                live_mean_diff: Some(0.12),
                live_rmse: Some(0.24),
                live_resid_corr: Some(0.84),
                live_dna_cos: Some(0.89),
                live_exact_score: 86.4,
                live_dna_score: 87.0,
                subtag_comparison: vec![
                    SubtagComparison {
                        tag: "smooth",
                        label: "Smooth / Center",
                        shared_count: 3,
                        user_resid: 0.72,
                        other_resid: 0.59,
                    },
                    SubtagComparison {
                        tag: "static_1w",
                        label: "Static (1w/ww)",
                        shared_count: 3,
                        user_resid: -0.18,
                        other_resid: -0.25,
                    },
                ],
                sample_live_pairs: vec![HeadToHeadRow {
                    lid: "102".to_string(),
                    scenario_name: "ww3t Voltaic".to_string(),
                    entries: 61_200,
                    user_rank: 1_920,
                    other_rank: 2_190,
                    user_score: "132.0".to_string(),
                    other_score: "130.0".to_string(),
                    logit_gap: 0.14,
                }],
            },
        ],
    }
}

fn build_demo_vt_s5_advanced_def() -> BenchmarkDefinition {
    let ranks = vec![
        BenchmarkRankMeta {
            name: "Grandmaster".to_string(),
            color: "#FFD700".to_string(),
        },
        BenchmarkRankMeta {
            name: "Nova".to_string(),
            color: "#7900FF".to_string(),
        },
        BenchmarkRankMeta {
            name: "Astra".to_string(),
            color: "#FF2262".to_string(),
        },
        BenchmarkRankMeta {
            name: "Celestial".to_string(),
            color: "#24DDD8".to_string(),
        },
    ];

    let mk = |name: &str, lid: &str, maxes: &[f64], score: f64| BenchmarkScenarioDef {
        name: name.to_string(),
        leaderboard_id: lid.to_string(),
        rank_maxes: maxes.to_vec(),
        api_score: Some(score),
        api_leaderboard_rank: Some(240),
    };

    BenchmarkDefinition {
        benchmark_id: 460,
        ranks,
        categories: vec![
            BenchmarkApiCategory {
                name: "Clicking".to_string(),
                scenarios: vec![
                    mk("VT Pasu Advanced S5", "98023", &[910.0, 1020.0, 1110.0, 1240.0], 1068.0),
                    mk("VT Popcorn Advanced S5", "98024", &[360.0, 410.0, 460.0, 520.0], 392.0),
                    mk("1w4ts reload", "101", &[102.0, 112.0, 122.0, 134.0], 114.0),
                    mk("ww3t Voltaic", "102", &[118.0, 130.0, 142.0, 155.0], 132.0),
                    mk("VT Floating Heads Advanced S5", "98027", &[950.0, 1050.0, 1150.0, 1250.0], 1035.0),
                    mk("VT Frogtagon Advanced S5", "98028", &[920.0, 1010.0, 1100.0, 1210.0], 965.0),
                ],
            },
            BenchmarkApiCategory {
                name: "Tracking".to_string(),
                scenarios: vec![
                    mk("Smoothbot Voltaic", "109", &[3100.0, 3400.0, 3700.0, 4050.0], 3410.2),
                    mk("VT Controlsphere Advanced S5", "98030", &[2800.0, 3100.0, 3400.0, 3700.0], 3040.0),
                    mk("VT Ground Advanced S5", "98031", &[2750.0, 3050.0, 3350.0, 3650.0], 2980.0),
                    mk("Air Angelic 4 Voltaic", "110", &[820.0, 895.0, 970.0, 1060.0], 884.5),
                    mk("VT Snake Track Advanced S5", "98033", &[2850.0, 3150.0, 3450.0, 3750.0], 3190.0),
                    mk("VT Aether Advanced S5", "98034", &[2800.0, 3100.0, 3400.0, 3700.0], 2920.0),
                ],
            },
            BenchmarkApiCategory {
                name: "Switching".to_string(),
                scenarios: vec![
                    mk("VT patTS Advanced S5", "98035", &[1000.0, 1100.0, 1200.0, 1300.0], 1135.0),
                    mk("VT dotTS Advanced S5", "98036", &[980.0, 1080.0, 1180.0, 1280.0], 1045.0),
                    mk("VT EddieTS Advanced S5", "98037", &[1000.0, 1100.0, 1200.0, 1300.0], 1112.0),
                    mk("VT DriftTS Advanced S5", "98038", &[990.0, 1090.0, 1190.0, 1290.0], 1020.0),
                    mk("VT FloatTS Advanced S5", "98039", &[1000.0, 1100.0, 1200.0, 1300.0], 1152.0),
                    mk("VT ControlTS Advanced S5", "98040", &[980.0, 1080.0, 1180.0, 1280.0], 1015.0),
                ],
            },
        ],
        fetched_at: 1_796_000_000,
        fetched_for_steam_id: Some("76561198000000001".to_string()),
    }
}

fn build_demo_vt_s5_inter_def() -> BenchmarkDefinition {
    let ranks = vec![
        BenchmarkRankMeta {
            name: "Platinum".to_string(),
            color: "#2FCFC2".to_string(),
        },
        BenchmarkRankMeta {
            name: "Diamond".to_string(),
            color: "#B9F2FF".to_string(),
        },
        BenchmarkRankMeta {
            name: "Jade".to_string(),
            color: "#85FA85".to_string(),
        },
        BenchmarkRankMeta {
            name: "Master".to_string(),
            color: "#EC44CA".to_string(),
        },
    ];
    let mk = |name: &str, lid: &str, maxes: &[f64], score: f64| BenchmarkScenarioDef {
        name: name.to_string(),
        leaderboard_id: lid.to_string(),
        rank_maxes: maxes.to_vec(),
        api_score: Some(score),
        api_leaderboard_rank: Some(410),
    };
    BenchmarkDefinition {
        benchmark_id: 458,
        ranks,
        categories: vec![
            BenchmarkApiCategory {
                name: "Clicking".to_string(),
                scenarios: vec![
                    mk("VT Pasu Rasp Intermediate", "121", &[780.0, 860.0, 940.0, 1020.0], 955.0),
                    mk("VT Bounceshot Intermediate", "128", &[700.0, 790.0, 880.0, 960.0], 892.0),
                    mk("1w6ts reload v2", "119", &[110.0, 122.0, 134.0, 146.0], 138.0),
                    mk("1wall 6targets small", "130", &[950.0, 1060.0, 1170.0, 1280.0], 1190.0),
                    mk("Pokeball Wide Wall 4t Small", "129", &[90.0, 100.0, 110.0, 120.0], 112.0),
                    mk("1w5ts Pasu Reload", "120", &[92.0, 104.0, 116.0, 128.0], 118.0),
                ],
            },
            BenchmarkApiCategory {
                name: "Tracking".to_string(),
                scenarios: vec![
                    mk("Centering I 180 no strafes", "123", &[2500.0, 2850.0, 3200.0, 3550.0], 3280.0),
                    mk("Smooth Thin Strafes Raspberry", "122", &[2400.0, 2750.0, 3100.0, 3450.0], 3140.0),
                    mk("Ground Plaza Voltaic", "125", &[820.0, 875.0, 920.0, 960.0], 926.0),
                    mk("Air Nun AIO", "124", &[760.0, 830.0, 900.0, 970.0], 908.0),
                    mk("Close Fast Strafes Invincible", "111", &[2600.0, 2950.0, 3300.0, 3650.0], 3350.0),
                    mk("PGTI Voltaic", "112", &[1200.0, 1380.0, 1560.0, 1740.0], 1580.0),
                ],
            },
            BenchmarkApiCategory {
                name: "Switching".to_string(),
                scenarios: vec![
                    mk("B180T Voltaic", "108", &[88.0, 98.0, 108.0, 118.0], 110.0),
                    mk("voxTargetSwitch Click", "113", &[102.0, 114.0, 126.0, 138.0], 129.0),
                    mk("psalmTS Voltaic", "127", &[92.0, 104.0, 116.0, 128.0], 118.0),
                    mk("patTargetSwitch Small No Reload", "126", &[86.0, 96.0, 106.0, 116.0], 108.0),
                    mk("devTargetSwitch Goated", "114", &[96.0, 108.0, 120.0, 132.0], 121.0),
                    mk("KinTS NR Extra Small", "118", &[74.0, 84.0, 94.0, 104.0], 92.0),
                ],
            },
        ],
        fetched_at: 1_796_000_000,
        fetched_for_steam_id: Some("76561198000000001".to_string()),
    }
}

fn build_demo_benchmark_catalog() -> Vec<KovaaksCatalogBenchmark> {
    vec![
        KovaaksCatalogBenchmark {
            id: 459,
            name: "Voltaic S5 Novice".to_string(),
            description: "Voltaic Season 5 Novice".to_string(),
            author: "Voltaic".to_string(),
            play_count: 180_000,
            algorithm: "vt-energy".to_string(),
            scenarios: vec![
                "VT Smoothsphere Novice S5".to_string(),
                "Pasu Voltaic Easy".to_string(),
                "1w4ts reload".to_string(),
                "Tile Frenzy 180".to_string(),
                "Pokeball Frenzy Auto 1w4ts".to_string(),
                "B180T Voltaic".to_string(),
            ],
        },
        KovaaksCatalogBenchmark {
            id: 2335,
            name: "Viscose Benchmarks S2 Easier".to_string(),
            description: "Viscose Season 2 Easier".to_string(),
            author: "Viscose".to_string(),
            play_count: 64_000,
            algorithm: "basic".to_string(),
            scenarios: vec![
                "ControlSphere Extra Small".to_string(),
                "1w2ts smallflicks 60s".to_string(),
                "Smooth Thin Strafes Raspberry".to_string(),
                "Popcorn Goated Tracking Invincible".to_string(),
                "KinTS NR Extra Small".to_string(),
            ],
        },
    ]
}

fn build_demo_benchmark_runs() -> Vec<RunHistoryRow> {
    let events: &[(&str, &str, f64, f64)] = &[
        ("2026-11-12T18:05:00", "VT Pasu Advanced S5", 925.0, 42.0),
        ("2026-11-12T18:12:00", "1w4ts reload", 104.0, 42.0),
        ("2026-11-12T18:18:00", "VT Floating Heads Advanced S5", 960.0, 42.0),
        ("2026-11-13T19:01:00", "Smoothbot Voltaic", 3150.0, 38.0),
        ("2026-11-13T19:08:00", "Air Angelic 4 Voltaic", 832.0, 35.0),
        ("2026-11-14T20:10:00", "VT Snake Track Advanced S5", 2900.0, 38.0),
        ("2026-11-15T17:45:00", "VT patTS Advanced S5", 1025.0, 40.0),
        ("2026-11-15T17:55:00", "VT EddieTS Advanced S5", 1015.0, 40.0),
        ("2026-11-16T21:15:00", "VT FloatTS Advanced S5", 1030.0, 40.0),
        ("2026-11-20T18:30:00", "VT Pasu Advanced S5", 1032.0, 42.0),
        ("2026-11-22T19:40:00", "1w4ts reload", 114.0, 45.0),
        ("2026-11-25T20:15:00", "Smoothbot Voltaic", 3410.2, 38.0),
        ("2026-11-28T19:05:00", "VT Snake Track Advanced S5", 3190.0, 38.0),
        ("2026-12-01T21:20:00", "VT patTS Advanced S5", 1135.0, 40.0),
        ("2026-12-03T18:50:00", "VT EddieTS Advanced S5", 1112.0, 40.0),
        ("2026-12-05T20:10:00", "VT FloatTS Advanced S5", 1152.0, 40.0),
        ("2026-12-07T19:30:00", "VT Pasu Advanced S5", 1068.0, 42.0),
        ("2026-12-08T18:10:00", "Air Angelic 4 Voltaic", 884.5, 35.0),
    ];

    events
        .iter()
        .enumerate()
        .map(|(i, &(ts, name, score, cm))| RunHistoryRow {
            filename: format!("{name} - Challenge - demo_{i:02} Stats.csv"),
            scenario_name: name.to_string(),
            played_at: ts.to_string(),
            score,
            duration_secs: Some(60.0),
            time_remaining_secs: Some(0.0),
            kills: Some(50),
            shots: Some(100),
            hits: Some(82),
            accuracy: Some(0.82),
            pause_count: Some(0),
            pause_duration_secs: Some(0.0),
            is_pb: true,
            is_aborted: false,
            horiz_sens: Some(1.0),
            sens_scale: Some("cm/360".to_string()),
            fov: Some(103.0),
            cm360: Some(cm),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::save_config;
    use tempfile::TempDir;

    fn render_headless_frames(app: &mut KovaaksApp, ctx: &egui::Context, w: f32, h: f32) {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(w, h),
            )),
            ..Default::default()
        };
        for _ in 0..2 {
            let output = ctx.run(raw.clone(), |ctx| {
                app.render_ui(ctx);
            });
            assert!(
                !output.shapes.is_empty(),
                "expected non-empty egui paint shapes at {w}x{h}"
            );
        }
    }

    #[test]
    fn headless_demo_renders_all_views_wide_and_narrow() {
        let dir = TempDir::new().unwrap();
        let mut app = KovaaksApp::new_headless_demo(dir.path());
        assert_eq!(app.filtered_row_count(), 30);
        assert!(app.selected_scenario_name().is_some());

        let ctx = egui::Context::default();
        KovaaksApp::apply_headless_theme(&ctx, false);

        let presets = [
            HeadlessViewOptions::default(),
            HeadlessViewOptions {
                inspector_open: true,
                autoplay_active: true,
                ..Default::default()
            },
            HeadlessViewOptions {
                tab: ActiveTab::Analytics,
                ..Default::default()
            },
            HeadlessViewOptions {
                tab: ActiveTab::AimerTwin,
                twin_source: twin::TwinSourceTab::Friends,
                twin_archetype: twin::FriendArchetype::Nemesis,
                ..Default::default()
            },
            HeadlessViewOptions {
                tab: ActiveTab::AimerTwin,
                twin_source: twin::TwinSourceTab::Global,
                ..Default::default()
            },
            HeadlessViewOptions {
                modal: Some(HeadlessModal::Settings),
                ..Default::default()
            },
            HeadlessViewOptions {
                modal: Some(HeadlessModal::Login),
                ..Default::default()
            },
            HeadlessViewOptions {
                modal: Some(HeadlessModal::ColumnMenu(None)),
                ..Default::default()
            },
            HeadlessViewOptions {
                log_open: true,
                search_query: Some("Voltaic".to_string()),
                ..Default::default()
            },
        ];

        for opts in &presets {
            app.apply_headless_view(opts);
            render_headless_frames(&mut app, &ctx, 1200.0, 800.0);
            render_headless_frames(&mut app, &ctx, 800.0, 600.0);
        }

        // Clearing search_query restores the full filtered list.
        app.apply_headless_view(&HeadlessViewOptions::default());
        assert_eq!(app.filtered_row_count(), 30);
        assert!(!app.is_settings_modal_open());
        assert!(!app.is_login_modal_open());
        assert!(!app.is_column_menu_open());
        assert!(!app.is_log_open());

        app.shutdown_background();
    }

    #[test]
    fn headless_from_data_dir_reads_isolated_db_readonly() {
        let source_dir = TempDir::new().unwrap();
        let scratch_dir = TempDir::new().unwrap();

        // Missing cache.sqlite reports a clear error instead of panicking.
        let missing = KovaaksApp::new_headless_from_data_dir(source_dir.path(), scratch_dir.path());
        assert!(missing.is_err());

        // Populate an isolated source directory with config + SQLite cache.
        let cfg = AppConfig {
            username: "tester".to_string(),
            min_entries: 100,
            ..Default::default()
        };
        save_config(&source_dir.path().join("config.json"), &cfg).unwrap();

        let src_db = CacheDb::open_at(source_dir.path().join("cache.sqlite")).unwrap();
        src_db
            .replace_scenarios(&[
                ("201".to_string(), "1w4ts reload".to_string(), 10_000, Some("Clicking".to_string())),
                ("202".to_string(), "Smoothbot Voltaic".to_string(), 8_000, Some("Tracking".to_string())),
            ])
            .unwrap();
        src_db
            .upsert_scores_and_checks_batch(&[(
                "201".to_string(),
                10_000,
                Some(UserScore {
                    rank: 250,
                    score: "110.0".to_string(),
                    date: "2026-12-08T00:00:00Z".to_string(),
                }),
                vec![],
                1_796_000_000,
            )])
            .unwrap();

        let mut app = KovaaksApp::new_headless_from_data_dir(source_dir.path(), scratch_dir.path())
            .expect("should load read-only data dir");
        assert_eq!(app.filtered_row_count(), 2);
        assert_eq!(app.global_points_sum, 10_000 - 250 + 1);

        let ctx = egui::Context::default();
        KovaaksApp::apply_headless_theme(&ctx, true);
        render_headless_frames(&mut app, &ctx, 1200.0, 800.0);

        // Scratch dir isolates any telemetry/config writes; source dir never gains live_state.json.
        assert!(!source_dir.path().join("live_state.json").exists());
        app.shutdown_background();
    }
}
