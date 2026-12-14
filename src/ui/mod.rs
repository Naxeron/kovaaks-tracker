//! Main `eframe::App` implementation for KovaaK's Scenario Tracker.

pub mod analytics;
pub mod benchmarks;
#[cfg(any(test, feature = "ui-snap"))]
pub mod headless;
pub mod theme;
pub mod twin;
#[cfg(feature = "ui-snap")]
pub mod ui_probe;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use egui::{Align, CornerRadius, Frame, Layout, Margin, RichText, Sense, Stroke, Vec2};
use egui_extras::{Column, TableBuilder};

use crate::audio::{AudioCuePlayer, AutoplayAudioCue};
use crate::benchmarks::{
    BenchmarkDefinition, BenchmarkOpportunityReport, BenchmarkRankHistory, BenchmarkSortMode,
    BenchmarkTaxonomy, EvaluatedBenchmark, KovaaksCatalogBenchmark, ProfileBenchmark,
    STEAM_PLAYLIST_URI_PREFIX, ScenarioTopMeta, SensitivityDistribution, build_benchmark_taxonomy,
    bundled_starter_benchmarks, compute_benchmark_opportunities, compute_benchmark_rank_history,
    delete_user_benchmark_profile, evaluate_benchmark, evxl_benchmark_url, evxl_scenarios_url,
    format_scores_for_clipboard, load_all_benchmark_profiles, parse_profile_benchmarks_json,
    save_user_benchmark_profile,
};
use crate::config::{AppConfig, AutoplayMode, load_config, save_config};
use crate::constants::{
    ALL_COLUMNS, DEFAULT_COLUMN_WIDTHS, STEAM_LAUNCH_URI_PREFIX, display_column_label,
};
use crate::credentials::CredentialStorage;
use crate::db::{
    CacheDb, ProfileSnapshotRecord, ScenarioRecord, ScoreEventRecord, ScoreRecord, UserActionRecord,
};
use crate::formula_expr::{CompiledFormula, POTENTIAL_FORMULA_FILENAME, load_formula_file};
use crate::logging::{clear_logs, get_logs_snapshot, log_revision};
use crate::paths::{default_stats_dir, expand_user_path, resolve_data_dir};
use crate::potential::{
    AutoplayPolicy, ClimbPreset, POTENTIAL_PROFILE_FILENAME, POTENTIAL_RULES_FILENAME,
    PotentialBreakdown, PotentialProfile, PotentialRules, load_potential_profile,
    load_potential_rules, save_potential_profile,
};
use crate::scoring::{format_with_commas, normalize_scenario_name};
use crate::stats::{LocalScenarioStats, RunHistoryRow};
use crate::table::{
    FilterState, GlobalStats, NextRankBreakdown, NextRankPaceContext, TableRow,
    build_table_rows_with_taxonomy_at, compute_auto_hidden_columns, compute_filtered_point_totals,
    compute_next_rank_breakdown_with_context, filter_and_sort_indices,
};
use crate::twin::{FriendTwinReport, GlobalHuntMode, GlobalTwinReport, compute_friend_twins};
use crate::worker::{
    AnalyticsSnapshot, AutoTuneRequest, ExperimentLedgerEntry, FetchMode, LaunchContext,
    LiveAutoplaySnapshot, LiveFiltersSnapshot, LiveStateSnapshot, LiveTopScenario,
    PrePlaySnapshot, RunSyncStage, SharedAuth, SharedLaunchTracker, SharedPotentialSnapshot,
    TelemetryWorker, UiEventReceiver, UiNotifier, WorkerEvent, plan_background_auto_tune,
    record_launch_context, spawn_auto_tune_potential, spawn_fetch_all,
    spawn_fetch_benchmark_catalog, spawn_fetch_evxl_catalog, spawn_forget_credentials,
    spawn_global_twin_hunt, spawn_live_config_watcher, spawn_load_benchmark_rank_history,
    spawn_load_benchmarks_cache, spawn_load_scenario_history, spawn_load_scenario_top_meta,
    spawn_next_rank_lookup, spawn_prefetch_benchmark_top_meta, spawn_reload_data,
    spawn_save_credentials_and_settings, spawn_startup_load, spawn_stats_watcher,
    spawn_sync_benchmark_difficulties, spawn_zombie_check,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ActiveTab {
    #[default]
    Tracker,
    Analytics,
    AimerTwin,
    Benchmarks,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AutoplayScope {
    #[default]
    GlobalTracker,
    ActiveBenchmark,
}

/// Decision returned by Smart Autoplay after a synced local run completes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SmartAutoplayDecision {
    Stay {
        reason: String,
    },
    RotateTo {
        next_scenario: String,
        reason: String,
    },
}

/// Pick the best next candidate scenario in current view order, avoiding zombies,
/// the current scenario, and recently rotated-off scenarios (unless no fresh ones remain).
pub fn pick_next_smart_candidate(
    current_name: &str,
    candidates: &[(String, i64, bool)],
    recently_rotated: &VecDeque<String>,
) -> Option<(String, i64)> {
    if let Some((name, pot, _)) = candidates.iter().find(|(name, _, is_zombie)| {
        !*is_zombie && name != current_name && !recently_rotated.iter().any(|r| r == name)
    }) {
        return Some((name.clone(), *pot));
    }
    candidates
        .iter()
        .find(|(name, _, is_zombie)| !*is_zombie && name != current_name)
        .map(|(name, pot, _)| (name.clone(), *pot))
}

/// Pick an exploration candidate from the mid-rank window `[rank_min, rank_max]` (1-based)
/// to gather unbiased calibration data outside the pure #1 greedy slot.
pub fn pick_exploration_candidate(
    current_name: &str,
    candidates: &[(String, i64, bool)],
    recently_rotated: &VecDeque<String>,
    rank_min: usize,
    rank_max: usize,
    rotation_idx: u32,
) -> Option<(String, i64)> {
    let start = rank_min.saturating_sub(1);
    let end = rank_max.min(candidates.len());
    if start >= end {
        return None;
    }
    let window: Vec<&(String, i64, bool)> = candidates[start..end]
        .iter()
        .filter(|(name, pot, is_zombie)| {
            !*is_zombie
                && *pot > 0
                && name != current_name
                && !recently_rotated.iter().any(|r| r == name)
        })
        .collect();
    if window.is_empty() {
        return None;
    }
    let chosen = window[(rotation_idx as usize) % window.len()];
    Some((chosen.0.clone(), chosen.1))
}

/// Pure Smart Autoplay rotation decision using default policy thresholds (backward-compatible).
#[allow(clippy::too_many_arguments)]
pub fn decide_smart_autoplay_step(
    current_name: &str,
    climb_points_delta: i64,
    runs_on_current_after: u32,
    dry_runs_after: u32,
    max_dry_runs: u32,
    current_potential_after: i64,
    candidates: &[(String, i64, bool)],
    recently_rotated: &VecDeque<String>,
) -> SmartAutoplayDecision {
    decide_smart_autoplay_step_with_policy(
        current_name,
        climb_points_delta,
        runs_on_current_after,
        dry_runs_after,
        max_dry_runs,
        current_potential_after,
        candidates,
        recently_rotated,
        &AutoplayPolicy::default(),
        0,
    )
    .0
}

/// Pure Smart Autoplay rotation decision honoring hot-reloaded `AutoplayPolicy` thresholds
/// and optional periodic exploration slots. Returns `(decision, is_exploration)`.
#[allow(clippy::too_many_arguments)]
pub fn decide_smart_autoplay_step_with_policy(
    current_name: &str,
    climb_points_delta: i64,
    runs_on_current_after: u32,
    dry_runs_after: u32,
    max_dry_runs: u32,
    current_potential_after: i64,
    candidates: &[(String, i64, bool)],
    recently_rotated: &VecDeque<String>,
    policy: &AutoplayPolicy,
    next_rotation_idx: u32,
) -> (SmartAutoplayDecision, bool) {
    let Some((top_name, top_pot)) =
        pick_next_smart_candidate(current_name, candidates, recently_rotated)
    else {
        return (
            SmartAutoplayDecision::Stay {
                reason: format!("Autoplay: staying on {current_name} (no other candidate in view)"),
            },
            false,
        );
    };

    let choose_rotate_target = || -> (String, i64, bool) {
        if policy.explore_every_n > 0
            && next_rotation_idx > 0
            && next_rotation_idx.is_multiple_of(policy.explore_every_n)
            && let Some((exp_name, exp_pot)) = pick_exploration_candidate(
                current_name,
                candidates,
                recently_rotated,
                policy.explore_rank_min,
                policy.explore_rank_max,
                next_rotation_idx,
            )
        {
            return (exp_name, exp_pot, true);
        }
        (top_name.clone(), top_pot, false)
    };

    if climb_points_delta > 0 {
        let stay_threshold = ((top_pot as f64) * policy.stay_potential_ratio).round() as i64;
        if runs_on_current_after < policy.max_runs_per_scenario
            && current_potential_after >= policy.min_stay_potential
            && current_potential_after >= stay_threshold
        {
            return (
                SmartAutoplayDecision::Stay {
                    reason: format!(
                        "Autoplay: +{} pts! Staying on {current_name} ({} pot left)",
                        format_with_commas(climb_points_delta),
                        format_with_commas(current_potential_after),
                    ),
                },
                false,
            );
        }
        let (next_name, next_pot, is_explore) = choose_rotate_target();
        let tag = if is_explore { " [Explore]" } else { "" };
        return (
            SmartAutoplayDecision::RotateTo {
                reason: format!(
                    "Autoplay{tag}: +{} pts captured! Rotating to {next_name} ({} pot)",
                    format_with_commas(climb_points_delta),
                    format_with_commas(next_pot),
                ),
                next_scenario: next_name,
            },
            is_explore,
        );
    }

    let limit = policy.max_dry_runs.unwrap_or(max_dry_runs).max(1);
    if dry_runs_after >= limit {
        let (next_name, next_pot, is_explore) = choose_rotate_target();
        let tag = if is_explore { " [Explore]" } else { "" };
        return (
            SmartAutoplayDecision::RotateTo {
                reason: format!(
                    "Autoplay{tag}: {dry_runs_after}/{limit} dry runs on {current_name} — rotating to {next_name} ({} pot)",
                    format_with_commas(next_pot),
                ),
                next_scenario: next_name,
            },
            is_explore,
        );
    }

    let decay_threshold = ((top_pot as f64) * policy.decay_potential_ratio).round() as i64;
    if current_potential_after < decay_threshold {
        let (next_name, next_pot, is_explore) = choose_rotate_target();
        let tag = if is_explore { " [Explore]" } else { "" };
        return (
            SmartAutoplayDecision::RotateTo {
                reason: format!(
                    "Autoplay{tag}: {current_name} ({} pot) fell behind {next_name} ({}) — rotating",
                    format_with_commas(current_potential_after),
                    format_with_commas(next_pot),
                ),
                next_scenario: next_name,
            },
            is_explore,
        );
    }

    (
        SmartAutoplayDecision::Stay {
            reason: format!(
                "Autoplay: dry run {dry_runs_after}/{limit} on {current_name} ({} pot) — retry or Skip",
                format_with_commas(current_potential_after),
            ),
        },
        false,
    )
}

#[derive(Default)]
struct LoginModalState {
    open: bool,
    username: String,
    password: String,
    show_password: bool,
    message: String,
    busy: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum SettingsTab {
    #[default]
    AccountData,
    Autoplay,
    BenchmarksDisplay,
}

#[derive(Debug, Clone)]
enum AutoplaySyncUiState {
    SyncingPb {
        scenario: String,
        run_seq: u64,
        started_at: Instant,
    },
    UploadDelayed {
        scenario: String,
        run_seq: u64,
    },
    Unavailable {
        scenario: String,
    },
}

impl AutoplaySyncUiState {
    fn scenario_name(&self) -> &str {
        match self {
            AutoplaySyncUiState::SyncingPb { scenario, .. }
            | AutoplaySyncUiState::UploadDelayed { scenario, .. }
            | AutoplaySyncUiState::Unavailable { scenario, .. } => scenario,
        }
    }
}

fn format_score_compact(score: f64) -> String {
    if !score.is_finite() {
        return "?".to_string();
    }
    if score.fract().abs() < 1e-4 {
        format!("{score:.0}")
    } else {
        let s = format!("{score:.2}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

#[derive(Default)]
struct SettingsModalState {
    open: bool,
    active_tab: SettingsTab,
    confirm_forget: bool,
    username: String,
    password: String,
    show_password: bool,
    stats_dir: String,
    min_entries: String,
    min_entries_err: Option<String>,
    auto_refresh: bool,
    auto_refresh_github_only: bool,
    refresh_interval: String,
    refresh_interval_err: Option<String>,
    always_show_total_points: bool,
    auto_fit_columns: bool,
    autoplay_scope: AutoplayScope,
    autoplay_mode: AutoplayMode,
    autoplay_max_dry_runs: u32,
    autoplay_audio_cues: bool,
    autoplay_audio_volume: f32,
    autoplay_rotation_deadline_secs: u32,
    steam_id: String,
    mouse_dpi: String,
    mouse_dpi_err: Option<String>,
    message: String,
    busy: bool,
}

pub struct KovaaksApp {
    db: CacheDb,
    data_dir: PathBuf,
    config: AppConfig,
    config_path: PathBuf,
    profile_path: PathBuf,
    formula_path: PathBuf,
    potential_profile: PotentialProfile,
    potential_formula: Option<Arc<CompiledFormula>>,
    formula_error: Option<String>,
    potential_rules: PotentialRules,
    active_profile_hash: String,
    previous_profile_state: Option<(PotentialProfile, Option<String>)>,
    last_self_saved_profile: Option<PotentialProfile>,
    external_reload_banner: Option<String>,
    potential_snapshot: SharedPotentialSnapshot,
    launch_tracker: SharedLaunchTracker,
    telemetry: TelemetryWorker,
    hidden_scenarios: HashSet<String>,

    // Auth & credentials state
    password: String,
    jwt_token: Option<String>,
    cred_storage: CredentialStorage,
    cred_message: String,
    cred_warning: bool,
    legacy_migration_pending: bool,
    credential_generation: u64,
    shared_auth: Arc<Mutex<SharedAuth>>,

    // Cached dataset & view model
    scenarios: Vec<ScenarioRecord>,
    scores: HashMap<String, ScoreRecord>,
    local_stats: HashMap<String, LocalScenarioStats>,
    zombies: HashSet<String>,
    user_played_lids: HashSet<String>,
    global_points_sum: i64,

    all_rows: Vec<TableRow>,
    global_stats: GlobalStats,
    filtered_indices: Vec<usize>,
    auto_hidden_cols: Vec<bool>,

    // Filters, sorting & selection
    filters: FilterState,
    sort_col: usize,
    sort_asc: bool,
    selected_scenario: Option<String>,
    scroll_to_row_idx: Option<usize>,

    // Autoplay
    autoplay_active: bool,
    autoplay_scope: AutoplayScope,
    autoplay_current_scenario: Option<String>,
    autoplay_runs_on_current: u32,
    autoplay_dry_runs_on_current: u32,
    autoplay_recently_finished: VecDeque<String>,
    autoplay_rotation_count: u32,
    last_autoplay_decision: Option<String>,
    autoplay_sync_status: Option<AutoplaySyncUiState>,
    audio_player: AudioCuePlayer,
    last_audio_cue: Option<AutoplayAudioCue>,

    // Next rank header display
    next_rank_display: String,
    next_rank_target_points: Option<f64>,
    next_rank_breakdown: NextRankBreakdown,

    // Background worker coordination
    rx: UiEventReceiver,
    notifier: UiNotifier,
    shutdown: Arc<AtomicBool>,
    fetch_cancel: Arc<AtomicBool>,
    watcher_stop: Arc<AtomicBool>,
    startup_done: bool,
    startup_analytics_loaded: bool,
    initial_fetch_triggered: bool,
    fetch_in_progress: bool,
    auto_tune_in_flight: bool,
    allow_background_auto_tune: bool,
    last_auto_refresh: Instant,

    // Status, progress & log drawer
    active_tab: ActiveTab,
    analytics: AnalyticsSnapshot,
    opportunity_filter: analytics::OpportunityFilter,
    opportunity_logit_x: bool,
    twin_cancel: Arc<AtomicBool>,
    twin_hunt_generation: u64,
    twin_ui_state: twin::TwinViewState,
    friend_twin_report: Option<FriendTwinReport>,
    friend_twin_dirty: bool,
    global_twin_report: Option<GlobalTwinReport>,
    global_twin_status: twin::GlobalHuntUiStatus,
    last_run_feedback: Option<(String, egui::Color32)>,
    last_run_feedback_scenario: Option<String>,
    last_run_feedback_at: Option<i64>,
    help_modal_open: bool,
    selected_history_lid: Option<String>,
    selected_history_points: Vec<(String, u32)>,
    selected_top_meta_lid: Option<String>,
    selected_top_meta: Option<ScenarioTopMeta>,
    selected_top_meta_loading: bool,
    selected_top_meta_error: Option<String>,
    selected_top_meta_auto_tried_lid: Option<String>,
    pending_top_meta_auto_fetch: Option<(String, Instant)>,
    allow_auto_network: bool,

    // Benchmarks state (evxl-compatible profiles, KovaaK's cached defs, live rank history)
    benchmark_profiles: Vec<ProfileBenchmark>,
    benchmark_definitions: HashMap<u64, BenchmarkDefinition>,
    benchmark_taxonomy: Arc<BenchmarkTaxonomy>,
    benchmarks_ui_state: benchmarks::BenchmarksViewState,
    evaluated_benchmark: Option<EvaluatedBenchmark>,
    benchmark_opportunities: BenchmarkOpportunityReport,
    benchmark_rank_history_bid: Option<u64>,
    benchmark_rank_history_runs: Vec<RunHistoryRow>,
    benchmark_rank_history: BenchmarkRankHistory,
    benchmark_catalog: Option<Vec<KovaaksCatalogBenchmark>>,
    benchmark_catalog_loading: bool,
    benchmark_catalog_auto_attempted: bool,
    evxl_catalog_loading: bool,
    evxl_catalog_auto_attempted: bool,
    benchmark_sens_prefetch_in_progress: bool,
    benchmark_sync_in_progress: bool,
    benchmark_sync_error: Option<String>,

    status_text: String,
    progress_current: f32,
    progress_total: f32,
    progress_indeterminate: bool,
    log_open: bool,
    inspector_open: bool,
    inspector_model_details_open: bool,
    log_cached_rev: u64,
    log_cached_text: String,

    // Modals, column picker & column width persistence
    login_modal: LoginModalState,
    settings_modal: SettingsModalState,
    column_menu_pos: Option<egui::Pos2>,
    prev_header_widths: HashMap<String, f32>,
    pending_width_save_at: Option<Instant>,
    /// Optional fixed wall-clock timestamp (Unix seconds) used by deterministic headless captures.
    fixed_now_unix: Option<i64>,
}

/// Logical grouping for the table column-visibility right-click picker.
pub const COLUMN_MENU_GROUPS: &[(&str, &[usize])] = &[
    ("SCENARIO", &[0, 1, 2, 3, 4, 5]),
    ("MY SCORES", &[6, 7, 8, 13]),
    ("FRIENDS", &[9, 10, 11, 12, 14, 15, 16]),
];

/// Action returned by [`render_column_picker_contents`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColumnMenuAction {
    Toggle(String),
    ShowAll,
    HideOptional,
    PresetClimb,
    PresetFriends,
}

/// Render the interior of the column-visibility picker menu.
/// Returns an action if the user toggled a column or clicked a quick action.
pub fn render_column_picker_contents(
    ui: &mut egui::Ui,
    vis_config: &Option<Vec<String>>,
    auto_hidden: &[bool],
    max_list_height: f32,
) -> Option<ColumnMenuAction> {
    let mut action: Option<ColumnMenuAction> = None;

    let visible_count = ALL_COLUMNS
        .iter()
        .enumerate()
        .filter(|&(idx, name)| {
            idx == 0
                || (!auto_hidden.get(idx).copied().unwrap_or(false)
                    && vis_config
                        .as_ref()
                        .is_none_or(|v| v.iter().any(|x| x == name)))
        })
        .count();
    let all_configured_visible = vis_config
        .as_ref()
        .is_none_or(|v| ALL_COLUMNS.iter().skip(1).all(|c| v.iter().any(|x| x == c)));
    let any_optional_configured_visible = vis_config
        .as_ref()
        .is_none_or(|v| ALL_COLUMNS.iter().skip(1).any(|c| v.iter().any(|x| x == c)));

    ui.set_width(228.0);
    ui.spacing_mut().item_spacing = Vec2::new(4.0, 2.0);

    // Header row: title + visible counter + All / None quick actions
    ui.allocate_ui_with_layout(
        Vec2::new(228.0, 22.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.add_space(4.0);
            ui.label(theme::bold_text("COLUMNS", 11.0, theme::TEXT_SECONDARY));
            ui.add_space(2.0);
            ui.label(
                RichText::new(format!("{visible_count}/{}", ALL_COLUMNS.len()))
                    .color(theme::ZOMBIE_TEXT)
                    .size(11.0),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_space(1.0);
                if theme::compact_menu_action(ui, "None", any_optional_configured_visible)
                    .on_hover_text("Hide all optional columns")
                    .clicked()
                {
                    action = Some(ColumnMenuAction::HideOptional);
                }
                if theme::compact_menu_action(ui, "All", !all_configured_visible)
                    .on_hover_text("Show all columns")
                    .clicked()
                {
                    action = Some(ColumnMenuAction::ShowAll);
                }
            });
        },
    );

    // Quick presets row
    ui.allocate_ui_with_layout(
        Vec2::new(228.0, 22.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.add_space(4.0);
            ui.label(RichText::new("Presets:").color(theme::TEXT_MUTED).size(10.5));
            if theme::compact_menu_action(ui, "Climb", true)
                .on_hover_text("Scenario, Entry Count, Climb Score, My Rank, Percentile")
                .clicked()
            {
                action = Some(ColumnMenuAction::PresetClimb);
            }
            if theme::compact_menu_action(ui, "Friends", true)
                .on_hover_text("Scenario, Entry Count, Climb Score, My Rank, Top Friend, Friend Rank, Rank Diff")
                .clicked()
            {
                action = Some(ColumnMenuAction::PresetFriends);
            }
        },
    );

    // Crisp hairline divider beneath header
    let (sep_rect, _) = ui.allocate_exact_size(Vec2::new(228.0, 7.0), Sense::hover());
    ui.painter().line_segment(
        [
            egui::pos2(sep_rect.left() + 8.0, sep_rect.center().y),
            egui::pos2(sep_rect.right() - 8.0, sep_rect.center().y),
        ],
        Stroke::new(1.0_f32, theme::GRID_LINE),
    );

    let mut render_groups = |ui: &mut egui::Ui| {
        let list_w = ui.available_width().max(212.0);
        ui.set_min_width(list_w);
        ui.spacing_mut().item_spacing.y = 1.0;

        for (group_idx, &(group_title, col_indices)) in COLUMN_MENU_GROUPS.iter().enumerate() {
            if group_idx > 0 {
                let (div_rect, _) =
                    ui.allocate_exact_size(Vec2::new(list_w, 9.0), Sense::hover());
                ui.painter().line_segment(
                    [
                        egui::pos2(div_rect.left() + 8.0, div_rect.center().y),
                        egui::pos2(div_rect.right() - 8.0, div_rect.center().y),
                    ],
                    Stroke::new(1.0_f32, theme::GRID_LINE),
                );
            }

            ui.horizontal(|ui| {
                ui.add_space(4.0);
                ui.label(theme::bold_text(
                    group_title,
                    10.0,
                    egui::Color32::from_rgb(120, 122, 140),
                ));
            });
            ui.add_space(2.0);

            for &col_idx in col_indices {
                let col_name = ALL_COLUMNS[col_idx];
                let is_auto_hidden = auto_hidden.get(col_idx).copied().unwrap_or(false);
                let configured_visible = col_idx == 0
                    || vis_config
                        .as_ref()
                        .is_none_or(|v| v.iter().any(|x| x == col_name));

                let item_state = if col_idx == 0 {
                    theme::ColumnMenuItemState::Pinned
                } else if is_auto_hidden {
                    theme::ColumnMenuItemState::AutoHidden { configured_visible }
                } else {
                    theme::ColumnMenuItemState::Toggleable {
                        visible: configured_visible,
                    }
                };

                let resp = theme::column_menu_item(ui, display_column_label(col_name), item_state);
                match item_state {
                    theme::ColumnMenuItemState::Pinned => {
                        resp.on_hover_text("Scenario column is always visible");
                    }
                    theme::ColumnMenuItemState::AutoHidden { .. } => {
                        resp.on_hover_text(
                            "Auto-hidden while current filters have no values in this column",
                        );
                    }
                    theme::ColumnMenuItemState::Toggleable { .. } => {
                        if resp.clicked() {
                            action = Some(ColumnMenuAction::Toggle(col_name.to_string()));
                        }
                    }
                }
            }
        }
    };

    if max_list_height >= 500.0 {
        render_groups(ui);
    } else {
        egui::ScrollArea::vertical()
            .id_salt("column_picker_scroll")
            .max_height(max_list_height)
            .auto_shrink([false, true])
            .show(ui, render_groups);
    }

    action
}

impl KovaaksApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        theme::apply_theme(&cc.egui_ctx);

        let data_dir = resolve_data_dir();
        let loaded = load_config(&data_dir);
        let config = loaded.config;
        let config_path = loaded.path;
        let hidden_scenarios = config.hidden_set();
        let legacy_migration_pending = loaded.legacy_password.is_some();

        let db = CacheDb::open_at(data_dir.join("cache.sqlite"))
            .expect("Could not initialize SQLite cache");
        let profile_path = data_dir.join(POTENTIAL_PROFILE_FILENAME);
        let formula_path = data_dir.join(POTENTIAL_FORMULA_FILENAME);
        let rules_path = data_dir.join(POTENTIAL_RULES_FILENAME);
        let potential_profile = match load_potential_profile(&profile_path) {
            Ok(p) => p,
            Err(err) => {
                log::warn!("{err}; falling back to default Potential profile");
                PotentialProfile::default()
            }
        };
        let (potential_formula, formula_error) = match load_formula_file(&formula_path) {
            Ok(opt) => (opt.map(Arc::new), None),
            Err(err) => {
                log::warn!("{err}");
                (None, Some(err))
            }
        };
        let potential_rules = match load_potential_rules(&rules_path) {
            Ok(r) => r,
            Err(err) => {
                log::warn!("{err}; using empty custom rules");
                PotentialRules::default()
            }
        };
        let active_profile_hash = potential_profile.content_hash(
            potential_formula.as_deref().map(CompiledFormula::source),
            (!potential_rules.is_empty()).then_some(&potential_rules),
        );
        let potential_snapshot: SharedPotentialSnapshot = Arc::new(RwLock::new(HashMap::new()));
        let launch_tracker: SharedLaunchTracker = Arc::new(RwLock::new(HashMap::new()));
        let telemetry = TelemetryWorker::spawn(db.clone(), data_dir.clone());
        let shutdown = Arc::new(AtomicBool::new(false));

        let ctx_clone = cc.egui_ctx.clone();
        let (notifier, rx) = UiNotifier::coalescing(Arc::new(move || ctx_clone.request_repaint()));

        let shared_auth = Arc::new(Mutex::new(SharedAuth {
            username: config.username.clone(),
            password: String::new(),
            jwt_token: None,
            min_entries: config.min_entries,
            autoplay_rotation_deadline_secs: config.autoplay_rotation_deadline_secs,
            login_lock: Arc::new(Mutex::new(())),
        }));

        spawn_live_config_watcher(
            profile_path.clone(),
            formula_path.clone(),
            rules_path,
            potential_profile.clone(),
            potential_formula.clone(),
            potential_rules.clone(),
            Arc::clone(&shutdown),
            notifier.clone(),
        );

        spawn_startup_load(
            db.clone(),
            config.clone(),
            config_path.clone(),
            loaded.legacy_password,
            notifier.clone(),
        );
        spawn_load_benchmarks_cache(db.clone(), data_dir.clone(), notifier.clone());

        let app = Self {
            db,
            data_dir,
            config,
            config_path,
            profile_path,
            formula_path,
            potential_profile,
            potential_formula,
            formula_error,
            potential_rules,
            active_profile_hash,
            previous_profile_state: None,
            last_self_saved_profile: None,
            external_reload_banner: None,
            potential_snapshot,
            launch_tracker,
            telemetry,
            hidden_scenarios,
            password: String::new(),
            jwt_token: None,
            cred_storage: CredentialStorage::Empty,
            cred_message: CredentialStorage::Empty.default_message().to_string(),
            cred_warning: false,
            legacy_migration_pending,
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
            sort_col: 1, // Default: Entry Count descending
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
            audio_player: AudioCuePlayer::new(true),
            last_audio_cue: None,
            next_rank_display: "Loading...".to_string(),
            next_rank_target_points: None,
            next_rank_breakdown: NextRankBreakdown::default(),
            rx,
            notifier,
            shutdown,
            fetch_cancel: Arc::new(AtomicBool::new(false)),
            watcher_stop: Arc::new(AtomicBool::new(false)),
            startup_done: false,
            startup_analytics_loaded: false,
            initial_fetch_triggered: false,
            fetch_in_progress: false,
            auto_tune_in_flight: false,
            allow_background_auto_tune: true,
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
            last_run_feedback: None,
            last_run_feedback_scenario: None,
            last_run_feedback_at: None,
            help_modal_open: false,
            selected_history_lid: None,
            selected_history_points: Vec::new(),
            selected_top_meta_lid: None,
            selected_top_meta: None,
            selected_top_meta_loading: false,
            selected_top_meta_error: None,
            selected_top_meta_auto_tried_lid: None,
            pending_top_meta_auto_fetch: None,
            allow_auto_network: true,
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
            benchmark_catalog_auto_attempted: false,
            evxl_catalog_loading: false,
            evxl_catalog_auto_attempted: false,
            benchmark_sens_prefetch_in_progress: false,
            benchmark_sync_in_progress: false,
            benchmark_sync_error: None,
            status_text: "Loading cache...".to_string(),
            progress_current: 0.0,
            progress_total: 1.0,
            progress_indeterminate: true,
            log_open: false,
            inspector_open: true,
            inspector_model_details_open: false,
            log_cached_rev: 0,
            log_cached_text: String::new(),
            login_modal: LoginModalState::default(),
            settings_modal: SettingsModalState::default(),
            column_menu_pos: None,
            prev_header_widths: HashMap::new(),
            pending_width_save_at: None,
            fixed_now_unix: None,
        };
        app.record_active_profile_snapshot();
        app
    }

    fn sync_shared_auth(&self) {
        if let Ok(mut guard) = self.shared_auth.lock() {
            let account_changed = guard.username.trim() != self.config.username.trim();
            guard.username = self.config.username.clone();
            guard.password = self.password.clone();
            guard.min_entries = self.config.min_entries;
            guard.autoplay_rotation_deadline_secs = self.config.autoplay_rotation_deadline_secs;
            if account_changed || self.password.is_empty() || self.jwt_token.is_some() {
                guard.jwt_token = self.jwt_token.clone();
            }
        }
    }

    fn clear_jwt_token(&mut self) {
        self.jwt_token = None;
        if let Ok(mut guard) = self.shared_auth.lock() {
            guard.jwt_token = None;
        }
    }

    fn persist_config(&self) {
        if self.legacy_migration_pending {
            return;
        }
        if let Err(err) = save_config(&self.config_path, &self.config) {
            log::warn!("Could not save config: {err}");
        }
    }

    fn start_file_watcher(&mut self) {
        self.watcher_stop.store(true, Ordering::Relaxed);
        self.watcher_stop = Arc::new(AtomicBool::new(false));
        let stats_dir = expand_user_path(&self.config.effective_stats_dir());
        spawn_stats_watcher(
            self.db.clone(),
            stats_dir,
            Arc::clone(&self.shared_auth),
            Arc::clone(&self.potential_snapshot),
            Arc::clone(&self.launch_tracker),
            Arc::clone(&self.watcher_stop),
            self.notifier.clone(),
        );
    }

    fn current_unix_secs() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    }

    fn effective_now_unix(&self) -> i64 {
        self.fixed_now_unix.unwrap_or_else(Self::current_unix_secs)
    }

    fn effective_date_naive(&self) -> chrono::NaiveDate {
        self.fixed_now_unix
            .and_then(|ts| chrono::DateTime::from_timestamp(ts, 0))
            .map(|dt| dt.date_naive())
            .unwrap_or_else(|| chrono::Local::now().date_naive())
    }

    fn effective_max_dry_runs(&self) -> u32 {
        self.potential_profile
            .autoplay
            .max_dry_runs
            .unwrap_or(self.config.autoplay_max_dry_runs)
            .max(1)
    }

    fn recompute_profile_hash(&mut self) -> bool {
        let new_hash = self.potential_profile.content_hash(
            self.potential_formula.as_deref().map(CompiledFormula::source),
            (!self.potential_rules.is_empty()).then_some(&self.potential_rules),
        );
        if new_hash != self.active_profile_hash {
            self.active_profile_hash = new_hash;
            true
        } else {
            false
        }
    }

    fn record_active_profile_snapshot(&self) {
        if let Ok(profile_json) = serde_json::to_string(&self.potential_profile) {
            self.telemetry.upsert_profile_snapshot(ProfileSnapshotRecord {
                profile_hash: self.active_profile_hash.clone(),
                created_at: Self::current_unix_secs(),
                name: self.potential_profile.name.clone(),
                note: self.potential_profile.note.clone(),
                profile_json,
                formula_expr: self
                    .potential_formula
                    .as_deref()
                    .map(|f| f.source().to_string()),
            });
        }
    }

    fn log_action(
        &self,
        action: &str,
        lid: Option<String>,
        scenario_name: Option<String>,
        queue_rank: Option<u32>,
        potential_val: Option<i64>,
        detail: Option<String>,
    ) {
        self.telemetry.log_user_action(UserActionRecord {
            recorded_at: Self::current_unix_secs(),
            action: action.to_string(),
            lid,
            scenario_name,
            queue_rank,
            potential_val,
            profile_hash: Some(self.active_profile_hash.clone()),
            detail,
        });
    }

    fn lookup_row_context(&self, scenario_name: &str) -> (Option<String>, Option<u32>, Option<i64>) {
        let vis_pos = self
            .filtered_indices
            .iter()
            .position(|&idx| self.all_rows[idx].scenario_name == scenario_name);
        if let Some(pos) = vis_pos {
            let r = &self.all_rows[self.filtered_indices[pos]];
            return (
                Some(r.lid.clone()),
                Some((pos + 1) as u32),
                Some(r.potential_breakdown.final_potential),
            );
        }
        if let Some(r) = self.all_rows.iter().find(|r| r.scenario_name == scenario_name) {
            return (
                Some(r.lid.clone()),
                None,
                Some(r.potential_breakdown.final_potential),
            );
        }
        (None, None, None)
    }

    fn sync_potential_snapshot_and_live_state(&self) {
        let mut vis_rank_by_idx: HashMap<usize, u32> = HashMap::with_capacity(self.filtered_indices.len());
        for (pos, &row_idx) in self.filtered_indices.iter().enumerate() {
            vis_rank_by_idx.insert(row_idx, (pos + 1) as u32);
        }

        let snap: HashMap<String, PrePlaySnapshot> = self
            .all_rows
            .iter()
            .enumerate()
            .map(|(idx, r)| {
                (
                    r.lid.clone(),
                    PrePlaySnapshot {
                        potential_before: r.potential_breakdown.final_potential,
                        expected_pct_before: r.potential_breakdown.expected_pct,
                        queue_rank: vis_rank_by_idx.get(&idx).copied(),
                        profile_hash: self.active_profile_hash.clone(),
                        breakdown: r.potential_breakdown.clone(),
                    },
                )
            })
            .collect();
        if let Ok(mut guard) = self.potential_snapshot.write() {
            *guard = snap;
        }

        let top_scenarios: Vec<LiveTopScenario> = self
            .filtered_indices
            .iter()
            .take(25)
            .enumerate()
            .map(|(pos, &idx)| {
                let r = &self.all_rows[idx];
                LiveTopScenario {
                    queue_rank: pos + 1,
                    lid: r.lid.clone(),
                    scenario_name: r.scenario_name.clone(),
                    entries: r.entries,
                    my_rank: r.my_rank,
                    potential: r.potential_breakdown.final_potential,
                    breakdown: r.potential_breakdown.clone(),
                }
            })
            .collect();

        let live = LiveStateSnapshot {
            updated_at: Self::current_unix_secs(),
            profile_hash: self.active_profile_hash.clone(),
            profile_name: self.potential_profile.name.clone(),
            profile_note: self.potential_profile.note.clone(),
            has_custom_formula: self.potential_formula.is_some(),
            formula_error: self.formula_error.clone(),
            custom_rules_count: self.potential_rules.custom_subtags.len()
                + self.potential_rules.scenario_overrides.len()
                + self.potential_profile.custom_subtags.len()
                + self.potential_profile.scenario_overrides.len(),
            sort_col: ALL_COLUMNS
                .get(self.sort_col)
                .copied()
                .unwrap_or("Entry Count")
                .to_string(),
            sort_asc: self.sort_asc,
            filters: LiveFiltersSnapshot {
                search: self.filters.search.clone(),
                losing: self.filters.losing,
                played: self.filters.played,
                unplayed: self.filters.unplayed,
                zombies: self.filters.zombies,
                hidden: self.filters.hidden,
            },
            autoplay: LiveAutoplaySnapshot {
                active: self.autoplay_active,
                mode: self.config.autoplay_mode.label().to_string(),
                current_scenario: self.autoplay_current_scenario.clone(),
                runs_on_current: self.autoplay_runs_on_current,
                dry_runs_on_current: self.autoplay_dry_runs_on_current,
                effective_max_dry_runs: self.effective_max_dry_runs(),
                recently_finished: self.autoplay_recently_finished.iter().cloned().collect(),
                last_decision: self.last_autoplay_decision.clone(),
                policy: self.potential_profile.autoplay.clone(),
            },
            fitted_curve: self.global_stats.fitted_curve.clone(),
            total_visible_rows: self.filtered_indices.len(),
            global_points: self.global_stats.points,
            top_scenarios,
        };
        self.telemetry.write_live_state(live);
    }

    fn rebuild_rows(&mut self) {
        if self.recompute_profile_hash() {
            self.record_active_profile_snapshot();
        }
        // Build benchmark taxonomy first so PotentialModel & TokenRidgeModel benefit from curated
        // category/subcategory tags (and active benchmark signals for custom `.expr` formulas).
        let tax = build_benchmark_taxonomy(
            &self.benchmark_profiles,
            &self.benchmark_definitions,
            self.evaluated_benchmark.as_ref(),
            &self.scores,
            &self.local_stats,
        );
        self.benchmark_taxonomy = Arc::new(tax);
        let tax_arc = (!self.benchmark_taxonomy.is_empty()).then(|| Arc::clone(&self.benchmark_taxonomy));
        let rules_arc = (!self.potential_rules.is_empty()).then(|| Arc::new(self.potential_rules.clone()));
        let reference_date = self
            .fixed_now_unix
            .and_then(|ts| chrono::DateTime::from_timestamp(ts, 0))
            .map(|dt| dt.date_naive());
        let (rows, stats) = build_table_rows_with_taxonomy_at(
            &self.scenarios,
            &self.scores,
            &self.local_stats,
            &self.zombies,
            &self.hidden_scenarios,
            self.filters.hidden,
            self.global_points_sum,
            &self.potential_profile,
            self.potential_formula.clone(),
            rules_arc,
            tax_arc,
            &self.user_played_lids,
            reference_date,
        );
        self.all_rows = rows;
        self.global_stats = stats;
        self.friend_twin_dirty = true;
        self.recompute_active_benchmark();
        self.recompute_benchmark_opportunities();
        self.reapply_filter_and_sort();
        self.refresh_next_rank_breakdown();
    }

    fn active_benchmark_profile_and_diff(&self) -> Option<(&ProfileBenchmark, usize, u64)> {
        let bidx = self.benchmarks_ui_state.selected_benchmark_idx;
        let prof = self.benchmark_profiles.get(bidx)?;
        let didx = self
            .benchmarks_ui_state
            .selected_difficulty_idx
            .min(prof.difficulties.len().saturating_sub(1));
        let bid = prof.difficulties.get(didx)?.kovaaks_benchmark_id;
        Some((prof, didx, bid))
    }

    fn recompute_active_benchmark(&mut self) {
        let Some((prof, didx, bid)) = self.active_benchmark_profile_and_diff() else {
            self.evaluated_benchmark = None;
            self.benchmark_rank_history = BenchmarkRankHistory::default();
            return;
        };
        let Some(def) = self.benchmark_definitions.get(&bid) else {
            self.evaluated_benchmark = None;
            self.benchmark_rank_history = BenchmarkRankHistory::default();
            return;
        };
        let global_breakdowns: HashMap<String, PotentialBreakdown> = self
            .all_rows
            .iter()
            .map(|r| (r.lid.clone(), r.potential_breakdown.clone()))
            .collect();
        self.evaluated_benchmark = evaluate_benchmark(
            prof,
            didx,
            def,
            &self.scenarios,
            &self.scores,
            &self.local_stats,
            &global_breakdowns,
            &self.benchmarks_ui_state.what_if_overrides,
            self.benchmarks_ui_state.compare_friend.as_deref(),
        );
        self.recompute_benchmark_rank_history();
    }

    fn recompute_benchmark_rank_history(&mut self) {
        let Some((prof, didx, bid)) = self.active_benchmark_profile_and_diff() else {
            self.benchmark_rank_history = BenchmarkRankHistory::default();
            return;
        };
        let Some(def) = self.benchmark_definitions.get(&bid) else {
            self.benchmark_rank_history = BenchmarkRankHistory::default();
            return;
        };
        if self.benchmark_rank_history_bid != Some(bid) {
            self.benchmark_rank_history = BenchmarkRankHistory::default();
            return;
        }
        let filter = self.benchmarks_ui_state.history_filter();
        self.benchmark_rank_history = compute_benchmark_rank_history(
            prof,
            didx,
            def,
            &self.benchmark_rank_history_runs,
            &filter,
        );
    }

    fn request_active_benchmark_rank_history(&mut self) {
        let Some((_, _, bid)) = self.active_benchmark_profile_and_diff() else {
            return;
        };
        let Some(def) = self.benchmark_definitions.get(&bid) else {
            return;
        };
        let names: Vec<String> = def
            .categories
            .iter()
            .flat_map(|c| c.scenarios.iter().map(|s| s.name.clone()))
            .collect();
        if names.is_empty() {
            return;
        }
        self.benchmark_rank_history_bid = Some(bid);
        spawn_load_benchmark_rank_history(self.db.clone(), bid, names, self.notifier.clone());
    }

    fn sample_played_lids_for_steam_lookup(&self) -> Vec<String> {
        let mut played: Vec<(&str, i64)> = self
            .scenarios
            .iter()
            .filter(|sc| {
                self.scores
                    .get(&sc.lid)
                    .and_then(|s| s.user.as_ref())
                    .is_some()
            })
            .map(|sc| (sc.lid.as_str(), sc.entries))
            .collect();
        played.sort_by(|a, b| b.1.cmp(&a.1));
        played.into_iter().take(4).map(|(l, _)| l.to_string()).collect()
    }

    fn recompute_benchmark_opportunities(&mut self) {
        let global_breakdowns: HashMap<String, PotentialBreakdown> = self
            .all_rows
            .iter()
            .map(|r| (r.lid.clone(), r.potential_breakdown.clone()))
            .collect();
        self.benchmark_opportunities = compute_benchmark_opportunities(
            &self.benchmark_profiles,
            &self.benchmark_definitions,
            self.benchmark_catalog.as_deref(),
            &self.scenarios,
            &self.scores,
            &self.local_stats,
            &global_breakdowns,
        );
    }

    fn sync_specific_benchmark_ids(&mut self, bids: Vec<u64>) {
        let mut unique: Vec<u64> = Vec::new();
        for bid in bids {
            if bid > 0 && !unique.contains(&bid) {
                unique.push(bid);
            }
        }
        if unique.is_empty() {
            return;
        }
        self.benchmark_sync_in_progress = true;
        self.benchmark_sync_error = None;
        let sample_lids = self.sample_played_lids_for_steam_lookup();
        spawn_sync_benchmark_difficulties(
            self.db.clone(),
            unique,
            self.config.username.clone(),
            self.config.steam_id.clone(),
            sample_lids,
            Arc::clone(&self.shutdown),
            self.notifier.clone(),
        );
    }

    fn sync_benchmark_difficulties(&mut self, all_difficulties: bool) {
        let Some((prof, _didx, bid)) = self.active_benchmark_profile_and_diff() else {
            return;
        };
        let bids = if all_difficulties {
            prof.difficulties
                .iter()
                .map(|d| d.kovaaks_benchmark_id)
                .collect()
        } else {
            vec![bid]
        };
        self.sync_specific_benchmark_ids(bids);
    }

    fn select_benchmark_diff(
        &mut self,
        pidx: usize,
        didx: usize,
        target_sub_tab: Option<benchmarks::BenchmarkSubTab>,
    ) {
        let Some(prof) = self.benchmark_profiles.get(pidx) else {
            return;
        };
        if prof.difficulties.is_empty() {
            return;
        }
        let clamped_didx = didx.min(prof.difficulties.len().saturating_sub(1));
        let bid = prof.difficulties[clamped_didx].kovaaks_benchmark_id;
        self.benchmarks_ui_state.selected_benchmark_idx = pidx;
        self.benchmarks_ui_state.selected_difficulty_idx = clamped_didx;
        self.benchmarks_ui_state.what_if_overrides.clear();
        self.benchmarks_ui_state.editing_scenario = None;
        if let Some(tab) = target_sub_tab {
            self.benchmarks_ui_state.sub_tab = tab;
        }
        self.persist_active_benchmark_selection();
        self.recompute_active_benchmark();
        self.request_active_benchmark_rank_history();
        if !self.benchmark_definitions.contains_key(&bid)
            && !self.benchmark_sync_in_progress
            && self.allow_auto_network
        {
            self.sync_specific_benchmark_ids(vec![bid]);
        }
    }

    fn set_status_info(&mut self, msg: impl Into<String>) {
        let s = msg.into();
        log::info!("{s}");
        self.status_text = s;
    }

    fn set_status_warn(&mut self, msg: impl Into<String>) {
        let s = msg.into();
        log::warn!("{s}");
        self.status_text = s;
    }

    fn jump_to_next_easy_win(&mut self) {
        let ordered = self
            .benchmark_opportunities
            .ordered_difficulty_indices(BenchmarkSortMode::EasyWins);
        if ordered.is_empty() {
            self.set_status_info("No benchmarks available to evaluate for Easy Wins.");
            return;
        }
        let mut candidates: Vec<usize> = ordered
            .iter()
            .copied()
            .filter(|&i| {
                let d = &self.benchmark_opportunities.difficulties[i];
                d.easy_win_score > 0 || d.total_global_potential > 0
            })
            .take(5)
            .collect();
        if candidates.is_empty() {
            candidates = ordered.into_iter().take(5).collect();
        }
        let cur = (
            self.benchmarks_ui_state.selected_benchmark_idx,
            self.benchmarks_ui_state.selected_difficulty_idx,
        );
        let next_pos = candidates
            .iter()
            .position(|&i| {
                let d = &self.benchmark_opportunities.difficulties[i];
                (d.profile_idx, d.difficulty_idx) == cur
            })
            .map(|p| (p + 1) % candidates.len())
            .unwrap_or(0);
        let opp = self.benchmark_opportunities.difficulties[candidates[next_pos]].clone();
        let target_tab = if self.benchmarks_ui_state.sub_tab == benchmarks::BenchmarkSubTab::EasyWins
        {
            Some(benchmarks::BenchmarkSubTab::Potential)
        } else {
            None
        };
        self.select_benchmark_diff(opp.profile_idx, opp.difficulty_idx, target_tab);
        let sync_note = if opp.is_synced {
            String::new()
        } else {
            " (syncing thresholds...)".to_string()
        };
        self.set_status_info(format!(
            "Easy Win #{}: {} {} — {}{sync_note}",
            next_pos + 1,
            opp.benchmark_name,
            opp.difficulty_name,
            opp.summary_badge
        ));
    }

    fn jump_to_benchmark(&mut self, benchmark_name: &str, difficulty_name: &str) {
        if let Some((bi, prof)) = self
            .benchmark_profiles
            .iter()
            .enumerate()
            .find(|(_, p)| p.benchmark_name.eq_ignore_ascii_case(benchmark_name))
        {
            let di = prof
                .difficulties
                .iter()
                .position(|d| d.difficulty_name.eq_ignore_ascii_case(difficulty_name))
                .unwrap_or(0);
            self.benchmarks_ui_state.selected_benchmark_idx = bi;
            self.benchmarks_ui_state.selected_difficulty_idx = di;
            self.benchmarks_ui_state.what_if_overrides.clear();
            self.benchmarks_ui_state.editing_scenario = None;
            self.benchmarks_ui_state.sub_tab = benchmarks::BenchmarkSubTab::Sheet;
            self.active_tab = ActiveTab::Benchmarks;
            self.recompute_active_benchmark();
            self.request_active_benchmark_rank_history();
        }
    }

    fn persist_active_benchmark_selection(&mut self) {
        let selection = self.active_benchmark_profile_and_diff().map(|(prof, didx, _)| {
            (
                prof.benchmark_name.clone(),
                prof.difficulties.get(didx).map(|d| d.difficulty_name.clone()),
            )
        });
        if let Some((bname, dname)) = selection {
            self.config.active_benchmark = Some(bname);
            self.config.active_benchmark_difficulty = dname;
            self.persist_config();
        }
    }

    fn restore_saved_benchmark_selection(&mut self) {
        if let Some(ref bname) = self.config.active_benchmark
            && let Some((bi, prof)) = self
                .benchmark_profiles
                .iter()
                .enumerate()
                .find(|(_, p)| p.benchmark_name.eq_ignore_ascii_case(bname))
        {
            self.benchmarks_ui_state.selected_benchmark_idx = bi;
            if let Some(ref dname) = self.config.active_benchmark_difficulty
                && let Some(di) = prof
                    .difficulties
                    .iter()
                    .position(|d| d.difficulty_name.eq_ignore_ascii_case(dname))
            {
                self.benchmarks_ui_state.selected_difficulty_idx = di;
            }
        }
    }

    fn available_benchmark_friends(&self) -> Vec<String> {
        let mut counts: HashMap<String, usize> = HashMap::new();
        for sr in self.scores.values() {
            for f in &sr.friends {
                let name = f.friend.trim();
                if !name.is_empty() {
                    *counts.entry(name.to_string()).or_insert(0) += 1;
                }
            }
        }
        let mut list: Vec<(String, usize)> = counts.into_iter().collect();
        list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        list.into_iter().take(40).map(|(n, _)| n).collect()
    }

    fn launch_playlist_sharecode(&mut self, sharecode: &str) {
        let clean = sharecode.trim();
        if clean.is_empty() {
            return;
        }
        let uri = format!("{STEAM_PLAYLIST_URI_PREFIX}{}", urlencoding::encode(clean));
        self.status_text = format!("Launching KovaaK's playlist: {clean}");
        log::info!("{}", self.status_text);
        if let Err(err) = open::that(&uri) {
            log::error!("Error launching playlist '{clean}': {err}");
            self.status_text = format!("Error launching playlist: {clean}");
        }
    }

    fn toggle_benchmark_autoplay(&mut self) {
        if self.autoplay_active && self.autoplay_scope == AutoplayScope::ActiveBenchmark {
            self.autoplay_active = false;
            self.autoplay_scope = AutoplayScope::GlobalTracker;
            self.autoplay_current_scenario = None;
            self.autoplay_sync_status = None;
            self.status_text = "Benchmark Autoplay OFF".to_string();
            return;
        }
        let Some(eval) = self.evaluated_benchmark.as_ref() else {
            self.status_text = "Sync a benchmark difficulty before starting Benchmark Autoplay.".to_string();
            return;
        };
        let top_name = eval
            .top_push_scenario_idx
            .and_then(|idx| eval.scenarios.get(idx))
            .map(|s| s.name.clone())
            .or_else(|| eval.scenarios.first().map(|s| s.name.clone()));
        let Some(target) = top_name else {
            return;
        };
        self.autoplay_active = true;
        self.autoplay_scope = AutoplayScope::ActiveBenchmark;
        self.autoplay_runs_on_current = 0;
        self.autoplay_dry_runs_on_current = 0;
        self.autoplay_recently_finished.clear();
        let msg = format!(
            "Benchmark Autoplay ON ({} {}) — launching {target}",
            eval.benchmark_name, eval.difficulty_name
        );
        self.launch_autoplay_target(target, Some(msg), "auto_top");
    }

    fn ensure_friend_twin_report(&mut self) {
        if self.friend_twin_dirty || self.friend_twin_report.is_none() {
            self.friend_twin_report = Some(compute_friend_twins(
                &self.scenarios,
                &self.scores,
                25,
                3,
            ));
            self.friend_twin_dirty = false;
        }
    }

    fn start_global_twin_hunt(&mut self, mode: GlobalHuntMode, strangers_only: bool) {
        self.twin_cancel.store(true, Ordering::Relaxed);
        self.twin_hunt_generation = self.twin_hunt_generation.wrapping_add(1);
        let generation = self.twin_hunt_generation;
        self.twin_cancel = Arc::new(AtomicBool::new(false));
        self.global_twin_status = twin::GlobalHuntUiStatus {
            running: true,
            stage: "Selecting diverse anchor scenarios...".to_string(),
            current: 0,
            total: 1,
            error: None,
        };
        spawn_global_twin_hunt(
            generation,
            self.config.username.trim().to_string(),
            mode,
            strangers_only,
            self.scenarios.clone(),
            self.scores.clone(),
            self.local_stats.clone(),
            Arc::clone(&self.twin_cancel),
            self.notifier.clone(),
        );
    }

    fn cancel_global_twin_hunt(&mut self) {
        self.twin_cancel.store(true, Ordering::Relaxed);
        if self.global_twin_status.running {
            self.global_twin_status.stage = "Cancelling global scan...".to_string();
        }
    }

    fn jump_to_scenario_in_table(&mut self, name: String, open_inspector: bool) {
        self.active_tab = ActiveTab::Tracker;
        if open_inspector {
            self.inspector_open = true;
        }
        self.select_scenario(name.clone());
        if let Some(vis_pos) = self
            .filtered_indices
            .iter()
            .position(|&idx| self.all_rows[idx].scenario_name == name)
        {
            self.scroll_to_row_idx = Some(vis_pos);
        } else {
            self.filters.search.clear();
            self.filters.losing = false;
            self.filters.played = false;
            self.filters.unplayed = false;
            self.reapply_filter_and_sort();
            if let Some(vis_pos) = self
                .filtered_indices
                .iter()
                .position(|&idx| self.all_rows[idx].scenario_name == name)
            {
                self.scroll_to_row_idx = Some(vis_pos);
            }
        }
    }

    fn refresh_next_rank_breakdown(&mut self) {
        let now_unix = Self::current_unix_secs();
        let metrics = analytics::compute_calibration_metrics(&self.analytics, now_unix);
        let recent_pace = if metrics.active_session_runs >= 3
            && let Some(v) = metrics.active_session_pts_per_hour
            && v > 0.0
        {
            Some(("session", v))
        } else if metrics.synced_runs_24h >= 3
            && let Some(v) = metrics.pts_per_hour_24h
            && v > 0.0
        {
            Some(("24h", v))
        } else {
            None
        };
        self.next_rank_breakdown = compute_next_rank_breakdown_with_context(
            &self.global_stats,
            self.next_rank_target_points,
            NextRankPaceContext {
                local_run_events: &self.analytics.local_run_events,
                default_overhead_secs: self.potential_profile.duration_overhead_secs,
                recent_pace,
            },
        );
    }

    fn reapply_filter_and_sort(&mut self) {
        self.filtered_indices = filter_and_sort_indices(
            &self.all_rows,
            &self.filters,
            false,
            self.sort_col,
            self.sort_asc,
        );
        self.auto_hidden_cols =
            compute_auto_hidden_columns(&self.all_rows, &self.filtered_indices);
        self.sync_potential_snapshot_and_live_state();
    }

    fn trigger_next_rank_refresh(&mut self) {
        if !self.config.always_show_total_points {
            return;
        }
        if self.global_stats.points <= 0 {
            self.next_rank_display = "N/A".to_string();
            self.next_rank_target_points = None;
            self.next_rank_breakdown = NextRankBreakdown::default();
            return;
        }
        if self.config.username.trim().is_empty() {
            self.next_rank_display = "N/A (No Username)".to_string();
            self.next_rank_target_points = None;
            self.next_rank_breakdown = NextRankBreakdown::default();
            return;
        }
        self.next_rank_display = "Loading...".to_string();
        spawn_next_rank_lookup(
            self.db.clone(),
            self.config.username.clone(),
            self.global_stats.points,
            self.credential_generation,
            Arc::clone(&self.shutdown),
            self.notifier.clone(),
        );
    }

    fn start_fetch(&mut self, mode: FetchMode) {
        if self.fetch_in_progress || self.shutdown.load(Ordering::Relaxed) {
            return;
        }
        let silent = mode == FetchMode::AutoRefresh;
        self.initial_fetch_triggered = true;
        self.fetch_in_progress = true;
        self.last_auto_refresh = Instant::now();
        self.fetch_cancel = Arc::new(AtomicBool::new(false));
        self.sync_shared_auth();
        if !silent {
            self.status_text = if mode == FetchMode::ForceFull {
                "Starting full score refresh from KovaaKs...".to_string()
            } else {
                "Fetching stats from KovaaKs...".to_string()
            };
            self.progress_indeterminate = true;
        }
        spawn_fetch_all(
            self.db.clone(),
            self.config.clone(),
            Arc::clone(&self.shared_auth),
            mode,
            Arc::clone(&self.fetch_cancel),
            self.notifier.clone(),
        );
    }

    fn request_cancel_fetch(&mut self) {
        if self.fetch_in_progress {
            self.fetch_cancel.store(true, Ordering::Relaxed);
            log::info!("Cancellation requested for the current fetch.");
            self.status_text = "Stopping fetch...".to_string();
        }
    }

    fn open_login_modal(&mut self) {
        self.initial_fetch_triggered = true;
        self.login_modal = LoginModalState {
            open: true,
            username: self.config.username.clone(),
            password: String::new(),
            show_password: false,
            message: self.cred_message.clone(),
            busy: false,
        };
    }

    fn open_settings_modal(&mut self) {
        self.settings_modal = SettingsModalState {
            open: true,
            active_tab: SettingsTab::AccountData,
            confirm_forget: false,
            username: self.config.username.clone(),
            password: String::new(),
            show_password: false,
            stats_dir: self.config.effective_stats_dir(),
            min_entries: self.config.min_entries.to_string(),
            min_entries_err: None,
            auto_refresh: self.config.auto_refresh,
            auto_refresh_github_only: self.config.auto_refresh_github_only,
            refresh_interval: self.config.refresh_interval.to_string(),
            refresh_interval_err: None,
            always_show_total_points: self.config.always_show_total_points,
            auto_fit_columns: self.config.auto_fit_columns,
            autoplay_scope: self.autoplay_scope,
            autoplay_mode: self.config.autoplay_mode,
            autoplay_max_dry_runs: self.config.autoplay_max_dry_runs,
            autoplay_audio_cues: self.config.autoplay_audio_cues,
            autoplay_audio_volume: self.config.autoplay_audio_volume,
            autoplay_rotation_deadline_secs: self.config.autoplay_rotation_deadline_secs,
            steam_id: self.config.steam_id.clone().unwrap_or_default(),
            mouse_dpi: self.config.mouse_dpi.to_string(),
            mouse_dpi_err: None,
            message: self.cred_message.clone(),
            busy: false,
        };
    }

    fn play_scenario(&mut self, name: &str) {
        self.play_scenario_with_mode(name, "manual");
    }

    fn play_scenario_with_mode(&mut self, name: &str, selection_mode: &str) {
        if name.trim().is_empty() {
            return;
        }
        let norm = normalize_scenario_name(name);
        if self.zombies.contains(&norm) {
            let msg = format!("Error: '{name}' has been deleted from Steam Workshop.");
            log::warn!("Scenario '{name}' is a zombie scenario (deleted from Steam Workshop).");
            self.status_text = msg;
            self.on_zombie_detected(name, &norm);
            return;
        }

        record_launch_context(
            &self.launch_tracker,
            LaunchContext {
                scenario_name: name.to_string(),
                launched_at_unix: Self::current_unix_secs(),
                selection_mode: selection_mode.to_string(),
            },
        );

        let (lid, q_rank, pot_val) = self.lookup_row_context(name);
        let action_name = match selection_mode {
            "auto_top" | "auto_every" => "launch_auto",
            "explore" => "launch_explore",
            _ => "launch_manual",
        };
        self.log_action(
            action_name,
            lid,
            Some(name.to_string()),
            q_rank,
            pot_val,
            Some(selection_mode.to_string()),
        );

        if self.autoplay_active {
            if self.autoplay_current_scenario.as_deref() != Some(name) {
                self.autoplay_runs_on_current = 0;
                self.autoplay_dry_runs_on_current = 0;
                self.autoplay_sync_status = None;
            }
            self.autoplay_current_scenario = Some(name.to_string());
            self.status_text = format!("Autoplay: launching '{name}' - waiting for score...");
        } else {
            self.status_text = format!("Launching: {name}");
        }
        log::info!("{}", self.status_text);
        self.sync_potential_snapshot_and_live_state();

        if !self.allow_auto_network {
            return;
        }

        let uri = format!("{STEAM_LAUNCH_URI_PREFIX}{}", urlencoding::encode(name));
        if let Err(err) = open::that(&uri) {
            log::error!("Error launching scenario '{name}': {err}");
            self.status_text = format!("Error launching: {name}");
            return;
        }

        let stats_dir = expand_user_path(&self.config.effective_stats_dir());
        spawn_zombie_check(
            self.db.clone(),
            name.to_string(),
            stats_dir,
            self.zombies.clone(),
            Arc::clone(&self.shutdown),
            self.notifier.clone(),
        );
    }

    fn select_scenario(&mut self, name: String) {
        self.selected_scenario = Some(name.clone());
        let lid = self
            .all_rows
            .iter()
            .find(|r| r.scenario_name == name)
            .map(|r| r.lid.clone());
        if let Some(lid) = lid {
            if self.selected_history_lid.as_deref() != Some(lid.as_str()) {
                self.selected_history_lid = Some(lid.clone());
                self.selected_history_points.clear();
                spawn_load_scenario_history(self.db.clone(), lid.clone(), self.notifier.clone());
            }
            if self.selected_top_meta_lid.as_deref() != Some(lid.as_str()) {
                self.selected_top_meta_lid = Some(lid.clone());
                self.selected_top_meta = None;
                self.selected_top_meta_loading = false;
                self.selected_top_meta_error = None;
                self.selected_top_meta_auto_tried_lid = None;
                self.pending_top_meta_auto_fetch = None;
                // Check SQLite cache first; if missing and no published `topMeta` exists,
                // `ScenarioTopMetaLoaded` arms a 300ms debounced live fetch.
                spawn_load_scenario_top_meta(
                    self.db.clone(),
                    lid,
                    false,
                    false,
                    Arc::clone(&self.shutdown),
                    self.notifier.clone(),
                );
            }
        }
    }

    fn toggle_hide_scenario(&mut self, lid: &str) {
        let sname = self
            .all_rows
            .iter()
            .find(|r| r.lid == lid)
            .map(|r| r.scenario_name.clone());
        let hiding = !self.hidden_scenarios.contains(lid);
        if hiding {
            self.hidden_scenarios.insert(lid.to_string());
        } else {
            self.hidden_scenarios.remove(lid);
        }
        self.log_action(
            if hiding { "hide" } else { "unhide" },
            Some(lid.to_string()),
            sname,
            None,
            None,
            None,
        );
        self.config.hidden_scenarios = self.hidden_scenarios.iter().cloned().collect();
        self.config.hidden_scenarios.sort();
        self.persist_config();
        self.rebuild_rows();
    }

    fn revert_last_external_reload(&mut self) {
        let Some((prev_profile, prev_formula_src)) = self.previous_profile_state.take() else {
            self.external_reload_banner = None;
            return;
        };
        let reverted_from = self.active_profile_hash.clone();
        self.last_self_saved_profile = Some(prev_profile.clone());
        if let Err(err) = save_potential_profile(&self.profile_path, &prev_profile) {
            log::warn!("Could not restore previous potential_profile.json: {err}");
        }
        if let Some(src) = prev_formula_src {
            let _ = std::fs::write(&self.formula_path, &src);
            self.potential_formula = CompiledFormula::compile_optional(&src)
                .ok()
                .flatten()
                .map(Arc::new);
        } else if self.formula_path.exists() && self.potential_formula.is_some() {
            let _ = std::fs::write(&self.formula_path, "");
            self.potential_formula = None;
        }
        self.formula_error = None;
        self.potential_profile = prev_profile;
        self.external_reload_banner = None;
        self.rebuild_rows();
        self.status_text = format!(
            "Reverted Potential profile to {} ({})",
            self.potential_profile.name, self.active_profile_hash
        );
        self.log_action(
            "revert_profile",
            None,
            None,
            None,
            None,
            Some(format!("reverted from {reverted_from}")),
        );
        self.telemetry.append_experiment(ExperimentLedgerEntry {
            timestamp: Self::current_unix_secs(),
            event: "revert".to_string(),
            profile_hash: self.active_profile_hash.clone(),
            profile_name: self.potential_profile.name.clone(),
            note: self.potential_profile.note.clone(),
            has_custom_formula: self.potential_formula.is_some(),
            detail: Some(format!("reverted from {reverted_from}")),
        });
    }

    fn apply_climb_preset(&mut self, preset: ClimbPreset) {
        let had_calibration = self.potential_profile.calibration.is_some();
        let profile = preset.apply_to(&self.potential_profile);
        self.last_self_saved_profile = Some(profile.clone());
        if let Err(err) = save_potential_profile(&self.profile_path, &profile) {
            log::warn!("Could not save preset potential_profile.json: {err}");
        }
        self.potential_profile = profile;
        if self.recompute_profile_hash() {
            self.record_active_profile_snapshot();
        }
        self.status_text = if had_calibration {
            format!(
                "Applied climb mode: {} (kept empirical calibration)",
                preset.profile_name()
            )
        } else {
            format!("Applied climb preset: {}", preset.profile_name())
        };
        self.rebuild_rows();
    }

    fn played_scenario_count(&self) -> usize {
        self.scores
            .values()
            .filter(|rec| rec.user.as_ref().is_some_and(|u| u.rank >= 1))
            .count()
    }

    fn trigger_auto_tune(&mut self, run_stage1: bool, is_manual: bool) {
        if self.auto_tune_in_flight {
            return;
        }
        let played_cnt = self.played_scenario_count();
        let local_runs = self.analytics.local_run_events.len();
        if played_cnt < 20 && local_runs < 10 {
            if is_manual {
                self.status_text =
                    "Need at least 20 played scenarios or 10 logged runs to auto-tune.".to_string();
            }
            return;
        }
        self.auto_tune_in_flight = true;
        if is_manual {
            self.status_text = "Auto-tuning empirical model in background...".to_string();
        }
        spawn_auto_tune_potential(
            AutoTuneRequest {
                scenarios: self.scenarios.clone(),
                scores: self.scores.clone(),
                local_stats: self.local_stats.clone(),
                user_played_lids: self.user_played_lids.clone(),
                local_run_events: self.analytics.local_run_events.clone(),
                benchmark_taxonomy: (!self.benchmark_taxonomy.is_empty())
                    .then(|| self.benchmark_taxonomy.clone()),
                base_profile: self.potential_profile.clone(),
                run_stage1,
                is_manual,
            },
            Arc::clone(&self.shutdown),
            self.notifier.clone(),
        );
    }

    fn maybe_schedule_background_auto_tune(&mut self) {
        if !self.allow_background_auto_tune
            || !self.config.auto_tune_potential
            || self.auto_tune_in_flight
            || !self.startup_done
            || !self.startup_analytics_loaded
            || self.scenarios.is_empty()
        {
            return;
        }
        let played_cnt = self.played_scenario_count();
        let local_runs = self.analytics.local_run_events.len();
        if let Some(plan) = plan_background_auto_tune(
            played_cnt,
            local_runs,
            self.potential_profile.calibration.as_ref(),
        ) {
            self.trigger_auto_tune(plan.run_stage1, false);
        }
    }

    fn record_recently_finished(&mut self, name: &str) {
        let cap = self.potential_profile.autoplay.cooldown_len.max(1);
        self.autoplay_recently_finished.retain(|s| s != name);
        self.autoplay_recently_finished.push_back(name.to_string());
        while self.autoplay_recently_finished.len() > cap {
            self.autoplay_recently_finished.pop_front();
        }
    }

    fn current_autoplay_candidates(&self) -> Vec<(String, i64, bool)> {
        if self.autoplay_scope == AutoplayScope::ActiveBenchmark
            && let Some(ref eval) = self.evaluated_benchmark
        {
            let mut cands: Vec<(String, i64, bool)> = eval
                .scenarios
                .iter()
                .map(|s| {
                    let is_z = self.zombies.contains(&normalize_scenario_name(&s.name));
                    (s.name.clone(), s.potential.score, is_z)
                })
                .collect();
            cands.sort_by(|a, b| b.1.cmp(&a.1));
            return cands;
        }
        self.filtered_indices
            .iter()
            .map(|&idx| {
                let row = &self.all_rows[idx];
                (
                    row.scenario_name.clone(),
                    row.potential_breakdown.final_potential,
                    row.is_zombie,
                )
            })
            .collect()
    }

    fn launch_autoplay_target(
        &mut self,
        next_name: String,
        status_msg: Option<String>,
        selection_mode: &str,
    ) {
        self.autoplay_current_scenario = Some(next_name.clone());
        self.autoplay_runs_on_current = 0;
        self.autoplay_dry_runs_on_current = 0;
        self.autoplay_sync_status = None;
        self.select_scenario(next_name.clone());
        if let Some(vis_pos) = self
            .filtered_indices
            .iter()
            .position(|&idx| self.all_rows[idx].scenario_name == next_name)
        {
            self.scroll_to_row_idx = Some(vis_pos);
        }
        self.play_scenario_with_mode(&next_name, selection_mode);
        if let Some(msg) = status_msg {
            self.last_autoplay_decision = Some(msg.clone());
            self.status_text = msg;
            self.sync_potential_snapshot_and_live_state();
        }
    }

    fn autoplay_skip_to_next(&mut self) {
        if !self.autoplay_active {
            return;
        }
        if let Some(cur) = self.autoplay_current_scenario.clone() {
            let (lid, q_rank, pot_val) = self.lookup_row_context(&cur);
            self.log_action(
                "skip",
                lid,
                Some(cur.clone()),
                q_rank,
                pot_val,
                Some(format!(
                    "runs={} dry={}",
                    self.autoplay_runs_on_current, self.autoplay_dry_runs_on_current
                )),
            );
            self.record_recently_finished(&cur);
        }
        match self.config.autoplay_mode {
            AutoplayMode::SmartRotate => {
                let cur = self.autoplay_current_scenario.clone().unwrap_or_default();
                let candidates = self.current_autoplay_candidates();
                if let Some((next_name, next_pot)) =
                    pick_next_smart_candidate(&cur, &candidates, &self.autoplay_recently_finished)
                {
                    let msg = format!(
                        "Autoplay: skipped to {next_name} ({} pot)",
                        format_with_commas(next_pot)
                    );
                    self.launch_autoplay_target(next_name, Some(msg), "auto_top");
                } else {
                    self.status_text = "Autoplay: no other scenario available to skip to".to_string();
                }
            }
            AutoplayMode::EveryRun => self.autoplay_advance(),
        }
    }

    fn play_autoplay_cue(&mut self, cue: AutoplayAudioCue) {
        if !self.config.autoplay_audio_cues {
            return;
        }
        self.last_audio_cue = Some(cue);
        self.audio_player.play(cue, self.config.autoplay_audio_volume);
    }

    fn autoplay_sync_badge(&self) -> Option<(String, egui::Color32, bool)> {
        if !self.autoplay_active {
            return None;
        }
        let cur = self.autoplay_current_scenario.as_deref()?;
        let state = self.autoplay_sync_status.as_ref()?;
        if state.scenario_name() != cur {
            return None;
        }
        match state {
            AutoplaySyncUiState::SyncingPb { started_at, .. } => Some((
                format!("Syncing PB… {}s", started_at.elapsed().as_secs()),
                theme::ORANGE,
                true,
            )),
            AutoplaySyncUiState::UploadDelayed { .. } => {
                Some(("PB delayed · staying".to_string(), theme::ORANGE, false))
            }
            AutoplaySyncUiState::Unavailable { .. } => {
                Some(("Sync unavailable".to_string(), theme::TEXT_SECONDARY, false))
            }
        }
    }

    fn on_run_sync_status(&mut self, scenario_name: &str, run_seq: u64, stage: RunSyncStage) {
        if !self.autoplay_active || self.config.autoplay_mode != AutoplayMode::SmartRotate {
            return;
        }
        if self.autoplay_current_scenario.as_deref() != Some(scenario_name) {
            return;
        }

        match stage {
            RunSyncStage::IgnoredAborted => {
                // Keep manual early restarts completely silent (no confusing beep when mashing R).
                let msg = format!("Autoplay: aborted restart ignored on '{scenario_name}'");
                self.status_text = msg;
                log::debug!("{}", self.status_text);
            }
            RunSyncStage::SyncingPb {
                achieved_score,
                prev_pb,
                attempt,
                max_attempts,
            } => {
                let already_tracking = matches!(
                    self.autoplay_sync_status,
                    Some(AutoplaySyncUiState::SyncingPb {
                        run_seq: prev_seq,
                        ..
                    }) if prev_seq == run_seq
                );
                let started_at = match &self.autoplay_sync_status {
                    Some(AutoplaySyncUiState::SyncingPb {
                        run_seq: prev_seq,
                        started_at,
                        ..
                    }) if *prev_seq == run_seq => *started_at,
                    _ => Instant::now(),
                };
                if !already_tracking && attempt <= 1 {
                    self.play_autoplay_cue(AutoplayAudioCue::PbSyncing);
                }
                let score_detail = match (achieved_score, prev_pb) {
                    (Some(s), Some(pb)) => {
                        format!(" ({} > {})", format_score_compact(s), format_score_compact(pb))
                    }
                    (Some(s), None) => format!(" ({})", format_score_compact(s)),
                    _ => String::new(),
                };
                self.autoplay_sync_status = Some(AutoplaySyncUiState::SyncingPb {
                    scenario: scenario_name.to_string(),
                    run_seq,
                    started_at,
                });
                self.status_text = format!(
                    "Autoplay: PB detected on {scenario_name}{score_detail} — syncing rank ({attempt}/{max_attempts})..."
                );
            }
            RunSyncStage::UploadDelayed {
                achieved_score: _,
                prev_pb: _,
                expect_pb,
            } => {
                let already_warned = matches!(
                    self.autoplay_sync_status,
                    Some(AutoplaySyncUiState::UploadDelayed {
                        run_seq: prev_seq,
                        ..
                    }) if prev_seq == run_seq
                );
                if expect_pb {
                    self.autoplay_dry_runs_on_current = 0;
                }
                if !already_warned {
                    self.play_autoplay_cue(AutoplayAudioCue::SyncWarning);
                }
                self.autoplay_sync_status = Some(AutoplaySyncUiState::UploadDelayed {
                    scenario: scenario_name.to_string(),
                    run_seq,
                });
                let msg = format!(
                    "Autoplay: PB upload delayed on {scenario_name} — syncing in background (won't interrupt next run)"
                );
                self.last_autoplay_decision = Some(msg.clone());
                self.status_text = msg;
                log::info!("{}", self.status_text);
                self.sync_potential_snapshot_and_live_state();
            }
            RunSyncStage::SyncUnavailable { reason, expect_pb } => {
                let already_warned = matches!(
                    self.autoplay_sync_status,
                    Some(AutoplaySyncUiState::UploadDelayed {
                        run_seq: prev_seq,
                        ..
                    }) if prev_seq == run_seq
                );
                if expect_pb {
                    self.autoplay_dry_runs_on_current = 0;
                }
                if !already_warned {
                    self.play_autoplay_cue(AutoplayAudioCue::SyncWarning);
                }
                self.autoplay_sync_status = Some(AutoplaySyncUiState::Unavailable {
                    scenario: scenario_name.to_string(),
                });
                let msg = format!(
                    "Autoplay: PB sync unavailable on {scenario_name} ({reason}) — staying"
                );
                self.last_autoplay_decision = Some(msg.clone());
                self.status_text = msg;
                log::info!("{}", self.status_text);
                self.sync_potential_snapshot_and_live_state();
            }
        }
    }

    fn on_smart_autoplay_run_synced(
        &mut self,
        ev: &ScoreEventRecord,
        allow_auto_rotate: bool,
        was_local_dry_fast_path: bool,
    ) {
        if !self.autoplay_active || self.config.autoplay_mode != AutoplayMode::SmartRotate {
            return;
        }
        let Some(cur) = self.autoplay_current_scenario.clone() else {
            return;
        };
        if cur != ev.scenario_name {
            return;
        }

        if self
            .autoplay_sync_status
            .as_ref()
            .is_some_and(|s| s.scenario_name() == cur)
        {
            self.autoplay_sync_status = None;
        }

        // Late PB sync (past rotation deadline or superseded by a newer run): update counters
        // cleanly and give a gentle confirmation chime, but NEVER yank KovaaK's mid-run.
        if !allow_auto_rotate {
            if ev.climb_points_delta > 0 {
                self.autoplay_dry_runs_on_current = 0;
                let msg = format!(
                    "Autoplay: delayed PB synced on {cur} (+{} pts) — keeping current run",
                    format_with_commas(ev.climb_points_delta),
                );
                self.last_autoplay_decision = Some(msg.clone());
                self.status_text = msg;
                log::info!("{}", self.status_text);
                self.play_autoplay_cue(AutoplayAudioCue::PbSyncedStay);
                self.sync_potential_snapshot_and_live_state();
            }
            return;
        }

        self.autoplay_runs_on_current = self.autoplay_runs_on_current.saturating_add(1);
        if ev.climb_points_delta > 0 {
            self.autoplay_dry_runs_on_current = 0;
        } else {
            self.autoplay_dry_runs_on_current = self.autoplay_dry_runs_on_current.saturating_add(1);
        }

        let current_pot_after = if self.autoplay_scope == AutoplayScope::ActiveBenchmark
            && let Some(ref eval) = self.evaluated_benchmark
        {
            eval.scenarios
                .iter()
                .find(|s| s.name == cur)
                .map(|s| s.potential.score)
                .unwrap_or(0)
        } else {
            self.all_rows
                .iter()
                .find(|r| r.scenario_name == cur)
                .map(|r| r.potential_breakdown.final_potential)
                .unwrap_or(0)
        };
        let candidates = self.current_autoplay_candidates();
        let next_rot_idx = self.autoplay_rotation_count.saturating_add(1);
        let (decision, is_explore) = decide_smart_autoplay_step_with_policy(
            &cur,
            ev.climb_points_delta,
            self.autoplay_runs_on_current,
            self.autoplay_dry_runs_on_current,
            self.config.autoplay_max_dry_runs,
            current_pot_after,
            &candidates,
            &self.autoplay_recently_finished,
            &self.potential_profile.autoplay,
            next_rot_idx,
        );

        match decision {
            SmartAutoplayDecision::Stay { mut reason } => {
                if was_local_dry_fast_path
                    && let Some(score) = ev.achieved_score
                {
                    reason = format!(
                        "{reason} (score {} vs PB {})",
                        format_score_compact(score),
                        ev.score_after
                    );
                }
                self.last_autoplay_decision = Some(reason.clone());
                self.status_text = reason.clone();
                log::info!("{}", self.status_text);
                if ev.climb_points_delta > 0 {
                    self.play_autoplay_cue(AutoplayAudioCue::PbSyncedStay);
                } else {
                    self.play_autoplay_cue(AutoplayAudioCue::DryRunStay);
                }
                let (lid, q_rank, _) = self.lookup_row_context(&cur);
                self.log_action(
                    "stay",
                    lid,
                    Some(cur),
                    q_rank,
                    Some(current_pot_after),
                    Some(reason),
                );
                self.sync_potential_snapshot_and_live_state();
            }
            SmartAutoplayDecision::RotateTo {
                next_scenario,
                reason,
            } => {
                self.autoplay_rotation_count = next_rot_idx;
                let (lid, q_rank, _) = self.lookup_row_context(&cur);
                self.log_action(
                    "rotate",
                    lid,
                    Some(cur.clone()),
                    q_rank,
                    Some(current_pot_after),
                    Some(reason.clone()),
                );
                self.record_recently_finished(&cur);
                log::info!("{reason}");
                self.play_autoplay_cue(AutoplayAudioCue::Rotate);
                let mode = if is_explore { "explore" } else { "auto_top" };
                self.launch_autoplay_target(next_scenario, Some(reason), mode);
            }
        }
    }

    fn on_local_score_detected(&mut self, scenario_name: &str) {
        if self.autoplay_active
            && self.config.autoplay_mode == AutoplayMode::EveryRun
            && self.autoplay_current_scenario.as_deref() == Some(scenario_name)
        {
            self.status_text =
                format!("Autoplay: local score detected for '{scenario_name}', advancing...");
            log::info!("{}", self.status_text);
            self.play_autoplay_cue(AutoplayAudioCue::Rotate);
            self.autoplay_advance();
        }
    }

    fn on_zombie_detected(&mut self, scenario_name: &str, norm_name: &str) {
        if self.zombies.insert(norm_name.to_string()) {
            self.rebuild_rows();
        }
        if self.autoplay_active
            && self.autoplay_current_scenario.as_deref() == Some(scenario_name)
        {
            self.status_text =
                format!("Autoplay: '{scenario_name}' is a zombie scenario, advancing...");
            log::info!("{}", self.status_text);
            if self.config.autoplay_mode == AutoplayMode::SmartRotate {
                self.autoplay_skip_to_next();
            } else {
                self.autoplay_advance();
            }
        }
    }

    fn autoplay_advance(&mut self) {
        if !self.autoplay_active {
            return;
        }
        if self.filtered_indices.is_empty() {
            self.status_text = "Autoplay: no scenarios in list".to_string();
            return;
        }
        let Some(current_name) = self.autoplay_current_scenario.clone() else {
            return;
        };

        let mut list = self.filtered_indices.clone();
        let mut current_pos = list
            .iter()
            .position(|&idx| self.all_rows[idx].scenario_name == current_name);

        if current_pos.is_none() {
            // Locate zombie-filtered scenario in order including zombies.
            list = filter_and_sort_indices(
                &self.all_rows,
                &self.filters,
                true,
                self.sort_col,
                self.sort_asc,
            );
            current_pos = list
                .iter()
                .position(|&idx| self.all_rows[idx].scenario_name == current_name);
        }

        let Some(pos) = current_pos else {
            self.status_text = format!("Autoplay: '{current_name}' not found in current view");
            return;
        };

        let mut next_pos = pos + 1;
        while next_pos < list.len() && self.all_rows[list[next_pos]].is_zombie {
            next_pos += 1;
        }

        if next_pos >= list.len() {
            self.autoplay_active = false;
            self.autoplay_current_scenario = None;
            self.autoplay_sync_status = None;
            self.status_text = "Autoplay: reached end of list, autoplay disabled".to_string();
            return;
        }

        let next_name = self.all_rows[list[next_pos]].scenario_name.clone();
        self.autoplay_current_scenario = Some(next_name.clone());
        self.autoplay_sync_status = None;
        self.select_scenario(next_name.clone());
        if let Some(vis_pos) = self
            .filtered_indices
            .iter()
            .position(|&idx| self.all_rows[idx].scenario_name == next_name)
        {
            self.scroll_to_row_idx = Some(vis_pos);
        }
        self.play_scenario_with_mode(&next_name, "auto_every");
    }

    fn visible_column_indices(&self) -> Vec<usize> {
        ALL_COLUMNS
            .iter()
            .enumerate()
            .filter(|&(idx, name)| {
                if idx == 0 {
                    return true;
                }
                if self.auto_hidden_cols.get(idx).copied().unwrap_or(false) {
                    return false;
                }
                if let Some(ref vis) = self.config.visible_columns {
                    return vis.iter().any(|c| c == name);
                }
                true
            })
            .map(|(idx, _)| idx)
            .collect()
    }

    fn toggle_column_visibility(&mut self, col_name: &str) {
        if col_name == "Scenario" {
            return;
        }
        let vis = self
            .config
            .visible_columns
            .get_or_insert_with(|| ALL_COLUMNS.iter().map(|s| s.to_string()).collect());
        if let Some(pos) = vis.iter().position(|c| c == col_name) {
            vis.remove(pos);
        } else {
            vis.push(col_name.to_string());
        }
        self.persist_config();
    }

    fn apply_column_menu_action(&mut self, action: ColumnMenuAction) {
        match action {
            ColumnMenuAction::Toggle(col_name) => self.toggle_column_visibility(&col_name),
            ColumnMenuAction::ShowAll => {
                self.config.visible_columns = None;
                self.persist_config();
            }
            ColumnMenuAction::HideOptional => {
                self.config.visible_columns = Some(vec!["Scenario".to_string()]);
                self.persist_config();
            }
            ColumnMenuAction::PresetClimb => {
                self.config.visible_columns = Some(vec![
                    "Scenario".to_string(),
                    "Entry Count".to_string(),
                    "Potential".to_string(),
                    "My Rank".to_string(),
                    "Percentile".to_string(),
                ]);
                self.persist_config();
            }
            ColumnMenuAction::PresetFriends => {
                self.config.visible_columns = Some(vec![
                    "Scenario".to_string(),
                    "Entry Count".to_string(),
                    "Potential".to_string(),
                    "My Rank".to_string(),
                    "Top Friend".to_string(),
                    "Friend Rank".to_string(),
                    "Rank Diff".to_string(),
                ]);
                self.persist_config();
            }
        }
    }

    fn default_col_width(col_idx: usize) -> f32 {
        DEFAULT_COLUMN_WIDTHS
            .get(col_idx)
            .map(|(_, w)| *w)
            .unwrap_or(100.0)
    }

    fn drain_worker_events(&mut self, events: Vec<WorkerEvent>) -> usize {
        let mut needs_rebuild = false;
        let mut needs_next_rank = false;
        let mut rebuilds = 0usize;

        for event in events {
            match event {
                WorkerEvent::StartupComplete {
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
                } => {
                    self.startup_done = true;
                    self.scenarios = scenarios;
                    self.scores = scores;
                    self.local_stats = local_stats;
                    self.zombies = zombies;
                    self.user_played_lids = user_played_lids;
                    self.global_points_sum = global_points;
                    self.password = password;
                    self.cred_storage = cred_storage;
                    self.cred_message = cred_message;
                    self.cred_warning = cred_warning;
                    self.legacy_migration_pending = legacy_migration_pending;
                    self.status_text = status_msg;
                    self.progress_indeterminate = false;
                    self.progress_current = 1.0;
                    self.progress_total = 1.0;

                    if let Some(nr) = next_rank
                        && nr.username == self.config.username.trim()
                    {
                        self.next_rank_target_points = Some(nr.points);
                    }

                    self.sync_shared_auth();
                    self.rebuild_rows();
                    rebuilds += 1;
                    needs_rebuild = false;
                    needs_next_rank = true;
                    self.start_file_watcher();

                    // Match startup behavior: auto-fetch on launch if signed in, or prompt login.
                    if !self.initial_fetch_triggered && !self.config.username.trim().is_empty() {
                        if !self.password.is_empty() {
                            self.start_fetch(FetchMode::Startup);
                        } else {
                            self.open_login_modal();
                        }
                    } else if !self.initial_fetch_triggered && self.scenarios.is_empty() {
                        // Fresh cache without credentials yet: fetch public scenario catalog automatically.
                        self.start_fetch(FetchMode::Startup);
                    }
                    self.maybe_schedule_background_auto_tune();
                }
                WorkerEvent::DataReloaded {
                    scenarios,
                    scores,
                    local_stats,
                    zombies,
                    user_played_lids,
                    global_points,
                } => {
                    self.scenarios = scenarios;
                    self.scores = scores;
                    self.local_stats = local_stats;
                    self.zombies = zombies;
                    self.user_played_lids = user_played_lids;
                    self.global_points_sum = global_points;
                    needs_rebuild = true;
                    needs_next_rank = true;
                    self.maybe_schedule_background_auto_tune();
                }
                WorkerEvent::PotentialProfileReloaded { profile, message } => {
                    let is_self_echo = profile == self.potential_profile
                        || self.last_self_saved_profile.as_ref() == Some(&profile);
                    if !is_self_echo {
                        self.previous_profile_state = Some((
                            self.potential_profile.clone(),
                            self.potential_formula
                                .as_deref()
                                .map(|f| f.source().to_string()),
                        ));
                        self.external_reload_banner = Some(message.clone());
                        self.potential_profile = profile;
                        let changed = self.recompute_profile_hash();
                        if changed {
                            self.record_active_profile_snapshot();
                        }
                        self.telemetry.append_experiment(ExperimentLedgerEntry {
                            timestamp: Self::current_unix_secs(),
                            event: "profile_reload".to_string(),
                            profile_hash: self.active_profile_hash.clone(),
                            profile_name: self.potential_profile.name.clone(),
                            note: self.potential_profile.note.clone(),
                            has_custom_formula: self.potential_formula.is_some(),
                            detail: Some(message.clone()),
                        });
                        self.log_action(
                            "profile_reload",
                            None,
                            None,
                            None,
                            None,
                            Some(message.clone()),
                        );
                        self.status_text = message;
                        needs_rebuild = true;
                    }
                }
                WorkerEvent::PotentialFormulaReloaded {
                    formula,
                    message,
                    error,
                } => {
                    self.formula_error = error.clone();
                    if error.is_none() {
                        self.previous_profile_state = Some((
                            self.potential_profile.clone(),
                            self.potential_formula
                                .as_deref()
                                .map(|f| f.source().to_string()),
                        ));
                        self.potential_formula = formula;
                        self.external_reload_banner = Some(message.clone());
                        if self.recompute_profile_hash() {
                            self.record_active_profile_snapshot();
                        }
                        self.telemetry.append_experiment(ExperimentLedgerEntry {
                            timestamp: Self::current_unix_secs(),
                            event: "formula_reload".to_string(),
                            profile_hash: self.active_profile_hash.clone(),
                            profile_name: self.potential_profile.name.clone(),
                            note: self.potential_profile.note.clone(),
                            has_custom_formula: self.potential_formula.is_some(),
                            detail: Some(message.clone()),
                        });
                        needs_rebuild = true;
                    } else {
                        self.sync_potential_snapshot_and_live_state();
                    }
                    self.status_text = message;
                }
                WorkerEvent::PotentialRulesReloaded { rules, message } => {
                    self.potential_rules = rules;
                    if self.recompute_profile_hash() {
                        self.record_active_profile_snapshot();
                    }
                    self.status_text = message;
                    needs_rebuild = true;
                }
                WorkerEvent::PotentialAutoTuned {
                    profile,
                    summary,
                    is_manual,
                    params_changed,
                    metadata_changed,
                    changed_fields,
                } => {
                    self.auto_tune_in_flight = false;
                    let mut merged = self.potential_profile.clone();
                    merged.merge_empirical_calibration_from(&profile, params_changed);
                    if params_changed {
                        self.previous_profile_state = Some((
                            self.potential_profile.clone(),
                            self.potential_formula
                                .as_deref()
                                .map(|f| f.source().to_string()),
                        ));
                        self.potential_profile = merged;
                        self.last_self_saved_profile = Some(self.potential_profile.clone());
                        if let Err(err) =
                            save_potential_profile(&self.profile_path, &self.potential_profile)
                        {
                            log::warn!("Could not save auto-tuned potential_profile.json: {err}");
                        }
                        if self.recompute_profile_hash() {
                            self.record_active_profile_snapshot();
                        }
                        self.telemetry.append_experiment(ExperimentLedgerEntry {
                            timestamp: Self::current_unix_secs(),
                            event: "auto_tune".to_string(),
                            profile_hash: self.active_profile_hash.clone(),
                            profile_name: self.potential_profile.name.clone(),
                            note: self.potential_profile.note.clone(),
                            has_custom_formula: self.potential_formula.is_some(),
                            detail: Some(changed_fields.join(", ")),
                        });
                        log::info!("{summary}");
                        self.status_text = summary;
                        needs_rebuild = true;
                    } else if metadata_changed {
                        self.potential_profile = merged;
                        self.last_self_saved_profile = Some(self.potential_profile.clone());
                        if let Err(err) =
                            save_potential_profile(&self.profile_path, &self.potential_profile)
                        {
                            log::warn!(
                                "Could not save calibration metadata to potential_profile.json: {err}"
                            );
                        }
                        if is_manual {
                            self.status_text = summary;
                        }
                    } else if is_manual {
                        self.status_text = summary;
                    }
                }
                WorkerEvent::AnalyticsUpdated(snapshot) => {
                    self.analytics = snapshot;
                    self.startup_analytics_loaded = true;
                    if !needs_rebuild {
                        self.refresh_next_rank_breakdown();
                    }
                    self.maybe_schedule_background_auto_tune();
                }
                WorkerEvent::ScenarioHistoryLoaded { lid, points } => {
                    if self.selected_history_lid.as_deref() == Some(lid.as_str()) {
                        self.selected_history_points = points;
                    }
                }
                WorkerEvent::RunSyncedFeedback {
                    event,
                    analytics,
                    allow_auto_rotate,
                    was_local_dry_fast_path,
                } => {
                    self.analytics = analytics;
                    self.startup_analytics_loaded = true;
                    if !needs_rebuild {
                        self.refresh_next_rank_breakdown();
                    }
                    self.last_run_feedback = Some(analytics::format_run_feedback_banner(&event));
                    self.last_run_feedback_scenario = Some(event.scenario_name.clone());
                    self.last_run_feedback_at = Some(event.recorded_at);
                    if self.autoplay_active
                        && self.config.autoplay_mode == AutoplayMode::SmartRotate
                        && self.autoplay_current_scenario.as_deref()
                            == Some(event.scenario_name.as_str())
                    {
                        if needs_rebuild {
                            self.rebuild_rows();
                            rebuilds += 1;
                            needs_rebuild = false;
                        }
                        self.on_smart_autoplay_run_synced(
                            &event,
                            allow_auto_rotate,
                            was_local_dry_fast_path,
                        );
                    }
                    self.maybe_schedule_background_auto_tune();
                }
                WorkerEvent::RunSyncStatus {
                    scenario_name,
                    run_filename: _,
                    run_seq,
                    stage,
                } => {
                    self.on_run_sync_status(&scenario_name, run_seq, stage);
                }
                WorkerEvent::ScoresBatchUpdated {
                    updates,
                    global_points,
                } => {
                    for (lid, rec) in updates {
                        self.user_played_lids.remove(&lid);
                        match rec {
                            Some(r) => {
                                self.scores.insert(lid, r);
                            }
                            None => {
                                self.scores.remove(&lid);
                            }
                        }
                    }
                    self.global_points_sum = global_points;
                    needs_rebuild = true;
                }
                WorkerEvent::CredentialsActionResult {
                    ok,
                    generation,
                    username,
                    password,
                    storage,
                    message,
                    warning,
                    legacy_migration_pending,
                    start_fetch_after,
                    close_modal,
                    reload_data,
                } => {
                    if generation != self.credential_generation {
                        continue;
                    }
                    self.login_modal.busy = false;
                    self.settings_modal.busy = false;
                    self.cred_storage = storage;
                    self.cred_message = message.clone();
                    self.cred_warning = warning;
                    self.legacy_migration_pending = legacy_migration_pending;

                    if ok {
                        self.config.username = username;
                        self.password = password;
                        self.sync_shared_auth();
                        if close_modal {
                            self.login_modal.open = false;
                            self.login_modal.password.clear();
                            self.settings_modal.open = false;
                            self.settings_modal.password.clear();
                        } else {
                            self.settings_modal.message = message;
                        }
                        if start_fetch_after {
                            self.start_fetch(FetchMode::ManualRefresh);
                        } else if reload_data {
                            let stats_dir = expand_user_path(&self.config.effective_stats_dir());
                            spawn_reload_data(
                                self.db.clone(),
                                self.config.min_entries,
                                stats_dir,
                                self.notifier.clone(),
                            );
                        }
                    } else {
                        self.login_modal.message = message.clone();
                        self.settings_modal.message = message;
                    }
                }
                WorkerEvent::StatusText(msg) => {
                    self.status_text = msg;
                }
                WorkerEvent::Progress {
                    current,
                    total,
                    indeterminate,
                } => {
                    self.progress_current = current;
                    self.progress_total = total;
                    self.progress_indeterminate = indeterminate;
                }
                WorkerEvent::FetchFinished {
                    cancelled,
                    session_expired,
                    jwt_token,
                    status_msg,
                    updated_etags,
                } => {
                    self.fetch_in_progress = false;
                    self.progress_indeterminate = false;
                    self.status_text = status_msg;
                    if session_expired {
                        self.clear_jwt_token();
                    } else if jwt_token.is_some() {
                        self.jwt_token = jwt_token;
                    }
                    if updated_etags != self.config.last_etags {
                        self.config.last_etags = updated_etags;
                        self.persist_config();
                    }
                    self.sync_shared_auth();
                    if cancelled {
                        self.progress_current = 0.0;
                    }
                }
                WorkerEvent::NextRankUpdated {
                    generation,
                    username,
                    display,
                    target_points,
                } => {
                    if generation == self.credential_generation
                        && username == self.config.username.trim()
                    {
                        self.next_rank_display = display;
                        self.next_rank_target_points = target_points;
                        if !needs_rebuild {
                            self.refresh_next_rank_breakdown();
                        }
                    }
                }
                WorkerEvent::LocalScoreDetected { scenario_name } => {
                    if self.evaluated_benchmark.is_some() {
                        self.request_active_benchmark_rank_history();
                    }
                    if self.autoplay_active
                        && self.config.autoplay_mode == AutoplayMode::EveryRun
                        && self.autoplay_current_scenario.as_deref()
                            == Some(scenario_name.as_str())
                    {
                        if needs_rebuild {
                            self.rebuild_rows();
                            rebuilds += 1;
                            needs_rebuild = false;
                        }
                        self.on_local_score_detected(&scenario_name);
                    }
                }
                WorkerEvent::ZombieDetected {
                    scenario_name,
                    norm_name,
                } => {
                    if self.zombies.insert(norm_name) {
                        needs_rebuild = true;
                    }
                    if self.autoplay_active
                        && self.autoplay_current_scenario.as_deref()
                            == Some(scenario_name.as_str())
                    {
                        if needs_rebuild {
                            self.rebuild_rows();
                            rebuilds += 1;
                            needs_rebuild = false;
                        }
                        self.status_text =
                            format!("Autoplay: '{scenario_name}' is a zombie scenario, advancing...");
                        log::info!("{}", self.status_text);
                        if self.config.autoplay_mode == AutoplayMode::SmartRotate {
                            self.autoplay_skip_to_next();
                        } else {
                            self.autoplay_advance();
                        }
                    }
                }
                WorkerEvent::GlobalTwinProgress {
                    generation,
                    stage,
                    current,
                    total,
                } => {
                    if generation == self.twin_hunt_generation && self.global_twin_status.running {
                        self.global_twin_status.stage = stage;
                        self.global_twin_status.current = current;
                        self.global_twin_status.total = total;
                    }
                }
                WorkerEvent::GlobalTwinFinished {
                    generation,
                    cancelled,
                    report,
                    error,
                } => {
                    if generation == self.twin_hunt_generation {
                        self.global_twin_status.running = false;
                        if cancelled {
                            self.global_twin_status.stage = "Scan cancelled.".to_string();
                            self.global_twin_status.error = None;
                        } else if let Some(rep) = report {
                            self.global_twin_status.stage = "Scan complete.".to_string();
                            self.global_twin_status.error = None;
                            self.twin_ui_state.selected_global =
                                rep.results.first().map(|r| r.webapp_username.clone());
                            self.global_twin_report = Some(rep);
                        } else {
                            if let Some(ref err) = error {
                                log::warn!("Global Aimer Twin scan failed: {err}");
                            }
                            self.global_twin_status.error = error;
                        }
                    }
                }
                WorkerEvent::BenchmarksCacheLoaded {
                    profiles,
                    definitions,
                    catalog,
                } => {
                    self.benchmark_profiles = profiles;
                    self.benchmark_definitions = definitions;
                    if catalog.is_some() {
                        self.benchmark_catalog = catalog;
                    }
                    self.restore_saved_benchmark_selection();
                    needs_rebuild = true;
                    self.request_active_benchmark_rank_history();
                }
                WorkerEvent::BenchmarkDefinitionSynced {
                    benchmark_id,
                    definition,
                    error,
                    resolved_steam_id,
                } => {
                    self.benchmark_sync_in_progress = false;
                    if let Some(sid) = resolved_steam_id
                        && self.config.steam_id.as_deref() != Some(sid.as_str())
                    {
                        self.config.steam_id = Some(sid);
                        self.persist_config();
                    }
                    if let Some(def) = definition {
                        self.benchmark_definitions.insert(benchmark_id, def);
                        self.benchmark_sync_error = None;
                        self.set_status_info(format!("Synced benchmark #{benchmark_id}"));
                        needs_rebuild = true;
                        self.request_active_benchmark_rank_history();
                    } else if let Some(err) = error {
                        self.benchmark_sync_error = Some(err.clone());
                        self.set_status_warn(format!("Benchmark #{benchmark_id} sync error: {err}"));
                    }
                }
                WorkerEvent::BenchmarkCatalogLoaded { catalog } => {
                    self.benchmark_catalog_loading = false;
                    match catalog {
                        Ok(list) => {
                            self.set_status_info(format!(
                                "Loaded {} benchmarks from KovaaK's catalog",
                                list.len()
                            ));
                            self.benchmark_catalog = Some(list);
                            self.recompute_benchmark_opportunities();
                        }
                        Err(err) => {
                            self.set_status_warn(format!("Benchmark catalog fetch failed: {err}"));
                        }
                    }
                }
                WorkerEvent::EvxlCatalogLoaded {
                    profiles,
                    evxl_count,
                } => {
                    self.evxl_catalog_loading = false;
                    match profiles {
                        Ok(merged) => {
                            let prev_name = self
                                .benchmark_profiles
                                .get(self.benchmarks_ui_state.selected_benchmark_idx)
                                .map(|p| p.benchmark_name.clone());
                            self.benchmark_profiles = merged;
                            if let Some(name) = prev_name
                                && let Some(idx) = self
                                    .benchmark_profiles
                                    .iter()
                                    .position(|p| p.benchmark_name.eq_ignore_ascii_case(&name))
                            {
                                self.benchmarks_ui_state.selected_benchmark_idx = idx;
                            }
                            needs_rebuild = true;
                            self.recompute_active_benchmark();
                            self.set_status_info(format!(
                                "Loaded {evxl_count} benchmarks live from evxl.app ({} total available)",
                                self.benchmark_profiles.len()
                            ));
                        }
                        Err(err) => {
                            self.set_status_warn(format!("evxl.app catalog load failed: {err}"));
                        }
                    }
                }
                WorkerEvent::BenchmarkTopMetaPrefetchDone {
                    fetched,
                    skipped,
                    total,
                } => {
                    self.benchmark_sens_prefetch_in_progress = false;
                    if fetched > 0 {
                        needs_rebuild = true;
                    }
                    self.set_status_info(format!(
                        "Top-100 sensitivity ready: {fetched} fetched, {skipped} cached ({total} scenarios)"
                    ));
                }
                WorkerEvent::BenchmarkRankHistoryLoaded { benchmark_id, runs } => {
                    if self.benchmark_rank_history_bid == Some(benchmark_id) {
                        self.benchmark_rank_history_runs = runs;
                        self.recompute_benchmark_rank_history();
                    }
                }
                WorkerEvent::ScenarioTopMetaLoaded { lid, meta, error } => {
                    if let Some(ref m) = meta {
                        let compact = m.to_compact();
                        if compact.is_useful()
                            && let Some(sc) = self.scenarios.iter_mut().find(|s| s.lid == lid)
                        {
                            sc.top_meta = Some(compact);
                        }
                    }
                    if self.selected_top_meta_lid.as_deref() == Some(lid.as_str()) {
                        self.selected_top_meta_loading = false;
                        if let Some(m) = meta {
                            self.selected_top_meta = Some(m);
                            self.selected_top_meta_error = None;
                            self.pending_top_meta_auto_fetch = None;
                        } else if let Some(ref err) = error {
                            log::warn!("Top-100 sensitivity fetch failed for lid {lid}: {err}");
                            self.selected_top_meta_error = error;
                            self.pending_top_meta_auto_fetch = None;
                        } else if self.allow_auto_network
                            && self.inspector_open
                            && self.selected_top_meta_auto_tried_lid.as_deref()
                                != Some(lid.as_str())
                        {
                            let has_published = self
                                .scenarios
                                .iter()
                                .find(|s| s.lid == lid)
                                .and_then(|s| s.top_meta.as_ref())
                                .is_some_and(|tm| tm.cm.is_some());
                            if !has_published {
                                self.selected_top_meta_auto_tried_lid = Some(lid.clone());
                                self.pending_top_meta_auto_fetch =
                                    Some((lid, Instant::now() + Duration::from_millis(300)));
                            }
                        }
                    }
                }
            }
        }

        if needs_rebuild {
            self.rebuild_rows();
            rebuilds += 1;
        }
        if needs_next_rank {
            self.trigger_next_rank_refresh();
        }
        rebuilds
    }

    fn drain_events(&mut self) {
        let events = self.rx.drain();
        let _ = self.drain_worker_events(events);

        // Periodic auto-refresh timer check.
        if self.startup_done
            && self.config.auto_refresh
            && !self.fetch_in_progress
            && !self.config.username.trim().is_empty()
            && !self.password.is_empty()
        {
            let interval = Duration::from_secs(u64::from(self.config.refresh_interval.max(1)) * 3600);
            if self.last_auto_refresh.elapsed() >= interval {
                self.start_fetch(FetchMode::AutoRefresh);
            }
        }

        // Flush debounced column width saves after drag finishes.
        if let Some(due) = self.pending_width_save_at
            && Instant::now() >= due
        {
            self.pending_width_save_at = None;
            self.persist_config();
        }

        // Flush debounced Inspector Top-100 sensitivity auto-load.
        if let Some((lid, due)) = self.pending_top_meta_auto_fetch.clone()
            && Instant::now() >= due
        {
            self.pending_top_meta_auto_fetch = None;
            if self.allow_auto_network
                && self.inspector_open
                && self.selected_top_meta_lid.as_deref() == Some(lid.as_str())
                && self.selected_top_meta.is_none()
                && !self.selected_top_meta_loading
            {
                self.selected_top_meta_loading = true;
                self.selected_top_meta_error = None;
                spawn_load_scenario_top_meta(
                    self.db.clone(),
                    lid,
                    true,
                    false,
                    Arc::clone(&self.shutdown),
                    self.notifier.clone(),
                );
            }
        }
    }

    fn next_timer_repaint_delay(&self) -> Option<Duration> {
        let mut delay: Option<Duration> = None;

        if self.startup_done
            && self.config.auto_refresh
            && !self.fetch_in_progress
            && !self.config.username.trim().is_empty()
            && !self.password.is_empty()
        {
            let interval =
                Duration::from_secs(u64::from(self.config.refresh_interval.max(1)) * 3600);
            let remaining = interval
                .saturating_sub(self.last_auto_refresh.elapsed())
                .max(Duration::from_secs(1));
            delay = Some(delay.map_or(remaining, |d| d.min(remaining)));
        }

        if let Some(due) = self.pending_width_save_at {
            let remaining = due.saturating_duration_since(Instant::now());
            delay = Some(delay.map_or(remaining, |d| d.min(remaining)));
        }

        if let Some((_, due)) = &self.pending_top_meta_auto_fetch {
            let remaining = due.saturating_duration_since(Instant::now());
            delay = Some(delay.map_or(remaining, |d| d.min(remaining)));
        }

        delay
    }

    fn render_header(&mut self, ui: &mut egui::Ui) {
        let avail_w = ui.available_width();
        let compact = avail_w < 920.0;
        let ultra_compact = avail_w < 840.0;
        let title_size = if ultra_compact {
            14.0
        } else if compact {
            15.0
        } else {
            20.0
        };
        let title_gap = if compact { 3.0 } else { 12.0 };
        let brand_title = if ultra_compact {
            "KovaaK's"
        } else if compact {
            "KovaaK's Tracker"
        } else {
            "KovaaK's Scenario Tracker"
        };
        ui.allocate_ui_with_layout(
            Vec2::new(avail_w, 28.0),
            Layout::left_to_right(Align::Center),
            |ui| {
                if compact {
                    ui.spacing_mut().item_spacing.x = 4.0;
                }
                theme::paint_crosshair(ui, 20.0, theme::PRIMARY_RED);
                ui.add_space(2.0);
                ui.label(theme::bold_text(
                    brand_title,
                    title_size,
                    theme::PRIMARY_RED,
                ));
                ui.add_space(title_gap);
                // Crisp subtle divider between brand title and top-level navigation tabs.
                let (div_rect, _) = ui.allocate_exact_size(Vec2::new(1.0, 18.0), Sense::hover());
                ui.painter().line_segment(
                    [div_rect.center_top(), div_rect.center_bottom()],
                    Stroke::new(1.0_f32, theme::BORDER_COLOR),
                );
                ui.add_space(if compact { 2.0 } else { 4.0 });

                if theme::nav_tab(
                    ui,
                    "Tracker",
                    self.active_tab == ActiveTab::Tracker,
                    theme::PRIMARY_RED,
                ) {
                    self.active_tab = ActiveTab::Tracker;
                }
                if theme::nav_tab(
                    ui,
                    "Analytics",
                    self.active_tab == ActiveTab::Analytics,
                    theme::PRIMARY_RED,
                ) {
                    self.active_tab = ActiveTab::Analytics;
                }
                if theme::nav_tab(
                    ui,
                    "Aimer Twin",
                    self.active_tab == ActiveTab::AimerTwin,
                    theme::PRIMARY_RED,
                ) {
                    self.active_tab = ActiveTab::AimerTwin;
                }
                if theme::nav_tab(
                    ui,
                    "Benchmarks",
                    self.active_tab == ActiveTab::Benchmarks,
                    theme::PRIMARY_RED,
                ) {
                    self.active_tab = ActiveTab::Benchmarks;
                    self.recompute_active_benchmark();
                    if self.benchmark_rank_history_runs.is_empty() {
                        self.request_active_benchmark_rank_history();
                    }
                }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if theme::icon_button(
                    ui,
                    theme::ButtonIcon::Gear,
                    None,
                    theme::ButtonStyle::subtle(),
                )
                .on_hover_text("Settings (Ctrl+,)")
                .clicked()
                {
                    self.open_settings_modal();
                }

                if self.fetch_in_progress {
                    if theme::icon_button(
                        ui,
                        theme::ButtonIcon::Stop,
                        Some("Stop"),
                        theme::ButtonStyle::danger_outline(),
                    )
                    .clicked()
                    {
                        self.request_cancel_fetch();
                    }
                } else {
                    let refresh_resp = theme::icon_button(
                        ui,
                        theme::ButtonIcon::Refresh,
                        Some("Refresh"),
                        theme::ButtonStyle::solid(theme::PRIMARY_RED),
                    )
                    .on_hover_text(
                        "Refresh scores (F5 · Shift+click or right-click for full uncached sweep)",
                    );
                    if refresh_resp.clicked() {
                        let force_full = ui.input(|i| i.modifiers.shift);
                        if self.config.username.trim().is_empty() || self.password.is_empty() {
                            self.open_login_modal();
                        } else if force_full {
                            self.start_fetch(FetchMode::ForceFull);
                        } else {
                            self.start_fetch(FetchMode::ManualRefresh);
                        }
                    }
                    refresh_resp.context_menu(|ui| {
                        if ui.button("Refresh (smart cache)").clicked() {
                            ui.close_menu();
                            if self.config.username.trim().is_empty() || self.password.is_empty() {
                                self.open_login_modal();
                            } else {
                                self.start_fetch(FetchMode::ManualRefresh);
                            }
                        }
                        if ui.button("Force Full Refresh (all scenarios)").clicked() {
                            ui.close_menu();
                            if self.config.username.trim().is_empty() || self.password.is_empty() {
                                self.open_login_modal();
                            } else {
                                self.start_fetch(FetchMode::ForceFull);
                            }
                        }
                    });
                }

                let autoplay_style = if self.autoplay_active {
                    theme::ButtonStyle::solid(theme::AUTOPLAY_GREEN)
                } else {
                    theme::ButtonStyle::subtle()
                };
                let autoplay_lbl = if self.autoplay_active {
                    if self.autoplay_scope == AutoplayScope::ActiveBenchmark {
                        if compact {
                            "Bench"
                        } else {
                            "Autoplay: Bench"
                        }
                    } else {
                        match self.config.autoplay_mode {
                            AutoplayMode::SmartRotate => {
                                if compact {
                                    "Smart"
                                } else {
                                    "Autoplay: Smart"
                                }
                            }
                            AutoplayMode::EveryRun => {
                                if compact {
                                    "Auto: ON"
                                } else {
                                    "Autoplay: ON"
                                }
                            }
                        }
                    }
                } else if self.active_tab == ActiveTab::Benchmarks
                    && self.evaluated_benchmark.is_some()
                {
                    if compact {
                        "Auto Bench"
                    } else {
                        "Autoplay Bench"
                    }
                } else {
                    "Autoplay"
                };
                let bench_name_opt = self
                    .evaluated_benchmark
                    .as_ref()
                    .map(|ev| format!("{} {}", ev.benchmark_name, ev.difficulty_name));
                let has_synced_bench = bench_name_opt.is_some();
                let autoplay_tip = if self.autoplay_active {
                    match self.autoplay_scope {
                        AutoplayScope::ActiveBenchmark => {
                            "Benchmark Autoplay active — click to stop, or open menu to change scope/mode"
                                .to_string()
                        }
                        AutoplayScope::GlobalTracker => format!(
                            "Tracker Autoplay active ({}) — click to stop, or open menu to change scope/mode",
                            self.config.autoplay_mode.label()
                        ),
                    }
                } else if let Some(ref bname) = bench_name_opt {
                    if self.active_tab == ActiveTab::Benchmarks {
                        format!(
                            "Start Autoplay inside {bname} (ordered by Push Queue) — right-click or use the options menu"
                        )
                    } else {
                        match self.config.autoplay_mode {
                            AutoplayMode::SmartRotate => format!(
                                "Start Smart Rotate (rotates after {} dry runs or PB drop) — right-click or use the options menu",
                                self.config.autoplay_max_dry_runs
                            ),
                            AutoplayMode::EveryRun => {
                                "Start Every Run (advances after every score CSV) — right-click or use the options menu"
                                    .to_string()
                            }
                        }
                    }
                } else {
                    match self.config.autoplay_mode {
                        AutoplayMode::SmartRotate => format!(
                            "Smart Rotate (auto-rotates after {} dry runs or PB drop) — right-click or use the options menu",
                            self.config.autoplay_max_dry_runs
                        ),
                        AutoplayMode::EveryRun => {
                            "Every Run (advances after every score CSV) — right-click or use the options menu"
                                .to_string()
                        }
                    }
                };

                let mut menu_set_scope: Option<AutoplayScope> = None;
                let mut menu_set_mode: Option<AutoplayMode> = None;
                let mut menu_set_dry: Option<u32> = None;
                let mut menu_toggle_audio = false;
                let mut menu_skip = false;
                let mut menu_stop = false;

                let popup_id = ui.make_persistent_id("header_autoplay_options_popup");
                let menu_open = ui.memory(|m| m.is_popup_open(popup_id));
                let caret_style = if menu_open {
                    theme::ButtonStyle {
                        fill: theme::SEGMENT_ACTIVE_BG,
                        border: Stroke::new(1.0_f32, theme::SEGMENT_ACTIVE_BORDER),
                        fg: egui::Color32::WHITE,
                        bold: false,
                        enabled: true,
                    }
                } else {
                    theme::ButtonStyle::subtle()
                };
                let caret_resp = theme::icon_button(
                    ui,
                    theme::ButtonIcon::ChevronDown,
                    None,
                    caret_style,
                )
                .on_hover_text("Autoplay scope & rotation options");
                if caret_resp.clicked() {
                    ui.memory_mut(|m| m.toggle_popup(popup_id));
                }
                egui::popup::popup_below_widget(
                    ui,
                    popup_id,
                    &caret_resp,
                    egui::PopupCloseBehavior::CloseOnClickOutside,
                    |ui| {
                        ui.set_min_width(225.0);
                        ui.spacing_mut().item_spacing = Vec2::new(4.0, 2.0);
                        ui.label(theme::bold_text(
                            "QUEUE SCOPE",
                            10.0,
                            theme::TEXT_MUTED,
                        ));
                        if theme::popup_menu_check_item(
                            ui,
                            "Tracker Queue",
                            self.autoplay_scope == AutoplayScope::GlobalTracker,
                            true,
                        )
                        .clicked()
                        {
                            menu_set_scope = Some(AutoplayScope::GlobalTracker);
                            ui.memory_mut(|m| m.close_popup());
                        }
                        let bench_item = match &bench_name_opt {
                            Some(n) => format!("Benchmark: {n}"),
                            None => "Active Benchmark (sync a pack)".to_string(),
                        };
                        if theme::popup_menu_check_item(
                            ui,
                            &bench_item,
                            self.autoplay_scope == AutoplayScope::ActiveBenchmark,
                            has_synced_bench,
                        )
                        .clicked()
                        {
                            menu_set_scope = Some(AutoplayScope::ActiveBenchmark);
                            ui.memory_mut(|m| m.close_popup());
                        }
                        ui.separator();
                        ui.label(theme::bold_text(
                            "ROTATION MODE",
                            10.0,
                            theme::TEXT_MUTED,
                        ));
                        let is_smart = self.config.autoplay_mode == AutoplayMode::SmartRotate;
                        if theme::popup_menu_check_item(
                            ui,
                            "Smart Rotate",
                            is_smart,
                            true,
                        )
                        .on_hover_text("Stays after a PB if strong Climb Score remains; rotates after dry runs")
                        .clicked()
                        {
                            menu_set_mode = Some(AutoplayMode::SmartRotate);
                            ui.memory_mut(|m| m.close_popup());
                        }
                        if theme::popup_menu_check_item(
                            ui,
                            "Every Run",
                            !is_smart,
                            true,
                        )
                        .on_hover_text("Advances to the next scenario after every completed local CSV")
                        .clicked()
                        {
                            menu_set_mode = Some(AutoplayMode::EveryRun);
                            ui.memory_mut(|m| m.close_popup());
                        }
                        ui.separator();
                        ui.label(theme::bold_text(
                            "ROTATE AFTER DRY RUNS",
                            10.0,
                            theme::TEXT_MUTED,
                        ));
                        for n in [2u32, 3, 5] {
                            let sel = self.config.autoplay_max_dry_runs == n;
                            if theme::popup_menu_check_item(
                                ui,
                                &format!("{n} runs"),
                                sel,
                                is_smart,
                            )
                            .clicked()
                            {
                                menu_set_dry = Some(n);
                                ui.memory_mut(|m| m.close_popup());
                            }
                        }
                        ui.separator();
                        if theme::popup_menu_check_item(
                            ui,
                            "Audio Cues (minimized)",
                            self.config.autoplay_audio_cues,
                            true,
                        )
                        .on_hover_text(
                            "Play subtle tones for Stay / Syncing PB / Rotate while KovaaK's is fullscreen",
                        )
                        .clicked()
                        {
                            menu_toggle_audio = true;
                            ui.memory_mut(|m| m.close_popup());
                        }
                        if self.autoplay_active {
                            ui.separator();
                            if theme::popup_menu_item(ui, "Skip to Next Scenario", true)
                                .clicked()
                            {
                                menu_skip = true;
                                ui.memory_mut(|m| m.close_popup());
                            }
                            if theme::popup_menu_item(ui, "Stop Autoplay", true).clicked() {
                                menu_stop = true;
                                ui.memory_mut(|m| m.close_popup());
                            }
                        }
                    },
                );

                let autoplay_resp = theme::icon_button(
                    ui,
                    if self.autoplay_active {
                        theme::ButtonIcon::Stop
                    } else {
                        theme::ButtonIcon::Play
                    },
                    Some(autoplay_lbl),
                    autoplay_style,
                )
                .on_hover_text(autoplay_tip);
                if autoplay_resp.clicked() {
                    if self.autoplay_active {
                        self.autoplay_active = false;
                        self.autoplay_current_scenario = None;
                        self.autoplay_sync_status = None;
                        self.status_text = "Autoplay OFF".to_string();
                    } else if self.active_tab == ActiveTab::Benchmarks && has_synced_bench {
                        self.toggle_benchmark_autoplay();
                    } else {
                        self.autoplay_active = true;
                        self.autoplay_scope = AutoplayScope::GlobalTracker;
                        self.autoplay_runs_on_current = 0;
                        self.autoplay_dry_runs_on_current = 0;
                        self.autoplay_recently_finished.clear();
                        let target = self.selected_scenario.clone().or_else(|| {
                            self.filtered_indices
                                .first()
                                .map(|&i| self.all_rows[i].scenario_name.clone())
                        });
                        if let Some(name) = target {
                            self.selected_scenario = Some(name.clone());
                            self.autoplay_current_scenario = Some(name.clone());
                            self.status_text = format!(
                                "Autoplay ON ({}) - waiting for score on: {name}",
                                self.config.autoplay_mode.label()
                            );
                        } else {
                            self.autoplay_current_scenario = None;
                            self.status_text =
                                "Autoplay ON - select or play a scenario to begin".to_string();
                        }
                    }
                }
                autoplay_resp.context_menu(|ui| {
                    ui.label(theme::bold_text("QUEUE SCOPE", 10.5, theme::TEXT_SECONDARY));
                    if ui
                        .selectable_label(
                            self.autoplay_scope == AutoplayScope::GlobalTracker,
                            "Tracker Queue",
                        )
                        .clicked()
                    {
                        menu_set_scope = Some(AutoplayScope::GlobalTracker);
                        ui.close_menu();
                    }
                    if ui
                        .add_enabled(
                            has_synced_bench,
                            egui::SelectableLabel::new(
                                self.autoplay_scope == AutoplayScope::ActiveBenchmark,
                                bench_name_opt
                                    .as_deref()
                                    .map(|n| format!("Benchmark: {n}"))
                                    .unwrap_or_else(|| "Active Benchmark".to_string()),
                            ),
                        )
                        .clicked()
                    {
                        menu_set_scope = Some(AutoplayScope::ActiveBenchmark);
                        ui.close_menu();
                    }
                    ui.separator();
                    ui.label(theme::bold_text("AUTOPLAY MODE", 10.5, theme::TEXT_SECONDARY));
                    let is_smart = self.config.autoplay_mode == AutoplayMode::SmartRotate;
                    if ui
                        .selectable_label(is_smart, "Smart Rotate (recommended)")
                        .clicked()
                    {
                        menu_set_mode = Some(AutoplayMode::SmartRotate);
                        ui.close_menu();
                    }
                    if ui
                        .selectable_label(!is_smart, "Every Run (classic sweep)")
                        .clicked()
                    {
                        menu_set_mode = Some(AutoplayMode::EveryRun);
                        ui.close_menu();
                    }
                    ui.separator();
                    ui.label(theme::bold_text(
                        "ROTATE AFTER DRY RUNS",
                        10.5,
                        theme::TEXT_SECONDARY,
                    ));
                    for n in [2u32, 3, 5] {
                        let sel = self.config.autoplay_max_dry_runs == n;
                        if ui
                            .selectable_label(sel, format!("{n} runs without PB"))
                            .clicked()
                        {
                            menu_set_dry = Some(n);
                            ui.close_menu();
                        }
                    }
                    ui.separator();
                    if ui
                        .selectable_label(
                            self.config.autoplay_audio_cues,
                            "Audio cues (minimized)",
                        )
                        .clicked()
                    {
                        menu_toggle_audio = true;
                        ui.close_menu();
                    }
                });

                if let Some(scope) = menu_set_scope {
                    match scope {
                        AutoplayScope::ActiveBenchmark => {
                            if !(self.autoplay_active
                                && self.autoplay_scope == AutoplayScope::ActiveBenchmark)
                            {
                                self.toggle_benchmark_autoplay();
                            }
                        }
                        AutoplayScope::GlobalTracker => {
                            self.autoplay_scope = AutoplayScope::GlobalTracker;
                            if self.autoplay_active {
                                self.status_text = format!(
                                    "Autoplay scope: Tracker ({})",
                                    self.config.autoplay_mode.label()
                                );
                            }
                        }
                    }
                }
                if let Some(mode) = menu_set_mode {
                    self.config.autoplay_mode = mode;
                    self.persist_config();
                }
                if let Some(n) = menu_set_dry {
                    self.config.autoplay_max_dry_runs = n;
                    self.config.autoplay_mode = AutoplayMode::SmartRotate;
                    self.persist_config();
                }
                if menu_toggle_audio {
                    self.config.autoplay_audio_cues = !self.config.autoplay_audio_cues;
                    self.persist_config();
                    self.status_text = if self.config.autoplay_audio_cues {
                        "Autoplay audio cues ON".to_string()
                    } else {
                        "Autoplay audio cues OFF".to_string()
                    };
                }
                if menu_skip {
                    self.autoplay_skip_to_next();
                }
                if menu_stop {
                    self.autoplay_active = false;
                    self.autoplay_current_scenario = None;
                    self.autoplay_sync_status = None;
                    self.status_text = "Autoplay OFF".to_string();
                }
            });
            },
        );
    }

    fn render_top_and_filter_bars(&mut self, ui: &mut egui::Ui) -> Option<egui::Pos2> {
        let mut open_col_menu_at: Option<egui::Pos2> = None;
        let avail_w = ui.available_width();
        let (filtered_pts, filtered_pot) =
            compute_filtered_point_totals(&self.all_rows, &self.filtered_indices);
        let (pts_display, pot_display, next_display) = if self.config.always_show_total_points {
            (
                format_with_commas(self.global_stats.points),
                format_with_commas(filtered_pot),
                self.next_rank_display.clone(),
            )
        } else {
            (
                format_with_commas(filtered_pts),
                format_with_commas(filtered_pot),
                "+?".to_string(),
            )
        };
        let rows_str = format!(
            "{} rows",
            format_with_commas(self.filtered_indices.len() as i64)
        );
        let show_total = self.config.always_show_total_points;
        let nr_breakdown = self.next_rank_breakdown.clone();
        let short_eta = (show_total && next_display.starts_with('+'))
            .then(|| nr_breakdown.grind_time_short.clone())
            .flatten();
        let build_next_rank_job = |size: f32| {
            let mut job = egui::text::LayoutJob::default();
            job.append(
                &next_display,
                0.0,
                egui::TextFormat::simple(
                    egui::FontId::new(size, theme::bold_family()),
                    theme::TEXT_PRIMARY,
                ),
            );
            if let Some(ref eta) = short_eta {
                let eta_color = if eta == "0m" {
                    theme::AUTOPLAY_GREEN
                } else if eta.starts_with('>') {
                    theme::TEXT_SECONDARY
                } else {
                    theme::YELLOW
                };
                job.append(
                    &format!(" ({eta})"),
                    0.0,
                    egui::TextFormat::simple(egui::FontId::proportional(size - 0.5), eta_color),
                );
            }
            job
        };
        let tooltip_ui = move |ui: &mut egui::Ui| {
            let (live_gap, grind_detail, pace_eta, left, cur_pct, req_pct, cal_note) = if show_total
            {
                (
                    nr_breakdown.live_gap.as_str(),
                    nr_breakdown.grind_time_detail.as_str(),
                    nr_breakdown.pace_eta.as_deref(),
                    nr_breakdown.scenarios_left.as_str(),
                    nr_breakdown.global_avg_pct.as_str(),
                    nr_breakdown.required_avg_pct.as_str(),
                    nr_breakdown.grind_calibration_note.as_deref(),
                )
            } else {
                ("?", "?", None, "?", "?", "?", None)
            };
            let grind_color = if grind_detail.starts_with("0m") {
                theme::AUTOPLAY_GREEN
            } else if grind_detail.starts_with('~') {
                theme::YELLOW
            } else {
                theme::TEXT_PRIMARY
            };
            egui::Grid::new("next_rank_tooltip_grid")
                .num_columns(2)
                .spacing([14.0, 4.0])
                .show(ui, |ui| {
                    ui.label(theme::bold_text(
                        "Live Gap to Target:",
                        12.0,
                        theme::TEXT_PRIMARY,
                    ));
                    ui.label(RichText::new(live_gap).size(12.0));
                    ui.end_row();
                    ui.label(theme::bold_text(
                        "Est. Grind Time:",
                        12.0,
                        theme::TEXT_PRIMARY,
                    ));
                    ui.label(RichText::new(grind_detail).size(12.0).color(grind_color));
                    ui.end_row();
                    if let Some(pace) = pace_eta {
                        ui.label(theme::bold_text(
                            "At Recent Pace:",
                            12.0,
                            theme::TEXT_PRIMARY,
                        ));
                        ui.label(RichText::new(pace).size(12.0));
                        ui.end_row();
                    }
                    ui.label(theme::bold_text(
                        "Scenarios to Next:",
                        12.0,
                        theme::TEXT_PRIMARY,
                    ));
                    ui.label(RichText::new(left).size(12.0));
                    ui.end_row();
                    ui.label(theme::bold_text(
                        "Current Avg Percentile:",
                        12.0,
                        theme::TEXT_PRIMARY,
                    ));
                    ui.label(RichText::new(cur_pct).size(12.0));
                    ui.end_row();
                    ui.label(theme::bold_text(
                        "Required Avg Percentile:",
                        12.0,
                        theme::TEXT_PRIMARY,
                    ));
                    ui.label(RichText::new(req_pct).size(12.0));
                    ui.end_row();
                });
            if let Some(note) = cal_note {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(note)
                        .color(theme::TEXT_SECONDARY)
                        .size(10.5),
                );
            }
        };

        let render_search_field = |ui: &mut egui::Ui, search: &mut String, width: f32| -> bool {
            let mut changed = false;
            let search_resp = ui.add(
                egui::TextEdit::singleline(search)
                    .id(egui::Id::new("tracker_search_input"))
                    .desired_width(width)
                    .margin(Margin::symmetric(8, 5))
                    .hint_text("Search scenarios, friends, scores... (/)"),
            );
            if search_resp.changed() {
                changed = true;
            }
            if !search.is_empty()
                && theme::compact_menu_action(ui, "Clear", true)
                    .on_hover_text("Clear search (Esc)")
                    .clicked()
            {
                search.clear();
                changed = true;
            }
            changed
        };

        let wide_threshold = if short_eta.is_some() { 860.0 } else { 780.0 };
        if avail_w >= wide_threshold {
            // Wide single-row layout: search input left, global stats right on one baseline
            ui.allocate_ui_with_layout(
                Vec2::new(avail_w, 28.0),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.label(RichText::new("Filter:").color(theme::TEXT_SECONDARY).size(12.0));
                    if render_search_field(ui, &mut self.filters.search, 250.0) {
                        self.reapply_filter_and_sort();
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        ui.label(
                            RichText::new(&rows_str)
                                .color(theme::TEXT_SECONDARY)
                                .size(12.0),
                        );
                        ui.add_space(14.0);

                        ui.label(theme::bold_text(&pot_display, 12.0, theme::TEXT_PRIMARY))
                            .on_hover_text(
                                "Maximum remaining global leaderboard points if you ranked #1 on every listed scenario (separate from Climb Score)",
                            );
                        ui.label(
                            RichText::new("Point Ceiling:")
                                .color(theme::TEXT_SECONDARY)
                                .size(12.0),
                        )
                        .on_hover_text(
                            "Maximum remaining global leaderboard points if you ranked #1 on every listed scenario (separate from Climb Score)",
                        );
                        ui.add_space(6.0);
                        let (d1, _) = ui.allocate_exact_size(Vec2::new(1.0, 13.0), Sense::hover());
                        ui.painter().line_segment(
                            [d1.center_top(), d1.center_bottom()],
                            Stroke::new(1.0_f32, theme::BORDER_COLOR),
                        );
                        ui.add_space(6.0);

                        ui.label(theme::bold_text(&pts_display, 12.0, theme::TEXT_PRIMARY));
                        ui.label(
                            RichText::new("Points:")
                                .color(theme::TEXT_SECONDARY)
                                .size(12.0),
                        );
                        ui.add_space(6.0);
                        let (d2, _) = ui.allocate_exact_size(Vec2::new(1.0, 13.0), Sense::hover());
                        ui.painter().line_segment(
                            [d2.center_top(), d2.center_bottom()],
                            Stroke::new(1.0_f32, theme::BORDER_COLOR),
                        );
                        ui.add_space(6.0);

                        let val_resp = ui.add(
                            egui::Label::new(build_next_rank_job(12.0))
                                .selectable(false)
                                .sense(Sense::hover()),
                        );
                        theme::paint_dashed_underline(
                            ui.painter(),
                            val_resp.rect,
                            theme::TEXT_SECONDARY,
                        );
                        if val_resp.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::Help);
                        }
                        val_resp.on_hover_ui(tooltip_ui.clone());

                        let lbl_resp = ui.add(
                            egui::Label::new(
                                RichText::new("Next Rank:")
                                    .color(theme::TEXT_SECONDARY)
                                    .size(12.0),
                            )
                            .selectable(false)
                            .sense(Sense::hover()),
                        );
                        if lbl_resp.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::Help);
                        }
                        lbl_resp.on_hover_ui(tooltip_ui);
                    });
                },
            );
        } else {
            // Narrow responsive layout: search bar on row 1, wrapped stats on row 2 (zero overlap)
            ui.horizontal(|ui| {
                ui.label(RichText::new("Filter:").color(theme::TEXT_SECONDARY).size(12.0));
                let search_w = (avail_w - if self.filters.search.is_empty() { 58.0 } else { 110.0 })
                    .clamp(120.0, 320.0);
                if render_search_field(ui, &mut self.filters.search, search_w) {
                    self.reapply_filter_and_sort();
                }
            });
            ui.add_space(3.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let lbl_resp = ui.add(
                    egui::Label::new(
                        RichText::new("Next Rank:")
                            .color(theme::TEXT_SECONDARY)
                            .size(11.5),
                    )
                    .selectable(false)
                    .sense(Sense::hover()),
                );
                if lbl_resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Help);
                }
                lbl_resp.on_hover_ui(tooltip_ui.clone());
                let val_resp = ui.add(
                    egui::Label::new(build_next_rank_job(11.5))
                        .selectable(false)
                        .sense(Sense::hover()),
                );
                theme::paint_dashed_underline(ui.painter(), val_resp.rect, theme::TEXT_SECONDARY);
                if val_resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Help);
                }
                val_resp.on_hover_ui(tooltip_ui);
                ui.add_space(4.0);
                let (d1, _) = ui.allocate_exact_size(Vec2::new(1.0, 12.0), Sense::hover());
                ui.painter().line_segment(
                    [d1.center_top(), d1.center_bottom()],
                    Stroke::new(1.0_f32, theme::BORDER_COLOR),
                );
                ui.add_space(4.0);

                ui.label(RichText::new("Points:").color(theme::TEXT_SECONDARY).size(11.5));
                ui.label(theme::bold_text(&pts_display, 11.5, theme::TEXT_PRIMARY));
                ui.add_space(4.0);
                let (d2, _) = ui.allocate_exact_size(Vec2::new(1.0, 12.0), Sense::hover());
                ui.painter().line_segment(
                    [d2.center_top(), d2.center_bottom()],
                    Stroke::new(1.0_f32, theme::BORDER_COLOR),
                );
                ui.add_space(4.0);

                ui.label(
                    RichText::new("Ceiling:")
                        .color(theme::TEXT_SECONDARY)
                        .size(11.5),
                )
                .on_hover_text(
                    "Maximum remaining global leaderboard points if you ranked #1 on every listed scenario",
                );
                ui.label(theme::bold_text(&pot_display, 11.5, theme::TEXT_PRIMARY))
                    .on_hover_text(
                        "Maximum remaining global leaderboard points if you ranked #1 on every listed scenario",
                    );
                ui.add_space(4.0);
                let (d3, _) = ui.allocate_exact_size(Vec2::new(1.0, 12.0), Sense::hover());
                ui.painter().line_segment(
                    [d3.center_top(), d3.center_bottom()],
                    Stroke::new(1.0_f32, theme::BORDER_COLOR),
                );
                ui.add_space(4.0);

                ui.label(
                    RichText::new(&rows_str)
                        .color(theme::TEXT_SECONDARY)
                        .size(11.5),
                );
            });
        }

        ui.add_space(4.0);

        let vis_col_count = self.visible_column_indices().len();
        let cols_label = format!("Columns ({vis_col_count}/{})", ALL_COLUMNS.len());
        let zombie_count = self.all_rows.iter().filter(|r| r.is_zombie).count();
        let hidden_count = self.hidden_scenarios.len();
        let zombies_label = if zombie_count > 0 {
            format!("Zombies ({zombie_count})")
        } else {
            "Zombies".to_string()
        };
        let hidden_label = if hidden_count > 0 {
            format!("Hidden ({hidden_count})")
        } else {
            "Hidden".to_string()
        };
        let any_filter_active = !self.filters.search.is_empty()
            || self.filters.losing
            || self.filters.played
            || self.filters.unplayed
            || self.filters.zombies
            || self.filters.hidden;

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum PlayScope {
            All,
            Played,
            Unplayed,
        }

        let play_scope_opts: &[(PlayScope, &str, egui::Color32)] = &[
            (PlayScope::All, "All", theme::NEUTRAL_ACCENT),
            (PlayScope::Played, "Played", theme::NEUTRAL_ACCENT),
            (PlayScope::Unplayed, "Unplayed", theme::NEUTRAL_ACCENT),
        ];

        // Mutually exclusive play scope segmented control + additive status filter chips
        let mut reset_filters = false;
        let mut filter_changed = false;
        let mut hidden_changed = false;
        let mut play_scope = if self.filters.played && !self.filters.unplayed {
            PlayScope::Played
        } else if self.filters.unplayed && !self.filters.played {
            PlayScope::Unplayed
        } else {
            PlayScope::All
        };

        let render_filter_controls =
            |ui: &mut egui::Ui,
             play_scope: &mut PlayScope,
             filters: &mut FilterState,
             filter_changed: &mut bool,
             hidden_changed: &mut bool,
             reset_filters: &mut bool| {
                if theme::segmented_control(ui, play_scope_opts, play_scope, true) {
                    match *play_scope {
                        PlayScope::All => {
                            filters.played = false;
                            filters.unplayed = false;
                        }
                        PlayScope::Played => {
                            filters.played = true;
                            filters.unplayed = false;
                        }
                        PlayScope::Unplayed => {
                            filters.played = false;
                            filters.unplayed = true;
                        }
                    }
                    *filter_changed = true;
                }
                ui.add_space(2.0);
                *filter_changed |=
                    theme::filter_chip(ui, "Losing", &mut filters.losing, theme::YELLOW);
                *filter_changed |=
                    theme::filter_chip(ui, &zombies_label, &mut filters.zombies, theme::ORANGE);
                *hidden_changed |= theme::filter_chip(
                    ui,
                    &hidden_label,
                    &mut filters.hidden,
                    theme::TEXT_SECONDARY,
                );
                if any_filter_active
                    && theme::compact_menu_action(ui, "Reset", true)
                        .on_hover_text("Clear search and all active filters")
                        .clicked()
                {
                    *reset_filters = true;
                }
            };

        let filter_row_threshold = if any_filter_active { 680.0 } else { 640.0 };
        if avail_w >= filter_row_threshold {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                render_filter_controls(
                    ui,
                    &mut play_scope,
                    &mut self.filters,
                    &mut filter_changed,
                    &mut hidden_changed,
                    &mut reset_filters,
                );

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if theme::toolbar_toggle_button(
                        ui,
                        theme::ButtonIcon::Sidebar,
                        "Inspector",
                        self.inspector_open,
                        theme::SEGMENT_ACTIVE_BORDER,
                    )
                    .on_hover_text("Toggle Scenario Inspector (I)")
                    .clicked()
                    {
                        self.inspector_open = !self.inspector_open;
                    }
                    let cols_resp = theme::toolbar_toggle_button(
                        ui,
                        theme::ButtonIcon::Columns,
                        &cols_label,
                        self.column_menu_pos.is_some(),
                        theme::SEGMENT_ACTIVE_BORDER,
                    )
                    .on_hover_text("Choose visible table columns (or right-click any header)");
                    if cols_resp.clicked() {
                        if self.column_menu_pos.is_some() {
                            self.column_menu_pos = None;
                        } else {
                            let anchor = egui::pos2(
                                (cols_resp.rect.right() - 240.0).max(8.0),
                                cols_resp.rect.bottom() + 4.0,
                            );
                            open_col_menu_at = Some(anchor);
                        }
                    }
                });
            });
        } else {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                render_filter_controls(
                    ui,
                    &mut play_scope,
                    &mut self.filters,
                    &mut filter_changed,
                    &mut hidden_changed,
                    &mut reset_filters,
                );
                let cols_resp = theme::toolbar_toggle_button(
                    ui,
                    theme::ButtonIcon::Columns,
                    &cols_label,
                    self.column_menu_pos.is_some(),
                    theme::SEGMENT_ACTIVE_BORDER,
                );
                if cols_resp.clicked() {
                    if self.column_menu_pos.is_some() {
                        self.column_menu_pos = None;
                    } else {
                        open_col_menu_at = Some(egui::pos2(
                            cols_resp.rect.left(),
                            cols_resp.rect.bottom() + 4.0,
                        ));
                    }
                }
                if theme::toolbar_toggle_button(
                    ui,
                    theme::ButtonIcon::Sidebar,
                    "Inspector",
                    self.inspector_open,
                    theme::SEGMENT_ACTIVE_BORDER,
                )
                .clicked()
                {
                    self.inspector_open = !self.inspector_open;
                }
            });
        }

        if reset_filters {
            let was_hidden = self.filters.hidden;
            self.filters = FilterState::default();
            if was_hidden {
                self.rebuild_rows();
            } else {
                self.reapply_filter_and_sort();
            }
        } else if hidden_changed {
            self.rebuild_rows();
        } else if filter_changed {
            self.reapply_filter_and_sort();
        }

        open_col_menu_at
    }

    /// Compact Session Assistant strip showing rolling climb progress, Autoplay status + Skip,
    /// and 1-click climb presets (stacks cleanly on narrow windows).
    fn render_session_assistant_bar(&mut self, ui: &mut egui::Ui) {
        let now_unix = self.effective_now_unix();
        let metrics = analytics::compute_calibration_metrics(&self.analytics, now_unix);
        let avail_w = ui.available_width();
        let active_preset = self.potential_profile.matching_preset();

        let mut preset_clicked: Option<ClimbPreset> = None;
        let mut skip_clicked = false;
        let mut toggle_autoplay_mode = false;
        let mut open_bench_boost = false;
        let bench_boost_pct = if self.potential_profile.benchmark_boost > 0.01 {
            Some((self.potential_profile.benchmark_boost * 100.0).round() as i32)
        } else {
            None
        };

        let (lead_lbl, climb_val, climb_col, detail_str) = if metrics.active_session_runs > 0 {
            let sign = if metrics.active_session_climb >= 0 { "+" } else { "" };
            let mut detail = format!(
                "{} run{} ({} hit{})",
                metrics.active_session_runs,
                if metrics.active_session_runs == 1 { "" } else { "s" },
                metrics.active_session_hits,
                if metrics.active_session_hits == 1 { "" } else { "s" },
            );
            if let Some(v) = metrics.active_session_pts_per_hour {
                detail.push_str(&format!(" · {}/hr", format_with_commas(v.round() as i64)));
            }
            (
                "Session:",
                format!("{sign}{}", format_with_commas(metrics.active_session_climb)),
                if metrics.active_session_climb > 0 {
                    theme::AUTOPLAY_GREEN
                } else {
                    theme::TEXT_PRIMARY
                },
                detail,
            )
        } else if metrics.synced_runs_24h > 0 {
            let sign = if metrics.climb_24h >= 0 { "+" } else { "" };
            let mut detail = format!("{} runs", metrics.synced_runs_24h);
            if let Some(v) = metrics.pts_per_hour_24h {
                detail.push_str(&format!(" · {}/hr", format_with_commas(v.round() as i64)));
            }
            (
                "24h Climb:",
                format!("{sign}{}", format_with_commas(metrics.climb_24h)),
                if metrics.climb_24h > 0 {
                    theme::AUTOPLAY_GREEN
                } else {
                    theme::TEXT_PRIMARY
                },
                detail,
            )
        } else {
            (
                "Assistant:",
                self.potential_profile.name.clone(),
                theme::TEXT_PRIMARY,
                "Pick a climb mode or enable Autoplay".to_string(),
            )
        };

        let autoplay_active = self.autoplay_active;
        let autoplay_scope = self.autoplay_scope;
        let autoplay_mode = self.config.autoplay_mode;
        let dry_runs = self.autoplay_dry_runs_on_current;
        let max_dry = self.effective_max_dry_runs();
        let sync_badge = self.autoplay_sync_badge();
        if sync_badge.as_ref().is_some_and(|(_, _, repaint)| *repaint) {
            ui.ctx().request_repaint_after(Duration::from_millis(500));
        }
        let mut revert_clicked = false;
        let mut dismiss_banner = false;

        if let Some(banner_msg) = self.external_reload_banner.clone() {
            let banner_w = (avail_w - 18.0).max(120.0);
            Frame::new()
                .fill(theme::INPUT_BG)
                .stroke(Stroke::new(1.0_f32, theme::LOG_TEXT))
                .corner_radius(CornerRadius::same(4))
                .inner_margin(Margin::symmetric(8, 4))
                .show(ui, |ui| {
                    ui.set_min_width(banner_w);
                    ui.set_max_width(banner_w);
                    ui.allocate_ui_with_layout(
                        Vec2::new(banner_w, theme::TOOLBAR_CONTROL_H),
                        Layout::right_to_left(Align::Center),
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if theme::compact_secondary_button(ui, "Dismiss", true).clicked() {
                                dismiss_banner = true;
                            }
                            if self.previous_profile_state.is_some()
                                && theme::compact_secondary_button(ui, "Revert", true)
                                    .on_hover_text("Restore the previous Potential profile/formula")
                                    .clicked()
                            {
                                revert_clicked = true;
                            }
                            let text_w = ui.available_width().max(40.0);
                            theme::centered_row(ui, text_w, theme::TOOLBAR_CONTROL_H, |ui| {
                                ui.set_max_width(text_w);
                                ui.label(theme::bold_text(
                                    "Live Reload:",
                                    11.0,
                                    theme::LOG_TEXT,
                                ));
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&banner_msg)
                                            .color(theme::TEXT_PRIMARY)
                                            .size(11.0),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(&banner_msg);
                            });
                        },
                    );
                });
            ui.add_space(4.0);
        }
        if revert_clicked {
            self.revert_last_external_reload();
        } else if dismiss_banner {
            self.external_reload_banner = None;
        }

        let session_w = (avail_w - 18.0).max(120.0);
        Frame::new()
            .fill(theme::INPUT_BG)
            .stroke(Stroke::new(1.0_f32, theme::BORDER_COLOR))
            .corner_radius(CornerRadius::same(4))
            .inner_margin(Margin::symmetric(8, 4))
            .show(ui, |ui| {
                ui.set_min_width(session_w);
                ui.set_max_width(session_w);
                let render_left = |ui: &mut egui::Ui,
                                   skip_clicked: &mut bool,
                                   toggle_mode: &mut bool,
                                   open_bench_boost: &mut bool| {
                    ui.label(RichText::new(lead_lbl).color(theme::TEXT_SECONDARY).size(11.5));
                    ui.label(theme::bold_text(&climb_val, 11.5, climb_col));
                    ui.label(RichText::new(&detail_str).color(theme::TEXT_SECONDARY).size(11.0));
                    if let Some(pct) = bench_boost_pct {
                        if theme::accent_pill_button(
                            ui,
                            &format!("Bench Boost +{pct}%"),
                            theme::LOG_TEXT,
                        )
                        .on_hover_text(format!(
                            "Benchmark Push Queue is boosting Tracker Climb Score by +{pct}%. Click to adjust in Benchmarks → Push Queue."
                        ))
                        .clicked()
                        {
                            *open_bench_boost = true;
                        }
                    }
                    if autoplay_active {
                        ui.label(RichText::new("·").color(theme::TEXT_SECONDARY).size(11.0));
                        let scope_prefix = if autoplay_scope == AutoplayScope::ActiveBenchmark {
                            "Bench · "
                        } else {
                            ""
                        };
                        let mode_badge = match autoplay_mode {
                            AutoplayMode::SmartRotate => {
                                format!("{scope_prefix}Smart ({dry_runs}/{max_dry} dry)")
                            }
                            AutoplayMode::EveryRun => format!("{scope_prefix}Every Run"),
                        };
                        let mode_resp = ui
                            .add(
                                egui::Label::new(theme::bold_text(
                                    mode_badge,
                                    11.0,
                                    theme::AUTOPLAY_GREEN,
                                ))
                                .selectable(false)
                                .sense(Sense::click()),
                            )
                            .on_hover_text("Click to toggle Smart Rotate / Every Run");
                        if mode_resp.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if mode_resp.clicked() {
                            *toggle_mode = true;
                        }
                        if let Some((ref badge_text, badge_col, _)) = sync_badge {
                            ui.label(RichText::new("·").color(theme::TEXT_MUTED).size(11.0));
                            ui.label(theme::bold_text(badge_text, 11.0, badge_col));
                        }
                        if theme::compact_secondary_button(ui, "Skip", true)
                            .on_hover_text("Rotate immediately to the next top scenario")
                            .clicked()
                        {
                            *skip_clicked = true;
                        }
                    }
                };

                let preset_opts: &[(Option<ClimbPreset>, &str, egui::Color32)] = &[
                    (Some(ClimbPreset::Balanced), "Balanced", theme::NEUTRAL_ACCENT),
                    (Some(ClimbPreset::MaxVelocity), "Velocity", theme::NEUTRAL_ACCENT),
                    (Some(ClimbPreset::PbPush), "PB Push", theme::NEUTRAL_ACCENT),
                ];

                let wide_bar_threshold = 610.0
                    + if bench_boost_pct.is_some() { 115.0 } else { 0.0 }
                    + if autoplay_active { 140.0 } else { 0.0 };
                if avail_w >= wide_bar_threshold {
                    theme::centered_row(ui, session_w, theme::TOOLBAR_CONTROL_H, |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        render_left(
                            ui,
                            &mut skip_clicked,
                            &mut toggle_autoplay_mode,
                            &mut open_bench_boost,
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            let mut sel = active_preset;
                            if theme::segmented_control(ui, preset_opts, &mut sel, true)
                                && let Some(p) = sel
                            {
                                preset_clicked = Some(p);
                            }
                            ui.label(
                                RichText::new("Climb Mode:")
                                    .color(theme::TEXT_SECONDARY)
                                    .size(11.0),
                            );
                        });
                    });
                } else {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        render_left(
                            ui,
                            &mut skip_clicked,
                            &mut toggle_autoplay_mode,
                            &mut open_bench_boost,
                        );
                    });
                    ui.add_space(3.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.label(
                            RichText::new("Climb Mode:")
                                .color(theme::TEXT_SECONDARY)
                                .size(11.0),
                        );
                        let mut sel = active_preset;
                        if theme::segmented_control(ui, preset_opts, &mut sel, true)
                            && let Some(p) = sel
                        {
                            preset_clicked = Some(p);
                        }
                    });
                }
            });

        if let Some(preset) = preset_clicked {
            self.apply_climb_preset(preset);
        }
        if open_bench_boost {
            self.active_tab = ActiveTab::Benchmarks;
            self.benchmarks_ui_state.sub_tab = benchmarks::BenchmarkSubTab::Potential;
            self.recompute_active_benchmark();
            self.recompute_benchmark_opportunities();
        }
        if toggle_autoplay_mode {
            self.config.autoplay_mode = match self.config.autoplay_mode {
                AutoplayMode::SmartRotate => AutoplayMode::EveryRun,
                AutoplayMode::EveryRun => AutoplayMode::SmartRotate,
            };
            self.persist_config();
            self.status_text = format!("Autoplay mode: {}", self.config.autoplay_mode.label());
        }
        if skip_clicked {
            self.autoplay_skip_to_next();
        }
    }

    /// Slim active-Autoplay status strip shown on non-Tracker tabs (Benchmarks, Analytics, Aimer Twin)
    /// so users always see which queue is active and can Skip or Stop without leaving their tab.
    fn render_global_autoplay_banner(&mut self, ui: &mut egui::Ui) {
        if !self.autoplay_active || self.active_tab == ActiveTab::Tracker {
            return;
        }
        let avail_w = ui.available_width();
        let scope_label = match self.autoplay_scope {
            AutoplayScope::ActiveBenchmark => match &self.evaluated_benchmark {
                Some(ev) => format!("Benchmark ({} {})", ev.benchmark_name, ev.difficulty_name),
                None => "Benchmark".to_string(),
            },
            AutoplayScope::GlobalTracker => "Tracker".to_string(),
        };
        let dry_runs = self.autoplay_dry_runs_on_current;
        let max_dry = self.effective_max_dry_runs();
        let mode_str = match self.config.autoplay_mode {
            AutoplayMode::SmartRotate => format!("Smart ({dry_runs}/{max_dry} dry)"),
            AutoplayMode::EveryRun => "Every Run".to_string(),
        };
        let cur_sc = self
            .autoplay_current_scenario
            .as_deref()
            .unwrap_or("Waiting for run...");
        let sync_badge = self.autoplay_sync_badge();
        if sync_badge.as_ref().is_some_and(|(_, _, repaint)| *repaint) {
            ui.ctx().request_repaint_after(Duration::from_millis(500));
        }

        let mut skip_clicked = false;
        let mut stop_clicked = false;

        let banner_inner_w = (avail_w - 22.0).max(160.0);
        Frame::new()
            .fill(theme::INPUT_BG)
            .stroke(Stroke::new(1.0_f32, theme::AUTOPLAY_GREEN.gamma_multiply(0.6)))
            .corner_radius(CornerRadius::same(4))
            .inner_margin(Margin::symmetric(10, 5))
            .show(ui, |ui| {
                ui.set_min_width(banner_inner_w);
                ui.set_max_width(banner_inner_w);
                ui.allocate_ui_with_layout(
                    Vec2::new(banner_inner_w, theme::TOOLBAR_CONTROL_H),
                    Layout::right_to_left(Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if theme::compact_secondary_button(ui, "Stop", true)
                            .on_hover_text("Turn off Autoplay")
                            .clicked()
                        {
                            stop_clicked = true;
                        }
                        if theme::compact_secondary_button(ui, "Skip", true)
                            .on_hover_text("Rotate immediately to the next scenario")
                            .clicked()
                        {
                            skip_clicked = true;
                        }
                        let left_w = ui.available_width().max(80.0);
                        theme::centered_row(ui, left_w, theme::TOOLBAR_CONTROL_H, |ui| {
                            ui.set_max_width(left_w);
                            ui.spacing_mut().item_spacing.x = 6.0;
                            let (dot_r, _) =
                                ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
                            ui.painter()
                                .circle_filled(dot_r.center(), 3.5, theme::AUTOPLAY_GREEN);
                            ui.label(theme::bold_text(
                                format!("Autoplay · {scope_label}"),
                                11.5,
                                theme::AUTOPLAY_GREEN,
                            ));
                            ui.label(RichText::new("·").color(theme::TEXT_MUTED).size(11.0));
                            ui.add(
                                egui::Label::new(
                                    RichText::new(cur_sc)
                                        .color(theme::TEXT_PRIMARY)
                                        .size(11.5),
                                )
                                .truncate(),
                            );
                            ui.label(
                                RichText::new(format!("· {mode_str}"))
                                    .color(theme::TEXT_SECONDARY)
                                    .size(11.0),
                            );
                            if let Some((ref badge_text, badge_col, _)) = sync_badge {
                                ui.label(RichText::new("·").color(theme::TEXT_MUTED).size(11.0));
                                ui.label(theme::bold_text(badge_text, 11.0, badge_col));
                            }
                        });
                    },
                );
            });
        ui.add_space(6.0);

        if stop_clicked {
            self.autoplay_active = false;
            self.autoplay_current_scenario = None;
            self.autoplay_sync_status = None;
            self.status_text = "Autoplay OFF".to_string();
        } else if skip_clicked {
            self.autoplay_skip_to_next();
        }
    }

    fn render_table(&mut self, ui: &mut egui::Ui) -> Option<egui::Pos2> {
        let visible_cols = self.visible_column_indices();
        let auto_fit = self.config.auto_fit_columns;

        let mut sort_clicked: Option<usize> = None;
        let mut open_col_menu_at: Option<egui::Pos2> = None;
        let mut play_requested: Option<String> = None;
        let mut select_requested: Option<String> = None;
        let mut inspect_requested: Option<String> = None;
        let mut hide_requested: Option<String> = None;
        let mut copy_requested: Option<String> = None;
        let mut reset_table_filters = false;
        let mut refresh_from_empty = false;
        let mut observed_widths: Vec<(String, f32)> = Vec::new();
        let any_overlay_open =
            self.login_modal.open || self.settings_modal.open || self.column_menu_pos.is_some();

        let available_w = ui.available_width();
        let total_fixed_w: f32 = if auto_fit {
            available_w
        } else {
            visible_cols
                .iter()
                .map(|&col_idx| {
                    let col_name = ALL_COLUMNS[col_idx];
                    self.config
                        .column_widths
                        .get(col_name)
                        .copied()
                        .unwrap_or_else(|| Self::default_col_width(col_idx))
                        .max(30.0)
                })
                .sum::<f32>()
        };
        const HEADER_HEIGHT: f32 = 31.0;
        const SCROLLBAR_GUTTER_W: f32 = 13.0;
        let needs_hscroll = !auto_fit && total_fixed_w > available_w - SCROLLBAR_GUTTER_W - 4.0;
        let bottom_reserve = if needs_hscroll { 16.0 } else { 0.0 };
        let scroll_to = self.scroll_to_row_idx.take();

        Frame::new()
            .fill(theme::SURFACE_COLOR)
            .stroke(Stroke::new(1.0_f32, theme::BORDER_COLOR))
            .corner_radius(CornerRadius::same(4))
            .inner_margin(Margin::same(1))
            .show(ui, |ui| {
                // Zero item_spacing prevents egui_extras StripLayout's gapless_rect
                // (`max_rect.expand2(0.5 * item_spacing)`) from bleeding 4px outside
                // the left table border or into the right scrollbar gutter.
                ui.spacing_mut().item_spacing = Vec2::ZERO;
                // Disable ScrollArea's default 3px clip_rect_margin so scrolled rows
                // clip cleanly at the header divider and bottom border instead of creeping past.
                ui.visuals_mut().clip_rect_margin = 0.0;

                let table_top_left = ui.cursor().min;
                let inner_w = ui.available_width();
                // Keep the bordered table Frame at full width even though the built-in scrollbar
                // is hidden, so the custom vertical scrollbar sits cleanly *inside* the right border.
                ui.set_min_width(inner_w);
                // Subtract header height and any horizontal scrollbar reserve so the body
                // stays strictly inside the rounded table border with zero overflow.
                let body_max_h = (ui.available_height() - HEADER_HEIGHT - bottom_reserve).max(60.0);

                // Paint the full-width header background across the entire table width
                // (including seamlessly above the vertical scrollbar gutter).
                let full_header_rect =
                    egui::Rect::from_min_size(table_top_left, Vec2::new(inner_w, HEADER_HEIGHT));
                ui.painter().rect_filled(
                    full_header_rect,
                    CornerRadius {
                        nw: 3,
                        ne: 3,
                        sw: 0,
                        se: 0,
                    },
                    theme::HEADER_ROW_BG,
                );

                // Balanced widths for auto-fit mode: Scenario absorbs remaining space,
                // numeric/date columns expand modestly when few columns are visible and
                // scale down smoothly when many columns are enabled.
                let auto_fit_widths: HashMap<usize, f32> = if auto_fit {
                    let scrollbar_reserve = ui.spacing().scroll.allocated_width();
                    let usable_w = (inner_w - scrollbar_reserve).max(320.0);
                    let non_scenario_raw: f32 = visible_cols
                        .iter()
                        .filter(|&&i| i != 0)
                        .map(|&i| Self::default_col_width(i))
                        .sum();
                    let scale = if non_scenario_raw > 0.0 {
                        let max_non_scenario = (usable_w - 220.0).max(120.0);
                        if non_scenario_raw > max_non_scenario {
                            max_non_scenario / non_scenario_raw
                        } else {
                            // Share modest extra space with numeric columns while keeping Scenario dominant.
                            let generous_budget = (usable_w * 0.44).max(non_scenario_raw);
                            (generous_budget / non_scenario_raw).min(1.28)
                        }
                    } else {
                        1.0
                    };
                    visible_cols
                        .iter()
                        .filter(|&&i| i != 0)
                        .map(|&i| (i, (Self::default_col_width(i) * scale).max(60.0)))
                        .collect()
                } else {
                    HashMap::new()
                };

                let mut scroll_info: Option<(egui::Id, f32, f32, f32, f32, f32)> = None;
                let body_top_limit = full_header_rect.bottom();
                let body_bottom_limit = body_top_limit + body_max_h;
                let body_hover_pos = if !any_overlay_open {
                    ui.input(|i| i.pointer.hover_pos()).filter(|p| {
                        p.x >= full_header_rect.left()
                            && p.x <= full_header_rect.right() - SCROLLBAR_GUTTER_W
                            && p.y >= body_top_limit
                            && p.y <= body_bottom_limit
                    })
                } else {
                    None
                };

                let mut render_table_inner = |ui: &mut egui::Ui| {
                    // Keep native wheel scrolling & scroll_to_row, but hide egui 0.31's
                    // un-clamped built-in scrollbar in favor of our strictly-clamped bar below.
                    let mut builder = TableBuilder::new(ui)
                        .id_salt("scenarios_table")
                        .striped(true)
                        .resizable(!auto_fit)
                        .cell_layout(Layout::left_to_right(Align::Center))
                        .min_scrolled_height(0.0)
                        .max_scroll_height(body_max_h)
                        .scroll_bar_visibility(
                            egui::scroll_area::ScrollBarVisibility::AlwaysHidden,
                        )
                        .sense(Sense::click());

                    if let Some(row_idx) = scroll_to {
                        builder = builder.scroll_to_row(row_idx, Some(Align::Center));
                    }

                    for &col_idx in &visible_cols {
                        let col_name = ALL_COLUMNS[col_idx];
                        let col = if auto_fit {
                            if col_idx == 0 {
                                Column::remainder().at_least(180.0).clip(true)
                            } else {
                                let w = auto_fit_widths.get(&col_idx).copied().unwrap_or(100.0);
                                Column::exact(w).clip(true)
                            }
                        } else {
                            let initial = self
                                .config
                                .column_widths
                                .get(col_name)
                                .copied()
                                .unwrap_or_else(|| Self::default_col_width(col_idx))
                                .max(30.0);
                            Column::initial(initial)
                                .at_least(30.0)
                                .resizable(true)
                                .clip(true)
                        };
                        builder = builder.column(col);
                    }
                    if !auto_fit {
                        // Trailing filler column so headers, row stripes, and selections extend
                        // cleanly to the right edge of the card when fewer columns are visible.
                        builder = builder.column(Column::remainder().at_least(1.0));
                    }

                    let all_rows = &self.all_rows;
                    let filtered = &self.filtered_indices;
                    let sort_col = self.sort_col;
                    let sort_asc = self.sort_asc;
                    let selected_name = self.selected_scenario.as_deref();
                    let show_hidden = self.filters.hidden;

                    let scroll_out = builder
                        .header(HEADER_HEIGHT, |mut header| {
                            for (pos, &col_idx) in visible_cols.iter().enumerate() {
                                let col_name = ALL_COLUMNS[col_idx];
                                header.col(|ui| {
                                    let cell_rect = ui.max_rect();
                                    let resp = ui.interact(
                                        cell_rect,
                                        ui.id().with(("tbl_hdr", col_idx)),
                                        Sense::click(),
                                    );
                                    if resp.hovered() {
                                        ui.painter().rect_filled(
                                            cell_rect,
                                            CornerRadius::ZERO,
                                            theme::SURFACE_HOVER,
                                        );
                                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                    // Draw on the left edge (+0.5px inside cell_rect) for pos > 0
                                    // so clip(true) with clip_rect_margin=0 and adjacent columns
                                    // never clip or overpaint the divider.
                                    if pos > 0 {
                                        let x = cell_rect.left() + 0.5;
                                        ui.painter().line_segment(
                                            [
                                                egui::pos2(x, cell_rect.top()),
                                                egui::pos2(x, cell_rect.bottom()),
                                            ],
                                            Stroke::new(1.0_f32, theme::GRID_LINE),
                                        );
                                    }

                                    if !auto_fit {
                                        observed_widths
                                            .push((col_name.to_string(), ui.available_width()));
                                    }
                                    let col_display = display_column_label(col_name);
                                    if is_numeric_table_col(col_idx) {
                                        ui.with_layout(
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                ui.add_space(10.0);
                                                if col_idx == sort_col {
                                                    theme::paint_sort_arrow(
                                                        ui,
                                                        sort_asc,
                                                        theme::TEXT_PRIMARY,
                                                    );
                                                    ui.add_space(6.0);
                                                }
                                                ui.add(
                                                    egui::Label::new(theme::bold_text(
                                                        col_display,
                                                        13.0,
                                                        theme::TEXT_PRIMARY,
                                                    ))
                                                    .truncate()
                                                    .selectable(false)
                                                    .sense(Sense::empty()),
                                                );
                                            },
                                        );
                                    } else {
                                        ui.add_space(10.0);
                                        ui.add(
                                            egui::Label::new(theme::bold_text(
                                                col_display,
                                                13.0,
                                                theme::TEXT_PRIMARY,
                                            ))
                                            .truncate()
                                            .selectable(false)
                                            .sense(Sense::empty()),
                                        );
                                        if col_idx == sort_col {
                                            ui.add_space(6.0);
                                            theme::paint_sort_arrow(
                                                ui,
                                                sort_asc,
                                                theme::TEXT_PRIMARY,
                                            );
                                        }
                                    }

                                    if resp.clicked() {
                                        sort_clicked = Some(col_idx);
                                    }
                                    if resp.secondary_clicked() {
                                        open_col_menu_at = ui
                                            .input(|i| i.pointer.interact_pos())
                                            .or_else(|| Some(cell_rect.left_bottom()));
                                    }
                                    if col_name == "Potential" {
                                        resp.clone().on_hover_text(
                                            "Climb Score (expected global pts/min): combines your skill curve, aim tags, friend anchors, tie walls, score leverage, and clean local run stats.",
                                        );
                                    } else if col_name == "Trend Mult" {
                                        resp.clone().on_hover_text(
                                            "Leaderboard population growth trend (informational only).",
                                        );
                                    }
                                });
                            }
                            if !auto_fit {
                                header.col(|ui| {
                                    let cell_rect = ui.max_rect();
                                    let filler_resp = ui.interact(
                                        cell_rect,
                                        ui.id().with("tbl_hdr_filler"),
                                        Sense::click(),
                                    );
                                    if filler_resp.secondary_clicked() {
                                        open_col_menu_at = ui
                                            .input(|i| i.pointer.interact_pos())
                                            .or_else(|| Some(cell_rect.left_bottom()));
                                    }
                                });
                            }
                        })
                        .body(|body| {
                            body.rows(28.0, filtered.len(), |mut row| {
                                let vis_row_idx = row.index();
                                let data_idx = filtered[vis_row_idx];
                                let rec = &all_rows[data_idx];
                                let is_selected = selected_name == Some(rec.scenario_name.as_str());
                                row.set_selected(is_selected);

                                for (pos, &col_idx) in visible_cols.iter().enumerate() {
                                    row.col(|ui| {
                                        let cell_rect = ui.max_rect();
                                        let row_hovered = !is_selected
                                            && body_hover_pos.is_some_and(|p| {
                                                p.y >= cell_rect.top() && p.y < cell_rect.bottom()
                                            });
                                        if row_hovered {
                                            ui.painter().rect_filled(
                                                cell_rect,
                                                CornerRadius::ZERO,
                                                theme::SURFACE_HOVER,
                                            );
                                        }

                                        let grid_stroke = Stroke::new(1.0_f32, theme::GRID_LINE);
                                        let bottom_y = cell_rect.bottom() - 0.5;
                                        ui.painter().line_segment(
                                            [
                                                egui::pos2(cell_rect.left(), bottom_y),
                                                egui::pos2(cell_rect.right(), bottom_y),
                                            ],
                                            grid_stroke,
                                        );
                                        if pos > 0 {
                                            let x = cell_rect.left() + 0.5;
                                            ui.painter().line_segment(
                                                [
                                                    egui::pos2(x, cell_rect.top()),
                                                    egui::pos2(x, cell_rect.bottom()),
                                                ],
                                                grid_stroke,
                                            );
                                        }

                                        // Skip emitting interactive controls for buffered rows clipped
                                        // outside the visible table body so off-screen buttons never
                                        // collide with the footer status bar in hit-testing/AccessKit.
                                        let cell_in_viewport = cell_rect.center().y
                                            >= body_top_limit + 2.0
                                            && cell_rect.center().y <= body_bottom_limit - 2.0;

                                        let (disp_text, text_color, is_bold) =
                                            format_table_cell_display(col_idx, rec);

                                        if col_idx == 0 {
                                            ui.add_space(4.0);
                                            ui.spacing_mut().item_spacing.x = 4.0;
                                            if cell_in_viewport {
                                                let play_resp = theme::play_icon_button(ui, 24.0);
                                                if play_resp.clicked() {
                                                    play_requested =
                                                        Some(rec.scenario_name.clone());
                                                }
                                            } else {
                                                ui.add_space(24.0);
                                            }
                                            let mut rt = if is_selected {
                                                theme::bold_text(&disp_text, 13.0, egui::Color32::WHITE)
                                            } else {
                                                RichText::new(&disp_text)
                                                    .color(text_color)
                                                    .size(13.0)
                                            };
                                            if rec.is_zombie {
                                                rt = rt.strikethrough();
                                            }
                                            let lbl = ui.add(
                                                egui::Label::new(rt)
                                                    .truncate()
                                                    .selectable(false)
                                                    .sense(if cell_in_viewport {
                                                        Sense::click()
                                                    } else {
                                                        Sense::empty()
                                                    }),
                                            );
                                            if cell_in_viewport {
                                                if lbl.double_clicked() {
                                                    play_requested =
                                                        Some(rec.scenario_name.clone());
                                                } else if lbl.clicked() {
                                                    select_requested =
                                                        Some(rec.scenario_name.clone());
                                                }
                                                lbl.context_menu(|ui| {
                                                    if ui.button("Play Scenario").clicked() {
                                                        play_requested =
                                                            Some(rec.scenario_name.clone());
                                                        ui.close_menu();
                                                    }
                                                    if ui.button("Inspect Scenario").clicked() {
                                                        inspect_requested =
                                                            Some(rec.scenario_name.clone());
                                                        ui.close_menu();
                                                    }
                                                    if ui.button("Copy Scenario Name").clicked() {
                                                        copy_requested =
                                                            Some(rec.scenario_name.clone());
                                                        ui.close_menu();
                                                    }
                                                    let hide_lbl = if show_hidden {
                                                        "Unhide Scenario"
                                                    } else {
                                                        "Hide Scenario"
                                                    };
                                                    if ui.button(hide_lbl).clicked() {
                                                        hide_requested = Some(rec.lid.clone());
                                                        ui.close_menu();
                                                    }
                                                });
                                            }
                                        } else {
                                            let mut rt = if is_bold {
                                                theme::bold_text(&disp_text, 12.5, text_color)
                                            } else {
                                                RichText::new(&disp_text)
                                                    .color(text_color)
                                                    .size(12.5)
                                            };
                                            if rec.is_zombie {
                                                rt = rt.strikethrough();
                                            }
                                            let render_cell = |ui: &mut egui::Ui| {
                                                let lbl = ui.add(
                                                    egui::Label::new(rt)
                                                        .truncate()
                                                        .selectable(false)
                                                        .sense(if cell_in_viewport {
                                                            Sense::click()
                                                        } else {
                                                            Sense::empty()
                                                        }),
                                                );
                                                if cell_in_viewport {
                                                    if col_idx == 5 {
                                                        lbl.clone().on_hover_text(
                                                            rec.potential_breakdown.short_summary(),
                                                        );
                                                    } else if matches!(col_idx, 8 | 12)
                                                        && !rec.cells[col_idx].is_empty()
                                                    {
                                                        lbl.clone()
                                                            .on_hover_text(&rec.cells[col_idx]);
                                                    }
                                                    if lbl.double_clicked() {
                                                        play_requested =
                                                            Some(rec.scenario_name.clone());
                                                    } else if lbl.clicked() {
                                                        select_requested =
                                                            Some(rec.scenario_name.clone());
                                                    }
                                                    lbl.context_menu(|ui| {
                                                        if ui.button("Play Scenario").clicked() {
                                                            play_requested =
                                                                Some(rec.scenario_name.clone());
                                                            ui.close_menu();
                                                        }
                                                        if ui.button("Inspect Scenario").clicked() {
                                                            inspect_requested =
                                                                Some(rec.scenario_name.clone());
                                                            ui.close_menu();
                                                        }
                                                        if ui.button("Copy Scenario Name").clicked()
                                                        {
                                                            copy_requested =
                                                                Some(rec.scenario_name.clone());
                                                            ui.close_menu();
                                                        }
                                                        let hide_lbl = if show_hidden {
                                                            "Unhide Scenario"
                                                        } else {
                                                            "Hide Scenario"
                                                        };
                                                        if ui.button(hide_lbl).clicked() {
                                                            hide_requested = Some(rec.lid.clone());
                                                            ui.close_menu();
                                                        }
                                                    });
                                                }
                                            };
                                            if is_numeric_table_col(col_idx) {
                                                ui.with_layout(
                                                    Layout::right_to_left(Align::Center),
                                                    |ui| {
                                                        ui.add_space(10.0);
                                                        render_cell(ui);
                                                    },
                                                );
                                            } else {
                                                ui.add_space(10.0);
                                                render_cell(ui);
                                            }
                                        }
                                    });
                                }
                                if !auto_fit {
                                    row.col(|ui| {
                                        let cell_rect = ui.max_rect();
                                        let row_hovered = !is_selected
                                            && body_hover_pos.is_some_and(|p| {
                                                p.y >= cell_rect.top() && p.y < cell_rect.bottom()
                                            });
                                        if row_hovered {
                                            ui.painter().rect_filled(
                                                cell_rect,
                                                CornerRadius::ZERO,
                                                theme::SURFACE_HOVER,
                                            );
                                        }
                                        let grid_stroke = Stroke::new(1.0_f32, theme::GRID_LINE);
                                        let bottom_y = cell_rect.bottom() - 0.5;
                                        ui.painter().line_segment(
                                            [
                                                egui::pos2(cell_rect.left(), bottom_y),
                                                egui::pos2(cell_rect.right(), bottom_y),
                                            ],
                                            grid_stroke,
                                        );
                                    });
                                }

                                let resp = row.response();
                                if resp.double_clicked() {
                                    play_requested = Some(rec.scenario_name.clone());
                                } else if resp.clicked() {
                                    select_requested = Some(rec.scenario_name.clone());
                                }
                                resp.context_menu(|ui| {
                                    if ui.button("Play Scenario").clicked() {
                                        play_requested = Some(rec.scenario_name.clone());
                                        ui.close_menu();
                                    }
                                    if ui.button("Inspect Scenario").clicked() {
                                        inspect_requested = Some(rec.scenario_name.clone());
                                        ui.close_menu();
                                    }
                                    if ui.button("Copy Scenario Name").clicked() {
                                        copy_requested = Some(rec.scenario_name.clone());
                                        ui.close_menu();
                                    }
                                    let hide_lbl = if show_hidden {
                                        "Unhide Scenario"
                                    } else {
                                        "Hide Scenario"
                                    };
                                    if ui.button(hide_lbl).clicked() {
                                        hide_requested = Some(rec.lid.clone());
                                        ui.close_menu();
                                    }
                                });
                            });
                        });
                    scroll_info = Some((
                        scroll_out.id,
                        scroll_out.content_size.y,
                        scroll_out.inner_rect.height(),
                        scroll_out.state.offset.y,
                        scroll_out.inner_rect.top(),
                        scroll_out.inner_rect.bottom(),
                    ));
                };

                if needs_hscroll {
                    egui::ScrollArea::horizontal()
                        .id_salt("table_hscroll")
                        .max_width((inner_w - SCROLLBAR_GUTTER_W).max(120.0))
                        .show(ui, render_table_inner);
                } else {
                    render_table_inner(ui);
                }

                // Align the header bottom divider with the exact body ScrollArea clip edge.
                let header_bottom_y = scroll_info
                    .map(|(_, _, _, _, body_top, _)| body_top)
                    .unwrap_or(full_header_rect.bottom());
                ui.painter().line_segment(
                    [
                        egui::pos2(full_header_rect.left(), header_bottom_y),
                        egui::pos2(full_header_rect.right(), header_bottom_y),
                    ],
                    Stroke::new(1.0_f32, theme::BORDER_COLOR),
                );

                // Paint and drive the strictly-clamped vertical scrollbar in the reserved right gutter.
                if let Some((scroll_id, content_h, viewport_h, offset_y, _body_top, body_bottom)) =
                    scroll_info
                {
                    let gutter_rect = egui::Rect::from_min_max(
                        egui::pos2(
                            full_header_rect.right() - SCROLLBAR_GUTTER_W,
                            header_bottom_y + 0.5,
                        ),
                        egui::pos2(full_header_rect.right(), body_bottom.max(header_bottom_y + 1.0)),
                    );
                    ui.expand_to_include_rect(gutter_rect);
                    theme::paint_clamped_vscrollbar(
                        ui,
                        gutter_rect,
                        scroll_id,
                        content_h,
                        viewport_h,
                        offset_y,
                    );
                }

                // Clear, actionable empty state when 0 scenarios match active search/filters or cache is empty.
                if self.filtered_indices.is_empty() {
                    let empty_rect = egui::Rect::from_min_size(
                        egui::pos2(full_header_rect.left(), header_bottom_y + 1.0),
                        Vec2::new(inner_w, (body_max_h - 1.0).max(96.0)),
                    );
                    ui.allocate_new_ui(
                        egui::UiBuilder::new()
                            .max_rect(empty_rect)
                            .layout(Layout::top_down(Align::Center)),
                        |ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                            let top_pad = ((empty_rect.height() - 108.0) * 0.36).clamp(16.0, 96.0);
                            ui.add_space(top_pad);
                            if self.all_rows.is_empty() {
                                if self.fetch_in_progress {
                                    ui.label(theme::bold_text(
                                        "Fetching KovaaK's scenarios...",
                                        13.0,
                                        theme::TEXT_PRIMARY,
                                    ));
                                    ui.label(
                                        RichText::new("Your scenario leaderboards will appear here as soon as the sync completes.")
                                            .color(theme::TEXT_SECONDARY)
                                            .size(11.5),
                                    );
                                } else {
                                    ui.label(theme::bold_text(
                                        "No scenarios loaded yet",
                                        13.0,
                                        theme::TEXT_PRIMARY,
                                    ));
                                    ui.label(
                                        RichText::new("Fetch your KovaaK's leaderboards to populate rankings, Climb Score, and Autoplay.")
                                            .color(theme::TEXT_SECONDARY)
                                            .size(11.5),
                                    );
                                    ui.add_space(4.0);
                                    if theme::compact_secondary_button(ui, "Refresh Scenarios", true)
                                        .on_hover_text("Fetch scores from KovaaK's (F5)")
                                        .clicked()
                                    {
                                        refresh_from_empty = true;
                                    }
                                }
                            } else {
                                let query = self.filters.search.trim();
                                let heading = if !query.is_empty() {
                                    format!("No scenarios match \"{query}\"")
                                } else {
                                    "No scenarios match the active filters".to_string()
                                };
                                ui.label(theme::bold_text(heading, 13.0, theme::TEXT_PRIMARY));
                                let subtitle = if self.filters.hidden {
                                    "Showing Hidden scenarios only — reset filters to return to your full scenario list."
                                } else if self.filters.losing
                                    || self.filters.zombies
                                    || self.filters.played
                                    || self.filters.unplayed
                                {
                                    "Try clearing your search or resetting active filter chips to see all listed scenarios."
                                } else {
                                    "Check spelling or clear the search query to restore all scenarios."
                                };
                                ui.label(
                                    RichText::new(subtitle)
                                        .color(theme::TEXT_SECONDARY)
                                        .size(11.5),
                                );
                                ui.add_space(4.0);
                                if theme::compact_secondary_button(ui, "Reset Filters", true)
                                    .on_hover_text("Clear search and all active filter chips")
                                    .clicked()
                                {
                                    reset_table_filters = true;
                                }
                            }
                        },
                    );
                }
            });

        // Persist column widths only when a column actively changes width from the prior frame
        // (avoids padding-offset shrink drift across restarts).
        if !auto_fit {
            let mut widths_changed = false;
            for (name, w) in observed_widths {
                let rounded = w.round().max(30.0);
                if let Some(&prev) = self.prev_header_widths.get(&name)
                    && (rounded - prev).abs() >= 2.0
                {
                    self.config.column_widths.insert(name.clone(), rounded);
                    widths_changed = true;
                }
                self.prev_header_widths.insert(name, rounded);
            }
            if widths_changed {
                self.pending_width_save_at = Some(Instant::now() + Duration::from_millis(400));
            }
        }

        if let Some(col_idx) = sort_clicked {
            if self.sort_col == col_idx {
                self.sort_asc = !self.sort_asc;
            } else {
                self.sort_col = col_idx;
                self.sort_asc = default_sort_asc_for_col(col_idx);
            }
            self.reapply_filter_and_sort();
        }
        if let Some(name) = inspect_requested {
            self.inspector_open = true;
            self.select_scenario(name);
        }
        if let Some(name) = select_requested {
            self.select_scenario(name.clone());
            if self.autoplay_active {
                if self.autoplay_current_scenario.as_deref() != Some(name.as_str()) {
                    self.autoplay_runs_on_current = 0;
                    self.autoplay_dry_runs_on_current = 0;
                    self.autoplay_sync_status = None;
                }
                self.autoplay_current_scenario = Some(name.clone());
                self.status_text = format!("Autoplay ON - waiting for score on: {name}");
            }
        }
        if let Some(name) = copy_requested {
            ui.ctx().copy_text(name.clone());
            self.status_text = format!("Copied: {name}");
        }
        if let Some(lid) = hide_requested {
            self.toggle_hide_scenario(&lid);
        }
        if let Some(name) = play_requested {
            self.select_scenario(name.clone());
            self.play_scenario(&name);
        }

        if reset_table_filters {
            let was_hidden = self.filters.hidden;
            self.filters = FilterState::default();
            if was_hidden {
                self.rebuild_rows();
            } else {
                self.reapply_filter_and_sort();
            }
        }
        if refresh_from_empty {
            if self.config.username.trim().is_empty() || self.password.is_empty() {
                self.open_login_modal();
            } else {
                self.start_fetch(FetchMode::ManualRefresh);
            }
        }

        open_col_menu_at
    }

    fn render_column_menu(&mut self, ctx: &egui::Context, just_opened: bool) {
        if self.login_modal.open || self.settings_modal.open {
            self.column_menu_pos = None;
            return;
        }
        let Some(pos) = self.column_menu_pos else {
            return;
        };

        let menu_frame = Frame::new()
            .fill(theme::SURFACE_COLOR)
            .stroke(Stroke::new(1.0_f32, theme::BORDER_COLOR))
            .corner_radius(CornerRadius::same(8))
            .shadow(ctx.style().visuals.popup_shadow)
            .inner_margin(Margin::symmetric(6, 8));

        let max_list_h = (ctx.screen_rect().height() - 60.0).max(200.0);

        let area_resp = egui::Area::new(egui::Id::new("table_column_picker_menu"))
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .constrain(true)
            .interactable(true)
            .show(ctx, |ui| {
                menu_frame
                    .show(ui, |ui| {
                        render_column_picker_contents(
                            ui,
                            &self.config.visible_columns,
                            &self.auto_hidden_cols,
                            max_list_h,
                        )
                    })
                    .inner
            });

        if let Some(action) = area_resp.inner {
            self.apply_column_menu_action(action);
        }

        if !just_opened {
            let esc_pressed = ctx.input(|i| i.key_pressed(egui::Key::Escape));
            let clicked_outside = ctx.input(|i| {
                i.pointer.any_pressed()
                    && i.pointer
                        .interact_pos()
                        .is_some_and(|p| !area_resp.response.rect.contains(p))
            });
            if esc_pressed || clicked_outside {
                self.column_menu_pos = None;
            }
        }
    }

    fn render_footer_panels(&mut self, ctx: &egui::Context) {
        // 1. Fixed-height status bar pinned at the very bottom edge.
        // Keeping this panel strictly constant height (40px) guarantees [Log] and [Help]
        // never shift vertically or clip below the window when toggling the log drawer.
        egui::TopBottomPanel::bottom("status_bar_panel")
            .resizable(false)
            .exact_height(40.0)
            .show_separator_line(false)
            .frame(Frame::new().fill(theme::BG_COLOR).inner_margin(Margin {
                left: 14,
                right: 14,
                top: 6,
                bottom: 8,
            }))
            .show(ctx, |ui| {
                self.render_status_bar(ui);
            });

        // 2. Collapsible Activity Log drawer stacked cleanly *above* the fixed status bar
        // with a deterministic height so it opens/closes on the click frame with zero 1-frame jump.
        if self.log_open {
            egui::TopBottomPanel::bottom("log_drawer_panel")
                .resizable(false)
                .exact_height(184.0)
                .show_separator_line(false)
                .frame(Frame::new().fill(theme::BG_COLOR).inner_margin(Margin {
                    left: 14,
                    right: 14,
                    top: 6,
                    bottom: 0,
                }))
                .show(ctx, |ui| {
                    self.render_log_drawer(ui);
                });
        }

        // 3. Optional active-work progress bar & credential warning notice stacked above the log drawer.
        let show_cred_notice =
            self.cred_storage.should_show_notice(self.cred_warning) && !self.cred_message.is_empty();
        let show_progress = self.fetch_in_progress
            || self.progress_indeterminate
            || (self.progress_total > 0.0
                && self.progress_current > 0.0
                && self.progress_current < self.progress_total);
        if show_cred_notice || show_progress {
            egui::TopBottomPanel::bottom("footer_progress_panel")
                .resizable(false)
                .show_separator_line(false)
                .frame(Frame::new().fill(theme::BG_COLOR).inner_margin(Margin {
                    left: 14,
                    right: 14,
                    top: 6,
                    bottom: 0,
                }))
                .show(ctx, |ui| {
                    self.render_footer_progress_and_notice(ui, show_cred_notice, show_progress);
                });
        }
    }

    fn render_footer_progress_and_notice(
        &mut self,
        ui: &mut egui::Ui,
        show_cred_notice: bool,
        show_progress: bool,
    ) {
        if show_cred_notice {
            ui.label(
                RichText::new(&self.cred_message)
                    .color(theme::ORANGE)
                    .size(11.5),
            );
            if show_progress {
                ui.add_space(4.0);
            }
        }

        // Only display the 5px red progress bar during active work (never a full-width crimson
        // strip while idle).
        if show_progress {
            let desired = Vec2::new(ui.available_width(), 5.0);
            let (rect, _) = ui.allocate_exact_size(desired, Sense::hover());
            let painter = ui.painter();
            painter.rect_filled(rect, CornerRadius::same(3), theme::BORDER_COLOR);

            if self.progress_indeterminate {
                let t = ui.input(|i| i.time) as f32;
                let phase = (t * 0.75) % 1.0;
                let seg_w = rect.width() * 0.35;
                let x0 = rect.left() + (rect.width() + seg_w) * phase - seg_w;
                let bar_rect = egui::Rect::from_min_max(
                    egui::pos2(x0.max(rect.left()), rect.top()),
                    egui::pos2((x0 + seg_w).min(rect.right()), rect.bottom()),
                );
                if bar_rect.width() > 0.0 {
                    painter.rect_filled(bar_rect, CornerRadius::same(3), theme::PRIMARY_RED);
                }
                ui.ctx().request_repaint_after(Duration::from_millis(33));
            } else if self.progress_total > 0.0 && self.progress_current > 0.0 {
                let frac = (self.progress_current / self.progress_total).clamp(0.0, 1.0);
                let bar_rect = egui::Rect::from_min_size(
                    rect.min,
                    Vec2::new(rect.width() * frac, rect.height()),
                );
                painter.rect_filled(bar_rect, CornerRadius::same(3), theme::PRIMARY_RED);
            }
        }
    }

    fn render_log_drawer(&mut self, ui: &mut egui::Ui) {
        let rev = log_revision();
        if rev != self.log_cached_rev {
            let (new_rev, text) = get_logs_snapshot();
            self.log_cached_rev = new_rev;
            self.log_cached_text = text;
        }
        let has_logs = !self.log_cached_text.trim().is_empty();

        Frame::new()
            .fill(theme::LOG_BG)
            .stroke(Stroke::new(1.0_f32, theme::BORDER_COLOR))
            .corner_radius(CornerRadius::same(4))
            .inner_margin(Margin::symmetric(8, 6))
            .show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                let header_w = ui.available_width();
                theme::centered_row(ui, header_w, theme::TOOLBAR_CONTROL_H, |ui| {
                    ui.label(theme::bold_text("ACTIVITY LOG", 10.5, theme::TEXT_MUTED));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if theme::compact_secondary_button(ui, "Clear", has_logs).clicked() {
                            clear_logs();
                            self.log_cached_text.clear();
                            self.log_cached_rev = log_revision();
                        }
                        if theme::compact_secondary_button(ui, "Copy", has_logs).clicked() {
                            ui.ctx().copy_text(self.log_cached_text.clone());
                        }
                    });
                });
                ui.add_space(4.0);
                let scroll_h = ui.available_height().max(60.0);
                ui.visuals_mut().clip_rect_margin = 0.0;
                ui.set_clip_rect(ui.max_rect().intersect(ui.clip_rect()));
                egui::ScrollArea::vertical()
                    .id_salt("log_drawer_scroll")
                    .max_height(scroll_h)
                    .min_scrolled_height(scroll_h)
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        if has_logs {
                            let mut text_view = self.log_cached_text.as_str();
                            ui.add(
                                egui::TextEdit::multiline(&mut text_view)
                                    .font(egui::TextStyle::Monospace)
                                    .text_color(theme::LOG_TEXT)
                                    .desired_rows(1)
                                    .frame(false)
                                    .margin(Margin::ZERO)
                                    .desired_width(f32::INFINITY),
                            );
                        } else {
                            ui.add_space(8.0);
                            ui.label(
                                RichText::new("No log entries recorded in this session yet.")
                                    .color(theme::TEXT_MUTED)
                                    .size(11.5),
                            );
                        }
                    });
            });
    }

    fn render_status_bar(&mut self, ui: &mut egui::Ui) {
        // Single sleek bottom status bar: [Log] [Help]  status text ...  [Clickable Last Run Chip]
        let avail_w = ui.available_width();
        let mut jump_last_run: Option<String> = None;
        let now_unix = self.effective_now_unix();
        ui.allocate_ui_with_layout(
            Vec2::new(avail_w, 26.0),
            Layout::left_to_right(Align::Center),
            |ui| {
                let log_icon = if self.log_open {
                    theme::ButtonIcon::ChevronDown
                } else {
                    theme::ButtonIcon::ChevronRight
                };
                if theme::toolbar_toggle_button(
                    ui,
                    log_icon,
                    "Log",
                    self.log_open,
                    theme::SEGMENT_ACTIVE_BORDER,
                )
                .on_hover_text("Toggle activity log drawer (L)")
                .clicked()
                {
                    self.log_open = !self.log_open;
                    ui.ctx().request_repaint();
                }
                ui.add_space(4.0);
                if theme::toolbar_toggle_button(
                    ui,
                    theme::ButtonIcon::Help,
                    "Help",
                    self.help_modal_open,
                    theme::SEGMENT_ACTIVE_BORDER,
                )
                .on_hover_text("Keyboard shortcuts & metric glossary (?)")
                .clicked()
                {
                    self.help_modal_open = !self.help_modal_open;
                    ui.ctx().request_repaint();
                }
                ui.add_space(6.0);

                if let Some((ref fb_msg, fb_color)) = self.last_run_feedback {
                    let age_str = self
                        .last_run_feedback_at
                        .map(|ts| format_relative_age(ts, now_unix));
                    let target_sc = self.last_run_feedback_scenario.clone();
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let max_chip_w = (avail_w * 0.52).clamp(200.0, 560.0);
                        let mut chip_resp = theme::status_chip_button(
                            ui,
                            fb_color,
                            fb_msg,
                            age_str.as_deref(),
                            target_sc.is_some(),
                            max_chip_w,
                        );
                        if let Some(ref target) = target_sc {
                            chip_resp = chip_resp.on_hover_text(format!(
                                "{fb_msg}\nLast synced run: {target}. Click to jump to it in Tracker."
                            ));
                            if chip_resp.clicked() {
                                jump_last_run = Some(target.clone());
                            }
                        } else {
                            chip_resp.on_hover_text(fb_msg);
                        }
                        ui.add_space(6.0);
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&self.status_text)
                                        .color(theme::TEXT_SECONDARY)
                                        .size(11.5),
                                )
                                .truncate(),
                            );
                        });
                    });
                } else {
                    ui.add(
                        egui::Label::new(
                            RichText::new(&self.status_text)
                                .color(theme::TEXT_SECONDARY)
                                .size(11.5),
                        )
                        .truncate(),
                    );
                }
            },
        );
        if let Some(target) = jump_last_run {
            self.jump_to_scenario_in_table(target, false);
        }
    }

    fn render_login_modal(&mut self, ctx: &egui::Context) {
        if !self.login_modal.open {
            return;
        }
        theme::modal_backdrop(ctx, "login_modal_backdrop");

        let mut submit_now = false;
        let mut cancel_now = !self.login_modal.busy && ctx.input(|i| i.key_pressed(egui::Key::Escape));

        const MODAL_INNER_W: f32 = 370.0;
        let modal_frame = Frame::window(&ctx.style())
            .fill(theme::SURFACE_COLOR)
            .stroke(Stroke::new(1.0_f32, theme::BORDER_COLOR))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::same(20));

        egui::Window::new("KovaaK's Login")
            .id(egui::Id::new("login_modal_window"))
            .order(egui::Order::Foreground)
            .title_bar(false)
            .collapsible(false)
            .resizable(false)
            .auto_sized()
            .frame(modal_frame)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_width(MODAL_INNER_W);
                ui.set_max_width(MODAL_INNER_W);

                ui.horizontal(|ui| {
                    ui.label(theme::bold_text("KovaaK's Login", 17.0, theme::TEXT_PRIMARY));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if theme::modal_close_button(ui, !self.login_modal.busy)
                            .on_hover_text("Close")
                            .clicked()
                        {
                            cancel_now = true;
                        }
                    });
                });
                ui.add_space(4.0);
                ui.separator();
                ui.add_space(10.0);

                ui.add_enabled_ui(!self.login_modal.busy, |ui| {
                    let content_w = ui.available_width();
                    let full_input_w = (content_w - 16.0).max(120.0);
                    let toggle_w = 56.0;
                    let spacing = ui.spacing().item_spacing.x;
                    let pass_input_w = (content_w - toggle_w - spacing - 16.0).max(100.0);

                    ui.label(RichText::new("Username").color(theme::TEXT_SECONDARY).size(12.0));
                    ui.add_space(3.0);
                    let user_resp = ui.add(
                        egui::TextEdit::singleline(&mut self.login_modal.username)
                            .desired_width(full_input_w)
                            .margin(Margin::symmetric(8, 6)),
                    );
                    ui.add_space(10.0);

                    ui.label(RichText::new("Password").color(theme::TEXT_SECONDARY).size(12.0));
                    ui.add_space(3.0);
                    let same_login_user =
                        self.login_modal.username.trim() == self.config.username.trim();
                    let has_saved_login_pw = !self.password.is_empty()
                        || self.cred_storage == CredentialStorage::Saved;
                    let login_pw_hint = if has_saved_login_pw && same_login_user {
                        "Saved on device (re-enter to replace)"
                    } else {
                        "Enter password"
                    };
                    let pass_resp = ui
                        .horizontal(|ui| {
                            let r = ui.add(
                                egui::TextEdit::singleline(&mut self.login_modal.password)
                                    .password(!self.login_modal.show_password)
                                    .hint_text(login_pw_hint)
                                    .desired_width(pass_input_w)
                                    .margin(Margin::symmetric(8, 6)),
                            );
                            let eye = if self.login_modal.show_password {
                                "Hide"
                            } else {
                                "Show"
                            };
                            if ui
                                .add_sized(
                                    Vec2::new(toggle_w, r.rect.height().max(28.0)),
                                    egui::Button::new(
                                        RichText::new(eye).color(theme::TEXT_PRIMARY).size(12.0),
                                    )
                                    .fill(egui::Color32::TRANSPARENT)
                                    .stroke(Stroke::new(1.0_f32, theme::BORDER_COLOR))
                                    .corner_radius(CornerRadius::same(4)),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                self.login_modal.show_password = !self.login_modal.show_password;
                            }
                            r
                        })
                        .inner;

                    if (user_resp.lost_focus() || pass_resp.lost_focus())
                        && ui.input(|i| i.key_pressed(egui::Key::Enter))
                    {
                        submit_now = true;
                    }

                    if !self.login_modal.message.is_empty() {
                        ui.add_space(8.0);
                        let login_msg_col = if self.login_modal.message.contains("saved securely") {
                            theme::AUTOPLAY_GREEN
                        } else if self.login_modal.message.starts_with("Enter ")
                            || self.login_modal.message.starts_with("Wait ")
                        {
                            theme::PRIMARY_RED
                        } else if self.cred_warning {
                            theme::ORANGE
                        } else {
                            theme::TEXT_SECONDARY
                        };
                        ui.label(
                            RichText::new(&self.login_modal.message)
                                .color(login_msg_col)
                                .size(11.0),
                        );
                    }

                    ui.add_space(16.0);
                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if theme::action_button(
                                ui,
                                "Login & Fetch",
                                theme::PRIMARY_RED,
                                !self.login_modal.busy,
                            )
                            .clicked()
                            {
                                submit_now = true;
                            }
                            if theme::secondary_button(ui, "Cancel", !self.login_modal.busy)
                                .clicked()
                            {
                                cancel_now = true;
                            }
                        });
                    });
                });
            });

        if cancel_now {
            self.login_modal.open = false;
            self.login_modal.password.clear();
            ctx.request_repaint();
            return;
        }

        if submit_now && !self.login_modal.busy {
            let user = self.login_modal.username.trim().to_string();
            let pass = self.login_modal.password.clone();
            if user.is_empty() || pass.is_empty() {
                self.login_modal.message = "Enter your username and password.".to_string();
                return;
            }
            if self.fetch_in_progress {
                self.login_modal.message =
                    "Wait for the current fetch to finish before changing credentials.".to_string();
                return;
            }
            self.login_modal.busy = true;
            self.login_modal.message = "Saving password...".to_string();
            self.credential_generation += 1;
            self.jwt_token = None;
            let mut next_cfg = self.config.clone();
            let changed_account = user != next_cfg.username;
            next_cfg.username = user;
            spawn_save_credentials_and_settings(
                next_cfg,
                self.config_path.clone(),
                pass,
                changed_account,
                self.credential_generation,
                self.legacy_migration_pending,
                true,
                self.notifier.clone(),
            );
        }
    }

    fn render_settings_modal(&mut self, ctx: &egui::Context) {
        if !self.settings_modal.open {
            return;
        }
        theme::modal_backdrop(ctx, "settings_modal_backdrop");

        let mut save_now = false;
        let mut forget_now = false;
        let mut cancel_now =
            !self.settings_modal.busy && ctx.input(|i| i.key_pressed(egui::Key::Escape));

        let same_user = self.settings_modal.username.trim() == self.config.username.trim();
        let has_saved_pw =
            !self.password.is_empty() || self.cred_storage == CredentialStorage::Saved;
        if !same_user {
            self.settings_modal.confirm_forget = false;
        }

        const MODAL_INNER_W: f32 = 520.0;
        let modal_frame = Frame::window(&ctx.style())
            .fill(theme::SURFACE_COLOR)
            .stroke(Stroke::new(1.0_f32, theme::BORDER_COLOR))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(20, 14));

        egui::Window::new("Settings")
            .id(egui::Id::new("settings_modal_window"))
            .order(egui::Order::Foreground)
            .title_bar(false)
            .collapsible(false)
            .resizable(false)
            .auto_sized()
            .frame(modal_frame)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_width(MODAL_INNER_W);
                ui.set_max_width(MODAL_INNER_W);

                ui.horizontal(|ui| {
                    ui.label(theme::bold_text("Settings", 17.0, theme::TEXT_PRIMARY));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if theme::modal_close_button(ui, !self.settings_modal.busy)
                            .on_hover_text("Close (Esc)")
                            .clicked()
                        {
                            cancel_now = true;
                        }
                    });
                });
                ui.add_space(6.0);

                // Clean 3-tab navigation eliminates hidden-below-the-fold sections.
                let prev_tab = self.settings_modal.active_tab;
                let tab_opts: &[(SettingsTab, &str, egui::Color32)] = &[
                    (SettingsTab::AccountData, "Account & Data", theme::NEUTRAL_ACCENT),
                    (SettingsTab::Autoplay, "Autoplay", theme::NEUTRAL_ACCENT),
                    (
                        SettingsTab::BenchmarksDisplay,
                        "Benchmarks & Display",
                        theme::NEUTRAL_ACCENT,
                    ),
                ];
                theme::segmented_control(
                    ui,
                    tab_opts,
                    &mut self.settings_modal.active_tab,
                    !self.settings_modal.busy,
                );
                if self.settings_modal.active_tab != prev_tab {
                    self.settings_modal.confirm_forget = false;
                }
                ui.add_space(4.0);
                ui.separator();
                ui.add_space(6.0);

                let content_w = ui.available_width();
                let full_input_w = (content_w - 16.0).max(160.0);
                let toggle_w = 56.0;
                let spacing = ui.spacing().item_spacing.x;
                let pass_input_w = (content_w - toggle_w - spacing - 16.0).max(120.0);
                let col_gap = 12.0;
                let half_col_w = ((content_w - col_gap) * 0.5).max(120.0);
                let half_input_w = (half_col_w - 16.0).max(80.0);

                // Keep a consistent body height across all 3 tabs so the tab strip and Cancel/Save
                // footer never jump vertically under the user's cursor, while clamping & scrolling
                // gracefully on shorter viewports so Save/Cancel never clip off-screen.
                const SETTINGS_BODY_TARGET_H: f32 = 404.0;
                let viewport_h = ctx.screen_rect().height();
                let body_h = (viewport_h - 170.0).clamp(220.0, SETTINGS_BODY_TARGET_H);
                let has_inline_err = self.settings_modal.min_entries_err.is_some()
                    || self.settings_modal.refresh_interval_err.is_some()
                    || self.settings_modal.mouse_dpi_err.is_some();
                let needs_scroll = body_h < SETTINGS_BODY_TARGET_H - 0.5
                    || (has_inline_err && viewport_h < 620.0);
                let mut render_settings_body = |ui: &mut egui::Ui| {
                    ui.add_enabled_ui(!self.settings_modal.busy, |ui| {
                        match self.settings_modal.active_tab {
                                SettingsTab::AccountData => {
                                    ui.label(theme::bold_text(
                                        "ACCOUNT",
                                        11.0,
                                        theme::TEXT_SECONDARY,
                                    ));
                                    ui.add_space(3.0);

                                    ui.label(
                                        RichText::new("KovaaK's Username")
                                            .color(theme::TEXT_SECONDARY)
                                            .size(12.0),
                                    );
                                    ui.add_space(1.0);
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.settings_modal.username)
                                            .desired_width(full_input_w)
                                            .margin(Margin::symmetric(8, 5)),
                                    );
                                    ui.add_space(6.0);

                                    ui.label(
                                        RichText::new("KovaaK's Password")
                                            .color(theme::TEXT_SECONDARY)
                                            .size(12.0),
                                    );
                            ui.add_space(1.0);
                            let placeholder = if has_saved_pw && same_user {
                                "Leave blank to keep current password"
                            } else {
                                "Enter password"
                            };
                            ui.horizontal(|ui| {
                                let pw_resp = ui.add(
                                    egui::TextEdit::singleline(&mut self.settings_modal.password)
                                        .password(!self.settings_modal.show_password)
                                        .hint_text(placeholder)
                                        .desired_width(pass_input_w)
                                        .margin(Margin::symmetric(8, 5)),
                                );
                                let eye = if self.settings_modal.show_password {
                                    "Hide"
                                } else {
                                    "Show"
                                };
                                if ui
                                    .add_sized(
                                        Vec2::new(toggle_w, pw_resp.rect.height().max(26.0)),
                                        egui::Button::new(
                                            RichText::new(eye)
                                                .color(theme::TEXT_PRIMARY)
                                                .size(12.0),
                                        )
                                        .fill(egui::Color32::TRANSPARENT)
                                        .stroke(Stroke::new(1.0_f32, theme::BORDER_COLOR))
                                        .corner_radius(CornerRadius::same(4)),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    self.settings_modal.show_password =
                                        !self.settings_modal.show_password;
                                }
                            });
                            ui.add_space(4.0);

                            let cred_status_col = if self.cred_message.contains("saved securely") {
                                theme::AUTOPLAY_GREEN
                            } else if self.cred_warning {
                                theme::ORANGE
                            } else {
                                theme::TEXT_SECONDARY
                            };
                            ui.allocate_ui_with_layout(
                                Vec2::new(content_w, 26.0),
                                Layout::left_to_right(Align::Center),
                                |ui| {
                                    if !self.cred_message.is_empty() {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&self.cred_message)
                                                    .color(cred_status_col)
                                                    .size(11.0),
                                            )
                                            .truncate(),
                                        );
                                    }
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0;
                                        if self.settings_modal.confirm_forget {
                                            if theme::compact_action_button(
                                                ui,
                                                "Confirm Forget",
                                                theme::PRIMARY_RED,
                                                same_user && !self.settings_modal.busy,
                                            )
                                            .on_hover_text("Immediately erase saved OS keyring password")
                                            .clicked()
                                            {
                                                self.settings_modal.confirm_forget = false;
                                                forget_now = true;
                                            }
                                            if theme::compact_secondary_button(ui, "Keep", true)
                                                .clicked()
                                            {
                                                self.settings_modal.confirm_forget = false;
                                            }
                                        } else {
                                            let forget_btn = theme::compact_secondary_button(
                                                ui,
                                                "Forget saved password",
                                                same_user && !self.settings_modal.busy,
                                            );
                                            if !same_user {
                                                forget_btn.clone().on_disabled_hover_text(
                                                    "Save account changes before forgetting the password",
                                                );
                                            }
                                            if forget_btn.clicked() {
                                                self.settings_modal.confirm_forget = true;
                                            }
                                        }
                                    });
                                },
                            );

                            ui.add_space(6.0);
                            ui.separator();
                            ui.add_space(5.0);

                            ui.label(theme::bold_text(
                                "DATA & REFRESH",
                                11.0,
                                theme::TEXT_SECONDARY,
                            ));
                            ui.add_space(3.0);

                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 5.0;
                                ui.label(
                                    RichText::new("Stats Folder")
                                        .color(theme::TEXT_SECONDARY)
                                        .size(12.0),
                                );
                                let expanded_stats =
                                    expand_user_path(self.settings_modal.stats_dir.trim());
                                let exists = !self.settings_modal.stats_dir.trim().is_empty()
                                    && expanded_stats.is_dir();
                                theme::paint_status_icon(ui, exists, 12.0);
                                ui.label(
                                    RichText::new(if exists { "Found" } else { "Not found" })
                                        .color(if exists {
                                            theme::AUTOPLAY_GREEN
                                        } else {
                                            theme::ORANGE
                                        })
                                        .size(11.0),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    if theme::compact_menu_action(ui, "Auto-detect", true)
                                        .on_hover_text("Fill default Steam KovaaK's stats directory")
                                        .clicked()
                                    {
                                        self.settings_modal.stats_dir = default_stats_dir();
                                    }
                                    let open_target = if exists {
                                        Some(expanded_stats.clone())
                                    } else {
                                        expanded_stats
                                            .parent()
                                            .filter(|p| p.is_dir())
                                            .map(PathBuf::from)
                                    };
                                    if theme::compact_menu_action(ui, "Open", open_target.is_some())
                                        .on_hover_text(if exists {
                                            "Open this stats folder in your file manager"
                                        } else {
                                            "Open parent folder in your file manager to locate stats/"
                                        })
                                        .clicked()
                                        && let Some(dir) = open_target
                                    {
                                        let _ = open::that(dir);
                                    }
                                });
                            });
                            ui.add_space(1.0);
                            let full_stats_tip = self.settings_modal.stats_dir.clone();
                            let stats_resp = ui.add(
                                egui::TextEdit::singleline(&mut self.settings_modal.stats_dir)
                                    .desired_width(full_input_w)
                                    .margin(Margin::symmetric(8, 5)),
                            );
                            if !full_stats_tip.trim().is_empty() {
                                stats_resp.on_hover_text(full_stats_tip);
                            }
                            ui.add_space(6.0);

                            ui.horizontal_top(|ui| {
                                ui.spacing_mut().item_spacing.x = col_gap;
                                ui.vertical(|ui| {
                                    ui.set_width(half_col_w);
                                    ui.label(
                                        RichText::new("Min Entries for Fetching")
                                            .color(theme::TEXT_SECONDARY)
                                            .size(12.0),
                                    );
                                    ui.add_space(1.0);
                                    if ui
                                        .add(
                                            egui::TextEdit::singleline(
                                                &mut self.settings_modal.min_entries,
                                            )
                                            .desired_width(half_input_w)
                                            .margin(Margin::symmetric(8, 5)),
                                        )
                                        .changed()
                                    {
                                        self.settings_modal.min_entries_err = None;
                                    }
                                    if let Some(ref err) = self.settings_modal.min_entries_err {
                                        ui.add_space(2.0);
                                        ui.label(
                                            RichText::new(err)
                                                .color(theme::PRIMARY_RED)
                                                .size(10.5),
                                        );
                                    }
                                });
                                ui.vertical(|ui| {
                                    ui.set_width(half_col_w);
                                    ui.label(
                                        RichText::new("Refresh Interval (hours)")
                                            .color(theme::TEXT_SECONDARY)
                                            .size(12.0),
                                    );
                                    ui.add_space(1.0);
                                    if ui
                                        .add(
                                            egui::TextEdit::singleline(
                                                &mut self.settings_modal.refresh_interval,
                                            )
                                            .desired_width(half_input_w)
                                            .margin(Margin::symmetric(8, 5)),
                                        )
                                        .changed()
                                    {
                                        self.settings_modal.refresh_interval_err = None;
                                    }
                                    if let Some(ref err) = self.settings_modal.refresh_interval_err
                                    {
                                        ui.add_space(2.0);
                                        ui.label(
                                            RichText::new(err)
                                                .color(theme::PRIMARY_RED)
                                                .size(10.5),
                                        );
                                    }
                                });
                            });
                            ui.add_space(6.0);

                            theme::styled_checkbox(
                                ui,
                                &mut self.settings_modal.auto_refresh,
                                "Auto Refresh",
                            );
                            ui.add_space(3.0);
                            ui.horizontal(|ui| {
                                ui.add_space(22.0);
                                theme::styled_checkbox_enabled(
                                    ui,
                                    &mut self.settings_modal.auto_refresh_github_only,
                                    "Wait for scenario data update",
                                    self.settings_modal.auto_refresh,
                                );
                            });
                        }
                        SettingsTab::Autoplay => {
                            ui.label(theme::bold_text("AUTOPLAY", 11.0, theme::TEXT_SECONDARY));
                            ui.add_space(6.0);
                            let has_synced_bench = self.evaluated_benchmark.is_some();
                            let settings_row_w = ui.available_width();
                            theme::centered_row(ui, settings_row_w, theme::TOOLBAR_CONTROL_H, |ui| {
                                ui.label(
                                    RichText::new("Queue Scope:")
                                        .color(theme::TEXT_SECONDARY)
                                        .size(12.0),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let scope_opts: &[(AutoplayScope, &str, egui::Color32)] = &[
                                        (
                                            AutoplayScope::GlobalTracker,
                                            "Tracker Queue",
                                            theme::NEUTRAL_ACCENT,
                                        ),
                                        (
                                            AutoplayScope::ActiveBenchmark,
                                            "Active Benchmark",
                                            theme::NEUTRAL_ACCENT,
                                        ),
                                    ];
                                    let scope_enabled = has_synced_bench
                                        || self.settings_modal.autoplay_scope
                                            == AutoplayScope::ActiveBenchmark;
                                    theme::segmented_control(
                                        ui,
                                        scope_opts,
                                        &mut self.settings_modal.autoplay_scope,
                                        scope_enabled,
                                    );
                                });
                            });
                            ui.add_space(6.0);
                            theme::centered_row(ui, settings_row_w, theme::TOOLBAR_CONTROL_H, |ui| {
                                ui.label(
                                    RichText::new("Rotation Mode:")
                                        .color(theme::TEXT_SECONDARY)
                                        .size(12.0),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let mode_opts: &[(AutoplayMode, &str, egui::Color32)] = &[
                                        (
                                            AutoplayMode::SmartRotate,
                                            "Smart Rotate",
                                            theme::NEUTRAL_ACCENT,
                                        ),
                                        (
                                            AutoplayMode::EveryRun,
                                            "Every Run",
                                            theme::NEUTRAL_ACCENT,
                                        ),
                                    ];
                                    theme::segmented_control(
                                        ui,
                                        mode_opts,
                                        &mut self.settings_modal.autoplay_mode,
                                        true,
                                    );
                                });
                            });
                            ui.add_space(6.0);
                            let smart_enabled =
                                self.settings_modal.autoplay_mode == AutoplayMode::SmartRotate;
                            theme::centered_row(ui, settings_row_w, theme::TOOLBAR_CONTROL_H, |ui| {
                                ui.label(
                                    RichText::new("Rotate after dry runs:")
                                        .color(if smart_enabled {
                                            theme::TEXT_SECONDARY
                                        } else {
                                            theme::TEXT_MUTED
                                        })
                                        .size(12.0),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let dry_opts: &[(u32, &str, egui::Color32)] = &[
                                        (2, "2 runs", theme::NEUTRAL_ACCENT),
                                        (3, "3 runs", theme::NEUTRAL_ACCENT),
                                        (5, "5 runs", theme::NEUTRAL_ACCENT),
                                    ];
                                    theme::segmented_control(
                                        ui,
                                        dry_opts,
                                        &mut self.settings_modal.autoplay_max_dry_runs,
                                        smart_enabled,
                                    );
                                });
                            });
                            ui.add_space(6.0);
                            theme::centered_row(ui, settings_row_w, theme::TOOLBAR_CONTROL_H, |ui| {
                                ui.label(
                                    RichText::new("Audio cues (minimized):")
                                        .color(theme::TEXT_SECONDARY)
                                        .size(12.0),
                                )
                                .on_hover_text(
                                    "Subtle tones distinguish Stay (instant local dry run), PB syncing, PB stay, Rotate, and delayed uploads while KovaaK's is fullscreen.",
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if theme::compact_secondary_button(
                                        ui,
                                        "Test",
                                        self.settings_modal.autoplay_audio_cues,
                                    )
                                    .on_hover_text("Play a sample Stay chime at the selected volume")
                                    .clicked()
                                    {
                                        self.audio_player.play(
                                            AutoplayAudioCue::PbSyncedStay,
                                            self.settings_modal.autoplay_audio_volume,
                                        );
                                    }
                                    let cue_opts: &[(bool, &str, egui::Color32)] = &[
                                        (true, "On", theme::NEUTRAL_ACCENT),
                                        (false, "Off", theme::NEUTRAL_ACCENT),
                                    ];
                                    theme::segmented_control(
                                        ui,
                                        cue_opts,
                                        &mut self.settings_modal.autoplay_audio_cues,
                                        true,
                                    );
                                });
                            });
                            if self.settings_modal.autoplay_audio_cues {
                                ui.add_space(4.0);
                                theme::centered_row(ui, settings_row_w, 22.0, |ui| {
                                    ui.label(
                                        RichText::new("Cue volume:")
                                            .color(theme::TEXT_SECONDARY)
                                            .size(12.0),
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        let pct = (self.settings_modal.autoplay_audio_volume
                                            * 100.0)
                                            .round()
                                            as u32;
                                        ui.label(
                                            RichText::new(format!("{pct}%"))
                                                .color(theme::TEXT_SECONDARY)
                                                .size(11.5),
                                        );
                                        ui.add_sized(
                                            [160.0, 18.0],
                                            egui::Slider::new(
                                                &mut self.settings_modal.autoplay_audio_volume,
                                                0.05..=1.0,
                                            )
                                            .show_value(false),
                                        );
                                    });
                                });
                            }
                            ui.add_space(6.0);
                            theme::centered_row(ui, settings_row_w, theme::TOOLBAR_CONTROL_H, |ui| {
                                ui.label(
                                    RichText::new("Late-rotate cutoff:")
                                        .color(if smart_enabled {
                                            theme::TEXT_SECONDARY
                                        } else {
                                            theme::TEXT_MUTED
                                        })
                                        .size(12.0),
                                )
                                .on_hover_text(
                                    "If KovaaK's takes longer than this to update a PB, finish syncing quietly in the background instead of yanking you mid-run.",
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let cutoff_opts: &[(u32, &str, egui::Color32)] = &[
                                        (3, "3s", theme::NEUTRAL_ACCENT),
                                        (5, "5s", theme::NEUTRAL_ACCENT),
                                        (8, "8s", theme::NEUTRAL_ACCENT),
                                        (0, "Off", theme::NEUTRAL_ACCENT),
                                    ];
                                    theme::segmented_control(
                                        ui,
                                        cutoff_opts,
                                        &mut self.settings_modal.autoplay_rotation_deadline_secs,
                                        smart_enabled,
                                    );
                                });
                            });
                            ui.add_space(10.0);
                            ui.label(
                                RichText::new(if smart_enabled {
                                    "Non-PB dry runs resolve immediately from local CSVs (~150ms). New PBs poll KovaaK's for rank without miscounting slow uploads as dry runs."
                                } else {
                                    "Every Run immediately launches the next scenario in your active queue after every completed local score CSV."
                                })
                                .color(theme::TEXT_MUTED)
                                .size(11.2),
                            );
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(
                                    "Quick access: you can also change Queue Scope, Rotation Mode, and Dry Runs anytime from the Autoplay chevron menu in the top bar.",
                                )
                                .color(theme::TEXT_MUTED)
                                .size(11.0),
                            );
                        }
                        SettingsTab::BenchmarksDisplay => {
                            ui.label(theme::bold_text(
                                "BENCHMARKS & SENSITIVITY",
                                11.0,
                                theme::TEXT_SECONDARY,
                            ));
                            ui.add_space(6.0);
                            ui.horizontal_top(|ui| {
                                ui.spacing_mut().item_spacing.x = col_gap;
                                ui.vertical(|ui| {
                                    ui.set_width(half_col_w);
                                    ui.label(
                                        RichText::new("Steam ID (optional, auto-detected)")
                                            .color(theme::TEXT_SECONDARY)
                                            .size(12.0),
                                    );
                                    ui.add_space(2.0);
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.settings_modal.steam_id)
                                            .desired_width(half_input_w)
                                            .hint_text("7656119...")
                                            .margin(Margin::symmetric(8, 6)),
                                    );
                                });
                                ui.vertical(|ui| {
                                    ui.set_width(half_col_w);
                                    ui.label(
                                        RichText::new("Mouse DPI (for CSV cm/360)")
                                            .color(theme::TEXT_SECONDARY)
                                            .size(12.0),
                                    );
                                    ui.add_space(2.0);
                                    if ui
                                        .add(
                                            egui::TextEdit::singleline(
                                                &mut self.settings_modal.mouse_dpi,
                                            )
                                            .desired_width(half_input_w)
                                            .hint_text("800")
                                            .margin(Margin::symmetric(8, 6)),
                                        )
                                        .changed()
                                    {
                                        self.settings_modal.mouse_dpi_err = None;
                                    }
                                    if let Some(ref err) = self.settings_modal.mouse_dpi_err {
                                        ui.add_space(2.0);
                                        ui.label(
                                            RichText::new(err)
                                                .color(theme::PRIMARY_RED)
                                                .size(10.5),
                                        );
                                    }
                                });
                            });

                            ui.add_space(12.0);
                            ui.separator();
                            ui.add_space(8.0);

                            ui.label(theme::bold_text("DISPLAY", 11.0, theme::TEXT_SECONDARY));
                            ui.add_space(6.0);
                            theme::styled_checkbox(
                                ui,
                                &mut self.settings_modal.always_show_total_points,
                                "Always display total points",
                            );
                            ui.add_space(5.0);
                            theme::styled_checkbox(
                                ui,
                                &mut self.settings_modal.auto_fit_columns,
                                "Auto fit columns to window (disables resizing)",
                            );
                                }
                            }
                        });
                };

                if needs_scroll {
                    egui::ScrollArea::vertical()
                        .id_salt("settings_modal_body_scroll")
                        .min_scrolled_height(body_h)
                        .max_height(body_h)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.set_width((content_w - 10.0).max(180.0));
                            render_settings_body(ui);
                        });
                } else {
                    ui.allocate_ui_with_layout(
                        Vec2::new(content_w, SETTINGS_BODY_TARGET_H),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            ui.set_min_height(SETTINGS_BODY_TARGET_H);
                            render_settings_body(ui);
                        },
                    );
                }

                if !self.settings_modal.busy
                    && ui.input(|i| i.key_pressed(egui::Key::Enter))
                    && ui.ctx().wants_keyboard_input()
                {
                    save_now = true;
                }

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let is_err_msg = self.settings_modal.min_entries_err.is_some()
                        || self.settings_modal.refresh_interval_err.is_some()
                        || self.settings_modal.mouse_dpi_err.is_some()
                        || self.settings_modal.message.starts_with("Enter ")
                        || self.settings_modal.message.starts_with("Wait ")
                        || self.settings_modal.message.starts_with("Save or ");
                    let footer_msg = if is_err_msg
                        || self.settings_modal.message.starts_with("Saving")
                        || self.settings_modal.message.starts_with("Removing")
                    {
                        self.settings_modal.message.as_str()
                    } else {
                        ""
                    };
                    if !footer_msg.is_empty() {
                        ui.add(
                            egui::Label::new(
                                RichText::new(footer_msg)
                                    .color(if is_err_msg {
                                        theme::PRIMARY_RED
                                    } else {
                                        theme::TEXT_SECONDARY
                                    })
                                    .size(11.0),
                            )
                            .truncate(),
                        );
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if theme::action_button(
                            ui,
                            "Save",
                            theme::PRIMARY_RED,
                            !self.settings_modal.busy,
                        )
                        .clicked()
                        {
                            save_now = true;
                        }
                        if theme::secondary_button(ui, "Cancel", !self.settings_modal.busy)
                            .clicked()
                        {
                            cancel_now = true;
                        }
                    });
                });
            });

        if cancel_now {
            self.settings_modal.open = false;
            self.settings_modal.confirm_forget = false;
            self.settings_modal.password.clear();
            ctx.request_repaint();
            return;
        }

        if forget_now && !self.settings_modal.busy {
            if self.fetch_in_progress {
                self.settings_modal.message =
                    "Wait for the current fetch to finish before forgetting credentials."
                        .to_string();
                return;
            }
            self.settings_modal.busy = true;
            self.settings_modal.message = "Removing password...".to_string();
            self.credential_generation += 1;
            self.clear_jwt_token();
            self.password.clear();
            self.legacy_migration_pending = false;
            self.sync_shared_auth();
            spawn_forget_credentials(
                self.config.clone(),
                self.config_path.clone(),
                self.config.username.trim().to_string(),
                self.credential_generation,
                self.notifier.clone(),
            );
            return;
        }

        if save_now && !self.settings_modal.busy {
            let Some((username, password, changed_account, min_entries, refresh_interval, mouse_dpi)) =
                self.validate_settings_inputs()
            else {
                return;
            };
            let clean_steam_id = {
                let s = self.settings_modal.steam_id.trim();
                (!s.is_empty()).then(|| s.to_string())
            };

            let old_stats_dir = self.config.effective_stats_dir();
            let old_dpi = self.config.mouse_dpi;

            let mut next_cfg = self.config.clone();
            next_cfg.username = username;
            next_cfg.stats_dir = self.settings_modal.stats_dir.trim().to_string();
            next_cfg.min_entries = min_entries;
            next_cfg.auto_refresh = self.settings_modal.auto_refresh;
            next_cfg.auto_refresh_github_only = self.settings_modal.auto_refresh_github_only;
            next_cfg.refresh_interval = refresh_interval;
            next_cfg.always_show_total_points = self.settings_modal.always_show_total_points;
            next_cfg.auto_fit_columns = self.settings_modal.auto_fit_columns;
            next_cfg.autoplay_mode = self.settings_modal.autoplay_mode;
            next_cfg.autoplay_max_dry_runs =
                self.settings_modal.autoplay_max_dry_runs.clamp(1, 10);
            next_cfg.autoplay_audio_cues = self.settings_modal.autoplay_audio_cues;
            next_cfg.autoplay_audio_volume =
                self.settings_modal.autoplay_audio_volume.clamp(0.0, 1.0);
            next_cfg.autoplay_rotation_deadline_secs =
                self.settings_modal.autoplay_rotation_deadline_secs.min(30);
            if self.settings_modal.autoplay_scope == AutoplayScope::GlobalTracker
                || self.evaluated_benchmark.is_some()
            {
                self.autoplay_scope = self.settings_modal.autoplay_scope;
            }
            next_cfg.steam_id = clean_steam_id;
            next_cfg.mouse_dpi = mouse_dpi;
            let _ = self.db.set_meta("mouse_dpi", &mouse_dpi.to_string());

            let stats_dir_changed = next_cfg.effective_stats_dir() != old_stats_dir;
            let dpi_changed = next_cfg.mouse_dpi != old_dpi;
            self.config = next_cfg.clone();

            if stats_dir_changed || dpi_changed {
                let _ = self.db.clear_local_stats_cache();
                self.local_stats.clear();
                if stats_dir_changed {
                    self.start_file_watcher();
                }
            }

            if changed_account || !password.is_empty() {
                self.credential_generation += 1;
                self.clear_jwt_token();
            }
            self.sync_shared_auth();

            self.settings_modal.busy = true;
            self.settings_modal.message = "Saving settings...".to_string();
            spawn_save_credentials_and_settings(
                next_cfg,
                self.config_path.clone(),
                password,
                changed_account,
                self.credential_generation,
                self.legacy_migration_pending,
                false,
                self.notifier.clone(),
            );
        }
    }

    fn validate_settings_inputs(&mut self) -> Option<(String, String, bool, u32, u32, u32)> {
        self.settings_modal.min_entries_err = None;
        self.settings_modal.refresh_interval_err = None;
        self.settings_modal.mouse_dpi_err = None;

        let username = self.settings_modal.username.trim().to_string();
        let password = self.settings_modal.password.clone();
        let changed_account = username != self.config.username.trim();
        if !password.is_empty() && username.is_empty() {
            self.settings_modal.active_tab = SettingsTab::AccountData;
            self.settings_modal.message = "Enter a username for this password.".to_string();
            return None;
        }
        if (changed_account || !password.is_empty()) && self.fetch_in_progress {
            self.settings_modal.active_tab = SettingsTab::AccountData;
            self.settings_modal.message =
                "Wait for the current fetch to finish before changing credentials.".to_string();
            return None;
        }
        if changed_account && self.legacy_migration_pending {
            self.settings_modal.active_tab = SettingsTab::AccountData;
            self.settings_modal.message =
                "Save or forget the current password before changing accounts.".to_string();
            return None;
        }

        let Ok(min_entries) = self.settings_modal.min_entries.trim().parse::<u32>() else {
            self.settings_modal.active_tab = SettingsTab::AccountData;
            self.settings_modal.min_entries_err = Some("Must be a non-negative integer.".to_string());
            self.settings_modal.message =
                "Min Entries must be a non-negative integer.".to_string();
            return None;
        };
        let Some(refresh_interval) = self
            .settings_modal
            .refresh_interval
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|&v| v >= 1)
        else {
            self.settings_modal.active_tab = SettingsTab::AccountData;
            self.settings_modal.refresh_interval_err = Some("Must be an integer >= 1.".to_string());
            self.settings_modal.message =
                "Refresh Interval must be an integer >= 1 hour.".to_string();
            return None;
        };
        let Some(mouse_dpi) = self
            .settings_modal
            .mouse_dpi
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|&d| (100..=32_000).contains(&d))
        else {
            self.settings_modal.active_tab = SettingsTab::BenchmarksDisplay;
            self.settings_modal.mouse_dpi_err =
                Some("Enter a number from 100 to 32,000.".to_string());
            self.settings_modal.message =
                "Mouse DPI must be between 100 and 32,000.".to_string();
            return None;
        };
        Some((
            username,
            password,
            changed_account,
            min_entries,
            refresh_interval,
            mouse_dpi,
        ))
    }

    fn render_help_modal(&mut self, ctx: &egui::Context) {
        if !self.help_modal_open {
            return;
        }
        theme::modal_backdrop(ctx, "help_modal_backdrop");

        let mut close_now = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        let screen = ctx.screen_rect();
        let modal_w = 700.0_f32.min((screen.width() - 32.0).max(320.0));
        let inner_w = modal_w - 36.0;
        let two_col = inner_w >= 540.0;

        egui::Window::new("Shortcuts & Glossary")
            .id(egui::Id::new("help_modal_window"))
            .order(egui::Order::Foreground)
            .title_bar(false)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .max_width(modal_w)
            .frame(
                Frame::new()
                    .fill(theme::SURFACE_COLOR)
                    .stroke(Stroke::new(1.0_f32, theme::BORDER_COLOR))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::same(18)),
            )
            .show(ctx, |ui| {
                ui.set_width(inner_w);
                ui.horizontal(|ui| {
                    ui.label(theme::bold_text(
                        "Shortcuts & Metric Glossary",
                        15.0,
                        theme::TEXT_PRIMARY,
                    ));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if theme::modal_close_button(ui, true)
                            .on_hover_text("Close (Esc)")
                            .clicked()
                        {
                            close_now = true;
                        }
                    });
                });
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Quick reference for navigation, keyboard shortcuts, and scoring terms.")
                        .color(theme::TEXT_SECONDARY)
                        .size(11.5),
                );
                ui.add_space(10.0);

                let render_shortcuts = |ui: &mut egui::Ui| {
                    ui.label(theme::bold_text("KEYBOARD SHORTCUTS", 10.5, theme::TEXT_MUTED));
                    ui.add_space(6.0);
                    let rows = [
                        ("1 – 4", "Switch tabs (Tracker–Benchmarks)"),
                        ("/ or Ctrl+F", "Focus Tracker search"),
                        ("I", "Toggle Scenario Inspector"),
                        ("L", "Toggle Activity Log drawer"),
                        ("↑ / ↓", "Move selection (Tracker / Bench)"),
                        ("Enter", "Launch selected scenario"),
                        ("F5", "Refresh (Shift+F5: full sweep)"),
                        ("Ctrl+,", "Open Settings"),
                        ("?", "Toggle Help reference"),
                        ("Esc", "Close dialog or clear search"),
                    ];
                    egui::Grid::new("help_shortcuts_grid")
                        .num_columns(2)
                        .spacing([10.0, 5.0])
                        .show(ui, |ui| {
                            for (key, desc) in rows {
                                Frame::new()
                                    .fill(theme::INPUT_BG)
                                    .stroke(Stroke::new(1.0_f32, theme::BORDER_COLOR))
                                    .corner_radius(CornerRadius::same(3))
                                    .inner_margin(Margin::symmetric(5, 2))
                                    .show(ui, |ui| {
                                        ui.label(
                                            RichText::new(key)
                                                .monospace()
                                                .size(10.5)
                                                .color(theme::TEXT_PRIMARY),
                                        );
                                    });
                                ui.label(
                                    RichText::new(desc)
                                        .size(11.5)
                                        .color(theme::TEXT_SECONDARY),
                                );
                                ui.end_row();
                            }
                        });
                };

                let render_glossary = |ui: &mut egui::Ui| {
                    ui.label(theme::bold_text("METRIC GLOSSARY", 10.5, theme::TEXT_MUTED));
                    ui.add_space(6.0);
                    let terms = [
                        (
                            "Climb Score",
                            "Expected global leaderboard points per minute based on your skill curve, entry count, and scenario length.",
                        ),
                        (
                            "Point Ceiling",
                            "Maximum remaining global points if you ranked #1 on every listed scenario (separate from Climb Score).",
                        ),
                        (
                            "Pop Trend",
                            "Leaderboard entry-count growth multiplier favoring active scenarios over stagnant ones.",
                        ),
                        (
                            "Push / Pack Gain",
                            "Estimated Benchmark Energy gain per scenario (Push) or across the active pack (Pack Gain).",
                        ),
                        (
                            "Zombies",
                            "Scenarios removed from Steam Workshop that fail to load in-game; automatically skipped by Autoplay.",
                        ),
                        (
                            "What-If Score",
                            "Click any Score cell in Benchmarks → Sheet to simulate how a new PB changes your rank and Energy.",
                        ),
                    ];
                    for (term, def) in terms {
                        ui.label(theme::bold_text(term, 11.5, theme::TEXT_PRIMARY));
                        ui.label(
                            RichText::new(def)
                                .size(11.0)
                                .color(theme::TEXT_SECONDARY),
                        );
                        ui.add_space(4.0);
                    }
                };

                if two_col {
                    let gap = 18.0;
                    let left_w = (inner_w - gap) * 0.48;
                    let right_w = inner_w - gap - left_w;
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        ui.vertical(|ui| {
                            ui.set_width(left_w);
                            ui.set_max_width(left_w);
                            render_shortcuts(ui);
                        });
                        ui.vertical(|ui| {
                            ui.set_width(right_w);
                            ui.set_max_width(right_w);
                            render_glossary(ui);
                        });
                    });
                } else {
                    render_shortcuts(ui);
                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(8.0);
                    render_glossary(ui);
                }

                ui.add_space(10.0);
                ui.separator();
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Press Esc or ? to close")
                            .color(theme::TEXT_MUTED)
                            .size(11.0),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if theme::secondary_button(ui, "Close", true).clicked() {
                            close_now = true;
                        }
                    });
                });
            });

        if close_now {
            self.help_modal_open = false;
            ctx.request_repaint();
        }
    }

    fn render_potential_inspector(&mut self, ctx: &egui::Context) {
        if !self.inspector_open || self.active_tab != ActiveTab::Tracker {
            return;
        }

        let mut play_requested: Option<String> = None;
        let mut copy_requested: Option<String> = None;
        let mut jump_benchmark: Option<(String, String)> = None;
        let mut fetch_top_meta_lid: Option<(String, bool)> = None;
        let mut open_evxl_scenarios = false;
        let mut close_panel = false;

        let selected_row_idx = self.selected_scenario.as_deref().and_then(|sel| {
            self.all_rows
                .iter()
                .position(|r| r.scenario_name == sel)
        });

        let screen_w = ctx.screen_rect().width();
        let max_insp_w = if screen_w < 920.0 { 265.0 } else { 420.0 };
        let def_insp_w = if screen_w < 920.0 { 255.0 } else { 296.0 };

        egui::SidePanel::right("potential_inspector_panel")
            .resizable(true)
            .default_width(def_insp_w)
            .min_width(235.0)
            .max_width(max_insp_w)
            .show_separator_line(false)
            .frame(Frame::new().fill(theme::BG_COLOR).inner_margin(Margin {
                left: 0,
                right: 14,
                top: 0,
                bottom: 0,
            }))
            .show(ctx, |ui| {
                Frame::new()
                    .fill(theme::SURFACE_COLOR)
                    .stroke(Stroke::new(1.0_f32, theme::BORDER_COLOR))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_min_size(ui.available_size());

                        // Header
                        let insp_hdr_w = ui.available_width();
                        theme::centered_row(ui, insp_hdr_w, 28.0, |ui| {
                            ui.label(theme::bold_text(
                                "Scenario Inspector",
                                13.5,
                                theme::TEXT_PRIMARY,
                            ));
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if theme::modal_close_button(ui, true)
                                    .on_hover_text("Hide Inspector (I)")
                                    .clicked()
                                {
                                    close_panel = true;
                                }
                            });
                        });
                        ui.add_space(3.0);
                        ui.separator();
                        ui.add_space(6.0);

                        // Collapsible Model Details footer frees vertical room for sparklines & benchmarks.
                        let footer_h = if self.inspector_model_details_open {
                            98.0
                        } else {
                            42.0
                        };
                        let scroll_h = (ui.available_height() - footer_h).max(110.0);

                        ui.allocate_ui_with_layout(
                            Vec2::new(ui.available_width(), scroll_h),
                            Layout::top_down(Align::LEFT),
                            |ui| {
                                let scroll_inner_w = (ui.available_width()
                                    - ui.spacing().scroll.allocated_width())
                                .max(160.0);
                                egui::ScrollArea::vertical()
                                    .id_salt("potential_inspector_scroll")
                                    .auto_shrink([false, false])
                                    .max_height(scroll_h)
                                    .show(ui, |ui| {
                                        ui.set_width(scroll_inner_w);
                                        ui.set_max_width(scroll_inner_w);
                                let Some(row_idx) = selected_row_idx else {
                                    ui.add_space(24.0);
                                    ui.label(
                                        RichText::new(
                                            "Click any scenario row to inspect its Potential breakdown, friend anchors, tie walls, and local run trend.",
                                        )
                                        .color(theme::TEXT_SECONDARY)
                                        .size(12.0),
                                    );
                                    return;
                                };

                                let row = &self.all_rows[row_idx];
                                let bd = &row.potential_breakdown;
                                let lstats = self.local_stats.get(&row.scenario_name);
                                let best_friend_pct = self
                                    .scores
                                    .get(&row.lid)
                                    .and_then(|sr| sr.friends.iter().min_by_key(|f| f.rank))
                                    .and_then(|f| {
                                        crate::scoring::calculate_rank_percentile(
                                            f.rank,
                                            row.entries,
                                        )
                                    });

                                // Scenario header + Potential badge + Play/Copy actions
                                ui.label(theme::bold_text(
                                    &row.scenario_name,
                                    13.5,
                                    theme::TEXT_PRIMARY,
                                ));
                                ui.add_space(4.0);

                                theme::centered_row(
                                    ui,
                                    scroll_inner_w,
                                    theme::TOOLBAR_CONTROL_H,
                                    |ui| {
                                        let pot_color = if bd.is_unsynced_played {
                                            theme::ORANGE
                                        } else if bd.final_potential >= 2_500 {
                                            theme::AUTOPLAY_GREEN
                                        } else if bd.final_potential >= 800 {
                                            theme::YELLOW
                                        } else if bd.final_potential >= 250 {
                                            theme::LOG_TEXT
                                        } else {
                                            theme::TEXT_SECONDARY
                                        };
                                        let pot_label = if bd.is_unsynced_played {
                                            "Unsynced".to_string()
                                        } else {
                                            format!(
                                                "Climb Score: {}",
                                                format_with_commas(bd.final_potential)
                                            )
                                        };
                                        ui.label(theme::bold_text(pot_label, 13.0, pot_color));
                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            ui.spacing_mut().item_spacing.x = 6.0;
                                            if theme::compact_play_button(ui, "Play", true)
                                                .on_hover_text("Launch in KovaaK's (Enter)")
                                                .clicked()
                                            {
                                                play_requested = Some(row.scenario_name.clone());
                                            }
                                            if theme::compact_secondary_button(ui, "Copy", true)
                                                .on_hover_text("Copy scenario name")
                                                .clicked()
                                            {
                                                copy_requested = Some(row.scenario_name.clone());
                                            }
                                        });
                                    },
                                );

                                ui.add_space(2.0);
                                let status_line = if bd.is_unsynced_played {
                                    format!(
                                        "{} entries · Played (rank not synced yet)",
                                        format_with_commas(row.entries)
                                    )
                                } else if let (Some(rank), Some(pct)) = (row.my_rank, bd.current_pct)
                                {
                                    format!(
                                        "{} entries · Rank #{} ({})",
                                        format_with_commas(row.entries),
                                        format_with_commas(rank),
                                        format_pct_precise(pct),
                                    )
                                } else {
                                    format!(
                                        "{} entries · Unplayed",
                                        format_with_commas(row.entries)
                                    )
                                };
                                ui.label(
                                    RichText::new(status_line)
                                        .color(theme::TEXT_SECONDARY)
                                        .size(11.0),
                                );

                                if bd.is_unsynced_played {
                                    ui.add_space(8.0);
                                    ui.label(
                                        RichText::new(
                                            "This scenario is in your played list, but its leaderboard rank has not synced yet. Click Refresh to fetch its rank and compute Potential.",
                                        )
                                        .color(theme::ORANGE)
                                        .size(11.0),
                                    );
                                    return;
                                }

                                // Logit-scaled Percentile Gauge (readable even at 98%-99.97%!)
                                ui.add_space(6.0);
                                paint_percentile_gauge(
                                    ui,
                                    bd.current_pct,
                                    bd.expected_pct,
                                    best_friend_pct,
                                );

                                ui.add_space(7.0);
                                ui.label(theme::bold_text(
                                    "EXPECTED PERCENTILE",
                                    10.5,
                                    theme::TEXT_MUTED,
                                ));
                                ui.add_space(2.0);

                                inspector_kv_tip(
                                    ui,
                                    "Pop Curve",
                                    &format_pct_precise(bd.pop_curve_pct),
                                    theme::TEXT_PRIMARY,
                                    "Baseline percentile predicted by your self-fitted log-entries skill curve.",
                                );
                                inspector_kv_tip(
                                    ui,
                                    "Aim + Sub-Tags",
                                    &format_pct_precise(bd.aim_subtag_pct),
                                    theme::TEXT_PRIMARY,
                                    "Population curve adjusted by your historical strengths across this scenario's aim sub-tags.",
                                );
                                if let Some(fpct) = bd.friend_anchor_pct {
                                    inspector_kv_tip(
                                        ui,
                                        "Friend Anchor",
                                        &format!(
                                            "{} ({} fr)",
                                            format_pct_precise(fpct),
                                            bd.friend_anchor_count
                                        ),
                                        theme::YELLOW,
                                        "Expected percentile inferred from friends who share this leaderboard with you.",
                                    );
                                } else {
                                    inspector_kv_tip(
                                        ui,
                                        "Friend Anchor",
                                        "—",
                                        theme::TEXT_MUTED,
                                        "No qualified friends have synced ranks on this scenario yet.",
                                    );
                                }
                                inspector_kv_tip(
                                    ui,
                                    "Blended Target",
                                    &format!(
                                        "{} (#{})",
                                        format_pct_precise(bd.expected_pct),
                                        format_with_commas(bd.target_rank)
                                    ),
                                    theme::AUTOPLAY_GREEN,
                                    "Final expected target percentile and rank combining curve, sub-tags, and friend anchors.",
                                );

                                if !bd.matched_subtags.is_empty() {
                                    ui.add_space(2.0);
                                    let formatted_tags: Vec<String> = bd
                                        .matched_subtags
                                        .iter()
                                        .map(|t| format_subtag_display(t))
                                        .collect();
                                    ui.label(
                                        RichText::new(format!(
                                            "Tags: {}",
                                            formatted_tags.join(" · ")
                                        ))
                                        .color(theme::TEXT_MUTED)
                                        .size(10.5),
                                    );
                                }

                                ui.add_space(5.0);
                                ui.label(theme::bold_text(
                                    "DRIVERS & MODIFIERS",
                                    10.5,
                                    theme::TEXT_MUTED,
                                ));
                                ui.add_space(2.0);

                                let (base_lbl, base_tip) = if bd.used_stretch_floor {
                                    (
                                        "Stretch Floor",
                                        "You already beat your expected target; this is the modest PB-stretch upside floor.",
                                    )
                                } else if bd.is_unplayed {
                                    (
                                        "Unplayed Est",
                                        "Global leaderboard points expected on your first synced run to target rank.",
                                    )
                                } else {
                                    (
                                        "Target Gap",
                                        "Raw global leaderboard points between your current rank and Blended Target rank.",
                                    )
                                };
                                inspector_kv_tip(
                                    ui,
                                    base_lbl,
                                    &format!("+{} pts", format_with_commas(bd.base_gain_pts)),
                                    theme::TEXT_PRIMARY,
                                    base_tip,
                                );
                                if self.potential_profile.played_capture_weight > 0.001 {
                                    let cap_pct = bd.capture_factor * 100.0;
                                    let cap_str = if bd.is_unplayed {
                                        format!("{cap_pct:.0}% (1st run)")
                                    } else {
                                        format!("{cap_pct:.0}% per run")
                                    };
                                    let cap_tip = match bd.logit_gap {
                                        Some(dl) if !bd.is_unplayed => format!(
                                            "Estimated share of the target gap capturable per clean run (log-odds gap: {dl:+.2})."
                                        ),
                                        _ => "Estimated share of the target gap capturable per clean run.".to_string(),
                                    };
                                    let cap_col = if bd.capture_factor >= 0.55 {
                                        theme::AUTOPLAY_GREEN
                                    } else if bd.capture_factor < 0.35 {
                                        theme::ORANGE
                                    } else {
                                        theme::TEXT_PRIMARY
                                    };
                                    inspector_kv_tip(
                                        ui,
                                        "Capture Odds",
                                        &cap_str,
                                        cap_col,
                                        &cap_tip,
                                    );
                                }
                                if bd.tie_wall_ranks >= 10 {
                                    inspector_kv_tip(
                                        ui,
                                        "Tie Wall",
                                        &format!(
                                            "{} tied (+{})",
                                            format_with_commas(bd.tie_wall_ranks),
                                            format_with_commas(bd.tie_wall_bonus)
                                        ),
                                        theme::AUTOPLAY_GREEN,
                                        "Players tied at your exact score — beating it by 1 unit leaps over the whole tie wall.",
                                    );
                                }
                                if let Some(ppl) = bd.leverage_pts_per_1pct {
                                    inspector_kv_tip(
                                        ui,
                                        "Score Leverage",
                                        &format!(
                                            "{}/+1% (x{:.2})",
                                            format_with_commas(ppl.round() as i64),
                                            bd.leverage_factor
                                        ),
                                        theme::YELLOW,
                                        "Estimated global points gained per +1% raw score improvement near your current rank.",
                                    );
                                }
                                let ovh_s = self.potential_profile.duration_overhead_secs;
                                let ovh_tag = if ovh_s > 0.5 {
                                    format!("+{ovh_s:.0}s")
                                } else {
                                    String::new()
                                };
                                let dur_str = match bd.duration_secs {
                                    Some(d) if bd.duration_inferred => {
                                        format!("~{d:.0}s{ovh_tag} name (x{:.2}/m)", bd.duration_factor)
                                    }
                                    Some(d) => format!("{d:.0}s{ovh_tag} (x{:.2}/m)", bd.duration_factor),
                                    None => "Unknown (60s est)".to_string(),
                                };
                                inspector_kv_tip(
                                    ui,
                                    "Duration",
                                    &dur_str,
                                    if bd.duration_secs.is_some() {
                                        theme::TEXT_PRIMARY
                                    } else {
                                        theme::TEXT_SECONDARY
                                    },
                                    "Run length + turnaround overhead used to normalize Potential into points per minute.",
                                );
                                if let Some(age) = bd.pb_age_days
                                    && age >= 14.0
                                {
                                    inspector_kv_tip(
                                        ui,
                                        "PB Age",
                                        &format!("{age:.0}d (x{:.2})", bd.pb_age_factor),
                                        if bd.pb_age_factor > 1.02 {
                                            theme::AUTOPLAY_GREEN
                                        } else {
                                            theme::TEXT_SECONDARY
                                        },
                                        "Older PBs receive a slight boost because your overall aim has likely improved since.",
                                    );
                                }
                                if let Some(prob) = bd.empirical_pb_prob {
                                    let z_note = bd
                                        .pb_zscore
                                        .map(|z| format!(" (z-score {z:+.2} vs recent runs)"))
                                        .unwrap_or_default();
                                    inspector_kv_tip(
                                        ui,
                                        "PB Hit Chance",
                                        &format!("{:.0}%", prob * 100.0),
                                        if prob >= 0.25 {
                                            theme::AUTOPLAY_GREEN
                                        } else {
                                            theme::TEXT_PRIMARY
                                        },
                                        &format!(
                                            "Single-run chance of beating your PB based on your recent local scores{z_note}."
                                        ),
                                    );
                                }
                                if bd.popularity_factor > 1.005 {
                                    inspector_kv_tip(
                                        ui,
                                        "Pop Growth",
                                        &format!("x{:.2}", bd.popularity_factor),
                                        theme::AUTOPLAY_GREEN,
                                        "Bonus for fast-growing leaderboards where each rank gains value over time.",
                                    );
                                }
                                if bd.sens_logit_adj.abs() > 0.005 {
                                    inspector_kv_tip(
                                        ui,
                                        "Sens Match",
                                        &format!("{:+.2}", bd.sens_logit_adj),
                                        theme::ORANGE,
                                        "Adjustment when your cm/360 sits far outside this scenario's Top-100 sensitivity range (in log-odds).",
                                    );
                                }
                                if bd.benchmark_boost_factor > 1.005 {
                                    inspector_kv_tip(
                                        ui,
                                        "Bench Boost",
                                        &format!("x{:.2}", bd.benchmark_boost_factor),
                                        theme::ORANGE,
                                        "Active-benchmark rank-up priority boost configured in the Benchmarks tab.",
                                    );
                                }
                                if let Some(ar) = bd.abort_rate
                                    && bd.abort_factor < 0.995
                                {
                                    inspector_kv_tip(
                                        ui,
                                        "Abort Friction",
                                        &format!("{:.0}% (x{:.2})", ar * 100.0, bd.abort_factor),
                                        theme::ORANGE,
                                        "Penalty for high local restart/abort rate that slows down clean completions.",
                                    );
                                }
                                if (bd.effort_factor - 1.0).abs() > 0.005 {
                                    let ef_color = if bd.effort_factor > 1.0 {
                                        theme::AUTOPLAY_GREEN
                                    } else {
                                        theme::ORANGE
                                    };
                                    inspector_kv_tip(
                                        ui,
                                        "Prior Effort",
                                        &format!("{} runs (x{:.2})", bd.clean_runs, bd.effort_factor),
                                        ef_color,
                                        "Adjusts priority based on how many clean local runs you have already invested here.",
                                    );
                                }
                                if bd.used_custom_formula {
                                    inspector_kv_tip(
                                        ui,
                                        "Formula Script",
                                        "potential_formula.expr",
                                        theme::LOG_TEXT,
                                        "Custom expression override loaded from data/potential_formula.expr.",
                                    );
                                }
                                if let Some(ratio) = bd.readiness_ratio {
                                    let r_color = if bd.readiness_factor > 1.02 {
                                        theme::AUTOPLAY_GREEN
                                    } else if bd.readiness_factor < 0.98 {
                                        theme::ORANGE
                                    } else {
                                        theme::TEXT_PRIMARY
                                    };
                                    inspector_kv_tip(
                                        ui,
                                        "PB Readiness",
                                        &format!(
                                            "{:.1}% PB (x{:.2})",
                                            ratio * 100.0,
                                            bd.readiness_factor
                                        ),
                                        r_color,
                                        "How close your recent median score is to your PB (closer = more likely to break PB soon).",
                                    );
                                }
                                let trend_str = if bd.clean_runs >= 5 {
                                    format!("x{:.2} ({} clean)", bd.trend_factor, bd.clean_runs)
                                } else {
                                    format!("Neutral ({}/5 runs)", bd.clean_runs)
                                };
                                inspector_kv_tip(
                                    ui,
                                    "Clean Trend",
                                    &trend_str,
                                    if bd.trend_factor > 1.01 {
                                        theme::AUTOPLAY_GREEN
                                    } else if bd.trend_factor < 0.99 {
                                        theme::ORANGE
                                    } else {
                                        theme::TEXT_SECONDARY
                                    },
                                    "Recent score trajectory across your last clean runs (activates after 5 clean runs).",
                                );
                                inspector_kv_tip(
                                    ui,
                                    "Plateau",
                                    &format!(
                                        "x{:.2} ({} since PB)",
                                        bd.plateau_factor, bd.runs_since_pb
                                    ),
                                    if bd.plateau_factor < 0.995 {
                                        theme::ORANGE
                                    } else {
                                        theme::TEXT_SECONDARY
                                    },
                                    "Dampens scenarios after consecutive clean runs without a new PB to prevent grinding stalls.",
                                );

                                // Local Runs Sparkline
                                if let Some(ls) = lstats
                                    && ls.clean_recent_scores.len() >= 2
                                {
                                    ui.add_space(10.0);
                                    ui.label(theme::bold_text(
                                        "RECENT CLEAN RUNS",
                                        10.5,
                                        theme::TEXT_MUTED,
                                    ));
                                    ui.add_space(3.0);
                                    let pb_ref = bd.true_pb_score.or(ls.best_score);
                                    paint_runs_sparkline(
                                        ui,
                                        &ls.clean_recent_scores,
                                        pb_ref,
                                    );
                                    ui.add_space(2.0);
                                    let mut caption = format!(
                                        "{} clean runs",
                                        ls.clean_recent_scores.len()
                                    );
                                    if let Some(best) = pb_ref {
                                        caption.push_str(&format!(" · PB {best:.1}"));
                                    }
                                    if let (Some(api_pb), Some(loc_best)) =
                                        (bd.true_pb_score, ls.best_score)
                                        && api_pb > loc_best + 0.05
                                    {
                                        caption.push_str(&format!(" (local {loc_best:.1})"));
                                    }
                                    if let Some(med) = ls.recent_median_score {
                                        caption.push_str(&format!(" · Med {med:.1}"));
                                    }
                                    if ls.aborted_count > 0 {
                                        caption.push_str(&format!(
                                            " · {} aborts filtered",
                                            ls.aborted_count
                                        ));
                                    }
                                    ui.label(
                                        RichText::new(caption)
                                            .color(theme::TEXT_SECONDARY)
                                            .size(10.8),
                                    );
                                }

                                // 7-Day Popularity Sparkline (from `history_series`)
                                if let Some(sc_rec) =
                                    self.scenarios.iter().find(|s| s.lid == row.lid)
                                {
                                    ui.add_space(7.0);
                                    ui.label(theme::bold_text(
                                        "7-DAY POPULARITY",
                                        10.5,
                                        theme::TEXT_MUTED,
                                    ));
                                    ui.add_space(2.0);
                                    let hist_pts: &[(String, u32)] =
                                        if self.selected_history_lid.as_deref()
                                            == Some(row.lid.as_str())
                                        {
                                            &self.selected_history_points
                                        } else {
                                            &[]
                                        };
                                    analytics::paint_popularity_sparkline(
                                        ui,
                                        hist_pts,
                                        sc_rec.new_entries_24h,
                                        sc_rec.popularity_trend,
                                    );
                                }

                                // Benchmark Memberships (clickable to open benchmark sheet)
                                let memberships =
                                    self.benchmark_taxonomy.memberships_for(&row.scenario_name);
                                if !memberships.is_empty() {
                                    ui.add_space(10.0);
                                    ui.label(theme::bold_text(
                                        "BENCHMARK MEMBERSHIP",
                                        10.5,
                                        theme::TEXT_MUTED,
                                    ));
                                    ui.add_space(3.0);
                                    for m in memberships.iter().take(4) {
                                        let rcol = benchmarks::hex_to_color32(
                                            &m.rank_color,
                                            theme::AUTOPLAY_GREEN,
                                        );
                                        let lbl = match &m.next_rank_name {
                                            Some(nr) => format!(
                                                "{} {} · {} ({:.0}% -> {nr})",
                                                m.benchmark_name,
                                                m.difficulty_name,
                                                m.rank_name,
                                                m.next_progress_pct
                                            ),
                                            None => format!(
                                                "{} {} · {}",
                                                m.benchmark_name, m.difficulty_name, m.rank_name
                                            ),
                                        };
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    RichText::new(lbl).color(rcol).size(10.8),
                                                )
                                                .fill(theme::INPUT_BG)
                                                .stroke(Stroke::new(0.8_f32, theme::BORDER_COLOR))
                                                .corner_radius(CornerRadius::same(3)),
                                            )
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text(format!(
                                                "{} / {} — click to open in Benchmarks tab",
                                                m.category_name, m.subcategory_name
                                            ))
                                            .clicked()
                                        {
                                            jump_benchmark = Some((
                                                m.benchmark_name.clone(),
                                                m.difficulty_name.clone(),
                                            ));
                                        }
                                        ui.add_space(2.0);
                                    }
                                }

                                // Top-100 Sensitivity (`cm/360`) Boxplot (cached in SQLite, on-demand fetch)
                                ui.add_space(16.0);
                                let published_meta = self
                                    .scenarios
                                    .iter()
                                    .find(|s| s.lid == row.lid)
                                    .and_then(|s| s.top_meta.as_ref());
                                let live_meta = (self.selected_top_meta_lid.as_deref()
                                    == Some(row.lid.as_str()))
                                .then_some(self.selected_top_meta.as_ref())
                                .flatten();
                                let has_any_sens = live_meta.is_some()
                                    || published_meta.is_some_and(|pm| pm.cm.is_some());
                                let sens_hdr_w = ui.available_width();
                                theme::centered_row(ui, sens_hdr_w, theme::TOOLBAR_CONTROL_H, |ui| {
                                    ui.label(theme::bold_text(
                                        "TOP-100 SENSITIVITY",
                                        10.5,
                                        theme::TEXT_MUTED,
                                    ));
                                    if live_meta.is_none()
                                        && published_meta.is_some_and(|pm| pm.cm.is_some())
                                    {
                                        ui.label(
                                            RichText::new("(published)")
                                                .color(theme::TEXT_MUTED)
                                                .size(9.8),
                                        );
                                    }
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if theme::compact_secondary_button(ui, "evxl ↗", true)
                                            .on_hover_text("Open evxl.app Scenarios explorer")
                                            .clicked()
                                        {
                                            open_evxl_scenarios = true;
                                        }
                                        let btn_lbl = if self.selected_top_meta_loading {
                                            "..."
                                        } else if has_any_sens {
                                            "Refresh"
                                        } else {
                                            "Fetch"
                                        };
                                        if theme::compact_secondary_button(
                                            ui,
                                            btn_lbl,
                                            !self.selected_top_meta_loading,
                                        )
                                        .on_hover_text(
                                            "Fetch fresh top-100 cm/360, FOV, FPS & top-25 players from KovaaK's API (cached locally)",
                                        )
                                        .clicked()
                                        {
                                            fetch_top_meta_lid =
                                                Some((row.lid.clone(), live_meta.is_some()));
                                        }
                                    });
                                });
                                ui.add_space(3.0);
                                let user_cm360 = lstats.and_then(|ls| ls.recent_cm360);
                                let dist_opt: Option<SensitivityDistribution> = live_meta
                                    .map(|m| m.sens.clone())
                                    .or_else(|| {
                                        published_meta
                                            .filter(|pm| pm.cm.is_some())
                                            .map(SensitivityDistribution::from_compact)
                                    });
                                if let Some(ref dist) = dist_opt {
                                    benchmarks::paint_sensitivity_boxplot(
                                        ui,
                                        dist,
                                        user_cm360,
                                    );
                                    let mut summary = format!(
                                        "IQR {:.1}–{:.1} cm/360 (n={})",
                                        dist.q1, dist.q3, dist.sample_count
                                    );
                                    if let Some(fov) = dist.median_fov {
                                        summary.push_str(&format!(" · FOV {fov:.0}"));
                                    }
                                    if let Some(fps) = dist.median_fps {
                                        summary.push_str(&format!(" · {:.0} FPS", fps));
                                    }
                                    ui.label(
                                        RichText::new(summary)
                                            .color(theme::TEXT_SECONDARY)
                                            .size(10.5),
                                    );
                                    if let Some(ucm) = user_cm360 {
                                        let diff = ucm - dist.median;
                                        let iqr = (dist.q3 - dist.q1).max(4.0);
                                        let z = diff / iqr;
                                        let align_note = if z.abs() <= 0.6 {
                                            "in sweet spot"
                                        } else if z > 0.6 {
                                            "slower than meta"
                                        } else {
                                            "faster than meta"
                                        };
                                        ui.label(
                                            RichText::new(format!(
                                                "Your sens: {ucm:.1} cm/360 ({diff:+.1} cm · {align_note})"
                                            ))
                                            .color(if z.abs() <= 0.6 {
                                                theme::AUTOPLAY_GREEN
                                            } else {
                                                theme::PRIMARY_RED
                                            })
                                            .size(10.5),
                                        );
                                    }
                                } else if let Some(ref err) = self.selected_top_meta_error {
                                    ui.label(
                                        RichText::new(format!("Could not fetch: {err}"))
                                            .color(theme::ORANGE)
                                            .size(10.5),
                                    );
                                } else if self.selected_top_meta_loading
                                    || self.pending_top_meta_auto_fetch.is_some()
                                {
                                    ui.label(
                                        RichText::new("Loading top-100 cm/360 quartiles, FOV & FPS...")
                                            .color(theme::TEXT_MUTED)
                                            .size(10.5),
                                    );
                                } else {
                                    ui.label(
                                        RichText::new(
                                            "Click Fetch to inspect top-100 cm/360 quartiles, FOV & FPS.",
                                        )
                                        .color(theme::TEXT_MUTED)
                                        .size(10.5),
                                    );
                                }
                            });
                        });

                        // Collapsible Model Details Footer (keeps sparklines & benchmarks visible above the fold)
                        ui.add_space(4.0);
                        ui.separator();
                        ui.add_space(3.0);
                        let c = &self.global_stats.fitted_curve;
                        let profile_tip = if c.sample_count >= 2 {
                            format!(
                                "{} played · {} friend anchors · watching data/potential_profile.json",
                                format_with_commas(c.sample_count as i64),
                                c.qualified_friends
                            )
                        } else {
                            "Watching data/potential_profile.json for live edits".to_string()
                        };
                        let toggle_icon = if self.inspector_model_details_open {
                            theme::ButtonIcon::ChevronDown
                        } else {
                            theme::ButtonIcon::ChevronRight
                        };
                        let toggle_lbl = format!("Model Details · {}", self.potential_profile.name);
                        if theme::toolbar_toggle_button(
                            ui,
                            toggle_icon,
                            &toggle_lbl,
                            self.inspector_model_details_open,
                            theme::SEGMENT_ACTIVE_BORDER,
                        )
                        .on_hover_text(&profile_tip)
                        .clicked()
                        {
                            self.inspector_model_details_open = !self.inspector_model_details_open;
                        }
                        if self.inspector_model_details_open {
                            ui.add_space(2.0);
                            if c.sample_count >= 2 {
                                ui.label(
                                    RichText::new(format!(
                                        "Skill curve — 1k: {:.1}% · 10k: {:.1}% · 100k: {:.1}%",
                                        c.pct_at_1k, c.pct_at_10k, c.pct_at_100k
                                    ))
                                    .color(theme::TEXT_SECONDARY)
                                    .size(10.8),
                                )
                                .on_hover_text(&profile_tip);
                            } else {
                                ui.label(
                                    RichText::new("Watching data/potential_profile.json")
                                        .color(theme::TEXT_SECONDARY)
                                        .size(10.8),
                                );
                            }
                            if self.auto_tune_in_flight {
                                ui.add_space(2.0);
                                ui.label(
                                    RichText::new("Auto-tuning empirical model in background...")
                                        .color(theme::TEXT_MUTED)
                                        .size(10.3),
                                );
                            } else if let Some(cal_summary) =
                                self.potential_profile.calibration_summary()
                            {
                                ui.add_space(2.0);
                                ui.label(
                                    RichText::new(cal_summary)
                                        .color(theme::TEXT_MUTED)
                                        .size(10.3),
                                );
                            } else {
                                ui.add_space(2.0);
                                ui.label(
                                    RichText::new("Auto-tunes automatically in background")
                                        .color(theme::TEXT_MUTED)
                                        .size(10.3),
                                );
                            }
                        }
                    });
            });

        if close_panel {
            self.inspector_open = false;
        }
        if let Some((bname, dname)) = jump_benchmark {
            self.jump_to_benchmark(&bname, &dname);
        }
        if let Some((lid, force_refresh)) = fetch_top_meta_lid {
            self.selected_top_meta_lid = Some(lid.clone());
            self.selected_top_meta_loading = true;
            self.selected_top_meta_error = None;
            spawn_load_scenario_top_meta(
                self.db.clone(),
                lid,
                true,
                force_refresh,
                Arc::clone(&self.shutdown),
                self.notifier.clone(),
            );
        }
        if open_evxl_scenarios {
            let _ = open::that(evxl_scenarios_url());
        }
        if let Some(name) = play_requested {
            self.play_scenario(&name);
        }
        if let Some(name) = copy_requested {
            ctx.copy_text(name.clone());
            self.status_text = format!("Copied: {name}");
        }
    }
}

fn format_pct_precise(pct: f64) -> String {
    if pct >= 99.0 && pct < 100.0 {
        format!("{pct:.2}%")
    } else {
        format!("{pct:.1}%")
    }
}

fn format_subtag_display(raw: &str) -> String {
    match raw {
        "180_360" => "180/360".to_string(),
        "1w_ww" => "1w/ww".to_string(),
        "lg_midrange" => "LG / Midrange".to_string(),
        "ts" | "target_switch" => "Target Switch".to_string(),
        other => other
            .split('_')
            .filter(|w| !w.is_empty())
            .map(|w| {
                let mut chars = w.chars();
                match chars.next() {
                    Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                    None => String::new(),
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
    }
}

fn inspector_kv_tip(
    ui: &mut egui::Ui,
    label: &str,
    value: &str,
    val_color: egui::Color32,
    tooltip: &str,
) {
    let w = ui.available_width().max(120.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 16.5), Sense::hover());
    if resp.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(3), theme::SURFACE_HOVER);
    }
    let painter = ui.painter();
    painter.text(
        egui::pos2(rect.left() + 3.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        egui::FontId::proportional(11.0),
        theme::TEXT_SECONDARY,
    );
    painter.text(
        egui::pos2(rect.right() - 3.0, rect.center().y),
        egui::Align2::RIGHT_CENTER,
        value,
        egui::FontId::new(11.0, theme::bold_family()),
        val_color,
    );
    resp.on_hover_text(tooltip);
}

fn paint_percentile_gauge(
    ui: &mut egui::Ui,
    current_pct: Option<f64>,
    expected_pct: f64,
    friend_pct: Option<f64>,
) {
    let w = ui.available_width().max(120.0);
    let bar_h = 12.0;
    let axis_h = 12.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, bar_h + 6.0 + axis_h), Sense::hover());
    let bar_rect = egui::Rect::from_min_size(
        egui::pos2(rect.left(), rect.top() + 3.0),
        Vec2::new(rect.width(), bar_h),
    );
    let painter = ui.painter();
    painter.rect_filled(bar_rect, CornerRadius::same(4), theme::INPUT_BG);
    painter.rect_stroke(
        bar_rect,
        CornerRadius::same(4),
        Stroke::new(1.0_f32, theme::BORDER_COLOR),
        egui::StrokeKind::Inside,
    );

    // Logit scale from 10%..99.98% so high-tier gaps (e.g. 98.5% vs 99.3% vs 99.97%) stay
    // visually distinct instead of collapsing into the final 2 pixels.
    let logit = |p: f64| -> f64 {
        let c = p.clamp(0.05, 0.9998);
        (c / (1.0 - c)).ln()
    };
    let l_min = logit(0.10);
    let l_max = logit(0.9998);
    let x_for = |pct: f64| -> f32 {
        let frac = ((logit(pct / 100.0) - l_min) / (l_max - l_min)).clamp(0.0, 1.0) as f32;
        bar_rect.left() + bar_rect.width() * frac
    };

    // Subtle logit reference ticks at 50%, 90%, 99%, 99.9%.
    for &(tick_pct, tick_lbl) in &[(50.0, "50%"), (90.0, "90%"), (99.0, "99%"), (99.9, "99.9%")] {
        let tx = x_for(tick_pct);
        painter.line_segment(
            [
                egui::pos2(tx, bar_rect.top() + 1.0),
                egui::pos2(tx, bar_rect.bottom() - 1.0),
            ],
            Stroke::new(1.0_f32, egui::Color32::from_rgba_unmultiplied(90, 92, 114, 90)),
        );
        painter.text(
            egui::pos2(tx, bar_rect.bottom() + 7.5),
            egui::Align2::CENTER_CENTER,
            tick_lbl,
            egui::FontId::proportional(9.5),
            theme::TEXT_MUTED,
        );
    }

    let target_x = x_for(expected_pct);
    if let Some(cur) = current_pct {
        let cur_x = x_for(cur);
        // Current fill
        if cur_x > bar_rect.left() + 1.0 {
            painter.rect_filled(
                egui::Rect::from_min_max(bar_rect.min, egui::pos2(cur_x, bar_rect.bottom())),
                CornerRadius::same(3),
                egui::Color32::from_rgba_unmultiplied(242, 66, 93, 145),
            );
        }
        // Upside gap highlight (current -> target)
        if target_x > cur_x + 1.0 {
            painter.rect_filled(
                egui::Rect::from_min_max(
                    egui::pos2(cur_x, bar_rect.top() + 1.0),
                    egui::pos2(target_x, bar_rect.bottom() - 1.0),
                ),
                CornerRadius::ZERO,
                egui::Color32::from_rgba_unmultiplied(46, 204, 113, 120),
            );
        }
    } else if target_x > bar_rect.left() + 1.0 {
        painter.rect_filled(
            egui::Rect::from_min_max(bar_rect.min, egui::pos2(target_x, bar_rect.bottom())),
            CornerRadius::same(3),
            egui::Color32::from_rgba_unmultiplied(46, 204, 113, 115),
        );
    }

    // Target vertical marker
    painter.line_segment(
        [
            egui::pos2(target_x, bar_rect.top() - 2.0),
            egui::pos2(target_x, bar_rect.bottom() + 2.0),
        ],
        Stroke::new(2.0_f32, theme::AUTOPLAY_GREEN),
    );

    // Top friend dot
    if let Some(fp) = friend_pct {
        let fx = x_for(fp);
        painter.circle_filled(egui::pos2(fx, bar_rect.center().y), 3.3, theme::YELLOW);
        painter.circle_stroke(
            egui::pos2(fx, bar_rect.center().y),
            3.3,
            Stroke::new(1.0_f32, theme::BG_COLOR),
        );
    }

    let tip = {
        let mut parts = Vec::new();
        if let Some(cur) = current_pct {
            parts.push(format!("You: {}", format_pct_precise(cur)));
        } else {
            parts.push("You: Unplayed".to_string());
        }
        parts.push(format!("Blended Target: {}", format_pct_precise(expected_pct)));
        if let Some(fp) = friend_pct {
            parts.push(format!("Top Friend: {}", format_pct_precise(fp)));
        }
        format!("{} (logit scale expands 90%-99.98%)", parts.join(" · "))
    };
    resp.on_hover_text(tip);

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        if let Some(cur) = current_pct {
            ui.label(
                RichText::new(format!("You {}", format_pct_precise(cur)))
                    .color(theme::PRIMARY_RED)
                    .size(11.0),
            );
        }
        ui.label(
            RichText::new(format!("Target {}", format_pct_precise(expected_pct)))
                .color(theme::AUTOPLAY_GREEN)
                .size(11.0),
        );
        if let Some(fp) = friend_pct {
            ui.label(
                RichText::new(format!("Top Fr {}", format_pct_precise(fp)))
                    .color(theme::YELLOW)
                    .size(11.0),
            );
        }
    });
}

fn paint_runs_sparkline(ui: &mut egui::Ui, scores: &[f64], best_score: Option<f64>) {
    let w = ui.available_width().max(120.0);
    let h = 62.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, h), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(4), theme::INPUT_BG);
    painter.rect_stroke(
        rect,
        CornerRadius::same(4),
        Stroke::new(1.0_f32, theme::BORDER_COLOR),
        egui::StrokeKind::Inside,
    );

    let mut min_v = scores.iter().copied().fold(f64::INFINITY, f64::min);
    let mut max_v = scores.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if let Some(best) = best_score
        && best.is_finite()
    {
        min_v = min_v.min(best);
        max_v = max_v.max(best);
    }
    let span = (max_v - min_v).max(1e-6);
    let pad_x = 8.0;
    let pad_y = 9.0;
    let inner_w = (rect.width() - pad_x * 2.0).max(1.0);
    let inner_h = (rect.height() - pad_y * 2.0).max(1.0);

    let y_for = |val: f64| -> f32 {
        let frac = ((val - min_v) / span).clamp(0.0, 1.0) as f32;
        rect.bottom() - pad_y - frac * inner_h
    };

    // PB horizontal reference line
    if let Some(best) = best_score
        && best.is_finite()
    {
        let pb_y = y_for(best);
        painter.line_segment(
            [
                egui::pos2(rect.left() + 4.0, pb_y),
                egui::pos2(rect.right() - 4.0, pb_y),
            ],
            Stroke::new(1.0_f32, egui::Color32::from_rgba_unmultiplied(251, 191, 36, 120)),
        );
    }

    // Subtle Y-range corner labels so the chart scale is immediately readable.
    painter.text(
        egui::pos2(rect.right() - 5.0, rect.top() + 3.0),
        egui::Align2::RIGHT_TOP,
        format!("{max_v:.1}"),
        egui::FontId::proportional(9.5),
        theme::TEXT_MUTED,
    );
    painter.text(
        egui::pos2(rect.right() - 5.0, rect.bottom() - 3.0),
        egui::Align2::RIGHT_BOTTOM,
        format!("{min_v:.1}"),
        egui::FontId::proportional(9.5),
        theme::TEXT_MUTED,
    );

    let n = scores.len();
    let pts: Vec<egui::Pos2> = scores
        .iter()
        .enumerate()
        .map(|(i, &val)| {
            let x = rect.left() + pad_x + inner_w * (i as f32 / (n - 1).max(1) as f32);
            egui::pos2(x, y_for(val))
        })
        .collect();

    if pts.len() >= 2 {
        painter.add(egui::Shape::line(
            pts.clone(),
            Stroke::new(1.8_f32, theme::PRIMARY_RED),
        ));
    }
    let pointer = resp.hover_pos();
    let mut nearest: Option<(usize, egui::Pos2, f32)> = None;
    for (i, &pt) in pts.iter().enumerate() {
        painter.circle_filled(pt, 2.4, theme::TEXT_PRIMARY);
        if let Some(p) = pointer {
            let d = (p.x - pt.x).abs();
            if d <= 14.0 && nearest.is_none_or(|(_, _, bd)| d < bd) {
                nearest = Some((i, pt, d));
            }
        }
    }
    if let Some((idx, pt, _)) = nearest {
        painter.circle_stroke(pt, 4.8, Stroke::new(1.5_f32, theme::YELLOW));
        let val = scores[idx];
        let pb_note = best_score
            .filter(|b| b.is_finite() && *b > 0.0)
            .map(|b| format!(" ({:.1}% of PB)", (val / b) * 100.0))
            .unwrap_or_default();
        egui::show_tooltip_at_pointer(
            ui.ctx(),
            ui.layer_id(),
            egui::Id::new("inspector_runs_sparkline_tip"),
            |ui| {
                ui.label(theme::bold_text(
                    format!("Run #{} of {n}: {val:.1}{pb_note}", idx + 1),
                    11.5,
                    theme::TEXT_PRIMARY,
                ));
            },
        );
    }
}

fn is_numeric_table_col(col_idx: usize) -> bool {
    matches!(col_idx, 1 | 2 | 3 | 4 | 5 | 6 | 7 | 10 | 11 | 13 | 14 | 15 | 16)
}

fn default_sort_asc_for_col(col_idx: usize) -> bool {
    // Text labels & rank columns default ascending (A-Z / #1 first);
    // counts, potential, percentiles, scores, and dates default descending (highest/newest first).
    matches!(col_idx, 0 | 6 | 9 | 10 | 15)
}

/// Format ISO-8601 score timestamps (`2026-12-07T18:30:00Z` / `2026-12-07`) into concise
/// readable dates (`Dec 7, 2026`) so table date columns never truncate into `2026-12-07T1...`.
pub fn format_short_date(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "—".to_string();
    }
    let date_part = trimmed
        .split(['T', ' '])
        .next()
        .unwrap_or(trimmed);
    let mut parts = date_part.split('-');
    if let (Some(y), Some(m), Some(d)) = (parts.next(), parts.next(), parts.next())
        && y.len() == 4
        && let (Ok(month), Ok(day)) = (m.parse::<u32>(), d.parse::<u32>())
        && (1..=12).contains(&month)
        && (1..=31).contains(&day)
    {
        const MONTHS: [&str; 12] = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ];
        return format!("{} {day}, {y}", MONTHS[(month - 1) as usize]);
    }
    trimmed.to_string()
}

/// Format elapsed seconds between a recorded timestamp and `now_unix` as a compact age suffix.
pub fn format_relative_age(ts_unix: i64, now_unix: i64) -> String {
    let diff = (now_unix - ts_unix).max(0);
    if diff < 60 {
        "just now".to_string()
    } else if diff < 3600 {
        format!("{}m ago", diff / 60)
    } else if diff < 86_400 {
        format!("{}h ago", diff / 3600)
    } else {
        format!("{}d ago", diff / 86_400)
    }
}

fn format_table_cell_display(col_idx: usize, rec: &TableRow) -> (String, egui::Color32, bool) {
    let raw = rec.cells[col_idx].as_str();
    let format_int = |s: &str| -> String {
        s.trim()
            .parse::<i64>()
            .map(format_with_commas)
            .unwrap_or_else(|_| s.to_string())
    };

    if rec.is_zombie {
        let disp = match col_idx {
            1 | 2 | 4 | 5 => format_int(raw),
            6 | 10 if !raw.is_empty() => format!("#{}", format_int(raw)),
            8 | 12 => format_short_date(raw),
            _ if raw.is_empty() => "—".to_string(),
            _ => raw.to_string(),
        };
        return (disp, theme::ZOMBIE_TEXT, false);
    }

    match col_idx {
        0 => (raw.to_string(), theme::TEXT_PRIMARY, false),
        1 => (format_with_commas(rec.entries), theme::TEXT_PRIMARY, false),
        2 => {
            let v = raw.trim().parse::<i64>().unwrap_or(0);
            if v > 0 {
                (
                    format!("+{}", format_with_commas(v)),
                    theme::AUTOPLAY_GREEN,
                    false,
                )
            } else {
                ("0".to_string(), theme::TEXT_MUTED, false)
            }
        }
        3 => {
            let col = if raw.starts_with("1.00") {
                theme::TEXT_SECONDARY
            } else {
                theme::TEXT_PRIMARY
            };
            (raw.to_string(), col, false)
        }
        4 => {
            let v = raw.trim().parse::<i64>().unwrap_or(0);
            if v > 0 {
                (format_with_commas(v), theme::TEXT_PRIMARY, false)
            } else {
                ("0".to_string(), theme::TEXT_MUTED, false)
            }
        }
        5 => {
            if rec.potential_breakdown.is_unsynced_played {
                ("Unsynced".to_string(), theme::ORANGE, true)
            } else {
                let pot = rec.potential_breakdown.final_potential;
                let (col, bold) = if pot >= 2_500 {
                    (theme::AUTOPLAY_GREEN, true)
                } else if pot >= 800 {
                    (theme::YELLOW, true)
                } else if pot >= 250 {
                    (theme::LOG_TEXT, true)
                } else if pot > 0 {
                    (theme::TEXT_PRIMARY, false)
                } else {
                    (theme::TEXT_MUTED, false)
                };
                (format_with_commas(pot), col, bold)
            }
        }
        6 => {
            if raw.is_empty() {
                ("—".to_string(), theme::TEXT_MUTED, false)
            } else {
                (format!("#{}", format_int(raw)), theme::TEXT_PRIMARY, false)
            }
        }
        8 | 12 => {
            if raw.is_empty() {
                ("—".to_string(), theme::TEXT_MUTED, false)
            } else {
                (
                    format_short_date(raw),
                    if col_idx == 8 {
                        theme::TEXT_SECONDARY
                    } else {
                        theme::TEXT_MUTED
                    },
                    false,
                )
            }
        }
        10 => {
            if raw.is_empty() {
                ("—".to_string(), theme::TEXT_MUTED, false)
            } else {
                (format!("#{}", format_int(raw)), theme::TEXT_SECONDARY, false)
            }
        }
        13 => {
            if raw.is_empty() {
                let tag = if rec.potential_breakdown.is_unsynced_played {
                    "—"
                } else {
                    "UNPL"
                };
                (tag.to_string(), theme::TEXT_MUTED, false)
            } else {
                (raw.to_string(), theme::TEXT_PRIMARY, false)
            }
        }
        14 => {
            if raw.is_empty() {
                ("—".to_string(), theme::TEXT_MUTED, false)
            } else {
                (raw.to_string(), theme::TEXT_SECONDARY, false)
            }
        }
        15 => match rec.rank_diff {
            Some(d) if d < 0 => (format_with_commas(d), theme::AUTOPLAY_GREEN, true),
            Some(d) if d > 0 => (format!("+{}", format_with_commas(d)), theme::PRIMARY_RED, false),
            Some(_) => ("0".to_string(), theme::TEXT_SECONDARY, false),
            None => ("—".to_string(), theme::TEXT_MUTED, false),
        },
        16 => {
            if raw.is_empty() {
                ("—".to_string(), theme::TEXT_MUTED, false)
            } else if raw.starts_with('+') {
                (raw.to_string(), theme::AUTOPLAY_GREEN, true)
            } else if raw.starts_with('-') {
                (raw.to_string(), theme::PRIMARY_RED, false)
            } else {
                (raw.to_string(), theme::TEXT_SECONDARY, false)
            }
        }
        _ => {
            if raw.is_empty() {
                ("—".to_string(), theme::TEXT_MUTED, false)
            } else {
                (raw.to_string(), theme::TEXT_PRIMARY, false)
            }
        }
    }
}

impl KovaaksApp {
    /// Global & Tracker-scoped keyboard shortcuts (guarded against active text inputs & modals).
    fn handle_keyboard_shortcuts(&mut self, ctx: &egui::Context) {
        if self.login_modal.open || self.settings_modal.open {
            return;
        }
        if self.help_modal_open {
            let toggle_close = ctx.input(|i| {
                i.key_pressed(egui::Key::Escape)
                    || i.events
                        .iter()
                        .any(|e| matches!(e, egui::Event::Text(t) if t == "?"))
                    || (i.modifiers.shift
                        && !i.modifiers.ctrl
                        && !i.modifiers.command
                        && !i.modifiers.alt
                        && i.key_pressed(egui::Key::Slash))
            });
            if toggle_close {
                self.help_modal_open = false;
                ctx.request_repaint();
            }
            return;
        }

        let search_id = egui::Id::new("tracker_search_input");
        let search_focused = ctx.memory(|m| m.has_focus(search_id));
        let wants_kbd = ctx.wants_keyboard_input();

        // Escape inside search input clears the query and unfocuses.
        if search_focused && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            if !self.filters.search.is_empty() {
                self.filters.search.clear();
                self.reapply_filter_and_sort();
            }
            ctx.memory_mut(|m| m.surrender_focus(search_id));
            return;
        }

        // Ctrl+F / Cmd+F -> jump to Tracker and focus search.
        let focus_search = ctx.input(|i| {
            (i.modifiers.command && i.key_pressed(egui::Key::F))
                || (!wants_kbd && !i.modifiers.any() && i.key_pressed(egui::Key::Slash))
        });
        if focus_search {
            self.active_tab = ActiveTab::Tracker;
            ctx.memory_mut(|m| m.request_focus(search_id));
            return;
        }

        // Ctrl+, / Cmd+, -> open Settings modal.
        if ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::Comma)) {
            self.open_settings_modal();
            return;
        }

        // F5 -> manual refresh; Shift+F5 -> full sweep.
        let (f5_pressed, f5_shift) = ctx.input(|i| (i.key_pressed(egui::Key::F5), i.modifiers.shift));
        if !self.fetch_in_progress && f5_pressed {
            if self.config.username.trim().is_empty() || self.password.is_empty() {
                self.open_login_modal();
            } else if f5_shift {
                self.start_fetch(FetchMode::ForceFull);
            } else {
                self.start_fetch(FetchMode::ManualRefresh);
            }
            return;
        }

        if wants_kbd || self.column_menu_pos.is_some() {
            return;
        }

        let open_help = ctx.input(|i| {
            i.events
                .iter()
                .any(|e| matches!(e, egui::Event::Text(t) if t == "?"))
                || (i.modifiers.shift
                    && !i.modifiers.ctrl
                    && !i.modifiers.command
                    && !i.modifiers.alt
                    && i.key_pressed(egui::Key::Slash))
        });
        if open_help {
            self.help_modal_open = true;
            ctx.request_repaint();
            return;
        }

        let (num1, num2, num3, num4, key_i, key_l, key_up, key_down, key_enter) = ctx.input(|i| {
            let plain = !i.modifiers.ctrl && !i.modifiers.command && !i.modifiers.alt;
            (
                plain && i.key_pressed(egui::Key::Num1),
                plain && i.key_pressed(egui::Key::Num2),
                plain && i.key_pressed(egui::Key::Num3),
                plain && i.key_pressed(egui::Key::Num4),
                plain && i.key_pressed(egui::Key::I),
                plain && i.key_pressed(egui::Key::L),
                plain && i.key_pressed(egui::Key::ArrowUp),
                plain && i.key_pressed(egui::Key::ArrowDown),
                plain && i.key_pressed(egui::Key::Enter),
            )
        });

        if num1 {
            self.active_tab = ActiveTab::Tracker;
        } else if num2 {
            self.active_tab = ActiveTab::Analytics;
        } else if num3 {
            self.active_tab = ActiveTab::AimerTwin;
        } else if num4 {
            self.active_tab = ActiveTab::Benchmarks;
            self.recompute_active_benchmark();
            if self.benchmark_rank_history_runs.is_empty() {
                self.request_active_benchmark_rank_history();
            }
        } else if key_l {
            self.log_open = !self.log_open;
            ctx.request_repaint();
        } else if self.active_tab == ActiveTab::Tracker {
            if key_i {
                self.inspector_open = !self.inspector_open;
            } else if (key_down || key_up) && !self.filtered_indices.is_empty() {
                let cur_pos = self.selected_scenario.as_deref().and_then(|sel| {
                    self.filtered_indices
                        .iter()
                        .position(|&idx| self.all_rows[idx].scenario_name == sel)
                });
                let next_pos = match cur_pos {
                    Some(p) if key_down => (p + 1).min(self.filtered_indices.len() - 1),
                    Some(p) => p.saturating_sub(1),
                    None => 0,
                };
                let row_idx = self.filtered_indices[next_pos];
                let name = self.all_rows[row_idx].scenario_name.clone();
                self.select_scenario(name);
                self.scroll_to_row_idx = Some(next_pos);
            } else if key_enter
                && let Some(name) = self.selected_scenario.clone()
            {
                self.play_scenario(&name);
            }
        }
    }

    /// Render one full application frame into `ctx`.
    ///
    /// Shared by both the live `eframe` window loop and headless `egui_kittest` / snapshot
    /// harnesses so visual inspection runs the exact same UI code path.
    pub fn render_ui(&mut self, ctx: &egui::Context) {
        self.drain_events();
        self.handle_keyboard_shortcuts(ctx);

        // Top header bar (no stray panel separator line above the rounded card)
        egui::TopBottomPanel::top("header_panel")
            .show_separator_line(false)
            .frame(Frame::new().fill(theme::BG_COLOR).inner_margin(Margin {
                left: 14,
                right: 14,
                top: 10,
                bottom: 6,
            }))
            .show(ctx, |ui| {
                self.render_header(ui);
            });

        // Bottom fixed status bar, collapsible log drawer, and active-only progress/notices
        self.render_footer_panels(ctx);

        // Right-hand Potential Inspector panel is scoped strictly to the Tracker tab.
        let show_inspector = self.active_tab == ActiveTab::Tracker && self.inspector_open;
        if show_inspector {
            self.render_potential_inspector(ctx);
        }

        let mut col_menu_just_opened = false;

        // Main surface card containing search/stats, filter bar, and virtualized table
        egui::CentralPanel::default()
            .frame(Frame::new().fill(theme::BG_COLOR).inner_margin(Margin {
                left: 14,
                right: if show_inspector { 8 } else { 14 },
                top: 0,
                bottom: 0,
            }))
            .show(ctx, |ui| {
                Frame::new()
                    .fill(theme::SURFACE_COLOR)
                    .stroke(Stroke::new(1.0_f32, theme::BORDER_COLOR))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(Margin {
                        left: 10,
                        right: 10,
                        top: 10,
                        bottom: 6,
                    })
                    .show(ui, |ui| {
                        // Fill full CentralPanel height and lock outer card width so narrow
                        // sub-view tables can never push the card border past the window edge.
                        let card_inner = ui.available_size();
                        ui.set_min_size(card_inner);
                        ui.set_max_width(card_inner.x);
                        self.render_global_autoplay_banner(ui);
                        match self.active_tab {
                            ActiveTab::Tracker => {
                                if let Some(pos) = self.render_top_and_filter_bars(ui) {
                                    self.column_menu_pos = Some(pos);
                                    col_menu_just_opened = true;
                                }
                                ui.add_space(5.0);
                                self.render_session_assistant_bar(ui);
                                ui.add_space(6.0);
                                if let Some(pos) = self.render_table(ui) {
                                    self.column_menu_pos = Some(pos);
                                    col_menu_just_opened = true;
                                }
                                if self.filtered_indices.is_empty() && self.startup_done {
                                    ui.add_space(24.0);
                                    ui.vertical_centered(|ui| {
                                        let hint = if self.scenarios.is_empty() {
                                            "No cached scenarios yet - click Refresh to download scenario data."
                                        } else {
                                            "No scenarios match the current filter."
                                        };
                                        ui.label(
                                            RichText::new(hint)
                                                .color(theme::TEXT_SECONDARY)
                                                .size(13.0),
                                        );
                                    });
                                }
                            }
                            ActiveTab::Analytics => {
                                ui.horizontal(|ui| {
                                    ui.label(theme::bold_text(
                                        "Climb Analytics & Calibration",
                                        14.0,
                                        theme::TEXT_PRIMARY,
                                    ));
                                });
                                ui.add_space(6.0);
                                let now_unix = self.effective_now_unix();
                                let actions = analytics::render_analytics_view_at(
                                    ui,
                                    &self.all_rows,
                                    &self.global_stats.fitted_curve,
                                    &self.analytics,
                                    self.selected_scenario.as_deref(),
                                    &mut self.opportunity_filter,
                                    &mut self.opportunity_logit_x,
                                    now_unix,
                                );
                                if let Some(name) = actions.select_scenario {
                                    self.select_scenario(name);
                                }
                                if let Some(name) = actions.play_scenario {
                                    self.select_scenario(name.clone());
                                    self.play_scenario(&name);
                                }
                                if let Some(name) = actions.inspect_in_tracker {
                                    self.jump_to_scenario_in_table(name, true);
                                }
                                if let Some(name) = actions.jump_to_table {
                                    self.jump_to_scenario_in_table(name, false);
                                }
                            }
                            ActiveTab::AimerTwin => {
                                self.ensure_friend_twin_report();
                                ui.horizontal(|ui| {
                                    ui.label(theme::bold_text(
                                        "Aiming DNA & Aimer Twin Finder",
                                        14.0,
                                        theme::TEXT_PRIMARY,
                                    ));
                                });
                                ui.add_space(6.0);
                                let friend_rep = self
                                    .friend_twin_report
                                    .as_ref()
                                    .expect("friend_twin_report populated by ensure_friend_twin_report");
                                let actions = twin::render_twin_view(
                                    ui,
                                    friend_rep,
                                    self.global_twin_report.as_ref(),
                                    &self.global_twin_status,
                                    &mut self.twin_ui_state,
                                );
                                if let Some((mode, strangers_only)) = actions.start_global_hunt {
                                    self.start_global_twin_hunt(mode, strangers_only);
                                }
                                if actions.cancel_global_hunt {
                                    self.cancel_global_twin_hunt();
                                }
                                if let Some(name) = actions.play_scenario {
                                    self.select_scenario(name.clone());
                                    self.play_scenario(&name);
                                }
                                if let Some(name) = actions.jump_to_scenario {
                                    self.jump_to_scenario_in_table(name, false);
                                }
                            }
                            ActiveTab::Benchmarks => {
                                if self.allow_auto_network
                                    && !self.evxl_catalog_auto_attempted
                                    && !self.evxl_catalog_loading
                                    && !self.benchmark_profiles.iter().any(|p| p.is_evxl_catalog)
                                {
                                    self.evxl_catalog_auto_attempted = true;
                                    self.evxl_catalog_loading = true;
                                    spawn_fetch_evxl_catalog(
                                        self.data_dir.clone(),
                                        Arc::clone(&self.shutdown),
                                        self.notifier.clone(),
                                    );
                                }
                                if self.allow_auto_network
                                    && !self.benchmark_catalog_auto_attempted
                                    && self.benchmark_catalog.is_none()
                                    && !self.benchmark_catalog_loading
                                {
                                    self.benchmark_catalog_auto_attempted = true;
                                    self.benchmark_catalog_loading = true;
                                    spawn_fetch_benchmark_catalog(
                                        self.data_dir.clone(),
                                        Arc::clone(&self.shutdown),
                                        self.notifier.clone(),
                                    );
                                }
                                let friends_list = self.available_benchmark_friends();
                                let prev_what_if = self.benchmarks_ui_state.what_if_overrides.clone();
                                let prev_friend = self.benchmarks_ui_state.compare_friend.clone();
                                let prev_hist_filter = (
                                    self.benchmarks_ui_state.history_min_cm.clone(),
                                    self.benchmarks_ui_state.history_max_cm.clone(),
                                    self.benchmarks_ui_state.history_start_date.clone(),
                                    self.benchmarks_ui_state.history_end_date.clone(),
                                );
                                let today = self.effective_date_naive();
                                let actions = benchmarks::render_benchmarks_view_at(
                                    ui,
                                    &self.benchmark_profiles,
                                    self.evaluated_benchmark.as_ref(),
                                    &self.benchmark_opportunities,
                                    &self.benchmark_rank_history,
                                    &friends_list,
                                    self.benchmark_catalog.as_deref(),
                                    self.benchmark_catalog_loading,
                                    self.evxl_catalog_loading,
                                    self.benchmark_sens_prefetch_in_progress,
                                    self.benchmark_sync_in_progress,
                                    self.benchmark_sync_error.as_deref(),
                                    self.potential_profile.benchmark_boost,
                                    self.config.steam_id.as_deref(),
                                    today,
                                    &mut self.benchmarks_ui_state,
                                );

                                let hist_filter_changed = (
                                    &self.benchmarks_ui_state.history_min_cm,
                                    &self.benchmarks_ui_state.history_max_cm,
                                    &self.benchmarks_ui_state.history_start_date,
                                    &self.benchmarks_ui_state.history_end_date,
                                ) != (
                                    &prev_hist_filter.0,
                                    &prev_hist_filter.1,
                                    &prev_hist_filter.2,
                                    &prev_hist_filter.3,
                                );

                                if actions.jump_easy_win {
                                    self.jump_to_next_easy_win();
                                } else if let Some((pidx, didx, target_tab)) =
                                    actions.select_benchmark_diff
                                {
                                    self.select_benchmark_diff(pidx, didx, target_tab);
                                } else if actions.selection_changed {
                                    self.persist_active_benchmark_selection();
                                    self.recompute_active_benchmark();
                                    self.request_active_benchmark_rank_history();
                                } else if self.benchmarks_ui_state.what_if_overrides != prev_what_if
                                    || self.benchmarks_ui_state.compare_friend != prev_friend
                                {
                                    self.recompute_active_benchmark();
                                } else if hist_filter_changed {
                                    self.recompute_benchmark_rank_history();
                                }

                                if actions.open_settings_data {
                                    self.open_settings_modal();
                                    self.settings_modal.active_tab = SettingsTab::AccountData;
                                }

                                if !actions.sync_benchmark_ids.is_empty()
                                    && !self.benchmark_sync_in_progress
                                {
                                    let count = actions.sync_benchmark_ids.len();
                                    self.sync_specific_benchmark_ids(actions.sync_benchmark_ids);
                                    self.set_status_info(format!(
                                        "Syncing {count} benchmark{} from KovaaK's API...",
                                        if count == 1 { "" } else { "s" }
                                    ));
                                }
                                if actions.sync_active_difficulty {
                                    self.sync_benchmark_difficulties(false);
                                }
                                if actions.sync_all_difficulties {
                                    self.sync_benchmark_difficulties(true);
                                }
                                if let Some(name) = actions.play_scenario {
                                    self.play_scenario(&name);
                                }
                                if let Some(sc) = actions.launch_playlist {
                                    self.launch_playlist_sharecode(&sc);
                                }
                                if let Some(name) = actions.inspect_scenario {
                                    self.jump_to_scenario_in_table(name, true);
                                }
                                if actions.copy_scores
                                    && let Some(ref ev) = self.evaluated_benchmark
                                {
                                    let text = format_scores_for_clipboard(ev);
                                    ctx.copy_text(text);
                                    self.status_text = format!(
                                        "Copied {} scores for {} {}",
                                        ev.scenarios.len(),
                                        ev.benchmark_name,
                                        ev.difficulty_name
                                    );
                                }
                                if actions.open_evxl_url
                                    && let Some((prof, didx, _)) =
                                        self.active_benchmark_profile_and_diff()
                                {
                                    let dname = prof
                                        .difficulties
                                        .get(didx)
                                        .map(|d| d.difficulty_name.as_str())
                                        .unwrap_or("");
                                    let url = evxl_benchmark_url(
                                        self.config.steam_id.as_deref(),
                                        &prof.benchmark_name,
                                        dname,
                                    );
                                    let _ = open::that(&url);
                                }
                                if let Some(url) = actions.open_spreadsheet_url {
                                    let _ = open::that(&url);
                                }
                                if let Some(raw_json) = actions.import_evxl_json {
                                    match parse_profile_benchmarks_json(&raw_json) {
                                        Ok(parsed) => {
                                            let mut last_name = None;
                                            let mut save_err = None;
                                            for p in &parsed {
                                                last_name = Some(p.benchmark_name.clone());
                                                if let Err(err) =
                                                    save_user_benchmark_profile(&self.data_dir, p)
                                                {
                                                    save_err = Some(err.to_string());
                                                    break;
                                                }
                                            }
                                            if let Some(err) = save_err {
                                                self.benchmarks_ui_state.import_error =
                                                    Some(format!("Could not save JSON: {err}"));
                                            } else {
                                                self.benchmark_profiles =
                                                    load_all_benchmark_profiles(&self.data_dir);
                                                self.recompute_benchmark_opportunities();
                                                self.benchmarks_ui_state.import_error = None;
                                                self.benchmarks_ui_state.import_json_buf.clear();
                                                self.benchmarks_ui_state.import_open = false;
                                                if let Some(name) = last_name {
                                                    self.jump_to_benchmark(&name, "");
                                                    self.sync_benchmark_difficulties(false);
                                                    self.set_status_info(format!(
                                                        "Imported benchmark '{name}' and syncing thresholds..."
                                                    ));
                                                }
                                            }
                                        }
                                        Err(err) => {
                                            self.benchmarks_ui_state.import_error = Some(err);
                                        }
                                    }
                                }
                                if actions.fetch_catalog && !self.benchmark_catalog_loading {
                                    self.benchmark_catalog_auto_attempted = true;
                                    self.benchmark_catalog_loading = true;
                                    spawn_fetch_benchmark_catalog(
                                        self.data_dir.clone(),
                                        Arc::clone(&self.shutdown),
                                        self.notifier.clone(),
                                    );
                                }
                                if actions.fetch_evxl_catalog && !self.evxl_catalog_loading {
                                    self.evxl_catalog_auto_attempted = true;
                                    self.evxl_catalog_loading = true;
                                    self.set_status_info(
                                        "Loading KovaaK's benchmarks live from evxl.app...",
                                    );
                                    spawn_fetch_evxl_catalog(
                                        self.data_dir.clone(),
                                        Arc::clone(&self.shutdown),
                                        self.notifier.clone(),
                                    );
                                }
                                if actions.prefetch_top_meta
                                    && !self.benchmark_sens_prefetch_in_progress
                                    && let Some(ref ev) = self.evaluated_benchmark
                                {
                                    let lids: Vec<String> = ev
                                        .scenarios
                                        .iter()
                                        .map(|s| s.leaderboard_id.clone())
                                        .filter(|l| !l.trim().is_empty())
                                        .collect();
                                    if !lids.is_empty() {
                                        self.benchmark_sens_prefetch_in_progress = true;
                                        self.set_status_info(format!(
                                            "Prefetching Top-100 sensitivity for {} benchmark scenarios...",
                                            lids.len()
                                        ));
                                        spawn_prefetch_benchmark_top_meta(
                                            self.db.clone(),
                                            lids,
                                            Arc::clone(&self.shutdown),
                                            self.notifier.clone(),
                                        );
                                    }
                                }
                                if let Some(new_boost) = actions.set_benchmark_boost {
                                    self.potential_profile.benchmark_boost =
                                        new_boost.clamp(0.0, 1.5);
                                    let _ = save_potential_profile(
                                        &self.profile_path,
                                        &self.potential_profile,
                                    );
                                    self.active_profile_hash =
                                        self.potential_profile.content_hash(
                                            self.potential_formula
                                                .as_deref()
                                                .map(CompiledFormula::source),
                                            (!self.potential_rules.is_empty())
                                                .then_some(&self.potential_rules),
                                        );
                                    self.rebuild_rows();
                                    self.status_text = format!(
                                        "Main Tracker Benchmark Boost set to {:.0}%",
                                        self.potential_profile.benchmark_boost * 100.0
                                    );
                                }
                                if let Some(pack) = actions.add_grouped_profile {
                                    let name = pack.benchmark_name.clone();
                                    match save_user_benchmark_profile(&self.data_dir, &pack) {
                                        Ok(_) => {
                                            self.benchmark_profiles =
                                                load_all_benchmark_profiles(&self.data_dir);
                                            self.recompute_benchmark_opportunities();
                                            self.benchmarks_ui_state.import_open = false;
                                            self.jump_to_benchmark(&name, "");
                                            self.sync_benchmark_difficulties(false);
                                            self.set_status_info(format!(
                                                "Added grouped pack '{name}' and syncing..."
                                            ));
                                        }
                                        Err(err) => {
                                            self.benchmarks_ui_state.import_error =
                                                Some(format!("Save failed: {err}"));
                                        }
                                    }
                                }
                                if let Some(cat_item) = actions.add_catalog_benchmark {
                                    let prof = cat_item.to_profile_benchmark();
                                    let name = prof.benchmark_name.clone();
                                    match save_user_benchmark_profile(&self.data_dir, &prof) {
                                        Ok(_) => {
                                            self.benchmark_profiles =
                                                load_all_benchmark_profiles(&self.data_dir);
                                            self.recompute_benchmark_opportunities();
                                            self.benchmarks_ui_state.import_open = false;
                                            self.jump_to_benchmark(&name, "");
                                            self.sync_benchmark_difficulties(false);
                                            self.set_status_info(format!(
                                                "Added '{name}' from KovaaK's catalog and syncing..."
                                            ));
                                        }
                                        Err(err) => {
                                            self.benchmarks_ui_state.import_error =
                                                Some(format!("Save failed: {err}"));
                                        }
                                    }
                                }
                                if let Some(del_name) = actions.delete_custom_benchmark {
                                    if delete_user_benchmark_profile(&self.data_dir, &del_name) {
                                        self.benchmark_profiles =
                                            load_all_benchmark_profiles(&self.data_dir);
                                        self.benchmarks_ui_state.selected_benchmark_idx = 0;
                                        self.benchmarks_ui_state.selected_difficulty_idx = 0;
                                        self.recompute_active_benchmark();
                                        self.recompute_benchmark_opportunities();
                                        self.set_status_info(format!(
                                            "Removed custom benchmark '{del_name}'"
                                        ));
                                    }
                                }
                            }
                        }
                    });
            });

        self.render_column_menu(ctx, col_menu_just_opened);
        self.render_login_modal(ctx);
        self.render_settings_modal(ctx);
        self.render_help_modal(ctx);

        if let Some(delay) = self.next_timer_repaint_delay() {
            ctx.request_repaint_after(delay);
        }
    }

    /// Cleanly stop background flags and wait for the telemetry worker thread to exit.
    pub fn shutdown_background(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        self.fetch_cancel.store(true, Ordering::Relaxed);
        self.twin_cancel.store(true, Ordering::Relaxed);
        self.watcher_stop.store(true, Ordering::Relaxed);
        self.telemetry.shutdown_and_wait();
    }

    pub fn active_tab(&self) -> ActiveTab {
        self.active_tab
    }

    pub fn filtered_row_count(&self) -> usize {
        self.filtered_indices.len()
    }

    pub fn selected_scenario_name(&self) -> Option<&str> {
        self.selected_scenario.as_deref()
    }

    pub fn is_inspector_open(&self) -> bool {
        self.inspector_open
    }

    pub fn is_settings_modal_open(&self) -> bool {
        self.settings_modal.open
    }

    pub fn is_login_modal_open(&self) -> bool {
        self.login_modal.open
    }

    pub fn is_help_modal_open(&self) -> bool {
        self.help_modal_open
    }

    pub fn is_log_open(&self) -> bool {
        self.log_open
    }

    pub fn is_column_menu_open(&self) -> bool {
        self.column_menu_pos.is_some()
    }

    pub fn selected_twin_friend(&self) -> Option<&str> {
        self.twin_ui_state.selected_friend.as_deref()
    }

    pub fn selected_twin_global(&self) -> Option<&str> {
        self.twin_ui_state.selected_global.as_deref()
    }

    pub fn twin_source(&self) -> twin::TwinSourceTab {
        self.twin_ui_state.source
    }

    pub fn twin_archetype(&self) -> twin::FriendArchetype {
        self.twin_ui_state.friend_archetype
    }

    pub fn twin_show_modifiers(&self) -> bool {
        self.twin_ui_state.show_modifiers
    }

    pub fn twin_strangers_only(&self) -> bool {
        self.twin_ui_state.strangers_only
    }

    pub fn search_query(&self) -> &str {
        &self.filters.search
    }

    pub fn sort_state(&self) -> (usize, bool) {
        (self.sort_col, self.sort_asc)
    }

    pub fn is_autoplay_active(&self) -> bool {
        self.autoplay_active
    }

    pub fn autoplay_scope(&self) -> AutoplayScope {
        self.autoplay_scope
    }
}

impl eframe::App for KovaaksApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.render_ui(ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.shutdown.store(true, Ordering::Relaxed);
        self.fetch_cancel.store(true, Ordering::Relaxed);
        self.twin_cancel.store(true, Ordering::Relaxed);
        self.watcher_stop.store(true, Ordering::Relaxed);
        self.telemetry.shutdown();
        if self.pending_width_save_at.is_some() {
            self.pending_width_save_at = None;
            self.persist_config();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::UserScore;
    use tempfile::TempDir;

    fn make_headless_app(dir: &TempDir) -> KovaaksApp {
        let data_dir = dir.path();
        let db = CacheDb::open_at(data_dir.join("cache.sqlite")).unwrap();
        let (notifier, rx) = UiNotifier::coalescing(Arc::new(|| {}));
        let config = AppConfig {
            always_show_total_points: true,
            ..Default::default()
        };
        let shared_auth = Arc::new(Mutex::new(SharedAuth::default()));

        let telemetry = TelemetryWorker::spawn(db.clone(), data_dir.to_path_buf());
        let profile = PotentialProfile::default();
        let active_profile_hash = profile.content_hash(None, None);

        KovaaksApp {
            db,
            data_dir: data_dir.to_path_buf(),
            config,
            config_path: data_dir.join("config.json"),
            profile_path: data_dir.join(POTENTIAL_PROFILE_FILENAME),
            formula_path: data_dir.join(POTENTIAL_FORMULA_FILENAME),
            potential_profile: profile,
            potential_formula: None,
            formula_error: None,
            potential_rules: PotentialRules::default(),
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
            fetch_in_progress: true,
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
            last_run_feedback: None,
            last_run_feedback_scenario: None,
            last_run_feedback_at: None,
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

    fn make_scenario(lid: &str, name: &str, entries: i64) -> ScenarioRecord {
        ScenarioRecord {
            lid: lid.to_string(),
            name: name.to_string(),
            entries,
            aim_type: Some("Clicking".to_string()),
            popularity_trend: 0.0,
            new_entries_24h: 0,
            plays: 0,
            top_meta: None,
        }
    }

    fn make_score(rank: i64, score: &str) -> ScoreRecord {
        ScoreRecord {
            user: Some(UserScore {
                rank,
                score: score.to_string(),
                date: "2026-12-07".to_string(),
            }),
            friends: Vec::new(),
        }
    }

    #[test]
    fn drain_worker_events_coalesces_many_batches_into_single_rebuild() {
        let dir = TempDir::new().unwrap();
        let mut app = make_headless_app(&dir);
        app.scenarios = vec![
            make_scenario("1", "1wall6targets TE", 10_000),
            make_scenario("2", "Pasu Track Invincible", 5_000),
            make_scenario("3", "Deleted Zombie", 1_000),
        ];
        app.user_played_lids.insert("1".to_string());

        // Even if an uncoalesced vector of 500 ScoresBatchUpdated + profile + zombie + next-rank
        // events is delivered in one frame, `rebuild_rows()` must run at most once.
        let mut events = Vec::with_capacity(505);
        for i in 1..=500 {
            events.push(WorkerEvent::ScoresBatchUpdated {
                updates: vec![("1".to_string(), Some(make_score(1000 - i, &format!("{i}"))))],
                global_points: 9_000 + i,
            });
        }
        events.push(WorkerEvent::PotentialProfileReloaded {
            profile: PotentialProfile {
                name: "Coalesced Test".to_string(),
                ..Default::default()
            },
            message: "Reloaded profile".to_string(),
        });
        events.push(WorkerEvent::ZombieDetected {
            scenario_name: "Deleted Zombie".to_string(),
            norm_name: "deletedzombie".to_string(),
        });
        events.push(WorkerEvent::NextRankUpdated {
            generation: 0,
            username: String::new(),
            display: "+500".to_string(),
            target_points: Some(10_000.0),
        });

        let rebuilds = app.drain_worker_events(events);
        assert_eq!(rebuilds, 1);
        assert!(!app.user_played_lids.contains("1"));
        assert_eq!(app.global_points_sum, 9_500);
        assert_eq!(app.global_stats.points, 9_500);
        assert_eq!(
            app.scores.get("1").and_then(|s| s.user.as_ref()).map(|u| u.rank),
            Some(500)
        );
        assert!(app.zombies.contains("deletedzombie"));
        assert_eq!(app.potential_profile.name, "Coalesced Test");
        assert_eq!(app.next_rank_breakdown.live_gap, "+500");
    }

    #[test]
    fn drain_events_end_to_end_via_coalescing_notifier() {
        let dir = TempDir::new().unwrap();
        let mut app = make_headless_app(&dir);
        app.scenarios = vec![
            make_scenario("10", "VT Air Angelic", 20_000),
            make_scenario("20", "beanTS", 8_000),
        ];

        for i in 0..300 {
            app.notifier.send(WorkerEvent::ScoresBatchUpdated {
                updates: vec![
                    ("10".to_string(), Some(make_score(500 - i, &format!("{i}")))),
                    ("20".to_string(), Some(make_score(400 - i, &format!("{i}")))),
                ],
                global_points: 27_000 + i * 2,
            });
            app.notifier.send(WorkerEvent::StatusText(format!("Batch {i}")));
            app.notifier.progress(i as f32 / 300.0, 1.0, false);
        }

        assert_eq!(app.rx.pending_len(), 3);
        app.drain_events();
        assert_eq!(app.rx.pending_len(), 0);
        assert_eq!(app.status_text, "Batch 299");
        assert_eq!(app.global_stats.points, 27_000 + 299 * 2);
        assert_eq!(app.all_rows.len(), 2);
        assert_eq!(
            app.scores.get("10").and_then(|s| s.user.as_ref()).map(|u| u.rank),
            Some(201)
        );
    }

    #[test]
    fn next_timer_repaint_delay_tracks_idle_auto_refresh_and_width_save() {
        let dir = TempDir::new().unwrap();
        let mut app = make_headless_app(&dir);
        app.fetch_in_progress = false;
        app.config.auto_refresh = false;
        assert!(app.next_timer_repaint_delay().is_none());

        app.config.auto_refresh = true;
        app.config.username = "naxeron".to_string();
        app.password = "secret".to_string();
        app.config.refresh_interval = 2;
        app.last_auto_refresh = Instant::now();
        let auto_delay = app.next_timer_repaint_delay().unwrap();
        assert!(auto_delay > Duration::from_secs(3600));

        // Shorter pending width save wins as the next wakeup deadline.
        app.pending_width_save_at = Some(Instant::now() + Duration::from_millis(250));
        let width_delay = app.next_timer_repaint_delay().unwrap();
        assert!(width_delay <= Duration::from_millis(300));
    }

    #[test]
    fn session_assistant_bar_and_inspector_render_headlessly_wide_and_narrow() {
        let dir = TempDir::new().unwrap();
        let mut app = make_headless_app(&dir);
        app.scenarios = vec![
            make_scenario("1", "VT voxTS Novice S5", 8_300),
            make_scenario("2", "beanTS", 100_000),
        ];
        app.scores.insert("2".to_string(), make_score(9_500, "133.95"));
        app.rebuild_rows();
        app.selected_scenario = Some("beanTS".to_string());
        app.inspector_open = true;
        app.autoplay_active = true;
        app.autoplay_current_scenario = Some("beanTS".to_string());
        app.autoplay_dry_runs_on_current = 2;

        // Switching presets persists to the isolated TempDir profile while preserving empirical
        // calibration, and background auto-tune merges cleanly without clobbering active strategy.
        app.apply_climb_preset(ClimbPreset::MaxVelocity);
        assert_eq!(app.potential_profile.name, "Max Velocity");
        assert!(app.profile_path.exists());

        // Simulate a background auto-tune finishing after the user switched to PB Push.
        app.apply_climb_preset(ClimbPreset::PbPush);
        let mut tuned = ClimbPreset::MaxVelocity.to_profile();
        tuned.capture_logit_center = 2.05;
        tuned.capture_scale = 0.30;
        tuned.duration_overhead_secs = 30.5;
        tuned.calibration = Some(crate::potential::CalibrationMeta {
            tuned_at_unix: 1_760_000_000,
            loo_scenarios: 7_329,
            replay_runs: 120,
            replay_played_scenarios: 22,
            loo_logit_rmse: Some(0.946),
            cv_replay_rmse: Some(945.0),
            cv_spearman_rho: Some(0.73),
        });
        app.auto_tune_in_flight = true;
        app.drain_worker_events(vec![WorkerEvent::PotentialAutoTuned {
            profile: tuned,
            summary: "Auto-tuned · 7,329 LOO · 120 runs".to_string(),
            is_manual: false,
            params_changed: true,
            metadata_changed: true,
            changed_fields: vec!["capture_logit_center=2.05".to_string()],
        }]);
        assert!(!app.auto_tune_in_flight);
        assert_eq!(app.potential_profile.matching_preset(), Some(ClimbPreset::PbPush));
        assert!((app.potential_profile.played_capture_weight - 0.35).abs() < 1e-9);
        assert!((app.potential_profile.capture_logit_center - 2.05).abs() < 1e-9);
        assert!((app.potential_profile.duration_overhead_secs - 30.5).abs() < 1e-9);

        // Switching to Balanced keeps the empirically calibrated parameters intact.
        app.apply_climb_preset(ClimbPreset::Balanced);
        assert_eq!(app.potential_profile.matching_preset(), Some(ClimbPreset::Balanced));
        assert!((app.potential_profile.capture_logit_center - 2.05).abs() < 1e-9);
        assert!((app.potential_profile.duration_overhead_secs - 30.5).abs() < 1e-9);
        app.inspector_model_details_open = true;

        let ctx = egui::Context::default();
        theme::apply_theme(&ctx);
        for (w, h) in [(1400.0_f32, 900.0_f32), (800.0_f32, 600.0_f32)] {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::Vec2::new(w, h),
                )),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::TopBottomPanel::top("test_hdr").show(ctx, |ui| {
                    app.render_header(ui);
                });
                app.render_potential_inspector(ctx);
                egui::CentralPanel::default().show(ctx, |ui| {
                    app.render_top_and_filter_bars(ui);
                    app.render_session_assistant_bar(ui);
                });
            });
        }
        app.telemetry.shutdown_and_wait();
    }

    #[test]
    fn external_reload_shows_revert_banner_and_restores_previous_profile_and_formula() {
        let dir = TempDir::new().unwrap();
        let mut app = make_headless_app(&dir);
        app.scenarios = vec![
            make_scenario("1", "VT voxTS Novice S5", 8_300),
            make_scenario("2", "beanTS", 100_000),
        ];
        app.scores.insert("2".to_string(), make_score(9_500, "133.95"));
        app.rebuild_rows();
        let orig_profile = app.potential_profile.clone();
        let orig_hash = app.active_profile_hash.clone();

        // Simulate an agent hot-reloading a modified profile with a note.
        let mut agent_prof = PotentialProfile {
            name: "Agent Exp 1".to_string(),
            note: Some("Boost PB age weight".to_string()),
            pb_age_weight: 0.45,
            ..PotentialProfile::default()
        };
        agent_prof = agent_prof.sanitized();
        app.notifier.send(WorkerEvent::PotentialProfileReloaded {
            profile: agent_prof.clone(),
            message: "Reloaded Agent Exp 1 — Boost PB age weight".to_string(),
        });
        let events = app.rx.drain();
        let rebuilds = app.drain_worker_events(events);
        assert_eq!(rebuilds, 1);
        assert_eq!(app.potential_profile.name, "Agent Exp 1");
        assert!(app.external_reload_banner.is_some());
        assert_ne!(app.active_profile_hash, orig_hash);

        // Render headlessly with an extra-long Live Reload banner active and verify it never
        // overflows the CentralPanel width (keeping Dismiss/Revert & table columns on-screen).
        app.external_reload_banner = Some(
            "Reloaded Max Velocity — Auto-tuned: token_ridge_lambda=8, friend_prior_precision=0.06, friend_slope_shrinkage=0.9, friend_corr_damping=0, friend_var_floor=0.02, unplayed_capture_rate=0.793, capture_logit_center=2.05, capture_scale=0.36, duration_overhead_secs=30.5".to_string(),
        );
        let ctx = egui::Context::default();
        theme::apply_theme(&ctx);
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(900.0, 600.0),
            )),
            ..Default::default()
        };
        let mut rendered_width = 0.0_f32;
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                app.render_session_assistant_bar(ui);
                rendered_width = ui.min_rect().width();
            });
        });
        assert!(
            rendered_width <= 900.0,
            "Long Live Reload banner must truncate instead of expanding CentralPanel width (got {rendered_width}px)"
        );

        // Clicking Revert restores previous profile, clears banner, and persists to TempDir.
        app.revert_last_external_reload();
        assert_eq!(app.potential_profile, orig_profile);
        assert!(app.external_reload_banner.is_none());
        assert_eq!(app.active_profile_hash, orig_hash);
        let disk_prof = load_potential_profile(&app.profile_path).unwrap();
        assert_eq!(disk_prof, orig_profile);

        // File-watcher echo of our own saved profile must not re-open the Live Reload banner.
        let echo_rebuilds = app.drain_worker_events(vec![WorkerEvent::PotentialProfileReloaded {
            profile: orig_profile.clone(),
            message: "Reloaded potential_profile.json".to_string(),
        }]);
        assert_eq!(echo_rebuilds, 0);
        assert!(app.external_reload_banner.is_none());

        // Clean shutdown flushes live_state.json + experiments.jsonl into TempDir.
        app.telemetry.shutdown_and_wait();
        assert!(dir.path().join(crate::worker::LIVE_STATE_FILENAME).exists());
        let ledger = std::fs::read_to_string(
            dir.path().join(crate::worker::EXPERIMENTS_LEDGER_FILENAME),
        )
        .expect("experiments.jsonl should be flushed before shutdown_and_wait returns");
        assert!(ledger.contains("\"profile_reload\""));
        assert!(ledger.contains("\"revert\""));
    }

    #[test]
    fn analytics_and_next_rank_events_refresh_active_grind_time_and_render_headlessly() {
        let dir = TempDir::new().unwrap();
        let mut app = make_headless_app(&dir);
        app.scenarios = vec![
            make_scenario("1", "VT voxTS Novice S5", 8_300),
            make_scenario("2", "beanTS", 100_000),
        ];
        app.scores.insert("2".to_string(), make_score(9_500, "133.95"));
        app.global_points_sum = 90_501;
        app.rebuild_rows();

        let now = KovaaksApp::current_unix_secs();
        let mut events = Vec::new();
        for i in 0..4 {
            events.push(crate::db::ScoreEventRecord {
                recorded_at: now - i * 80,
                lid: format!("ev_{i}"),
                scenario_name: format!("Map {i}"),
                trigger: "local_run".to_string(),
                entries_after: 5_000,
                rank_before: None,
                rank_after: 500,
                score_after: "100".to_string(),
                climb_points_delta: 2_000,
                net_points_delta: 2_000,
                potential_before: Some(2_000),
                run_duration_secs: Some(60.0),
                overhead_secs: Some(12.0),
                ..Default::default()
            });
        }

        let rebuilds = app.drain_worker_events(vec![
            WorkerEvent::NextRankUpdated {
                generation: 0,
                username: String::new(),
                display: "+5,000".to_string(),
                target_points: Some(95_501.0),
            },
            WorkerEvent::AnalyticsUpdated(AnalyticsSnapshot {
                local_run_events: events,
                session_runs_24h: 4,
                session_duration_secs_24h: 240.0,
            }),
        ]);
        assert_eq!(rebuilds, 0);
        assert_eq!(app.next_rank_breakdown.live_gap, "+5,000");
        assert!(app.next_rank_breakdown.grind_time_short.is_some());
        assert!(app.next_rank_breakdown.grind_time_detail.contains("run"));
        assert!(
            app.next_rank_breakdown
                .pace_eta
                .as_deref()
                .is_some_and(|p| p.contains("(session:"))
        );

        let ctx = egui::Context::default();
        theme::apply_theme(&ctx);
        for (w, h) in [(1400.0_f32, 900.0_f32), (800.0_f32, 600.0_f32)] {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::Vec2::new(w, h),
                )),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    app.render_top_and_filter_bars(ui);
                });
            });
        }
        app.telemetry.shutdown_and_wait();
    }

    #[test]
    fn aimer_twin_tab_handles_events_and_renders_headlessly_in_friends_and_global_modes() {
        use crate::db::FriendScore;
        use crate::twin::{GlobalTwinRow, HeadToHeadRow, SubtagComparison, logit_to_rank};

        let dir = TempDir::new().unwrap();
        let mut app = make_headless_app(&dir);

        // Populate 36 scenarios across 3 aim categories with 2 distinct friends.
        let templates = [
            ("VT 1w6ts Static", "Clicking", -0.8_f64),
            ("Ground Plaza Reactive", "Tracking", 0.8_f64),
            ("voxTS Switch", "Target Switching", 0.2_f64),
        ];
        let mut idx = 1usize;
        for &(prefix, aim, bias) in &templates {
            for k in 0..12 {
                let lid = format!("t_{idx}");
                idx += 1;
                let entries = 8_000 + (k as i64) * 2_000;
                let base = -2.2 + 1.2 * (entries as f64).log10();
                let jitter = (k as f64 - 5.5) * 0.03;
                app.scenarios.push(ScenarioRecord {
                    lid: lid.clone(),
                    name: format!("{prefix} #{k}"),
                    entries,
                    aim_type: Some(aim.to_string()),
                    plays: entries * 8,
                    ..Default::default()
                });
                app.scores.insert(
                    lid,
                    ScoreRecord {
                        user: Some(UserScore {
                            rank: logit_to_rank(base + bias + jitter, entries),
                            score: "100".to_string(),
                            date: "2026-12-08".to_string(),
                        }),
                        friends: vec![
                            FriendScore {
                                friend: "MirrorBuddy".to_string(),
                                rank: logit_to_rank(base + bias + jitter * 0.9, entries),
                                score: "100".to_string(),
                                date: "2026-12-08".to_string(),
                            },
                            FriendScore {
                                friend: "PolarNemesis".to_string(),
                                rank: logit_to_rank(base - bias - jitter * 0.5, entries),
                                score: "100".to_string(),
                                date: "2026-12-08".to_string(),
                            },
                        ],
                    },
                );
            }
        }
        app.rebuild_rows();
        app.ensure_friend_twin_report();

        let rep = app.friend_twin_report.as_ref().unwrap();
        assert_eq!(rep.qualified_friends, 2);
        assert_eq!(rep.exact_twins[0].friend, "MirrorBuddy");
        assert_eq!(rep.nemeses.len(), 1);
        assert_eq!(rep.nemeses[0].friend, "PolarNemesis");

        // Verify generation-gated GlobalTwinProgress and GlobalTwinFinished events.
        app.twin_hunt_generation = 7;
        app.global_twin_status.running = true;
        app.drain_worker_events(vec![
            // Stale generation (6) must be ignored!
            WorkerEvent::GlobalTwinProgress {
                generation: 6,
                stage: "stale".to_string(),
                current: 99,
                total: 100,
            },
            WorkerEvent::GlobalTwinProgress {
                generation: 7,
                stage: "Stage 1/3".to_string(),
                current: 10,
                total: 52,
            },
        ]);
        assert_eq!(app.global_twin_status.stage, "Stage 1/3");
        assert_eq!(app.global_twin_status.current, 10);

        let mock_global = GlobalTwinReport {
            mode: GlobalHuntMode::Exact,
            anchors_scanned: 26,
            unique_players_seen: 4_362,
            candidates_screened: 16,
            live_verified_count: 1,
            results: vec![GlobalTwinRow {
                webapp_username: "aimslvt".to_string(),
                display_name: "aimslvt".to_string(),
                is_friend: false,
                stage1_hits: 4,
                stage1_subtags: 4,
                total_played_reported: 1_830,
                tp_shared: 298,
                tp_dna_cos: Some(0.45),
                live_shared: 24,
                live_subtags_covered: 10,
                live_mean_diff: Some(-0.07),
                live_rmse: Some(0.84),
                live_resid_corr: Some(0.52),
                live_dna_cos: Some(0.31),
                live_exact_score: 29.0,
                live_dna_score: 32.4,
                subtag_comparison: vec![SubtagComparison {
                    tag: "reactive",
                    label: "Reactive / Air",
                    shared_count: 3,
                    user_resid: 0.4,
                    other_resid: 0.35,
                }],
                sample_live_pairs: vec![HeadToHeadRow {
                    lid: "t_1".to_string(),
                    scenario_name: "VT 1w6ts Static #0".to_string(),
                    entries: 8_000,
                    user_rank: 1_000,
                    other_rank: 999,
                    user_score: "100".to_string(),
                    other_score: "100".to_string(),
                    logit_gap: -0.01,
                }],
            }],
        };

        app.drain_worker_events(vec![WorkerEvent::GlobalTwinFinished {
            generation: 7,
            cancelled: false,
            report: Some(mock_global),
            error: None,
        }]);
        assert!(!app.global_twin_status.running);
        assert_eq!(app.twin_ui_state.selected_global.as_deref(), Some("aimslvt"));
        assert!(app.global_twin_report.is_some());

        // Render both Friends (Exact / AimDna / Nemesis) and Global sub-views headlessly across wide & narrow sizes.
        let ctx = egui::Context::default();
        theme::apply_theme(&ctx);
        app.active_tab = ActiveTab::AimerTwin;
        let configs = [
            (twin::TwinSourceTab::Friends, twin::FriendArchetype::Exact, 1400.0_f32, 900.0_f32),
            (twin::TwinSourceTab::Friends, twin::FriendArchetype::Nemesis, 760.0_f32, 640.0_f32),
            (twin::TwinSourceTab::Global, twin::FriendArchetype::Exact, 1400.0_f32, 900.0_f32),
            (twin::TwinSourceTab::Global, twin::FriendArchetype::Exact, 760.0_f32, 640.0_f32),
        ];
        for (src, arch, w, h) in configs {
            app.twin_ui_state.source = src;
            app.twin_ui_state.friend_archetype = arch;
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::Vec2::new(w, h),
                )),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let friend_rep = app.friend_twin_report.as_ref().unwrap();
                    let _ = twin::render_twin_view(
                        ui,
                        friend_rep,
                        app.global_twin_report.as_ref(),
                        &app.global_twin_status,
                        &mut app.twin_ui_state,
                    );
                });
            });
        }

        // Verify clean cancellation hook sets twin_cancel.
        app.cancel_global_twin_hunt();
        assert!(app.twin_cancel.load(Ordering::Relaxed));
        app.telemetry.shutdown_and_wait();
    }

    #[test]
    fn format_short_date_and_column_display_labels_stay_concise() {
        assert_eq!(format_short_date("2026-12-07T18:30:00Z"), "Dec 7, 2026");
        assert_eq!(format_short_date("2025-01-15 09:00:00"), "Jan 15, 2025");
        assert_eq!(format_short_date("2026-07-04"), "Jul 4, 2026");
        assert_eq!(format_short_date(""), "—");
        assert_eq!(format_short_date("custom-text"), "custom-text");

        assert_eq!(display_column_label("Potential"), "Climb Score");
        assert_eq!(display_column_label("Trend Mult"), "Pop Trend");
        assert_eq!(display_column_label("My Rank"), "My Rank");

        assert_eq!(format_relative_age(1_000, 1_020), "just now");
        assert_eq!(format_relative_age(1_000, 1_180), "3m ago");
        assert_eq!(format_relative_age(1_000, 8_200), "2h ago");
        assert_eq!(format_relative_age(1_000, 1_000 + 200_000), "2d ago");
    }

    #[test]
    fn settings_modal_validates_mouse_dpi_and_guards_forget_password() {
        let dir = TempDir::new().unwrap();
        let mut app = make_headless_app(&dir);
        app.password = "secret-pass".to_string();
        app.open_settings_modal();
        assert!(app.settings_modal.open);
        assert_eq!(app.settings_modal.active_tab, SettingsTab::AccountData);
        assert!(!app.settings_modal.confirm_forget);

        // Invalid Mouse DPI while on AccountData tab rejects Save & switches to BenchmarksDisplay.
        app.settings_modal.mouse_dpi = "999999".to_string();
        assert!(app.validate_settings_inputs().is_none());
        assert_eq!(app.settings_modal.active_tab, SettingsTab::BenchmarksDisplay);
        assert!(app.settings_modal.mouse_dpi_err.is_some());

        // Invalid Min Entries while on BenchmarksDisplay switches back to AccountData.
        app.settings_modal.mouse_dpi = "1600".to_string();
        app.settings_modal.min_entries = "-10".to_string();
        assert!(app.validate_settings_inputs().is_none());
        assert_eq!(app.settings_modal.active_tab, SettingsTab::AccountData);
        assert!(app.settings_modal.min_entries_err.is_some());

        // Valid inputs succeed cleanly.
        app.settings_modal.min_entries = "100".to_string();
        let parsed = app.validate_settings_inputs().expect("valid inputs should pass");
        assert_eq!(parsed.3, 100);
        assert_eq!(parsed.5, 1600);
        assert!(app.settings_modal.mouse_dpi_err.is_none());
        assert!(app.settings_modal.min_entries_err.is_none());

        // Rendering all 3 tabs + 2-step confirm forget state headlessly never panics.
        let ctx = egui::Context::default();
        theme::apply_theme(&ctx);
        for (tab, confirm) in [
            (SettingsTab::AccountData, false),
            (SettingsTab::AccountData, true),
            (SettingsTab::Autoplay, false),
            (SettingsTab::BenchmarksDisplay, false),
        ] {
            app.settings_modal.active_tab = tab;
            app.settings_modal.confirm_forget = confirm;
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::Vec2::new(1200.0, 800.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                app.render_settings_modal(ctx);
            });
        }

        app.telemetry.shutdown_and_wait();
    }

    #[test]
    fn smart_autoplay_sync_lifecycle_cues_and_late_rotate_guard() {
        let dir = TempDir::new().unwrap();
        let mut app = make_headless_app(&dir);
        app.config.autoplay_mode = AutoplayMode::SmartRotate;
        app.config.autoplay_max_dry_runs = 3;
        app.config.autoplay_audio_cues = true;
        app.autoplay_active = true;
        app.autoplay_current_scenario = Some("MapA".to_string());
        app.scenarios = vec![
            ScenarioRecord {
                lid: "1".to_string(),
                name: "MapA".to_string(),
                entries: 25_000,
                aim_type: None,
                popularity_trend: 1.0,
                new_entries_24h: 10,
                plays: 100,
                top_meta: None,
            },
            ScenarioRecord {
                lid: "2".to_string(),
                name: "MapB".to_string(),
                entries: 5_000,
                aim_type: None,
                popularity_trend: 1.0,
                new_entries_24h: 10,
                plays: 100,
                top_meta: None,
            },
        ];
        app.scores.insert(
            "1".to_string(),
            ScoreRecord {
                user: Some(UserScore {
                    rank: 15_000,
                    score: "120".to_string(),
                    date: "2026-12-08".to_string(),
                }),
                friends: Vec::new(),
            },
        );
        app.scores.insert(
            "2".to_string(),
            ScoreRecord {
                user: Some(UserScore {
                    rank: 2_500,
                    score: "80".to_string(),
                    date: "2026-12-08".to_string(),
                }),
                friends: Vec::new(),
            },
        );
        app.rebuild_rows();

        // 1. Aborted restart stays silent and does not touch dry run count.
        app.on_run_sync_status("MapA", 0, RunSyncStage::IgnoredAborted);
        assert_eq!(app.autoplay_dry_runs_on_current, 0);
        assert_eq!(app.last_audio_cue, None);

        // 2. Fast local dry run -> increments dry run to 1/3, plays DryRunStay, stays on MapA.
        let dry_ev = ScoreEventRecord {
            recorded_at: 1_760_000_100,
            lid: "1".to_string(),
            scenario_name: "MapA".to_string(),
            trigger: "local_run".to_string(),
            entries_after: 10_000,
            rank_before: Some(4_000),
            rank_after: 4_000,
            score_before: Some("120".to_string()),
            score_after: "120".to_string(),
            climb_points_delta: 0,
            achieved_score: Some(112.5),
            ..Default::default()
        };
        app.on_smart_autoplay_run_synced(&dry_ev, true, true);
        assert_eq!(app.autoplay_dry_runs_on_current, 1);
        assert_eq!(app.autoplay_current_scenario.as_deref(), Some("MapA"));
        assert_eq!(app.last_audio_cue, Some(AutoplayAudioCue::DryRunStay));
        assert!(app.status_text.contains("112.5"));

        // 3. PB detected -> SyncingPb attempt 1 plays PbSyncing; retry attempt 2 does not re-trigger cue.
        app.last_audio_cue = None;
        app.on_run_sync_status(
            "MapA",
            7,
            RunSyncStage::SyncingPb {
                achieved_score: Some(128.0),
                prev_pb: Some(120.0),
                attempt: 1,
                max_attempts: 9,
            },
        );
        assert_eq!(app.last_audio_cue, Some(AutoplayAudioCue::PbSyncing));
        assert!(
            app.autoplay_sync_badge()
                .is_some_and(|(lbl, _, repaint)| lbl.starts_with("Syncing PB") && repaint)
        );
        app.last_audio_cue = None;
        app.on_run_sync_status(
            "MapA",
            7,
            RunSyncStage::SyncingPb {
                achieved_score: Some(128.0),
                prev_pb: Some(120.0),
                attempt: 2,
                max_attempts: 9,
            },
        );
        assert_eq!(app.last_audio_cue, None);

        // 4. UploadDelayed past rotation deadline -> resets dry runs to 0 (never miscounts PB as dry)
        //    and plays SyncWarning once; subsequent SyncUnavailable for the same run does not double-warn.
        app.on_run_sync_status(
            "MapA",
            7,
            RunSyncStage::UploadDelayed {
                achieved_score: Some(128.0),
                prev_pb: Some(120.0),
                expect_pb: true,
            },
        );
        assert_eq!(app.autoplay_dry_runs_on_current, 0);
        assert_eq!(app.last_audio_cue, Some(AutoplayAudioCue::SyncWarning));
        assert!(
            app.autoplay_sync_badge()
                .is_some_and(|(lbl, _, repaint)| lbl.contains("PB delayed") && !repaint)
        );
        app.last_audio_cue = None;
        app.on_run_sync_status(
            "MapA",
            7,
            RunSyncStage::SyncUnavailable {
                reason: "timeout".to_string(),
                expect_pb: true,
            },
        );
        assert_eq!(app.autoplay_dry_runs_on_current, 0);
        assert_eq!(app.last_audio_cue, None);

        // 5. Late PB RunSyncedFeedback (allow_auto_rotate = false) -> clears sync badge, plays
        //    PbSyncedStay, resets dry runs, and does NOT rotate away from MapA mid-run.
        let late_pb_ev = ScoreEventRecord {
            recorded_at: 1_760_000_120,
            lid: "1".to_string(),
            scenario_name: "MapA".to_string(),
            trigger: "local_run".to_string(),
            entries_after: 10_000,
            rank_before: Some(4_000),
            rank_after: 50,
            score_before: Some("120".to_string()),
            score_after: "128".to_string(),
            climb_points_delta: 3_950,
            achieved_score: Some(128.0),
            ..Default::default()
        };
        app.autoplay_dry_runs_on_current = 2;
        app.on_smart_autoplay_run_synced(&late_pb_ev, false, false);
        assert_eq!(app.autoplay_dry_runs_on_current, 0);
        assert_eq!(app.autoplay_current_scenario.as_deref(), Some("MapA"));
        assert_eq!(app.last_audio_cue, Some(AutoplayAudioCue::PbSyncedStay));
        assert!(app.autoplay_sync_badge().is_none());

        // 6. Hitting max_dry_runs (3/3) triggers Rotate cue and switches to MapB.
        app.autoplay_dry_runs_on_current = 2;
        app.last_audio_cue = None;
        app.on_smart_autoplay_run_synced(&dry_ev, true, true);
        assert_eq!(app.last_audio_cue, Some(AutoplayAudioCue::Rotate));
        assert_eq!(app.autoplay_current_scenario.as_deref(), Some("MapB"));
        assert_eq!(app.autoplay_dry_runs_on_current, 0);

        app.telemetry.shutdown_and_wait();
    }
}
