//! Native Benchmarks dashboard & Top-100 Sensitivity boxplot painter.
//!
//! Renders four sub-views inside the main central panel using `egui::Painter` with zero
//! extra crate dependencies:
//! - `Sheet`: `evxl.app`-style category/subcategory benchmark table with colored rank bars,
//!   inline What-If score editing, friend comparison, and Benchmark Potential badges.
//! - `Benchmark Potential`: priority grind queue combining marginal Energy / Rank-Up / Complete
//!   impact with empirical hit probability and Potential v3 practice signals.
//! - `Rank History`: instant live progression chart replayed from local SQLite `run_history`
//!   (no manual stats-folder upload required), with optional `cm/360` & date filtering.
//! - `Radar & Breakdown`: native spider chart (with optional friend overlay) and weakest-first
//!   subcategory bottleneck bars.

use std::collections::HashMap;
use std::f32::consts::{FRAC_PI_2, TAU};

use egui::{
    Align, Align2, Color32, CornerRadius, FontId, Frame, Layout, Margin, Pos2, Rect, RichText,
    Sense, Shape, Stroke, Vec2,
};

use crate::benchmarks::{
    BenchmarkOpportunityReport, BenchmarkRankHistory, BenchmarkSortMode, EvaluatedBenchmark,
    KovaaksCatalogBenchmark, ProfileBenchmark, RankHistoryFilter, SensitivityDistribution,
    group_kovaaks_catalog_benchmarks, parse_hex_rgb,
};
use crate::scoring::format_with_commas;
use crate::ui::theme;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BenchmarkSubTab {
    #[default]
    Sheet,
    Potential,
    EasyWins,
    History,
    Radar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RadarGrouping {
    #[default]
    Subcategories,
    Categories,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ImportModalTab {
    #[default]
    EvxlJson,
    KovaaksCatalog,
}

#[derive(Debug, Clone)]
pub struct BenchmarksViewState {
    pub sub_tab: BenchmarkSubTab,
    pub selected_benchmark_idx: usize,
    pub selected_difficulty_idx: usize,
    pub benchmark_search: String,
    pub benchmark_sort: BenchmarkSortMode,
    pub easy_wins_only_synced: bool,
    pub compare_friend: Option<String>,
    pub what_if_overrides: HashMap<String, f64>,
    pub editing_scenario: Option<String>,
    pub editing_just_started: bool,
    pub edit_buf: String,
    pub radar_grouping: RadarGrouping,
    pub history_min_cm: String,
    pub history_max_cm: String,
    pub history_start_date: String,
    pub history_end_date: String,
    pub import_open: bool,
    pub import_tab: ImportModalTab,
    pub import_json_buf: String,
    pub import_error: Option<String>,
    pub catalog_search: String,
    pub catalog_grouped: bool,
    pub selected_push_idx: usize,
    pub selected_easy_win_idx: usize,
}

impl Default for BenchmarksViewState {
    fn default() -> Self {
        Self {
            sub_tab: BenchmarkSubTab::default(),
            selected_benchmark_idx: 0,
            selected_difficulty_idx: 0,
            benchmark_search: String::new(),
            benchmark_sort: BenchmarkSortMode::EasyWins,
            easy_wins_only_synced: false,
            compare_friend: None,
            what_if_overrides: HashMap::new(),
            editing_scenario: None,
            editing_just_started: false,
            edit_buf: String::new(),
            radar_grouping: RadarGrouping::default(),
            history_min_cm: String::new(),
            history_max_cm: String::new(),
            history_start_date: String::new(),
            history_end_date: String::new(),
            import_open: false,
            import_tab: ImportModalTab::default(),
            import_json_buf: String::new(),
            import_error: None,
            catalog_search: String::new(),
            catalog_grouped: true,
            selected_push_idx: 0,
            selected_easy_win_idx: 0,
        }
    }
}

impl BenchmarksViewState {
    pub fn history_filter(&self) -> RankHistoryFilter {
        RankHistoryFilter {
            min_cm360: self
                .history_min_cm
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v > 0.0),
            max_cm360: self
                .history_max_cm
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v > 0.0),
            start_date: (!self.history_start_date.trim().is_empty())
                .then(|| self.history_start_date.trim().to_string()),
            end_date: (!self.history_end_date.trim().is_empty())
                .then(|| self.history_end_date.trim().to_string()),
        }
    }
}

#[derive(Debug, Default)]
pub struct BenchmarksActions {
    pub selection_changed: bool,
    pub jump_easy_win: bool,
    pub select_benchmark_diff: Option<(usize, usize, Option<BenchmarkSubTab>)>,
    pub sync_benchmark_ids: Vec<u64>,
    pub sync_active_difficulty: bool,
    pub sync_all_difficulties: bool,
    pub play_scenario: Option<String>,
    pub launch_playlist: Option<String>,
    pub inspect_scenario: Option<String>,
    pub copy_scores: bool,
    pub open_evxl_url: bool,
    pub open_spreadsheet_url: Option<String>,
    pub import_evxl_json: Option<String>,
    pub fetch_catalog: bool,
    pub fetch_evxl_catalog: bool,
    pub prefetch_top_meta: bool,
    pub add_catalog_benchmark: Option<KovaaksCatalogBenchmark>,
    pub add_grouped_profile: Option<ProfileBenchmark>,
    pub delete_custom_benchmark: Option<String>,
    pub set_benchmark_boost: Option<f64>,
    pub open_settings_data: bool,
}

pub fn hex_to_color32(hex: &str, fallback: Color32) -> Color32 {
    parse_hex_rgb(hex)
        .map(|(r, g, b)| Color32::from_rgb(r, g, b))
        .unwrap_or(fallback)
}

/// Ensure saturated/dark rank hex colors (e.g. Nova `#7900FF`, Baikal, Adept) meet WCAG AA
/// (`>= 4.5:1`) text contrast against dark card surfaces (`#242530`).
fn readable_on_dark(c: Color32) -> Color32 {
    theme::wcag_readable_on_dark(c, theme::SURFACE_COLOR)
}

fn card_frame() -> Frame {
    Frame::new()
        .fill(theme::INPUT_BG)
        .stroke(Stroke::new(1.0_f32, theme::BORDER_COLOR))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(10, 8))
}

fn fmt_score(val: f64) -> String {
    if !val.is_finite() || val <= 0.0 {
        "—".to_string()
    } else if val >= 1000.0 && (val - val.round()).abs() < 0.05 {
        format_with_commas(val.round() as i64)
    } else if (val - val.round()).abs() < 0.005 {
        format!("{:.0}", val)
    } else {
        format!("{:.1}", val)
    }
}

fn fmt_threshold(val: f64) -> String {
    if !val.is_finite() {
        "—".to_string()
    } else if (val - val.round()).abs() < 0.005 {
        if val >= 10_000.0 {
            format!("{:.1}k", val / 1000.0)
        } else {
            format!("{:.0}", val)
        }
    } else {
        format!("{:.1}", val)
    }
}

/// Paint a crisp, compact Top-100 Sensitivity (`cm/360`) box-and-whisker + histogram widget
/// (shared by the Potential Inspector and Benchmark views).
pub fn paint_sensitivity_boxplot(
    ui: &mut egui::Ui,
    dist: &SensitivityDistribution,
    user_cm360: Option<f64>,
) {
    if dist.sample_count == 0 {
        ui.label(
            RichText::new("No cm/360 samples found in top-100 leaderboard attributes.")
                .color(theme::TEXT_MUTED)
                .size(10.8),
        );
        return;
    }

    let w = ui.available_width().max(160.0);
    let h = 64.0_f32;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, h), Sense::hover());
    let painter = ui.painter();

    painter.rect_filled(rect, CornerRadius::same(4), theme::INPUT_BG);
    painter.rect_stroke(
        rect,
        CornerRadius::same(4),
        Stroke::new(1.0_f32, theme::BORDER_COLOR),
        egui::StrokeKind::Inside,
    );

    let pad_x = 10.0_f32;
    let plot_left = rect.left() + pad_x;
    let plot_right = rect.right() - pad_x;
    let plot_w = (plot_right - plot_left).max(20.0);

    // Extend axis slightly if user's own cm/360 falls outside top-100 range.
    let mut lo = dist.min;
    let mut hi = dist.max;
    if let Some(ucm) = user_cm360.filter(|v| v.is_finite() && *v > 0.0) {
        lo = lo.min(ucm);
        hi = hi.max(ucm);
    }
    let span = (hi - lo).max(1.0);
    let map_x = |v: f64| -> f32 {
        let t = ((v - lo) / span).clamp(0.0, 1.0) as f32;
        plot_left + t * plot_w
    };

    // Subtle 12-bin histogram backdrop over `[dist.min, dist.max]`.
    let max_bin = dist.hist_counts.iter().copied().max().unwrap_or(1).max(1) as f32;
    let hist_top = rect.top() + 7.0;
    let hist_bot = rect.bottom() - 22.0;
    let hist_h = (hist_bot - hist_top).max(12.0);
    let bins = dist.hist_counts.len().max(1);
    let bin_span = (dist.max - dist.min).max(1e-6) / bins as f64;
    for (i, &cnt) in dist.hist_counts.iter().enumerate() {
        if cnt == 0 {
            continue;
        }
        let bx0 = map_x(dist.min + i as f64 * bin_span);
        let bx1 = map_x(dist.min + (i + 1) as f64 * bin_span).max(bx0 + 2.0);
        let bh = (cnt as f32 / max_bin) * hist_h * 0.85;
        let brect = Rect::from_min_max(Pos2::new(bx0 + 0.5, hist_bot - bh), Pos2::new(bx1 - 0.5, hist_bot));
        painter.rect_filled(
            brect,
            CornerRadius::same(1),
            Color32::from_rgba_unmultiplied(96, 165, 250, 48),
        );
    }

    // Box-and-whisker centered cleanly inside the upper plot zone (clear of bottom axis labels).
    let cy = hist_top + hist_h * 0.52;
    let x_min = map_x(dist.min);
    let x_q1 = map_x(dist.q1);
    let x_med = map_x(dist.median);
    let x_q3 = map_x(dist.q3);
    let x_max = map_x(dist.max);

    let whisker_stroke = Stroke::new(1.5_f32, theme::TEXT_SECONDARY);
    painter.line_segment([Pos2::new(x_min, cy), Pos2::new(x_q1, cy)], whisker_stroke);
    painter.line_segment([Pos2::new(x_q3, cy), Pos2::new(x_max, cy)], whisker_stroke);
    painter.line_segment(
        [Pos2::new(x_min, cy - 4.5), Pos2::new(x_min, cy + 4.5)],
        whisker_stroke,
    );
    painter.line_segment(
        [Pos2::new(x_max, cy - 4.5), Pos2::new(x_max, cy + 4.5)],
        whisker_stroke,
    );

    // IQR box
    let box_rect = Rect::from_min_max(
        Pos2::new(x_q1, cy - 6.0),
        Pos2::new(x_q3.max(x_q1 + 2.0), cy + 6.0),
    );
    painter.rect_filled(
        box_rect,
        CornerRadius::same(2),
        Color32::from_rgba_unmultiplied(96, 165, 250, 95),
    );
    painter.rect_stroke(
        box_rect,
        CornerRadius::same(2),
        Stroke::new(1.4_f32, theme::LOG_TEXT),
        egui::StrokeKind::Inside,
    );

    // Median line
    painter.line_segment(
        [Pos2::new(x_med, cy - 7.0), Pos2::new(x_med, cy + 7.0)],
        Stroke::new(2.2_f32, theme::AUTOPLAY_GREEN),
    );

    // User's own cm/360 marker triangle
    if let Some(ucm) = user_cm360.filter(|v| v.is_finite() && *v > 0.0) {
        let ux = map_x(ucm);
        let tip = Pos2::new(ux, hist_top + 1.0);
        let tri = vec![
            Pos2::new(ux - 4.5, tip.y),
            Pos2::new(ux + 4.5, tip.y),
            Pos2::new(ux, tip.y + 6.5),
        ];
        painter.add(Shape::convex_polygon(tri, theme::PRIMARY_RED, Stroke::NONE));
        painter.line_segment(
            [Pos2::new(ux, tip.y + 6.0), Pos2::new(ux, hist_bot)],
            Stroke::new(1.2_f32, Color32::from_rgba_unmultiplied(242, 66, 93, 175)),
        );
    }

    // Bottom axis labels
    let font = FontId::proportional(9.5);
    painter.text(
        Pos2::new(plot_left, rect.bottom() - 4.0),
        Align2::LEFT_BOTTOM,
        format!("{:.0}cm", lo),
        font.clone(),
        theme::TEXT_MUTED,
    );
    painter.text(
        Pos2::new(x_med.clamp(plot_left + 32.0, plot_right - 32.0), rect.bottom() - 4.0),
        Align2::CENTER_BOTTOM,
        format!("Med {:.1}cm", dist.median),
        font.clone(),
        theme::AUTOPLAY_GREEN,
    );
    painter.text(
        Pos2::new(plot_right, rect.bottom() - 4.0),
        Align2::RIGHT_BOTTOM,
        format!("{:.0}cm", hi),
        font,
        theme::TEXT_MUTED,
    );

    let mut tip = format!(
        "Top-100 Sensitivity ({} samples{}):\nMin {:.1} · Q1 {:.1} · Median {:.1} · Mean {:.1} · Q3 {:.1} · Max {:.1} cm/360",
        dist.sample_count,
        if dist.excluded_outliers > 0 {
            format!(", {} outliers trimmed", dist.excluded_outliers)
        } else {
            String::new()
        },
        dist.min,
        dist.q1,
        dist.median,
        dist.mean,
        dist.q3,
        dist.max,
    );
    if let Some(ucm) = user_cm360 {
        let delta = ucm - dist.median;
        tip.push_str(&format!(
            "\nYour sens: {ucm:.1} cm/360 ({:+.1} cm vs top-100 median)",
            delta
        ));
    }
    if let Some(fov) = dist.median_fov {
        tip.push_str(&format!("\nMedian FOV: {fov:.0}"));
    }
    if let Some(fps) = dist.median_fps {
        tip.push_str(&format!(" · Median FPS: {:.0}", fps));
    }
    resp.on_hover_text(tip);
}

/// Render the complete Benchmarks dashboard tab.
#[allow(clippy::too_many_arguments)]
pub fn render_benchmarks_view(
    ui: &mut egui::Ui,
    profiles: &[ProfileBenchmark],
    eval: Option<&EvaluatedBenchmark>,
    opportunities: &BenchmarkOpportunityReport,
    rank_history: &BenchmarkRankHistory,
    available_friends: &[String],
    catalog: Option<&[KovaaksCatalogBenchmark]>,
    catalog_loading: bool,
    evxl_catalog_loading: bool,
    sens_prefetch_in_progress: bool,
    sync_in_progress: bool,
    sync_error: Option<&str>,
    benchmark_boost: f64,
    steam_id: Option<&str>,
    state: &mut BenchmarksViewState,
) -> BenchmarksActions {
    render_benchmarks_view_at(
        ui,
        profiles,
        eval,
        opportunities,
        rank_history,
        available_friends,
        catalog,
        catalog_loading,
        evxl_catalog_loading,
        sens_prefetch_in_progress,
        sync_in_progress,
        sync_error,
        benchmark_boost,
        steam_id,
        chrono::Local::now().date_naive(),
        state,
    )
}

/// Render the complete Benchmarks dashboard tab anchored to `today` (for deterministic captures).
#[allow(clippy::too_many_arguments)]
pub fn render_benchmarks_view_at(
    ui: &mut egui::Ui,
    profiles: &[ProfileBenchmark],
    eval: Option<&EvaluatedBenchmark>,
    opportunities: &BenchmarkOpportunityReport,
    rank_history: &BenchmarkRankHistory,
    available_friends: &[String],
    catalog: Option<&[KovaaksCatalogBenchmark]>,
    catalog_loading: bool,
    evxl_catalog_loading: bool,
    sens_prefetch_in_progress: bool,
    sync_in_progress: bool,
    sync_error: Option<&str>,
    benchmark_boost: f64,
    steam_id: Option<&str>,
    today: chrono::NaiveDate,
    state: &mut BenchmarksViewState,
) -> BenchmarksActions {
    let mut actions = BenchmarksActions::default();

    if profiles.is_empty() {
        ui.add_space(24.0);
        ui.vertical_centered(|ui| {
            ui.label(
                RichText::new("No benchmark definitions loaded.")
                    .color(theme::TEXT_SECONDARY)
                    .size(13.0),
            );
        });
        return actions;
    }

    if state.selected_benchmark_idx >= profiles.len() {
        state.selected_benchmark_idx = 0;
        state.selected_difficulty_idx = 0;
    }
    let active_profile = &profiles[state.selected_benchmark_idx];
    if state.selected_difficulty_idx >= active_profile.difficulties.len() {
        state.selected_difficulty_idx = 0;
    }

    let is_easy_wins = state.sub_tab == BenchmarkSubTab::EasyWins;
    let evxl_loaded = profiles.iter().filter(|p| p.is_evxl_catalog).count();

    let render_packs_menu = |ui: &mut egui::Ui,
                             state: &mut BenchmarksViewState,
                             actions: &mut BenchmarksActions,
                             multi_diff: bool| {
        if state.import_open {
            if theme::compact_secondary_button(ui, "Close Import", true).clicked() {
                state.import_open = false;
            }
            return;
        }
        theme::dropdown_menu_button(
            ui,
            "benchmarks_packs_menu",
            "Packs",
            "Sync thresholds, load community evxl.app packs, or import custom JSON",
            220.0,
            |ui| {
                if !is_easy_wins {
                    let sync_lbl = if sync_in_progress {
                        "Syncing thresholds..."
                    } else {
                        "Sync This Difficulty"
                    };
                    if theme::popup_menu_item(ui, sync_lbl, !sync_in_progress).clicked() {
                        actions.sync_active_difficulty = true;
                        ui.memory_mut(|m| m.close_popup());
                    }
                    if multi_diff
                        && theme::popup_menu_item(ui, "Sync All Difficulties", !sync_in_progress)
                            .clicked()
                    {
                        actions.sync_all_difficulties = true;
                        ui.memory_mut(|m| m.close_popup());
                    }
                    ui.separator();
                }
                let evxl_lbl = if evxl_catalog_loading {
                    "Loading evxl.app catalog..."
                } else if evxl_loaded > 0 {
                    "Refresh evxl.app Catalog"
                } else {
                    "Load evxl.app Catalog (151+)"
                };
                if theme::popup_menu_item(ui, evxl_lbl, !evxl_catalog_loading).clicked() {
                    actions.fetch_evxl_catalog = true;
                    ui.memory_mut(|m| m.close_popup());
                }
                if theme::popup_menu_item(ui, "Import JSON / Browse 772 Catalog...", true).clicked()
                {
                    state.import_open = true;
                    if state.import_tab == ImportModalTab::KovaaksCatalog
                        && catalog.is_none()
                        && !catalog_loading
                    {
                        actions.fetch_catalog = true;
                    }
                    ui.memory_mut(|m| m.close_popup());
                }
            },
        );
    };

    // -----------------------------------------------------------------------
    // 1. Sub-tab switcher (pinned at the top so switching tabs never shifts Y)
    // -----------------------------------------------------------------------
    let top_avail_w = ui.available_width();
    let tabs: &[(BenchmarkSubTab, &str, Color32)] = &[
        (BenchmarkSubTab::Sheet, "Sheet", theme::NEUTRAL_ACCENT),
        (BenchmarkSubTab::Potential, "Push Queue", theme::NEUTRAL_ACCENT),
        (BenchmarkSubTab::EasyWins, "Easy Wins", theme::NEUTRAL_ACCENT),
        (BenchmarkSubTab::History, "Rank History", theme::NEUTRAL_ACCENT),
        (BenchmarkSubTab::Radar, "Radar & Balance", theme::NEUTRAL_ACCENT),
    ];
    let render_subtab_utilities =
        |ui: &mut egui::Ui, state: &mut BenchmarksViewState, actions: &mut BenchmarksActions| {
            if is_easy_wins {
                if let Some(err) = sync_error {
                    ui.label(
                        RichText::new(format!("Sync warning: {err}"))
                            .color(theme::ORANGE)
                            .size(10.8),
                    );
                }
            } else if let Some(ev) = eval {
                let more_lbl = if sens_prefetch_in_progress {
                    "More (Sens...)"
                } else {
                    "More"
                };
                theme::dropdown_menu_button(
                    ui,
                    "benchmarks_more_menu",
                    more_lbl,
                    "Sensitivity prefetch, spreadsheet copy, and external links",
                    205.0,
                    |ui| {
                        let sens_item = if sens_prefetch_in_progress {
                            "Prefetching Top-100 Sens..."
                        } else {
                            "Prefetch Top-100 Sens"
                        };
                        if theme::popup_menu_item(ui, sens_item, !sens_prefetch_in_progress)
                            .on_hover_text(
                                "Fetch Top-100 cm/360, FOV, FPS & score curves for every scenario in this benchmark (~5–7s once, cached locally)",
                            )
                            .clicked()
                        {
                            actions.prefetch_top_meta = true;
                            ui.memory_mut(|m| m.close_popup());
                        }
                        if theme::popup_menu_item(ui, "Copy Scores for Sheets", true)
                            .on_hover_text("Copy all scenario scores (one per line) for spreadsheets")
                            .clicked()
                        {
                            actions.copy_scores = true;
                            ui.memory_mut(|m| m.close_popup());
                        }
                        ui.separator();
                        let evxl_tip = if steam_id.is_some() {
                            "Open this benchmark for your Steam ID on evxl.app"
                        } else {
                            "Open KovaaK's benchmarks on evxl.app (set Steam ID in Settings for direct profile links)"
                        };
                        if theme::popup_menu_item(ui, "Open on evxl.app ↗", true)
                            .on_hover_text(evxl_tip)
                            .clicked()
                        {
                            actions.open_evxl_url = true;
                            ui.memory_mut(|m| m.close_popup());
                        }
                        if let Some(ref url) = ev.spreadsheet_url
                            && !url.trim().is_empty()
                            && theme::popup_menu_item(ui, "Open Original Sheet ↗", true)
                                .on_hover_text("Open original community benchmark spreadsheet")
                                .clicked()
                        {
                            actions.open_spreadsheet_url = Some(url.clone());
                            ui.memory_mut(|m| m.close_popup());
                        }
                    },
                );

                // Direct Playlist launch button (daily play action stays 1 click)
                if let Some(ref sc) = ev.sharecode
                    && !sc.trim().is_empty()
                    && theme::compact_secondary_icon_button(
                        ui,
                        theme::ButtonIcon::Play,
                        "Playlist",
                        true,
                    )
                    .on_hover_text(format!("Launch playlist in KovaaK's ({sc})"))
                    .clicked()
                {
                    actions.launch_playlist = Some(sc.clone());
                }

                if ev.has_what_if_edits {
                    if theme::compact_action_button(ui, "Reset What-If", theme::ORANGE, true)
                        .on_hover_text("Clear simulated score edits and return to live scores")
                        .clicked()
                    {
                        state.what_if_overrides.clear();
                        state.editing_scenario = None;
                    }
                } else if let Some(err) = sync_error {
                    ui.label(
                        RichText::new(format!("Sync warning: {err}"))
                            .color(theme::ORANGE)
                            .size(10.8),
                    );
                }
            }
        };

    let subtab_single_row = top_avail_w >= if eval.is_some_and(|e| e.has_what_if_edits) {
        760.0
    } else {
        660.0
    };
    if subtab_single_row {
        theme::centered_row(ui, top_avail_w, theme::TOOLBAR_CONTROL_H, |ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
            theme::segmented_control(ui, tabs, &mut state.sub_tab, true);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                render_subtab_utilities(ui, state, &mut actions);
            });
        });
    } else {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
            theme::segmented_control(ui, tabs, &mut state.sub_tab, true);
        });
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
            render_subtab_utilities(ui, state, &mut actions);
        });
    }

    ui.add_space(6.0);

    // Refresh flag after sub-tab click so switching to/from Easy Wins reflects on this frame.
    let is_easy_wins = state.sub_tab == BenchmarkSubTab::EasyWins;

    // -----------------------------------------------------------------------
    // 2. Scope & Action Strip (stable 26px toolbar row on ALL 5 sub-tabs so
    //    Sync and Packs stay anchored on the right and Easy Wins never collapses abruptly)
    // -----------------------------------------------------------------------
    if !is_easy_wins {
        let cur_name = if profiles.len() > 12 {
            format!("{} ({})", active_profile.benchmark_name, profiles.len())
        } else {
            active_profile.benchmark_name.clone()
        };
        let diff_opts: Vec<(usize, &str, Color32)> = active_profile
            .difficulties
            .iter()
            .enumerate()
            .map(|(didx, diff)| (didx, diff.difficulty_name.as_str(), theme::NEUTRAL_ACCENT))
            .collect();
        let est_diffs_w: f32 = diff_opts
            .iter()
            .map(|(_, lbl, _)| (lbl.len() as f32 * 6.8 + 18.0).max(46.0))
            .sum::<f32>()
            + 8.0;
        let combo_w = if top_avail_w < 860.0 { 172.0 } else { 205.0 };
        let pack_single_row = top_avail_w >= (combo_w + est_diffs_w + 160.0);

        let render_pack_left = |ui: &mut egui::Ui,
                                state: &mut BenchmarksViewState,
                                actions: &mut BenchmarksActions| {
            theme::select_dropdown(
                ui,
                "benchmark_selector_combo",
                &cur_name,
                true,
                false,
                combo_w,
                "Switch benchmark pack",
                300.0,
                |ui| {
                    if profiles.len() > 5 {
                        ui.add(
                            egui::TextEdit::singleline(&mut state.benchmark_search)
                                .desired_width(284.0)
                                .hint_text("Filter benchmarks (Voltaic, Aimerz, Viscose...)"),
                        );
                        ui.add_space(3.0);
                    }
                    theme::centered_row(ui, 284.0, theme::TOOLBAR_CONTROL_H, |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.label(RichText::new("Order:").color(theme::TEXT_MUTED).size(10.5));
                        let order_opts: &[(BenchmarkSortMode, &str, Color32)] = &[
                            (BenchmarkSortMode::EasyWins, "Easy Wins", theme::NEUTRAL_ACCENT),
                            (
                                BenchmarkSortMode::TotalPotential,
                                "Pack Gain",
                                theme::NEUTRAL_ACCENT,
                            ),
                            (BenchmarkSortMode::DefaultOrder, "Default", theme::NEUTRAL_ACCENT),
                        ];
                        theme::segmented_control(ui, order_opts, &mut state.benchmark_sort, true);
                    });
                    ui.add_space(3.0);

                    let ordered_idxs = if opportunities.by_profile.len() == profiles.len() {
                        opportunities.ordered_profile_indices(state.benchmark_sort)
                    } else {
                        (0..profiles.len()).collect()
                    };
                    let q = state.benchmark_search.trim().to_ascii_lowercase();
                    egui::ScrollArea::vertical()
                        .id_salt("benchmark_selector_scroll")
                        .max_height(320.0)
                        .show(ui, |ui| {
                            let mut shown = 0usize;
                            for idx in ordered_idxs {
                                let p = &profiles[idx];
                                if !q.is_empty()
                                    && !p.benchmark_name.to_ascii_lowercase().contains(&q)
                                    && !p.abbreviation.to_ascii_lowercase().contains(&q)
                                {
                                    continue;
                                }
                                let name_part = if p.abbreviation.is_empty() {
                                    p.benchmark_name.clone()
                                } else {
                                    format!("[{}] {}", p.abbreviation, p.benchmark_name)
                                };
                                let psum = opportunities.by_profile.get(idx);
                                let (badge_str, badge_col) = if let Some(ps) = psum {
                                    match state.benchmark_sort {
                                        BenchmarkSortMode::EasyWins => {
                                            let col = if ps.best_easy_win_score >= 300 {
                                                theme::AUTOPLAY_GREEN
                                            } else if ps.best_easy_win_score > 0 {
                                                theme::YELLOW
                                            } else {
                                                theme::TEXT_MUTED
                                            };
                                            (ps.easy_win_badge.as_str(), col)
                                        }
                                        BenchmarkSortMode::TotalPotential => {
                                            let col = if ps.best_total_global_potential > 0 {
                                                theme::YELLOW
                                            } else {
                                                theme::TEXT_MUTED
                                            };
                                            let lbl = if !ps.total_pot_badge.is_empty() {
                                                ps.total_pot_badge.as_str()
                                            } else {
                                                ps.easy_win_badge.as_str()
                                            };
                                            (lbl, col)
                                        }
                                        BenchmarkSortMode::DefaultOrder => {
                                            let lbl = if ps.synced_diffs > 0
                                                && !ps.easy_win_badge.is_empty()
                                            {
                                                ps.easy_win_badge.as_str()
                                            } else {
                                                ps.total_pot_badge.as_str()
                                            };
                                            (lbl, theme::TEXT_SECONDARY)
                                        }
                                    }
                                } else {
                                    ("", theme::TEXT_MUTED)
                                };

                                let selected = idx == state.selected_benchmark_idx;
                                let mut job = egui::text::LayoutJob::default();
                                job.append(
                                    &name_part,
                                    0.0,
                                    egui::TextFormat {
                                        font_id: FontId::proportional(11.8),
                                        color: theme::TEXT_PRIMARY,
                                        ..Default::default()
                                    },
                                );
                                if !badge_str.is_empty() {
                                    let final_badge_col = if selected {
                                        Color32::from_rgb(245, 245, 250)
                                    } else {
                                        badge_col
                                    };
                                    job.append(
                                        &format!("  ·  {badge_str}"),
                                        0.0,
                                        egui::TextFormat {
                                            font_id: FontId::proportional(10.5),
                                            color: final_badge_col,
                                            ..Default::default()
                                        },
                                    );
                                }

                                if ui.selectable_label(selected, job).clicked() {
                                    if !selected {
                                        let best_diff = psum
                                            .map(|ps| match state.benchmark_sort {
                                                BenchmarkSortMode::EasyWins => {
                                                    ps.best_easy_win_diff_idx
                                                }
                                                BenchmarkSortMode::TotalPotential => {
                                                    ps.best_total_pot_diff_idx
                                                }
                                                BenchmarkSortMode::DefaultOrder => 0,
                                            })
                                            .unwrap_or(0);
                                        actions.select_benchmark_diff = Some((idx, best_diff, None));
                                    }
                                    ui.memory_mut(|m| m.close_popup());
                                }
                                shown += 1;
                            }
                            if shown == 0 {
                                ui.label(
                                    RichText::new("No matching benchmarks")
                                        .color(theme::TEXT_MUTED)
                                        .size(11.0),
                                );
                            }
                        });
                },
            );

            // Difficulty selector as a restrained segmented control (no neon pills)
            let mut selected_diff = state.selected_difficulty_idx;
            if theme::segmented_control(ui, &diff_opts, &mut selected_diff, true)
                && selected_diff != state.selected_difficulty_idx
            {
                state.selected_difficulty_idx = selected_diff;
                state.what_if_overrides.clear();
                state.editing_scenario = None;
                actions.selection_changed = true;
            }
        };

        let render_pack_right = |ui: &mut egui::Ui,
                                 state: &mut BenchmarksViewState,
                                 actions: &mut BenchmarksActions| {
            render_packs_menu(
                ui,
                state,
                actions,
                active_profile.difficulties.len() > 1,
            );

            // Quiet Sync button matching exact 26px toolbar control height beside Packs
            let sync_label = if sync_in_progress { "Syncing..." } else { "Sync" };
            let sync_resp = theme::compact_secondary_icon_button(
                ui,
                theme::ButtonIcon::Refresh,
                sync_label,
                !sync_in_progress,
            )
            .on_hover_text(
                "Fetch thresholds & live scores from KovaaK's API (Shift+click to sync all difficulties)",
            );
            if sync_resp.clicked() && !sync_in_progress {
                if ui.input(|i| i.modifiers.shift) {
                    actions.sync_all_difficulties = true;
                } else {
                    actions.sync_active_difficulty = true;
                }
            }
        };

        if pack_single_row {
            theme::centered_row(ui, top_avail_w, theme::TOOLBAR_CONTROL_H, |ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                render_pack_left(ui, state, &mut actions);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    render_pack_right(ui, state, &mut actions);
                });
            });
        } else {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                render_pack_left(ui, state, &mut actions);
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                render_pack_right(ui, state, &mut actions);
            });
        }

        ui.add_space(6.0);
    } else {
        // Cross-pack Easy Wins toolbar occupying the exact same 26px Row 2 rail
        // with Sync Top 5 & Packs anchored in the exact same right-edge slot.
        let active_mode = match state.benchmark_sort {
            BenchmarkSortMode::TotalPotential => BenchmarkSortMode::TotalPotential,
            _ => BenchmarkSortMode::EasyWins,
        };
        let ordered_all = opportunities.ordered_difficulty_indices(active_mode);
        let top_unsynced_ids: Vec<u64> = ordered_all
            .iter()
            .filter_map(|&i| {
                let d = &opportunities.difficulties[i];
                (!d.is_synced && d.benchmark_id > 0).then_some(d.benchmark_id)
            })
            .take(5)
            .collect();
        let show_load_catalog = catalog.is_none() && !catalog_loading;
        let ew_single_row = top_avail_w >= if show_load_catalog { 760.0 } else { 640.0 };

        let render_ew_left =
            |ui: &mut egui::Ui, state: &mut BenchmarksViewState, actions: &mut BenchmarksActions| {
                let mut mode_sel = active_mode;
                let modes: &[(BenchmarkSortMode, &str, Color32)] = &[
                    (BenchmarkSortMode::EasyWins, "Easy Wins", theme::NEUTRAL_ACCENT),
                    (BenchmarkSortMode::TotalPotential, "Pack Gain", theme::NEUTRAL_ACCENT),
                ];
                theme::segmented_control(ui, modes, &mut mode_sel, true);
                if mode_sel != active_mode {
                    state.benchmark_sort = mode_sel;
                }
                theme::filter_chip(
                    ui,
                    "Synced Only",
                    &mut state.easy_wins_only_synced,
                    theme::NEUTRAL_ACCENT,
                );
                if theme::compact_secondary_button(
                    ui,
                    "Jump #1",
                    !opportunities.difficulties.is_empty(),
                )
                .on_hover_text(
                    "Jump straight to your #1 Easy Win benchmark (click again to cycle top 5)",
                )
                .clicked()
                {
                    actions.jump_easy_win = true;
                }
                if show_load_catalog
                    && theme::compact_secondary_button(ui, "Load Catalog Est.", true)
                        .on_hover_text(
                            "Fetch KovaaK's 772-pack catalog once (cached offline) to estimate Pack Gain across all unsynced benchmarks",
                        )
                        .clicked()
                {
                    actions.fetch_catalog = true;
                }
            };

        let render_ew_right =
            |ui: &mut egui::Ui, state: &mut BenchmarksViewState, actions: &mut BenchmarksActions| {
                render_packs_menu(ui, state, actions, false);
                if !top_unsynced_ids.is_empty() {
                    let sync_lbl = if sync_in_progress {
                        "Syncing..."
                    } else {
                        "Sync Top 5"
                    };
                    if theme::compact_secondary_icon_button(
                        ui,
                        theme::ButtonIcon::Refresh,
                        sync_lbl,
                        !sync_in_progress,
                    )
                    .on_hover_text(
                        "Fetch exact rank thresholds from KovaaK's API for the top 5 unsynced benchmarks in the current ranking",
                    )
                    .clicked()
                    {
                        actions.sync_benchmark_ids = top_unsynced_ids.clone();
                    }
                }
            };

        if ew_single_row {
            theme::centered_row(ui, top_avail_w, theme::TOOLBAR_CONTROL_H, |ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                render_ew_left(ui, state, &mut actions);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    render_ew_right(ui, state, &mut actions);
                });
            });
        } else {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                render_ew_left(ui, state, &mut actions);
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                render_ew_right(ui, state, &mut actions);
            });
        }

        ui.add_space(6.0);
    }

    // Optional inline Import / KovaaK's Catalog panel
    if state.import_open {
        render_import_panel(
            ui,
            profiles,
            catalog,
            catalog_loading,
            evxl_catalog_loading,
            state,
            &mut actions,
        );
        ui.add_space(6.0);
    }

    // -----------------------------------------------------------------------
    // 3. Summary Band (Full Hero on Sheet; matching Slim Strip on Push Queue,
    //    Easy Wins, Rank History, and Radar & Balance so switching tabs feels seamless)
    // -----------------------------------------------------------------------
    if is_easy_wins {
        render_easy_wins_summary_strip(
            ui,
            opportunities,
            &active_profile.benchmark_name,
            state,
            &mut actions,
        );
        ui.add_space(6.0);
    } else if let Some(ev) = eval {
        if state.sub_tab == BenchmarkSubTab::Sheet {
            render_hero_summary(ui, ev, available_friends, state, &mut actions);
        } else {
            render_slim_hero_strip(ui, ev, available_friends, state, &mut actions);
        }
        ui.add_space(6.0);
    }

    // -----------------------------------------------------------------------
    // 4. Active Sub-View Content
    // -----------------------------------------------------------------------
    if state.sub_tab != BenchmarkSubTab::EasyWins && eval.is_none() {
        let diff = &active_profile.difficulties[state.selected_difficulty_idx];
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical_centered(|ui| {
                ui.add_space(18.0);
                ui.label(theme::bold_text(
                    format!(
                        "{} — {}",
                        active_profile.benchmark_name, diff.difficulty_name
                    ),
                    15.0,
                    theme::TEXT_PRIMARY,
                ));
                ui.add_space(6.0);
                if let Some(err) = sync_error {
                    ui.label(
                        RichText::new(format!("Sync error: {err}"))
                            .color(theme::PRIMARY_RED)
                            .size(12.0),
                    );
                    ui.add_space(6.0);
                }
                let hint = if sync_in_progress {
                    format!(
                        "Fetching benchmark #{} thresholds & scores from KovaaK's API...",
                        diff.kovaaks_benchmark_id
                    )
                } else {
                    format!(
                        "Benchmark #{} isn't cached yet. Click Sync to download scenario thresholds from KovaaK's API (cached offline in SQLite afterward).",
                        diff.kovaaks_benchmark_id
                    )
                };
                ui.label(RichText::new(hint).color(theme::TEXT_SECONDARY).size(12.0));
                ui.add_space(10.0);
                if !sync_in_progress {
                    ui.horizontal(|ui| {
                        if theme::action_button(ui, "Sync This Difficulty", theme::PRIMARY_RED, true)
                            .clicked()
                        {
                            actions.sync_active_difficulty = true;
                        }
                        if active_profile.difficulties.len() > 1
                            && theme::secondary_button(ui, "Sync All Difficulties", true).clicked()
                        {
                            actions.sync_all_difficulties = true;
                        }
                        if theme::secondary_button(ui, "Browse Easy Wins", true).clicked() {
                            state.sub_tab = BenchmarkSubTab::EasyWins;
                        }
                    });
                }
                ui.add_space(18.0);
            });
        });
        return actions;
    }

    let content_w = (ui.available_width() - ui.spacing().scroll.allocated_width()).max(260.0);
    egui::ScrollArea::vertical()
        .id_salt("benchmarks_main_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_width(content_w);
            ui.set_max_width(content_w);

            match state.sub_tab {
                BenchmarkSubTab::EasyWins => render_easy_wins_view(
                    ui,
                    opportunities,
                    sync_in_progress,
                    state,
                    &mut actions,
                ),
                BenchmarkSubTab::Sheet => {
                    if let Some(ev) = eval {
                        render_sheet_table(ui, ev, state, &mut actions);
                    }
                }
                BenchmarkSubTab::Potential => {
                    if let Some(ev) = eval {
                        render_potential_queue(ui, ev, benchmark_boost, state, &mut actions);
                    }
                }
                BenchmarkSubTab::History => {
                    if let Some(ev) = eval {
                        render_rank_history_view(ui, ev, rank_history, today, state, &mut actions);
                    }
                }
                BenchmarkSubTab::Radar => {
                    if let Some(ev) = eval {
                        render_radar_and_breakdown(ui, ev, state, &mut actions);
                    }
                }
            }
        });

    actions
}

fn render_import_panel(
    ui: &mut egui::Ui,
    profiles: &[ProfileBenchmark],
    catalog: Option<&[KovaaksCatalogBenchmark]>,
    catalog_loading: bool,
    evxl_catalog_loading: bool,
    state: &mut BenchmarksViewState,
    actions: &mut BenchmarksActions,
) {
    card_frame().show(ui, |ui| {
        let import_w = ui.available_width();
        ui.set_width(import_w);
        theme::centered_row(ui, import_w, theme::TOOLBAR_CONTROL_H, |ui| {
            ui.label(theme::bold_text(
                "Add or Import Benchmarks",
                12.5,
                theme::TEXT_PRIMARY,
            ));
            ui.add_space(8.0);
            let prev = state.import_tab;
            let import_tabs: &[(ImportModalTab, &str, Color32)] = &[
                (ImportModalTab::EvxlJson, "evxl.app / JSON", theme::NEUTRAL_ACCENT),
                (
                    ImportModalTab::KovaaksCatalog,
                    "KovaaK's Catalog (772)",
                    theme::NEUTRAL_ACCENT,
                ),
            ];
            theme::segmented_control(ui, import_tabs, &mut state.import_tab, true);
            if state.import_tab != prev
                && state.import_tab == ImportModalTab::KovaaksCatalog
                && catalog.is_none()
                && !catalog_loading
            {
                actions.fetch_catalog = true;
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let sel = &profiles[state.selected_benchmark_idx];
                if !sel.is_bundled && !sel.is_evxl_catalog {
                    let bname = sel.benchmark_name.clone();
                    if theme::compact_action_button(ui, "Remove Selected", theme::PRIMARY_RED, true)
                        .on_hover_text("Delete this user-imported benchmark JSON from data/benchmarks/")
                        .clicked()
                    {
                        actions.delete_custom_benchmark = Some(bname);
                    }
                }
            });
        });
        ui.add_space(6.0);

        match state.import_tab {
            ImportModalTab::EvxlJson => {
                ui.horizontal_wrapped(|ui| {
                    let evxl_cnt = profiles.iter().filter(|p| p.is_evxl_catalog).count();
                    let sync_lbl = if evxl_catalog_loading {
                        "Syncing evxl.app catalog..."
                    } else if evxl_cnt > 0 {
                        "Refresh Live evxl.app Catalog"
                    } else {
                        "Live-Load All ~151 evxl.app Benchmarks"
                    };
                    if theme::compact_action_button(
                        ui,
                        sync_lbl,
                        theme::LOG_TEXT,
                        !evxl_catalog_loading,
                    )
                    .clicked()
                    {
                        actions.fetch_evxl_catalog = true;
                    }
                    ui.label(
                        RichText::new(if evxl_cnt > 0 {
                            format!("{evxl_cnt} live evxl.app benchmarks cached — or paste custom evxl.app/benchmark-builder JSON below.")
                        } else {
                            "Loads all public KovaaK's benchmarks directly from evxl.app, or paste any custom JSON below.".to_string()
                        })
                        .color(theme::TEXT_SECONDARY)
                        .size(11.0),
                    );
                });
                ui.add_space(4.0);
                egui::ScrollArea::vertical()
                    .id_salt("evxl_json_import_scroll")
                    .max_height(110.0)
                    .show(ui, |ui| {
                        ui.add(
                            egui::TextEdit::multiline(&mut state.import_json_buf)
                                .desired_width(f32::INFINITY)
                                .desired_rows(4)
                                .code_editor()
                                .hint_text(
                                    r#"{ "benchmarkName": "My Benchmark", "rankCalculation": "generic-energy", "difficulties": [...] }"#,
                                ),
                        );
                    });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if theme::compact_action_button(
                        ui,
                        "Import & Save JSON",
                        theme::AUTOPLAY_GREEN,
                        !state.import_json_buf.trim().is_empty(),
                    )
                    .clicked()
                    {
                        actions.import_evxl_json = Some(state.import_json_buf.clone());
                    }
                    if let Some(ref err) = state.import_error {
                        ui.label(RichText::new(err).color(theme::PRIMARY_RED).size(11.0));
                    }
                });
            }
            ImportModalTab::KovaaksCatalog => {
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut state.catalog_search)
                            .desired_width(240.0)
                            .hint_text("Search KovaaK's benchmarks (name, author, scenario)..."),
                    );
                    if theme::compact_secondary_button(
                        ui,
                        if catalog_loading { "Loading..." } else { "Reload List" },
                        !catalog_loading,
                    )
                    .clicked()
                    {
                        actions.fetch_catalog = true;
                    }
                    theme::filter_chip(
                        ui,
                        "Group Difficulties",
                        &mut state.catalog_grouped,
                        theme::LOG_TEXT,
                    );
                    if let Some(list) = catalog {
                        ui.label(
                            RichText::new(format!("{} benchmarks available", list.len()))
                                .color(theme::TEXT_MUTED)
                                .size(11.0),
                        );
                    }
                });
                ui.add_space(4.0);
                if catalog_loading {
                    ui.label(
                        RichText::new("Downloading KovaaK's public benchmark catalog...")
                            .color(theme::TEXT_SECONDARY)
                            .size(11.5),
                    );
                } else if let Some(list) = catalog {
                    let q = state.catalog_search.trim().to_ascii_lowercase();
                    if state.catalog_grouped {
                        let grouped = group_kovaaks_catalog_benchmarks(list);
                        let matches: Vec<ProfileBenchmark> = grouped
                            .into_iter()
                            .filter(|p| {
                                q.is_empty()
                                    || p.benchmark_name.to_ascii_lowercase().contains(&q)
                                    || p.difficulties.iter().any(|d| {
                                        d.difficulty_name.to_ascii_lowercase().contains(&q)
                                    })
                            })
                            .take(30)
                            .collect();
                        egui::ScrollArea::vertical()
                            .id_salt("kovaaks_catalog_grouped_scroll")
                            .max_height(145.0)
                            .show(ui, |ui| {
                                for pack in matches {
                                    ui.horizontal(|ui| {
                                        ui.label(theme::bold_text(
                                            &pack.benchmark_name,
                                            11.5,
                                            theme::TEXT_PRIMARY,
                                        ));
                                        let diffs: Vec<&str> = pack
                                            .difficulties
                                            .iter()
                                            .map(|d| d.difficulty_name.as_str())
                                            .collect();
                                        ui.label(
                                            RichText::new(format!(
                                                "{} diff(s): {}",
                                                diffs.len(),
                                                diffs.join(", ")
                                            ))
                                            .color(theme::TEXT_MUTED)
                                            .size(10.8),
                                        );
                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            if theme::compact_secondary_button(ui, "+ Add Pack", true)
                                                .clicked()
                                            {
                                                actions.add_grouped_profile = Some(pack.clone());
                                            }
                                        });
                                    });
                                }
                            });
                    } else {
                        let matches: Vec<&KovaaksCatalogBenchmark> = list
                            .iter()
                            .filter(|b| {
                                q.is_empty()
                                    || b.name.to_ascii_lowercase().contains(&q)
                                    || b.author.to_ascii_lowercase().contains(&q)
                                    || b.scenarios
                                        .iter()
                                        .any(|s| s.to_ascii_lowercase().contains(&q))
                            })
                            .take(30)
                            .collect();
                        egui::ScrollArea::vertical()
                            .id_salt("kovaaks_catalog_list_scroll")
                            .max_height(145.0)
                            .show(ui, |ui| {
                                for b in matches {
                                    ui.horizontal(|ui| {
                                        ui.label(theme::bold_text(&b.name, 11.5, theme::TEXT_PRIMARY));
                                        ui.label(
                                            RichText::new(format!(
                                                "by {} · {} plays · {} scenarios",
                                                if b.author.is_empty() { "?" } else { &b.author },
                                                format_with_commas(b.play_count),
                                                b.scenarios.len()
                                            ))
                                            .color(theme::TEXT_MUTED)
                                            .size(10.8),
                                        );
                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            if theme::compact_secondary_button(ui, "+ Add", true)
                                                .clicked()
                                            {
                                                actions.add_catalog_benchmark = Some(b.clone());
                                            }
                                        });
                                    });
                                }
                            });
                    }
                } else {
                    ui.label(
                        RichText::new("Click Reload List to browse all 772 public KovaaK's benchmarks.")
                            .color(theme::TEXT_MUTED)
                            .size(11.0),
                    );
                }
            }
        }
    });
}

fn render_compare_friend_dropdown(
    ui: &mut egui::Ui,
    id_salt: &str,
    width: f32,
    tooltip: &str,
    available_friends: &[String],
    state: &mut BenchmarksViewState,
) {
    let is_placeholder = state.compare_friend.is_none();
    let cmp_text = state
        .compare_friend
        .clone()
        .unwrap_or_else(|| "Compare Friend".to_string());
    theme::select_dropdown(
        ui,
        id_salt,
        &cmp_text,
        false,
        is_placeholder,
        width,
        tooltip,
        164.0,
        |ui| {
            egui::ScrollArea::vertical()
                .id_salt((id_salt, "scroll"))
                .max_height(260.0)
                .show(ui, |ui| {
                    if theme::popup_menu_check_item(ui, "None", state.compare_friend.is_none(), true)
                        .clicked()
                    {
                        state.compare_friend = None;
                        ui.memory_mut(|m| m.close_popup());
                    }
                    for f in available_friends {
                        let sel = state.compare_friend.as_deref() == Some(f.as_str());
                        if theme::popup_menu_check_item(ui, f, sel, true).clicked() {
                            state.compare_friend = Some(f.clone());
                            ui.memory_mut(|m| m.close_popup());
                        }
                    }
                });
        },
    );
}

fn render_hero_summary(
    ui: &mut egui::Ui,
    ev: &EvaluatedBenchmark,
    available_friends: &[String],
    state: &mut BenchmarksViewState,
    actions: &mut BenchmarksActions,
) {
    let rank_col = hex_to_color32(&ev.overall_rank_color, theme::TEXT_PRIMARY);
    let rank_text_col = readable_on_dark(rank_col);
    let avail_w = ui.available_width();
    let single_row = avail_w >= 1060.0;
    const HERO_ROW_H: f32 = 52.0;

    let render_rank_and_energy = |ui: &mut egui::Ui| {
        // Custom-painted 52px Overall Rank pill with optically centered stacked labels so it
        // matches the exact height and centerline of the Energy summary & Best Next Push card.
        let top_galley = ui.painter().layout_no_wrap(
            "OVERALL RANK".to_string(),
            FontId::proportional(9.5),
            theme::TEXT_SECONDARY,
        );
        let rank_galley = ui.painter().layout_no_wrap(
            ev.overall_rank_name.clone(),
            FontId::new(16.0, theme::bold_family()),
            rank_text_col,
        );
        let pill_w = (top_galley.size().x.max(rank_galley.size().x) + 24.0).ceil();
        let (pill_rect, pill_resp) =
            ui.allocate_exact_size(Vec2::new(pill_w, HERO_ROW_H), Sense::hover());
        pill_resp.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::Label,
                true,
                format!("OVERALL RANK {}", ev.overall_rank_name),
            )
        });
        let painter = ui.painter();
        painter.rect(
            pill_rect,
            CornerRadius::same(4),
            Color32::from_rgba_unmultiplied(rank_col.r(), rank_col.g(), rank_col.b(), 42),
            Stroke::new(1.3_f32, rank_text_col),
            egui::StrokeKind::Inside,
        );
        let line_gap = 2.0;
        let stack_h = top_galley.size().y + line_gap + rank_galley.size().y;
        let stack_top = pill_rect.center().y - stack_h * 0.5;
        let top_h = top_galley.size().y;
        painter.galley(
            Pos2::new(pill_rect.left() + 12.0, stack_top),
            top_galley,
            theme::TEXT_SECONDARY,
        );
        painter.galley(
            Pos2::new(pill_rect.left() + 12.0, stack_top + top_h + line_gap),
            rank_galley,
            rank_text_col,
        );

        // Energy / Progress summary centered vertically inside the exact 52px hero height
        ui.allocate_ui_with_layout(
            Vec2::new(220.0, HERO_ROW_H),
            Layout::top_down(Align::LEFT),
            |ui| {
                ui.add_space(2.0);
                ui.spacing_mut().item_spacing.y = 4.0;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.label(theme::bold_text(
                        format!("{:.1} Energy", ev.overall_energy),
                        14.0,
                        theme::TEXT_PRIMARY,
                    ));
                    ui.label(
                        RichText::new(format!("[{}]", ev.calc_kind.label()))
                            .color(theme::TEXT_MUTED)
                            .size(10.8),
                    )
                    .on_hover_text(format!(
                        "Formula: {} ({})\n{}",
                        ev.calc_kind.label(),
                        ev.calc_raw,
                        ev.calc_kind.description()
                    ));
                });

                let bar_w = 190.0_f32;
                let (brect, _) = ui.allocate_exact_size(Vec2::new(bar_w, 7.0), Sense::hover());
                ui.painter()
                    .rect_filled(brect, CornerRadius::same(3), theme::SURFACE_COLOR);
                let fill_w =
                    (brect.width() * ev.overall_progress_to_next as f32).clamp(0.0, brect.width());
                if fill_w > 0.5 {
                    let frect = Rect::from_min_size(brect.min, Vec2::new(fill_w, brect.height()));
                    ui.painter()
                        .rect_filled(frect, CornerRadius::same(3), rank_col);
                }
                let next_lbl = match &ev.next_overall_rank_name {
                    Some(n) => format!("{:.0}% → {n}", ev.overall_progress_to_next * 100.0),
                    None => "Max tier reached".to_string(),
                };
                ui.label(RichText::new(next_lbl).color(theme::TEXT_SECONDARY).size(10.8));
            },
        );
    };

    let render_next_push = |ui: &mut egui::Ui, actions: &mut BenchmarksActions| {
        if let Some(top_idx) = ev.top_push_scenario_idx
            && let Some(top_sc) = ev.scenarios.get(top_idx)
        {
            let inner_h = HERO_ROW_H - 8.0; // 44px inner + 4px top/bottom margin = exact 52px
            Frame::new()
                .fill(theme::SURFACE_COLOR)
                .stroke(Stroke::new(1.0_f32, theme::BORDER_COLOR))
                .corner_radius(CornerRadius::same(4))
                .inner_margin(Margin::symmetric(10, 4))
                .show(ui, |ui| {
                    ui.set_min_height(inner_h);
                    ui.set_max_height(inner_h);
                    ui.horizontal_centered(|ui| {
                        ui.spacing_mut().item_spacing.x = 12.0;
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 1.0;
                            ui.label(theme::bold_text(
                                "BEST NEXT PUSH",
                                9.2,
                                theme::AUTOPLAY_GREEN,
                            ));
                            ui.label(theme::bold_text(&top_sc.name, 12.0, theme::TEXT_PRIMARY));
                            ui.label(
                                RichText::new(format!(
                                    "{} · Push {}",
                                    top_sc.potential.reason_tag,
                                    format_with_commas(top_sc.potential.score)
                                ))
                                .color(theme::TEXT_SECONDARY)
                                .size(10.5),
                            );
                        });
                        if theme::compact_play_button(ui, "Play", true)
                            .on_hover_text(format!("Launch '{}' in KovaaK's", top_sc.name))
                            .clicked()
                        {
                            actions.play_scenario = Some(top_sc.name.clone());
                        }
                    });
                });
        }
    };

    let render_friend_compare = |ui: &mut egui::Ui, state: &mut BenchmarksViewState| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let has_delta = ev.friend_name.is_some()
                && ev.friend_overall_energy.is_some()
                && ev.friend_overall_rank_name.is_some();
            if has_delta {
                ui.allocate_ui_with_layout(
                    Vec2::new(180.0, 44.0),
                    Layout::top_down(Align::RIGHT),
                    |ui| {
                        ui.spacing_mut().item_spacing.y = 3.0;
                        render_compare_friend_dropdown(
                            ui,
                            "bench_compare_friend_combo",
                            144.0,
                            "Compare against a friend on this benchmark",
                            available_friends,
                            state,
                        );
                        if let (Some(fname), Some(fe), Some(fr)) = (
                            &ev.friend_name,
                            ev.friend_overall_energy,
                            &ev.friend_overall_rank_name,
                        ) {
                            let delta = ev.overall_energy - fe;
                            let col = if delta >= 0.0 {
                                theme::AUTOPLAY_GREEN
                            } else {
                                theme::PRIMARY_RED
                            };
                            ui.label(
                                RichText::new(format!("vs {fname}: {fr} ({delta:+.1}E)"))
                                    .color(col)
                                    .size(10.8),
                            );
                        }
                    },
                );
            } else {
                render_compare_friend_dropdown(
                    ui,
                    "bench_compare_friend_combo",
                    144.0,
                    "Compare against a friend on this benchmark",
                    available_friends,
                    state,
                );
            }
        });
    };

    let inner_w = (avail_w - 26.0).max(200.0);
    Frame::new()
        .fill(theme::INPUT_BG)
        .stroke(Stroke::new(1.0_f32, theme::BORDER_COLOR))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.set_max_width(inner_w);
            if single_row {
                // Every sub-block is strictly 52px tall (top-anchored on exact 52px row) while
                // the right-aligned friend control centers vertically inside the same 52px band.
                ui.allocate_ui_with_layout(
                    Vec2::new(inner_w, HERO_ROW_H),
                    Layout::left_to_right(Align::TOP),
                    |ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(14.0, 0.0);
                        render_rank_and_energy(ui);
                        render_next_push(ui, actions);
                        render_friend_compare(ui, state);
                    },
                );
            } else {
                ui.allocate_ui_with_layout(
                    Vec2::new(inner_w, HERO_ROW_H),
                    Layout::left_to_right(Align::TOP),
                    |ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(12.0, 0.0);
                        render_rank_and_energy(ui);
                        render_friend_compare(ui, state);
                    },
                );
                if ev.top_push_scenario_idx.is_some() {
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        render_next_push(ui, actions);
                    });
                }
            }
        });
}

/// Slim 1-line pack summary bar shown on secondary single-pack sub-tabs (`Push Queue`,
/// `Rank History`, `Radar & Balance`) to preserve vertical budget for charts and lists.
fn render_slim_hero_strip(
    ui: &mut egui::Ui,
    ev: &EvaluatedBenchmark,
    available_friends: &[String],
    state: &mut BenchmarksViewState,
    actions: &mut BenchmarksActions,
) {
    let rank_col = hex_to_color32(&ev.overall_rank_color, theme::TEXT_PRIMARY);
    let rank_text_col = readable_on_dark(rank_col);
    let avail_w = ui.available_width();
    let inner_w = (avail_w - 22.0).max(200.0);
    let show_friend_delta_inline = inner_w >= 900.0;
    let name_max_w = (inner_w - if show_friend_delta_inline { 560.0 } else { 440.0 }).clamp(70.0, 260.0);
    Frame::new()
        .fill(theme::INPUT_BG)
        .stroke(Stroke::new(1.0_f32, theme::BORDER_COLOR))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.set_max_width(inner_w);
            theme::centered_row(ui, inner_w, theme::TOOLBAR_CONTROL_H, |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;

                // Compact overall rank badge (22px optically centered)
                theme::inline_badge(
                    ui,
                    &ev.overall_rank_name,
                    Color32::from_rgba_unmultiplied(rank_col.r(), rank_col.g(), rank_col.b(), 40),
                    rank_text_col,
                    rank_text_col,
                );

                ui.label(theme::bold_text(
                    format!("{:.1}E", ev.overall_energy),
                    12.0,
                    theme::TEXT_PRIMARY,
                ));
                let next_lbl = match &ev.next_overall_rank_name {
                    Some(n) => format!("{:.0}% → {n}", ev.overall_progress_to_next * 100.0),
                    None => "Max tier".to_string(),
                };
                ui.label(
                    RichText::new(next_lbl)
                        .color(theme::TEXT_SECONDARY)
                        .size(11.0),
                );

                if let Some(top_idx) = ev.top_push_scenario_idx
                    && let Some(top_sc) = ev.scenarios.get(top_idx)
                {
                    let (sep_r, _) = ui.allocate_exact_size(Vec2::new(1.0, 14.0), Sense::hover());
                    ui.painter().line_segment(
                        [
                            Pos2::new(sep_r.center().x, sep_r.top()),
                            Pos2::new(sep_r.center().x, sep_r.bottom()),
                        ],
                        Stroke::new(1.0_f32, theme::BORDER_COLOR),
                    );
                    ui.label(
                        RichText::new("Next Push:")
                            .color(theme::TEXT_MUTED)
                            .size(10.8),
                    );
                    ui.scope(|ui| {
                        ui.set_max_width(name_max_w);
                        ui.add(
                            egui::Label::new(theme::bold_text(
                                &top_sc.name,
                                11.4,
                                theme::TEXT_PRIMARY,
                            ))
                            .truncate(),
                        )
                        .on_hover_text(&top_sc.name);
                    });
                    if theme::compact_play_button(ui, "Play", true)
                        .on_hover_text(format!("Launch '{}' in KovaaK's", top_sc.name))
                        .clicked()
                    {
                        actions.play_scenario = Some(top_sc.name.clone());
                    }
                }

                // Keep Compare Friend accessible on Radar, History, and Push Queue — exact 26px height
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let friend_tip = match (&ev.friend_name, ev.friend_overall_energy) {
                        (Some(fname), Some(fe)) => {
                            format!("vs {fname} ({:+.1}E)", ev.overall_energy - fe)
                        }
                        _ => "Compare against a friend on this benchmark".to_string(),
                    };
                    render_compare_friend_dropdown(
                        ui,
                        "bench_slim_compare_friend_combo",
                        136.0,
                        &friend_tip,
                        available_friends,
                        state,
                    );
                    if show_friend_delta_inline
                        && let (Some(fname), Some(fe)) = (&ev.friend_name, ev.friend_overall_energy)
                    {
                        let delta = ev.overall_energy - fe;
                        let col = if delta >= 0.0 {
                            theme::AUTOPLAY_GREEN
                        } else {
                            theme::PRIMARY_RED
                        };
                        ui.label(
                            RichText::new(format!("vs {fname} ({delta:+.1}E)"))
                                .color(col)
                                .size(10.5),
                        );
                    }
                });
            });
        });
}

/// Slim 1-line cross-benchmark summary bar on `Easy Wins`, matching `render_slim_hero_strip`'s
/// exact height & visual cadence so switching tabs never causes an abrupt vertical collapse.
fn render_easy_wins_summary_strip(
    ui: &mut egui::Ui,
    opportunities: &BenchmarkOpportunityReport,
    active_pack_name: &str,
    state: &BenchmarksViewState,
    actions: &mut BenchmarksActions,
) {
    let active_mode = match state.benchmark_sort {
        BenchmarkSortMode::TotalPotential => BenchmarkSortMode::TotalPotential,
        _ => BenchmarkSortMode::EasyWins,
    };
    let synced_cnt = opportunities
        .difficulties
        .iter()
        .filter(|d| d.is_synced)
        .count();
    let est_cnt = opportunities
        .difficulties
        .iter()
        .filter(|d| !d.is_synced && d.catalog_estimated && d.total_global_potential > 0)
        .count();
    let total_cnt = opportunities.difficulties.len();

    let top_opp = opportunities
        .ordered_difficulty_indices(active_mode)
        .into_iter()
        .map(|i| &opportunities.difficulties[i])
        .find(|d| {
            (!state.easy_wins_only_synced || d.is_synced)
                && (d.is_synced || d.catalog_estimated || d.total_global_potential > 0)
        });

    let avail_w = ui.available_width();
    let inner_w = (avail_w - 22.0).max(200.0);
    let show_top_inline = inner_w >= 640.0;
    let show_pack_ctx = inner_w >= 980.0;
    let name_max_w = (inner_w - if show_pack_ctx { 600.0 } else { 440.0 }).clamp(80.0, 260.0);

    Frame::new()
        .fill(theme::INPUT_BG)
        .stroke(Stroke::new(1.0_f32, theme::BORDER_COLOR))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.set_max_width(inner_w);
            theme::centered_row(ui, inner_w, theme::TOOLBAR_CONTROL_H, |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;

                theme::inline_badge(
                    ui,
                    "All Packs",
                    theme::SEGMENT_ACTIVE_BG,
                    theme::SEGMENT_ACTIVE_BORDER,
                    theme::TEXT_PRIMARY,
                );
                ui.label(
                    RichText::new(format!(
                        "{synced_cnt} synced · {est_cnt} est · {total_cnt} difficulties"
                    ))
                    .color(theme::TEXT_SECONDARY)
                    .size(11.0),
                );

                if show_top_inline && let Some(top) = top_opp {
                    let (sep_r, _) = ui.allocate_exact_size(Vec2::new(1.0, 14.0), Sense::hover());
                    ui.painter().line_segment(
                        [
                            Pos2::new(sep_r.center().x, sep_r.top()),
                            Pos2::new(sep_r.center().x, sep_r.bottom()),
                        ],
                        Stroke::new(1.0_f32, theme::BORDER_COLOR),
                    );
                    let lead = match active_mode {
                        BenchmarkSortMode::TotalPotential => "Top Gain:",
                        _ => "Top Win:",
                    };
                    ui.label(RichText::new(lead).color(theme::TEXT_MUTED).size(10.8));
                    let target_lbl = top
                        .best_push_scenario
                        .as_deref()
                        .unwrap_or(top.benchmark_name.as_str());
                    ui.scope(|ui| {
                        ui.set_max_width(name_max_w);
                        ui.add(
                            egui::Label::new(theme::bold_text(
                                target_lbl,
                                11.4,
                                theme::TEXT_PRIMARY,
                            ))
                            .truncate(),
                        )
                        .on_hover_text(format!(
                            "{} {} — {}",
                            top.benchmark_name, top.difficulty_name, target_lbl
                        ));
                    });
                    if let Some(ref sc) = top.best_push_scenario
                        && theme::compact_play_button(ui, "Play", true)
                            .on_hover_text(format!("Launch '{sc}' in KovaaK's"))
                            .clicked()
                    {
                        actions.play_scenario = Some(sc.clone());
                    }
                }

                if show_pack_ctx {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("Selected: {active_pack_name}"))
                                .color(theme::TEXT_MUTED)
                                .size(10.8),
                        );
                    });
                }
            });
        });
}

fn render_sheet_table(
    ui: &mut egui::Ui,
    ev: &EvaluatedBenchmark,
    state: &mut BenchmarksViewState,
    actions: &mut BenchmarksActions,
) {
    let container_w = ui.available_width().max(320.0);
    let num_ranks = ev.ranks.len().max(1);
    let has_friend = ev.friend_name.is_some();

    // Responsive column widths strictly accounting for inner frame margins (12px), borders (2px),
    // and every 4px inter-column gap so narrow windows never push the outer card border off-screen.
    const FRAME_CHROME: f32 = 14.0;
    const COL_GAP: f32 = 4.0;
    let compact = container_w < 920.0;
    let w_cat = if compact { 64.0_f32 } else { 78.0_f32 };
    let w_act = if compact { 42.0_f32 } else { 44.0_f32 };
    let w_score = if compact { 62.0_f32 } else { 72.0_f32 };
    let w_pot = if compact { 42.0_f32 } else { 56.0_f32 };
    let w_energy = if compact { 46.0_f32 } else { 58.0_f32 };
    let w_friend = if has_friend {
        if compact { 58.0_f32 } else { 76.0_f32 }
    } else {
        0.0_f32
    };
    let num_cols = 6 + num_ranks + usize::from(has_friend);
    let total_gaps = (num_cols.saturating_sub(1)) as f32 * COL_GAP;
    let fixed_sum = w_cat + w_act + w_score + w_pot + w_energy + w_friend;
    let flex_avail = (container_w - FRAME_CHROME - total_gaps - fixed_sum).max(0.0);

    let min_name = if compact { 112.0_f32 } else { 135.0_f32 };
    let min_rank = if compact { 42.0_f32 } else { 46.0_f32 };
    let min_flex = min_name + min_rank * num_ranks as f32;

    let (w_name, w_rank_col) = if flex_avail >= min_flex {
        let ideal_name = (flex_avail * 0.40).clamp(min_name, 250.0);
        let max_name_for_ranks = (flex_avail - min_rank * num_ranks as f32).max(min_name);
        let name_w = ideal_name.min(max_name_for_ranks);
        let rank_w = ((flex_avail - name_w) / num_ranks as f32).clamp(min_rank, 118.0);
        (name_w, rank_w)
    } else {
        (min_name, min_rank)
    };
    let row_inner_w = (fixed_sum + w_name + w_rank_col * num_ranks as f32 + total_gaps)
        .max(container_w - FRAME_CHROME);
    let needs_hscroll = row_inner_w + FRAME_CHROME > container_w + 0.5;

    // Above-the-fold micro-hint so inline What-If score editing is immediately discoverable.
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(
                "Click any Score cell for What-If simulation · Crosshair inspects scenario",
            )
            .color(theme::TEXT_MUTED)
            .size(10.5),
        );
    });
    ui.add_space(3.0);

    let mut render_table_content = |ui: &mut egui::Ui| {
        ui.set_width(row_inner_w + FRAME_CHROME);
        // Table header bar
        Frame::new()
            .fill(theme::HEADER_ROW_BG)
            .stroke(Stroke::new(1.0_f32, theme::BORDER_COLOR))
            .corner_radius(CornerRadius {
                nw: 4,
                ne: 4,
                sw: 0,
                se: 0,
            })
            .inner_margin(Margin::symmetric(6, 5))
            .show(ui, |ui| {
                ui.set_width(row_inner_w);
                ui.set_max_width(row_inner_w);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = COL_GAP;
                    let (h_sub, _) = ui.allocate_exact_size(Vec2::new(w_cat, 16.0), Sense::hover());
                    ui.painter().with_clip_rect(h_sub).text(
                        Pos2::new(h_sub.left() + 7.0, h_sub.center().y),
                        Align2::LEFT_CENTER,
                        "Subcat",
                        FontId::new(10.5, theme::bold_family()),
                        theme::TEXT_MUTED,
                    );
                    let (h_act, _) = ui.allocate_exact_size(Vec2::new(w_act, 16.0), Sense::hover());
                    ui.painter().text(
                        h_act.center(),
                        Align2::CENTER_CENTER,
                        "Actions",
                        FontId::new(10.0, theme::bold_family()),
                        theme::TEXT_MUTED,
                    );
                    let (h_name, _) = ui.allocate_exact_size(Vec2::new(w_name, 16.0), Sense::hover());
                    ui.painter().with_clip_rect(h_name).text(
                        Pos2::new(h_name.left() + 2.0, h_name.center().y),
                        Align2::LEFT_CENTER,
                        "Scenario",
                        FontId::new(10.5, theme::bold_family()),
                        theme::TEXT_MUTED,
                    );
                    ui.add_sized([w_score, 16.0], egui::Label::new(theme::bold_text("Score", 10.5, theme::TEXT_MUTED)))
                        .on_hover_text("Click any score cell to simulate a What-If score");
                    ui.add_sized([w_pot, 16.0], egui::Label::new(theme::bold_text("Push", 10.5, theme::TEXT_MUTED)))
                        .on_hover_text("Benchmark push priority: expected Energy gain & rank-up impact per minute");
                    for r in &ev.ranks {
                        let rcol = readable_on_dark(hex_to_color32(&r.color, theme::TEXT_PRIMARY));
                        ui.add_sized(
                            [w_rank_col, 16.0],
                            egui::Label::new(theme::bold_text(&r.name, 10.5, rcol)).truncate(),
                        );
                    }
                    ui.add_sized([w_energy, 16.0], egui::Label::new(theme::bold_text("Energy", 10.5, theme::TEXT_MUTED)))
                        .on_hover_text("Subcategory energy score");
                    if has_friend {
                        ui.add_sized(
                            [w_friend, 16.0],
                            egui::Label::new(theme::bold_text("Friend", 10.5, theme::YELLOW)),
                        );
                    }
                });
            });

        // Subcategory index lookup for displaying subcategory energy once per group + linking continuation rows
        let mut sub_energy_info: HashMap<usize, (bool, f64, usize)> = HashMap::new();
        for (si, sub) in ev.subcategories.iter().enumerate() {
            for (pos, &sc_idx) in sub.scenario_indices.iter().enumerate() {
                sub_energy_info.insert(sc_idx, (pos == 0, sub.energy, si));
            }
        }

        let mut prev_cat = "";
        let mut prev_sub = "";
        for (row_i, sc) in ev.scenarios.iter().enumerate() {
            if !prev_cat.is_empty() {
                if prev_cat != sc.category_name {
                    ui.add_space(6.0);
                } else if prev_sub != sc.subcategory_name {
                    ui.add_space(3.0);
                }
            }
            prev_cat = &sc.category_name;
            prev_sub = &sc.subcategory_name;

            let row_bg = if row_i % 2 == 0 {
                theme::SURFACE_COLOR
            } else {
                theme::ROW_ALT_BG
            };
            let sub_col = hex_to_color32(&sc.subcategory_color, theme::LOG_TEXT);
            let cat_col = hex_to_color32(&sc.category_color, theme::BORDER_COLOR);

            Frame::new()
                .fill(row_bg)
                .stroke(Stroke::new(0.5_f32, theme::GRID_LINE))
                .inner_margin(Margin::symmetric(6, 4))
                .show(ui, |ui| {
                    ui.set_width(row_inner_w);
                    ui.set_max_width(row_inner_w);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = COL_GAP;

                        // Category/Subcategory pill cell
                        let (sub_rect, _) = ui.allocate_exact_size(Vec2::new(w_cat, 22.0), Sense::hover());
                        let bar = Rect::from_min_size(sub_rect.min, Vec2::new(3.5, sub_rect.height()));
                        ui.painter().rect_filled(bar, CornerRadius::same(1), cat_col);
                        ui.painter().with_clip_rect(sub_rect).text(
                            Pos2::new(sub_rect.left() + 7.0, sub_rect.center().y),
                            Align2::LEFT_CENTER,
                            &sc.subcategory_name,
                            FontId::proportional(10.8),
                            sub_col,
                        );

                    // Play + Inspect buttons
                    ui.allocate_ui_with_layout(
                        Vec2::new(w_act, 22.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 2.0;
                            if theme::play_icon_button(ui, 20.0)
                                .on_hover_text(format!("Play '{}' in KovaaK's", sc.name))
                                .clicked()
                            {
                                actions.play_scenario = Some(sc.name.clone());
                            }
                            if theme::inspect_icon_button(ui, 20.0)
                                .on_hover_text("Inspect in Tracker & Scenario Inspector")
                                .clicked()
                            {
                                actions.inspect_scenario = Some(sc.name.clone());
                            }
                        },
                    );

                    // Scenario Name (exact fixed column width so every column aligns pixel-perfectly)
                    let (nrect, name_resp) =
                        ui.allocate_exact_size(Vec2::new(w_name, 22.0), Sense::hover());
                    ui.painter().with_clip_rect(nrect).text(
                        Pos2::new(nrect.left() + 2.0, nrect.center().y),
                        Align2::LEFT_CENTER,
                        &sc.name,
                        FontId::proportional(11.5),
                        theme::TEXT_PRIMARY,
                    );
                    let mut name_tip = format!(
                        "{} ({} / {})\nScore: {} ({})\nRank: {} · Energy: {:.1}",
                        sc.name,
                        sc.category_name,
                        sc.subcategory_name,
                        fmt_score(sc.score),
                        sc.source.label(),
                        sc.rank_name,
                        sc.energy
                    );
                    if let Some(gp) = sc.global_potential {
                        name_tip.push_str(&format!(
                            "\nClimb Score: {} · Local runs: {}",
                            format_with_commas(gp),
                            sc.local_runs
                        ));
                    }
                    name_resp.on_hover_text(name_tip);

                    // Click-to-edit What-If Score cell
                    let is_editing = state.editing_scenario.as_deref() == Some(sc.name.as_str());
                    if is_editing {
                        let edit_id = ui.make_persistent_id(("bench_what_if_edit", &sc.name));
                        let just_started = state.editing_just_started;
                        if just_started {
                            ui.ctx().memory_mut(|m| m.request_focus(edit_id));
                            let mut te_state =
                                egui::TextEdit::load_state(ui.ctx(), edit_id).unwrap_or_default();
                            let char_len = state.edit_buf.chars().count();
                            te_state.cursor.set_char_range(Some(
                                egui::text::CCursorRange::two(
                                    egui::text::CCursor::new(0),
                                    egui::text::CCursor::new(char_len),
                                ),
                            ));
                            te_state.store(ui.ctx(), edit_id);
                            state.editing_just_started = false;
                        }
                        let resp = ui
                            .scope(|ui| {
                                ui.visuals_mut().selection.stroke =
                                    Stroke::new(1.5_f32, theme::ORANGE);
                                ui.visuals_mut().selection.bg_fill =
                                    Color32::from_rgba_unmultiplied(245, 166, 35, 85);
                                ui.add_sized(
                                    [w_score, 22.0],
                                    egui::TextEdit::singleline(&mut state.edit_buf)
                                        .id(edit_id)
                                        .font(FontId::new(11.5, theme::bold_family()))
                                        .text_color(theme::TEXT_PRIMARY)
                                        .horizontal_align(Align::Center)
                                        .margin(Margin::symmetric(4, 2)),
                                )
                            })
                            .inner
                            .on_hover_text("Type a score · Enter to simulate · Esc to cancel");
                        // Crisp amber ring so active What-If input is unmistakable at a glance.
                        ui.painter().rect_stroke(
                            resp.rect,
                            CornerRadius::same(3),
                            Stroke::new(1.5_f32, theme::ORANGE),
                            egui::StrokeKind::Inside,
                        );
                        let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                        let esc = ui.input(|i| i.key_pressed(egui::Key::Escape));
                        if esc {
                            state.editing_scenario = None;
                            state.editing_just_started = false;
                        } else if enter || (!just_started && resp.lost_focus()) {
                            let trimmed = state.edit_buf.trim();
                            if trimmed.is_empty() {
                                state.what_if_overrides.remove(&sc.name);
                            } else if let Ok(v) = trimmed.replace(',', "").parse::<f64>()
                                && v.is_finite()
                                && v >= 0.0
                            {
                                state.what_if_overrides.insert(sc.name.clone(), v);
                            }
                            state.editing_scenario = None;
                            state.editing_just_started = false;
                        }
                    } else {
                        let score_col = match sc.source {
                            crate::benchmarks::ScoreSource::WhatIf => theme::ORANGE,
                            crate::benchmarks::ScoreSource::LocalCsv => theme::AUTOPLAY_GREEN,
                            crate::benchmarks::ScoreSource::None => theme::TEXT_MUTED,
                            _ => theme::TEXT_PRIMARY,
                        };
                        let (srect, sresp) =
                            ui.allocate_exact_size(Vec2::new(w_score, 22.0), Sense::click());
                        sresp.widget_info(|| {
                            egui::WidgetInfo::labeled(
                                egui::WidgetType::Button,
                                true,
                                format!("Edit {} score", sc.name),
                            )
                        });
                        let shover = sresp.hovered();
                        if shover {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        let sborder = if sc.source == crate::benchmarks::ScoreSource::WhatIf {
                            theme::ORANGE
                        } else if shover {
                            theme::ROW_SELECT_BORDER
                        } else {
                            theme::BORDER_COLOR
                        };
                        let sfill = if shover {
                            theme::SURFACE_HOVER
                        } else {
                            theme::INPUT_BG
                        };
                        ui.painter().rect(
                            srect,
                            CornerRadius::same(3),
                            sfill,
                            Stroke::new(if shover { 1.0_f32 } else { 0.8_f32 }, sborder),
                            egui::StrokeKind::Inside,
                        );
                        let score_center = if shover {
                            Pos2::new(srect.center().x - 5.0, srect.center().y)
                        } else {
                            srect.center()
                        };
                        ui.painter().text(
                            score_center,
                            Align2::CENTER_CENTER,
                            fmt_score(sc.score),
                            FontId::new(11.5, theme::bold_family()),
                            score_col,
                        );
                        if shover {
                            theme::paint_edit_pencil(
                                ui.painter(),
                                Pos2::new(srect.right() - 8.5, srect.center().y),
                                9.5,
                                theme::TEXT_SECONDARY,
                            );
                        }
                        let btn = sresp.on_hover_text(format!(
                            "Source: {}\nClick to edit score locally (What-If simulation). Clear to reset.",
                            sc.source.label()
                        ));
                        if btn.clicked() {
                            state.editing_scenario = Some(sc.name.clone());
                            state.editing_just_started = true;
                            state.edit_buf = if sc.score > 0.0 {
                                format!("{:.1}", sc.score)
                            } else {
                                String::new()
                            };
                        }
                    }

                    // Benchmark Potential badge
                    let pot = sc.potential.score;
                    let pot_col = if sc.potential.unblocks_overall_rank || sc.potential.unblocks_complete {
                        theme::AUTOPLAY_GREEN
                    } else if pot >= 300 {
                        theme::YELLOW
                    } else if pot >= 120 {
                        theme::LOG_TEXT
                    } else {
                        theme::TEXT_MUTED
                    };
                    let (prect, presp) = ui.allocate_exact_size(Vec2::new(w_pot, 22.0), Sense::hover());
                    ui.painter().text(
                        prect.center(),
                        Align2::CENTER_CENTER,
                        if pot > 0 {
                            format_with_commas(pot)
                        } else {
                            "—".to_string()
                        },
                        FontId::new(11.0, theme::bold_family()),
                        pot_col,
                    );
                    presp.on_hover_text(format!(
                        "Benchmark Potential: {}\n{}\nMarginal Overall Energy: +{:.1}\nEst. hit probability: {:.0}%",
                        format_with_commas(pot),
                        sc.potential.reason_tag,
                        sc.potential.marginal_energy,
                        sc.potential.hit_prob * 100.0
                    ));

                    // Rank threshold progress bar cells
                    for (ri, rmeta) in ev.ranks.iter().enumerate() {
                        let threshold = sc.rank_maxes.get(ri).copied().unwrap_or(0.0);
                        let fill = sc.tier_fills.get(ri).copied().unwrap_or(0.0);
                        let rcol = hex_to_color32(&rmeta.color, theme::LOG_TEXT);
                        let (trect, tresp) =
                            ui.allocate_exact_size(Vec2::new(w_rank_col, 22.0), Sense::hover());

                        ui.painter()
                            .rect_filled(trect, CornerRadius::same(2), theme::INPUT_BG);
                        let achieved = fill >= 0.999;
                        let in_progress = fill > 0.001 && !achieved;
                        if achieved {
                            ui.painter().rect_filled(
                                trect,
                                CornerRadius::same(2),
                                Color32::from_rgba_unmultiplied(rcol.r(), rcol.g(), rcol.b(), 192),
                            );
                        } else if in_progress {
                            // Soft whole-cell tint + crisp 4px bottom progress bar so centered
                            // threshold digits never straddle a vertical fill seam.
                            ui.painter().rect_filled(
                                trect,
                                CornerRadius::same(2),
                                Color32::from_rgba_unmultiplied(rcol.r(), rcol.g(), rcol.b(), 28),
                            );
                            let strip_h = 4.0_f32;
                            let track_rect = Rect::from_min_max(
                                Pos2::new(trect.left() + 1.0, trect.bottom() - strip_h - 1.0),
                                Pos2::new(trect.right() - 1.0, trect.bottom() - 1.0),
                            );
                            ui.painter().rect_filled(
                                track_rect,
                                CornerRadius::same(1),
                                Color32::from_rgba_unmultiplied(20, 20, 28, 120),
                            );
                            let fw = (track_rect.width() * fill as f32).clamp(3.0, track_rect.width());
                            let bar_rect =
                                Rect::from_min_size(track_rect.min, Vec2::new(fw, track_rect.height()));
                            ui.painter().rect_filled(
                                bar_rect,
                                CornerRadius::same(1),
                                Color32::from_rgba_unmultiplied(rcol.r(), rcol.g(), rcol.b(), 225),
                            );
                        }
                        let border_stroke = if in_progress {
                            Stroke::new(0.8_f32, Color32::from_rgba_unmultiplied(rcol.r(), rcol.g(), rcol.b(), 110))
                        } else {
                            Stroke::new(0.6_f32, theme::BORDER_COLOR)
                        };
                        ui.painter().rect_stroke(
                            trect,
                            CornerRadius::same(2),
                            border_stroke,
                            egui::StrokeKind::Inside,
                        );

                        let txt_col = if achieved {
                            theme::ink_on_accent(rcol)
                        } else if in_progress {
                            theme::TEXT_PRIMARY
                        } else {
                            theme::TEXT_SECONDARY
                        };
                        let txt_center = if in_progress {
                            Pos2::new(trect.center().x, trect.center().y - 1.5)
                        } else {
                            trect.center()
                        };
                        ui.painter().text(
                            txt_center,
                            Align2::CENTER_CENTER,
                            fmt_threshold(threshold),
                            FontId::proportional(10.8),
                            txt_col,
                        );
                        tresp.on_hover_text(format!(
                            "{}: {} ({:.0}% filled)",
                            rmeta.name,
                            fmt_score(threshold),
                            fill * 100.0
                        ));
                    }

                    // Subcategory energy cell: bold value on row 1, quiet connector rail on pair continuation rows
                    let (erect, eresp) =
                        ui.allocate_exact_size(Vec2::new(w_energy, 22.0), Sense::hover());
                    if let Some(&(is_first, sub_e, _)) = sub_energy_info.get(&sc.index) {
                        if is_first {
                            ui.painter().text(
                                erect.center(),
                                Align2::CENTER_CENTER,
                                format!("{sub_e:.0}"),
                                FontId::new(11.0, theme::bold_family()),
                                theme::TEXT_PRIMARY,
                            );
                            eresp.on_hover_text(format!(
                                "{} subcategory Energy: {:.1}E (shared across scenarios in this subcategory)",
                                sc.subcategory_name, sub_e
                            ));
                        } else {
                            let cx = erect.center().x;
                            let rail_stroke = Stroke::new(1.2_f32, theme::BORDER_COLOR);
                            ui.painter().line_segment(
                                [Pos2::new(cx, erect.top() + 2.0), Pos2::new(cx, erect.center().y)],
                                rail_stroke,
                            );
                            ui.painter().line_segment(
                                [
                                    Pos2::new(cx - 4.0, erect.center().y),
                                    Pos2::new(cx + 4.0, erect.center().y),
                                ],
                                rail_stroke,
                            );
                            eresp.on_hover_text(format!(
                                "Shares {} subcategory Energy ({:.1}E) with row above",
                                sc.subcategory_name, sub_e
                            ));
                        }
                    }

                    // Optional Friend comparison delta cell
                    if has_friend {
                        let (frect, fresp) =
                            ui.allocate_exact_size(Vec2::new(w_friend, 22.0), Sense::hover());
                        if let Some(fs) = sc.friend_score {
                            let diff = sc.score - fs;
                            let fcol = if diff >= 0.0 {
                                theme::AUTOPLAY_GREEN
                            } else {
                                theme::PRIMARY_RED
                            };
                            ui.painter().text(
                                frect.center(),
                                Align2::CENTER_CENTER,
                                format!("{diff:+.1}"),
                                FontId::proportional(10.8),
                                fcol,
                            );
                            fresp.on_hover_text(format!(
                                "{}: {} (You {:+.1})",
                                ev.friend_name.as_deref().unwrap_or("Friend"),
                                fmt_score(fs),
                                diff
                            ));
                        } else {
                            ui.painter().text(
                                frect.center(),
                                Align2::CENTER_CENTER,
                                "—",
                                FontId::proportional(10.8),
                                theme::TEXT_MUTED,
                            );
                        }
                    }
                });
            });
        }
    };

    if needs_hscroll {
        egui::ScrollArea::horizontal()
            .id_salt("bench_sheet_hscroll")
            .max_width(container_w)
            .show(ui, render_table_content);
    } else {
        render_table_content(ui);
    }
    ui.add_space(6.0);
}

fn render_potential_queue(
    ui: &mut egui::Ui,
    ev: &EvaluatedBenchmark,
    benchmark_boost: f64,
    state: &mut BenchmarksViewState,
    actions: &mut BenchmarksActions,
) {
    card_frame().show(ui, |ui| {
        let hdr_w = ui.available_width();
        ui.set_width(hdr_w);
        let render_boost_ctrl = |ui: &mut egui::Ui, actions: &mut BenchmarksActions| {
            let mut boost_idx = if (benchmark_boost - 1.0).abs() < 0.05 {
                3usize
            } else if (benchmark_boost - 0.5).abs() < 0.05 {
                2usize
            } else if (benchmark_boost - 0.25).abs() < 0.05 {
                1usize
            } else {
                0usize
            };
            let boost_opts: &[(usize, &str, Color32)] = &[
                (0, "Off", theme::NEUTRAL_ACCENT),
                (1, "25%", theme::NEUTRAL_ACCENT),
                (2, "50%", theme::NEUTRAL_ACCENT),
                (3, "100%", theme::NEUTRAL_ACCENT),
            ];
            if theme::segmented_control(ui, boost_opts, &mut boost_idx, true) {
                let next_val = match boost_idx {
                    1 => 0.25,
                    2 => 0.5,
                    3 => 1.0,
                    _ => 0.0,
                };
                actions.set_benchmark_boost = Some(next_val);
            }
            ui.label(
                RichText::new("Main Tracker Boost:")
                    .color(theme::TEXT_MUTED)
                    .size(10.8),
            )
            .on_hover_text(
                "Blend active-benchmark push priority into Tracker Climb Score & Global Autoplay",
            );
        };
        if hdr_w >= 540.0 {
            theme::centered_row(ui, hdr_w, theme::TOOLBAR_CONTROL_H, |ui| {
                ui.label(theme::bold_text(
                    "Benchmark Push Queue",
                    13.0,
                    theme::TEXT_PRIMARY,
                ));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    render_boost_ctrl(ui, actions);
                });
            });
        } else {
            ui.horizontal_wrapped(|ui| {
                ui.label(theme::bold_text(
                    "Benchmark Push Queue",
                    13.0,
                    theme::TEXT_PRIMARY,
                ));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    render_boost_ctrl(ui, actions);
                });
            });
        }
        ui.add_space(2.0);
        ui.label(
            RichText::new(
                "Ranked by expected Energy gain and rank-up impact per minute, combining your recent runs, skill curve, readiness, and plateau decay.",
            )
            .color(theme::TEXT_SECONDARY)
            .size(11.0),
        );
    });
    ui.add_space(6.0);

    let mut ordered: Vec<usize> = (0..ev.scenarios.len()).collect();
    ordered.sort_by(|&a, &b| {
        let sa = &ev.scenarios[a];
        let sb = &ev.scenarios[b];
        sb.potential
            .score
            .cmp(&sa.potential.score)
            .then_with(|| sb.potential.marginal_energy.total_cmp(&sa.potential.marginal_energy))
            .then_with(|| a.cmp(&b))
    });

    if !ordered.is_empty() {
        state.selected_push_idx = state.selected_push_idx.min(ordered.len() - 1);
        let wants_kbd = ui.ctx().wants_keyboard_input();
        if !wants_kbd {
            let (up, down, enter) = ui.ctx().input(|i| {
                let plain = !i.modifiers.command && !i.modifiers.alt;
                (
                    plain && i.key_pressed(egui::Key::ArrowUp),
                    plain && i.key_pressed(egui::Key::ArrowDown),
                    plain && i.key_pressed(egui::Key::Enter),
                )
            });
            if down {
                state.selected_push_idx = (state.selected_push_idx + 1).min(ordered.len() - 1);
            } else if up {
                state.selected_push_idx = state.selected_push_idx.saturating_sub(1);
            } else if enter
                && let Some(&sel_sc_idx) = ordered.get(state.selected_push_idx)
            {
                actions.play_scenario = Some(ev.scenarios[sel_sc_idx].name.clone());
            }
        }
    }

    for (rank_pos, &idx) in ordered.iter().enumerate() {
        let sc = &ev.scenarios[idx];
        let p = &sc.potential;
        let is_selected = rank_pos == state.selected_push_idx;
        let row_bg = if is_selected {
            theme::ROW_SELECT_BG
        } else if rank_pos % 2 == 0 {
            theme::SURFACE_COLOR
        } else {
            theme::ROW_ALT_BG
        };
        let row_border = if is_selected {
            theme::ROW_SELECT_BORDER
        } else {
            theme::BORDER_COLOR
        };
        let accent = if p.unblocks_overall_rank || p.unblocks_complete {
            theme::AUTOPLAY_GREEN
        } else if p.score >= 300 {
            theme::YELLOW
        } else {
            theme::LOG_TEXT
        };

        let frame_resp = Frame::new()
            .fill(row_bg)
            .stroke(Stroke::new(if is_selected { 1.0_f32 } else { 0.8_f32 }, row_border))
            .corner_radius(CornerRadius::same(4))
            .inner_margin(Margin::symmetric(10, 6))
            .show(ui, |ui| {
                let row_w = ui.available_width();
                ui.set_width(row_w);
                theme::centered_row(ui, row_w, 36.0, |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.add_sized(
                        [26.0, 22.0],
                        egui::Label::new(theme::bold_text(
                            format!("#{}", rank_pos + 1),
                            12.0,
                            theme::TEXT_MUTED,
                        )),
                    );
                    if theme::play_icon_button(ui, 22.0)
                        .on_hover_text(format!("Launch '{}' in KovaaK's", sc.name))
                        .clicked()
                    {
                        state.selected_push_idx = rank_pos;
                        actions.play_scenario = Some(sc.name.clone());
                    }
                    ui.add_space(2.0);

                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.horizontal(|ui| {
                            ui.label(theme::bold_text(&sc.name, 12.5, theme::TEXT_PRIMARY));
                            ui.label(
                                RichText::new(format!(
                                    "{} / {}",
                                    sc.category_name, sc.subcategory_name
                                ))
                                .color(theme::TEXT_MUTED)
                                .size(10.8),
                            );
                        });
                        let target_str = match (&p.next_rank_name, p.next_threshold, p.gap_to_next) {
                            (Some(nr), Some(nt), Some(g)) => format!(
                                "{} → {} {} (need +{:.1})",
                                fmt_score(sc.score),
                                nr,
                                fmt_score(nt),
                                g
                            ),
                            _ => fmt_score(sc.score),
                        };
                        ui.label(
                            RichText::new(format!(
                                "{target_str} · Hit {:.0}% · ΔE +{:.1} · ~{:.0}s/run",
                                p.hit_prob * 100.0,
                                p.marginal_energy,
                                p.duration_secs
                            ))
                            .color(theme::TEXT_SECONDARY)
                            .size(11.0),
                        );
                    });

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if theme::compact_secondary_button(ui, "Inspect", true)
                            .on_hover_text("Open in Tracker & Potential Inspector")
                            .clicked()
                        {
                            state.selected_push_idx = rank_pos;
                            actions.inspect_scenario = Some(sc.name.clone());
                        }
                        ui.add_space(10.0);
                        ui.allocate_ui_with_layout(
                            Vec2::new(210.0, 32.0),
                            Layout::top_down(Align::RIGHT),
                            |ui| {
                                ui.spacing_mut().item_spacing.y = 1.5;
                                ui.label(theme::bold_text(
                                    format!("Push {}", format_with_commas(p.score)),
                                    13.0,
                                    accent,
                                ));
                                ui.label(RichText::new(&p.reason_tag).color(accent).size(10.5));
                            },
                        );
                    });
                });
            });
        let row_click = ui.interact(
            frame_resp.response.rect,
            ui.id().with(("push_queue_row", rank_pos)),
            Sense::click(),
        );
        if row_click.clicked() {
            state.selected_push_idx = rank_pos;
        }
        ui.add_space(4.0);
    }
}

fn render_easy_wins_view(
    ui: &mut egui::Ui,
    opportunities: &BenchmarkOpportunityReport,
    sync_in_progress: bool,
    state: &mut BenchmarksViewState,
    actions: &mut BenchmarksActions,
) {
    let active_mode = match state.benchmark_sort {
        BenchmarkSortMode::TotalPotential => BenchmarkSortMode::TotalPotential,
        _ => BenchmarkSortMode::EasyWins,
    };
    let ordered_all = opportunities.ordered_difficulty_indices(active_mode);

    // Subtle 1-line mode micro-hint matching Sheet's caption style (controls & counts live in the
    // stable Row 2 toolbar and Row 3 summary strip above).
    let subtitle = match active_mode {
        BenchmarkSortMode::EasyWins => {
            "Ranked by fastest rank-up unblocks, hit chance, and top-3 push priority across all benchmarks"
        }
        _ => {
            "Ranked by summed Climb Score across scenarios — exact for synced packs and catalog-estimated for unsynced packs"
        }
    };
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(subtitle)
                .color(theme::TEXT_MUTED)
                .size(10.5),
        );
    });
    ui.add_space(4.0);

    let visible: Vec<usize> = ordered_all
        .into_iter()
        .filter(|&i| {
            let d = &opportunities.difficulties[i];
            if state.easy_wins_only_synced && !d.is_synced {
                return false;
            }
            d.is_synced || d.catalog_estimated || d.total_global_potential > 0
        })
        .take(40)
        .collect();

    if visible.is_empty() {
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical_centered(|ui| {
                ui.add_space(20.0);
                ui.label(
                    RichText::new(if state.easy_wins_only_synced {
                        "No synced benchmarks yet. Turn off 'Synced Only' or click Sync to populate exact rankings."
                    } else {
                        "Sync a benchmark or load KovaaK's catalog to compute cross-benchmark Easy Wins & Total Potential."
                    })
                    .color(theme::TEXT_SECONDARY)
                    .size(12.0),
                );
                ui.add_space(20.0);
            });
        });
        return;
    }

    state.selected_easy_win_idx = state.selected_easy_win_idx.min(visible.len() - 1);
    if !ui.ctx().wants_keyboard_input() {
        let (up, down, enter) = ui.ctx().input(|i| {
            let plain = !i.modifiers.command && !i.modifiers.alt;
            (
                plain && i.key_pressed(egui::Key::ArrowUp),
                plain && i.key_pressed(egui::Key::ArrowDown),
                plain && i.key_pressed(egui::Key::Enter),
            )
        });
        if down {
            state.selected_easy_win_idx = (state.selected_easy_win_idx + 1).min(visible.len() - 1);
        } else if up {
            state.selected_easy_win_idx = state.selected_easy_win_idx.saturating_sub(1);
        } else if enter
            && let Some(&sel_idx) = visible.get(state.selected_easy_win_idx)
        {
            let opp = &opportunities.difficulties[sel_idx];
            if let Some(ref sc) = opp.best_push_scenario {
                actions.play_scenario = Some(sc.clone());
            } else {
                actions.select_benchmark_diff = Some((
                    opp.profile_idx,
                    opp.difficulty_idx,
                    Some(BenchmarkSubTab::Potential),
                ));
            }
        }
    }

    for (rank_pos, idx) in visible.into_iter().enumerate() {
        let opp = &opportunities.difficulties[idx];
        let is_active = opp.profile_idx == state.selected_benchmark_idx
            && opp.difficulty_idx == state.selected_difficulty_idx;
        let is_kbd_sel = rank_pos == state.selected_easy_win_idx;
        let row_bg = if is_active || is_kbd_sel {
            theme::ROW_SELECT_BG
        } else if rank_pos % 2 == 0 {
            theme::SURFACE_COLOR
        } else {
            theme::ROW_ALT_BG
        };
        let border_col = if is_active || is_kbd_sel {
            theme::ROW_SELECT_BORDER
        } else {
            theme::BORDER_COLOR
        };
        let diff_accent = readable_on_dark(hex_to_color32(&opp.accent_color, theme::LOG_TEXT));
        let rank_col = readable_on_dark(hex_to_color32(&opp.overall_rank_color, theme::TEXT_MUTED));
        let score_col = match active_mode {
            BenchmarkSortMode::TotalPotential => {
                if opp.total_global_potential >= 10_000 {
                    theme::AUTOPLAY_GREEN
                } else if opp.total_global_potential > 0 {
                    theme::YELLOW
                } else {
                    theme::TEXT_MUTED
                }
            }
            _ => {
                if opp.unblocks_overall_rank || opp.unblocks_complete {
                    theme::AUTOPLAY_GREEN
                } else if opp.easy_win_score >= 300 {
                    theme::YELLOW
                } else if opp.easy_win_score > 0 {
                    theme::LOG_TEXT
                } else {
                    theme::TEXT_MUTED
                }
            }
        };

        Frame::new()
            .fill(row_bg)
            .stroke(Stroke::new(if is_active { 1.2_f32 } else { 0.8_f32 }, border_col))
            .corner_radius(CornerRadius::same(4))
            .inner_margin(Margin::symmetric(10, 7))
            .show(ui, |ui| {
                let row_w = ui.available_width().max(480.0);
                ui.set_width(row_w);
                let right_reserve = if opp.is_synced { 262.0 } else { 318.0 };
                let left_w = (row_w - 66.0 - right_reserve).max(160.0);
                theme::centered_row(ui, row_w, 36.0, |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let rank_num_col = if rank_pos == 0 {
                        theme::AUTOPLAY_GREEN
                    } else {
                        theme::TEXT_MUTED
                    };
                    ui.add_sized(
                        [26.0, 22.0],
                        egui::Label::new(theme::bold_text(
                            format!("#{}", rank_pos + 1),
                            12.0,
                            rank_num_col,
                        )),
                    );

                    if let Some(ref sc_name) = opp.best_push_scenario {
                        if theme::play_icon_button(ui, 22.0)
                            .on_hover_text(format!("Play top push scenario '{sc_name}' in KovaaK's"))
                            .clicked()
                        {
                            actions.play_scenario = Some(sc_name.clone());
                        }
                    } else {
                        ui.add_space(22.0);
                    }

                    ui.allocate_ui_with_layout(
                        Vec2::new(left_w, 34.0),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            ui.set_max_width(left_w);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                ui.label(theme::bold_text(
                                    &opp.benchmark_name,
                                    12.4,
                                    theme::TEXT_PRIMARY,
                                ));
                                ui.label(theme::bold_text(&opp.difficulty_name, 11.4, diff_accent));
                                if opp.is_synced {
                                    let status_str = if let Some(ref nr) = opp.next_overall_rank_name
                                    {
                                        format!(
                                            "·  {} ({:.0}% → {nr})",
                                            opp.overall_rank_name,
                                            (opp.overall_progress_to_next * 100.0).clamp(0.0, 100.0)
                                        )
                                    } else {
                                        format!("·  {}", opp.overall_rank_name)
                                    };
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(status_str).color(rank_col).size(10.8),
                                        )
                                        .truncate(),
                                    );
                                } else {
                                    ui.label(
                                        RichText::new("·  Catalog Est.")
                                            .color(theme::TEXT_MUTED)
                                            .size(10.5),
                                    );
                                }
                                if is_active {
                                    Frame::new()
                                        .fill(theme::SEGMENT_ACTIVE_BG)
                                        .stroke(Stroke::new(0.8_f32, theme::SEGMENT_ACTIVE_BORDER))
                                        .corner_radius(CornerRadius::same(3))
                                        .inner_margin(Margin::symmetric(5, 1))
                                        .show(ui, |ui| {
                                            ui.label(theme::bold_text(
                                                "Active",
                                                9.8,
                                                theme::TEXT_PRIMARY,
                                            ));
                                        });
                                }
                            });

                            let mut detail = format!(
                                "Pack Gain +{} pts (avg +{}) · {}/{} unplayed",
                                format_with_commas(opp.total_global_potential),
                                format_with_commas(opp.avg_global_potential),
                                opp.unplayed_count,
                                opp.scenario_count
                            );
                            if let Some(ref sc) = opp.best_push_scenario {
                                if opp.is_synced && opp.best_hit_prob > 0.0 {
                                    detail.push_str(&format!(
                                        " · Push: {sc} ({:.0}%)",
                                        opp.best_hit_prob * 100.0
                                    ));
                                } else {
                                    detail.push_str(&format!(" · Top: {sc}"));
                                }
                            }
                            ui.add(
                                egui::Label::new(
                                    RichText::new(detail)
                                        .color(theme::TEXT_SECONDARY)
                                        .size(10.8),
                                )
                                .truncate(),
                            );
                        },
                    );

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        if opp.is_synced {
                            if theme::compact_secondary_button(ui, "Open", true)
                                .on_hover_text(format!(
                                    "Switch to {} {} Push Queue",
                                    opp.benchmark_name, opp.difficulty_name
                                ))
                                .clicked()
                            {
                                actions.select_benchmark_diff = Some((
                                    opp.profile_idx,
                                    opp.difficulty_idx,
                                    Some(BenchmarkSubTab::Potential),
                                ));
                            }
                        } else {
                            if theme::compact_secondary_button(ui, "Sync", !sync_in_progress)
                                .on_hover_text(format!(
                                    "Fetch exact thresholds for {} {} (#{}) from KovaaK's API",
                                    opp.benchmark_name, opp.difficulty_name, opp.benchmark_id
                                ))
                                .clicked()
                            {
                                actions.sync_benchmark_ids.push(opp.benchmark_id);
                            }
                            if theme::compact_secondary_button(ui, "Open", true)
                                .on_hover_text("Select this benchmark difficulty")
                                .clicked()
                            {
                                actions.select_benchmark_diff = Some((
                                    opp.profile_idx,
                                    opp.difficulty_idx,
                                    Some(BenchmarkSubTab::Sheet),
                                ));
                            }
                        }

                        ui.add_space(6.0);
                        ui.allocate_ui_with_layout(
                            Vec2::new(192.0, 32.0),
                            Layout::top_down(Align::RIGHT),
                            |ui| {
                                let headline = match active_mode {
                                    BenchmarkSortMode::TotalPotential => format!(
                                        "+{} pts",
                                        format_with_commas(opp.total_global_potential)
                                    ),
                                    _ => {
                                        if opp.is_synced {
                                            format!(
                                                "Easy {}",
                                                format_with_commas(opp.easy_win_score)
                                            )
                                        } else {
                                            format!(
                                                "Est. {}",
                                                format_with_commas(opp.easy_win_score)
                                            )
                                        }
                                    }
                                };
                                ui.label(theme::bold_text(headline, 12.6, score_col));
                                let sub_str = match active_mode {
                                    BenchmarkSortMode::TotalPotential => {
                                        if opp.unblocks_overall_rank || opp.unblocks_complete {
                                            opp.summary_badge.clone()
                                        } else if !opp.is_synced && opp.catalog_estimated {
                                            format!(
                                                "Catalog est. · {} unplayed",
                                                opp.unplayed_count
                                            )
                                        } else {
                                            format!(
                                                "Easy {} · avg +{}",
                                                format_with_commas(opp.easy_win_score),
                                                format_with_commas(opp.avg_global_potential)
                                            )
                                        }
                                    }
                                    _ => opp.summary_badge.clone(),
                                };
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(sub_str).color(score_col).size(10.3),
                                    )
                                    .truncate(),
                                );
                            },
                        );
                    });
                });
            });
        ui.add_space(4.0);
    }
}

/// Format an inclusive lookback start date (`YYYY-MM-DD`) `days` before `anchor`.
pub fn preset_start_date(anchor: chrono::NaiveDate, days: i64) -> String {
    (anchor - chrono::Duration::days(days.max(0)))
        .format("%Y-%m-%d")
        .to_string()
}

/// Validate Rank History cm/360 and ISO date inputs, returning a concise inline error when invalid.
pub fn validate_history_filters(
    min_cm: &str,
    max_cm: &str,
    start_date: &str,
    end_date: &str,
) -> Option<String> {
    let parse_cm = |raw: &str, label: &str| -> Result<Option<f64>, String> {
        let t = raw.trim();
        if t.is_empty() {
            return Ok(None);
        }
        match t.parse::<f64>() {
            Ok(v) if v.is_finite() && v > 0.0 => Ok(Some(v)),
            _ => Err(format!("{label} cm/360 must be a positive number.")),
        }
    };
    let min_v = match parse_cm(min_cm, "Min") {
        Ok(v) => v,
        Err(e) => return Some(e),
    };
    let max_v = match parse_cm(max_cm, "Max") {
        Ok(v) => v,
        Err(e) => return Some(e),
    };
    if let (Some(lo), Some(hi)) = (min_v, max_v)
        && lo > hi
    {
        return Some("Min cm/360 must be ≤ Max cm/360.".to_string());
    }

    let parse_date = |raw: &str, label: &str| -> Result<Option<chrono::NaiveDate>, String> {
        let t = raw.trim();
        if t.is_empty() {
            return Ok(None);
        }
        chrono::NaiveDate::parse_from_str(t, "%Y-%m-%d")
            .map(Some)
            .map_err(|_| format!("{label} date must use YYYY-MM-DD."))
    };
    let start_d = match parse_date(start_date, "Start") {
        Ok(v) => v,
        Err(e) => return Some(e),
    };
    let end_d = match parse_date(end_date, "End") {
        Ok(v) => v,
        Err(e) => return Some(e),
    };
    if let (Some(s), Some(e)) = (start_d, end_d)
        && s > e
    {
        return Some("Start date must be on or before End date.".to_string());
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HistoryDatePreset {
    Days7,
    Days30,
    Days90,
    All,
    Custom,
}

fn active_history_preset(today: chrono::NaiveDate, start: &str, end: &str) -> HistoryDatePreset {
    let s = start.trim();
    let e = end.trim();
    if s.is_empty() && e.is_empty() {
        return HistoryDatePreset::All;
    }
    if e.is_empty() {
        if s == preset_start_date(today, 7) {
            return HistoryDatePreset::Days7;
        }
        if s == preset_start_date(today, 30) {
            return HistoryDatePreset::Days30;
        }
        if s == preset_start_date(today, 90) {
            return HistoryDatePreset::Days90;
        }
    }
    HistoryDatePreset::Custom
}

/// Format an ISO timestamp like `"2026-12-08T18:10:00"` into human-scannable `"Dec 8 · 18:10"`.
fn format_history_timestamp(raw: &str) -> String {
    let clean = raw.trim();
    let date_part = clean.get(..10).unwrap_or("");
    let time_part = clean.get(11..16).unwrap_or("");
    if let Ok(d) = chrono::NaiveDate::parse_from_str(date_part, "%Y-%m-%d") {
        let day_str = d.format("%b %-d");
        if !time_part.is_empty() {
            return format!("{day_str} · {time_part}");
        }
        return day_str.to_string();
    }
    clean.replace('T', " ")
}

/// Format Rank History X-axis start/end ISO timestamps into concise human dates
/// (`"Nov 12"` / `"Dec 8"`, adding the year only when the range crosses a year boundary).
fn format_history_axis_dates(first_raw: &str, last_raw: &str) -> (String, String) {
    use chrono::Datelike;

    let f0 = first_raw.trim().get(..10).unwrap_or(first_raw.trim());
    let f1 = last_raw.trim().get(..10).unwrap_or(last_raw.trim());
    match (
        chrono::NaiveDate::parse_from_str(f0, "%Y-%m-%d"),
        chrono::NaiveDate::parse_from_str(f1, "%Y-%m-%d"),
    ) {
        (Ok(d0), Ok(d1)) => {
            let fmt = if d0.year() == d1.year() {
                "%b %-d"
            } else {
                "%b %-d, %Y"
            };
            (d0.format(fmt).to_string(), d1.format(fmt).to_string())
        }
        _ => (f0.to_string(), f1.to_string()),
    }
}

fn render_rank_history_view(
    ui: &mut egui::Ui,
    ev: &EvaluatedBenchmark,
    history: &BenchmarkRankHistory,
    today: chrono::NaiveDate,
    state: &mut BenchmarksViewState,
    actions: &mut BenchmarksActions,
) {
    // Filter & KPI card
    card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 4.0);
            ui.label(theme::bold_text(
                "Live Local-CSV Rank History",
                12.5,
                theme::TEXT_PRIMARY,
            ));
            ui.label(
                RichText::new(format!(
                    "{} runs · {} PB milestones · {:.1}h playtime",
                    format_with_commas(history.total_matching_runs as i64),
                    history.total_pb_events,
                    history.total_playtime_secs / 3600.0
                ))
                .color(theme::TEXT_SECONDARY)
                .size(11.2),
            );
        });
        ui.add_space(6.0);
        let hist_inner_w = ui.available_width();
        let render_hist_filters = |ui: &mut egui::Ui, state: &mut BenchmarksViewState| {
            ui.label(RichText::new("cm/360:").color(theme::TEXT_MUTED).size(11.0));
            ui.add(
                egui::TextEdit::singleline(&mut state.history_min_cm)
                    .desired_width(48.0)
                    .margin(Margin::symmetric(6, 4))
                    .hint_text("Min"),
            );
            ui.label(RichText::new("–").color(theme::TEXT_MUTED));
            ui.add(
                egui::TextEdit::singleline(&mut state.history_max_cm)
                    .desired_width(48.0)
                    .margin(Margin::symmetric(6, 4))
                    .hint_text("Max"),
            );
            ui.add_space(8.0);
            ui.label(RichText::new("Dates:").color(theme::TEXT_MUTED).size(11.0));
            let mut preset =
                active_history_preset(today, &state.history_start_date, &state.history_end_date);
            let preset_opts: &[(HistoryDatePreset, &str, Color32)] = &[
                (HistoryDatePreset::Days7, "7d", theme::NEUTRAL_ACCENT),
                (HistoryDatePreset::Days30, "30d", theme::NEUTRAL_ACCENT),
                (HistoryDatePreset::Days90, "90d", theme::NEUTRAL_ACCENT),
                (HistoryDatePreset::All, "All", theme::NEUTRAL_ACCENT),
            ];
            if theme::segmented_control(ui, preset_opts, &mut preset, true) {
                match preset {
                    HistoryDatePreset::Days7 => {
                        state.history_start_date = preset_start_date(today, 7);
                        state.history_end_date.clear();
                    }
                    HistoryDatePreset::Days30 => {
                        state.history_start_date = preset_start_date(today, 30);
                        state.history_end_date.clear();
                    }
                    HistoryDatePreset::Days90 => {
                        state.history_start_date = preset_start_date(today, 90);
                        state.history_end_date.clear();
                    }
                    HistoryDatePreset::All => {
                        state.history_start_date.clear();
                        state.history_end_date.clear();
                    }
                    HistoryDatePreset::Custom => {}
                }
            }
            ui.add(
                egui::TextEdit::singleline(&mut state.history_start_date)
                    .desired_width(86.0)
                    .margin(Margin::symmetric(6, 4))
                    .hint_text("YYYY-MM-DD"),
            );
            ui.label(RichText::new("to").color(theme::TEXT_MUTED).size(11.0));
            ui.add(
                egui::TextEdit::singleline(&mut state.history_end_date)
                    .desired_width(86.0)
                    .margin(Margin::symmetric(6, 4))
                    .hint_text("YYYY-MM-DD"),
            );
            if (!state.history_min_cm.is_empty()
                || !state.history_max_cm.is_empty()
                || !state.history_start_date.is_empty()
                || !state.history_end_date.is_empty())
                && theme::compact_secondary_button(ui, "Clear", true).clicked()
            {
                state.history_min_cm.clear();
                state.history_max_cm.clear();
                state.history_start_date.clear();
                state.history_end_date.clear();
            }
        };
        if hist_inner_w >= 640.0 {
            theme::centered_row(ui, hist_inner_w, theme::TOOLBAR_CONTROL_H, |ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                render_hist_filters(ui, state);
            });
        } else {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                render_hist_filters(ui, state);
            });
        }
        if let Some(err) = validate_history_filters(
            &state.history_min_cm,
            &state.history_max_cm,
            &state.history_start_date,
            &state.history_end_date,
        ) {
            ui.add_space(4.0);
            ui.label(RichText::new(err).color(theme::PRIMARY_RED).size(10.8));
        }
    });

    ui.add_space(6.0);

    if history.points.is_empty() {
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical_centered(|ui| {
                ui.add_space(20.0);
                ui.label(
                    RichText::new(
                        "No local stats CSV runs matched this benchmark difficulty (or current filter) yet.",
                    )
                    .color(theme::TEXT_PRIMARY)
                    .size(12.2),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Your current rank above comes from KovaaK's online leaderboards; Rank History replays local CSV runs from your KovaaK's stats/ folder.",
                    )
                    .color(theme::TEXT_MUTED)
                    .size(11.0),
                );
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    // Center buttons horizontally
                    let top_sc = ev
                        .top_push_scenario_idx
                        .and_then(|i| ev.scenarios.get(i))
                        .map(|s| s.name.clone());
                    let btn_w = if top_sc.is_some() { 264.0 } else { 154.0 };
                    let pad = ((ui.available_width() - btn_w) * 0.5).max(0.0);
                    ui.add_space(pad);
                    if theme::compact_secondary_button(ui, "Configure Stats Folder", true)
                        .on_hover_text("Open Settings → Account & Data to check your KovaaK's stats/ folder")
                        .clicked()
                    {
                        actions.open_settings_data = true;
                    }
                    if let Some(sc_name) = top_sc {
                        ui.add_space(6.0);
                        if theme::compact_play_button(ui, "Play Best Push", true)
                            .on_hover_text(format!("Launch '{sc_name}' in KovaaK's"))
                            .clicked()
                        {
                            actions.play_scenario = Some(sc_name);
                        }
                    }
                });
                ui.add_space(20.0);
            });
        });
        return;
    }

    // Progression Chart Card
    card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        let chart_w = ui.available_width().max(260.0);
        let chart_h = 230.0_f32;
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(chart_w, chart_h), Sense::hover());
        let painter = ui.painter();
        painter.rect_filled(rect, CornerRadius::same(4), theme::SURFACE_COLOR);

        let pad_l = 52.0_f32;
        let pad_r = 16.0_f32;
        let pad_t = 16.0_f32;
        let pad_b = 26.0_f32;
        let plot = Rect::from_min_max(
            Pos2::new(rect.left() + pad_l, rect.top() + pad_t),
            Pos2::new(rect.right() - pad_r, rect.bottom() - pad_b),
        );

        let max_tier_e = (ev.ranks.len() as f64 * 100.0).max(100.0);
        let max_pt_e = history
            .points
            .iter()
            .map(|p| p.overall_energy)
            .fold(0.0_f64, f64::max);
        let y_max = (max_pt_e.max(max_tier_e) * 1.06).max(100.0);
        let map_y = |e: f64| -> f32 {
            let t = (e / y_max).clamp(0.0, 1.0) as f32;
            plot.bottom() - t * plot.height()
        };

        // Horizontal rank tier guide lines + colored labels
        for (ri, rmeta) in ev.ranks.iter().enumerate() {
            let tier_e = (ri + 1) as f64 * 100.0;
            if tier_e > y_max {
                continue;
            }
            let y = map_y(tier_e);
            let rcol = hex_to_color32(&rmeta.color, theme::TEXT_MUTED);
            painter.line_segment(
                [Pos2::new(plot.left(), y), Pos2::new(plot.right(), y)],
                Stroke::new(
                    1.0_f32,
                    Color32::from_rgba_unmultiplied(rcol.r(), rcol.g(), rcol.b(), 75),
                ),
            );
            painter.text(
                Pos2::new(plot.left() - 6.0, y),
                Align2::RIGHT_CENTER,
                format!("{tier_e:.0}"),
                FontId::proportional(9.8),
                rcol,
            );
            painter.text(
                Pos2::new(plot.right() - 4.0, y - 2.0),
                Align2::RIGHT_BOTTOM,
                &rmeta.name,
                FontId::proportional(9.5),
                Color32::from_rgba_unmultiplied(rcol.r(), rcol.g(), rcol.b(), 195),
            );
        }

        // Plot polyline across chronological PB events
        let n = history.points.len();
        let mut pts = Vec::with_capacity(n);
        for (i, pt) in history.points.iter().enumerate() {
            let frac = if n <= 1 {
                0.5
            } else {
                i as f32 / (n - 1) as f32
            };
            let x = plot.left() + frac * plot.width();
            let y = map_y(pt.overall_energy);
            pts.push(Pos2::new(x, y));
        }

        if pts.len() >= 2 {
            painter.add(Shape::line(
                pts.clone(),
                Stroke::new(2.0_f32, theme::LOG_TEXT),
            ));
        }

        // Markers (rank-ups get glowing colored rings)
        for (i, &pos) in pts.iter().enumerate() {
            let pt = &history.points[i];
            let col = hex_to_color32(&pt.rank_color, theme::LOG_TEXT);
            if pt.is_rank_up {
                painter.circle_filled(pos, 4.8, col);
                painter.circle_stroke(pos, 6.2, Stroke::new(1.2_f32, theme::TEXT_PRIMARY));
            } else if n <= 60 {
                painter.circle_filled(pos, 2.4, theme::LOG_TEXT);
            }
        }

        // First / last date labels on X axis
        if let (Some(first), Some(last)) = (history.points.first(), history.points.last()) {
            let (d0, d1) = format_history_axis_dates(&first.played_at, &last.played_at);
            painter.text(
                Pos2::new(plot.left(), rect.bottom() - 6.0),
                Align2::LEFT_BOTTOM,
                d0,
                FontId::proportional(10.0),
                theme::TEXT_MUTED,
            );
            painter.text(
                Pos2::new(plot.right(), rect.bottom() - 6.0),
                Align2::RIGHT_BOTTOM,
                d1,
                FontId::proportional(10.0),
                theme::TEXT_MUTED,
            );
        }

        // Hover nearest point
        if let Some(hover_pos) = resp.hover_pos()
            && plot.contains(hover_pos)
            && let Some((best_i, best_pos)) = pts
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| {
                    (a.x - hover_pos.x)
                        .abs()
                        .total_cmp(&(b.x - hover_pos.x).abs())
                })
        {
            let pt = &history.points[best_i];
            painter.line_segment(
                [Pos2::new(best_pos.x, plot.top()), Pos2::new(best_pos.x, plot.bottom())],
                Stroke::new(1.0_f32, theme::BORDER_COLOR),
            );
            painter.circle_filled(*best_pos, 5.0, theme::YELLOW);
            let mut tip = format!(
                "{}\nRank: {} · Energy: {:.1}\nPB: {} → {}",
                pt.played_at.replace('T', " "),
                pt.rank_name,
                pt.overall_energy,
                pt.trigger_scenario,
                fmt_score(pt.trigger_score)
            );
            if let Some(cm) = pt.cm360 {
                tip.push_str(&format!(" ({cm:.1} cm/360)"));
            }
            resp.on_hover_text(tip);
        }
    });

    ui.add_space(6.0);

    // Recent Milestones Table (newest first)
    card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(theme::bold_text(
                "Recent Benchmark PB & Rank-Up Log",
                12.0,
                theme::TEXT_PRIMARY,
            ));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new("Historical rank & Energy at time of PB")
                        .color(theme::TEXT_MUTED)
                        .size(10.5),
                );
            });
        });
        ui.add_space(4.0);
        for pt in history.points.iter().rev().take(25) {
            ui.horizontal(|ui| {
                let col = readable_on_dark(hex_to_color32(&pt.rank_color, theme::TEXT_SECONDARY));
                let full_ts = pt.played_at.replace('T', " ");
                ui.label(
                    RichText::new(format_history_timestamp(&pt.played_at))
                        .color(theme::TEXT_MUTED)
                        .size(10.8),
                )
                .on_hover_text(full_ts);
                if pt.is_rank_up {
                    ui.label(theme::bold_text("RANK UP", 10.2, col));
                }
                ui.label(theme::bold_text(&pt.trigger_scenario, 11.2, theme::TEXT_PRIMARY));
                ui.label(
                    RichText::new(format!("→ {}", fmt_score(pt.trigger_score)))
                        .color(theme::AUTOPLAY_GREEN)
                        .size(11.0),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(theme::bold_text(
                        format!("{} ({:.1}E)", pt.rank_name, pt.overall_energy),
                        11.0,
                        col,
                    ));
                });
            });
        }
        ui.add_space(4.0);
    });
    ui.add_space(6.0);
}

fn render_radar_and_breakdown(
    ui: &mut egui::Ui,
    ev: &EvaluatedBenchmark,
    state: &mut BenchmarksViewState,
    actions: &mut BenchmarksActions,
) {
    let avail_w = ui.available_width().max(480.0);
    let side_by_side = avail_w >= 760.0;
    let tier_cap_e = (ev.ranks.len().max(1) as f64) * 100.0;
    let bar_max_e = ev
        .subcategories
        .iter()
        .map(|s| s.energy)
        .chain(ev.subcategories.iter().filter_map(|s| s.friend_energy))
        .fold(tier_cap_e, f64::max);
    let radar_max_e = ev
        .subcategories
        .iter()
        .map(|s| s.energy)
        .chain(ev.categories.iter().map(|c| c.avg_energy))
        .chain(ev.subcategories.iter().filter_map(|s| s.friend_energy))
        .chain(ev.categories.iter().filter_map(|c| c.friend_avg_energy))
        .fold(tier_cap_e, f64::max);

    let axes: Vec<(String, Color32, f64, Option<f64>)> = match state.radar_grouping {
        RadarGrouping::Subcategories => ev
            .subcategories
            .iter()
            .map(|s| {
                (
                    s.subcategory_name.clone(),
                    hex_to_color32(&s.subcategory_color, theme::LOG_TEXT),
                    s.energy,
                    s.friend_energy,
                )
            })
            .collect(),
        RadarGrouping::Categories => ev
            .categories
            .iter()
            .map(|c| {
                (
                    c.category_name.clone(),
                    hex_to_color32(&c.category_color, theme::LOG_TEXT),
                    c.avg_energy,
                    c.friend_avg_energy,
                )
            })
            .collect(),
    };

    let render_radar = |ui: &mut egui::Ui, state: &mut BenchmarksViewState, w: f32| {
        let card_inner_w = (w - 22.0).max(200.0);
        ui.allocate_ui_with_layout(
            Vec2::new(w, 0.0),
            Layout::top_down(Align::LEFT),
            |ui| {
                ui.set_max_width(w);
                card_frame().show(ui, |ui| {
                    ui.set_width(card_inner_w);
                    ui.set_max_width(card_inner_w);
                    theme::centered_row(ui, card_inner_w, theme::TOOLBAR_CONTROL_H, |ui| {
                        ui.label(theme::bold_text("Skill Radar", 12.5, theme::TEXT_PRIMARY));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let radar_opts: &[(RadarGrouping, &str, Color32)] = &[
                                (RadarGrouping::Subcategories, "Subcategories", theme::NEUTRAL_ACCENT),
                                (RadarGrouping::Categories, "Categories", theme::NEUTRAL_ACCENT),
                            ];
                            theme::segmented_control(ui, radar_opts, &mut state.radar_grouping, true);
                        });
                    });
                    if let Some(ref fname) = ev.friend_name {
                        let player_col = readable_on_dark(hex_to_color32(
                            &ev.overall_rank_color,
                            theme::LOG_TEXT,
                        ));
                        ui.add_space(3.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 5.0;
                            let (p_rect, _) =
                                ui.allocate_exact_size(Vec2::new(10.0, 10.0), Sense::hover());
                            ui.painter().rect_filled(
                                Rect::from_center_size(p_rect.center(), Vec2::new(8.0, 3.0)),
                                CornerRadius::same(1),
                                player_col,
                            );
                            ui.label(RichText::new("You").color(theme::TEXT_SECONDARY).size(10.5));
                            ui.add_space(8.0);
                            let (f_rect, _) =
                                ui.allocate_exact_size(Vec2::new(10.0, 10.0), Sense::hover());
                            ui.painter().rect_filled(
                                Rect::from_center_size(f_rect.center(), Vec2::new(8.0, 2.0)),
                                CornerRadius::same(1),
                                theme::YELLOW,
                            );
                            ui.label(RichText::new(fname).color(theme::TEXT_SECONDARY).size(10.5));
                        });
                    }
                    ui.add_space(6.0);

                    let size = (card_inner_w - 8.0).clamp(240.0, 340.0);
                    let (rect, _) =
                        ui.allocate_exact_size(Vec2::new(card_inner_w, size), Sense::hover());
                    let painter = ui.painter();
                    let center = rect.center();
                    let radius = (size * 0.34).max(58.0);

                    let m = axes.len().max(3);
                    let angle_for = |i: usize| -> f32 { -FRAC_PI_2 + (i as f32 / m as f32) * TAU };

                    // Concentric rank polygons (scaled cleanly to `radar_max_e` so above-max Master
                    // Energy stays inside the radar envelope without clipping labels).
                    for (ri, rmeta) in ev.ranks.iter().enumerate() {
                        let tier_e = ((ri + 1) as f64) * 100.0;
                        let frac = (tier_e / radar_max_e).clamp(0.1, 1.0) as f32;
                        let ring_r = radius * frac;
                        let rcol = hex_to_color32(&rmeta.color, theme::BORDER_COLOR);
                        let poly: Vec<Pos2> = (0..m)
                            .map(|i| {
                                let a = angle_for(i);
                                Pos2::new(center.x + ring_r * a.cos(), center.y + ring_r * a.sin())
                            })
                            .collect();
                        painter.add(Shape::closed_line(
                            poly,
                            Stroke::new(
                                0.9_f32,
                                Color32::from_rgba_unmultiplied(rcol.r(), rcol.g(), rcol.b(), 85),
                            ),
                        ));
                    }

                    // Spokes & axis labels
                    for (i, (label, col, val, _)) in axes.iter().enumerate() {
                        let a = angle_for(i);
                        let tip =
                            Pos2::new(center.x + radius * a.cos(), center.y + radius * a.sin());
                        painter.line_segment([center, tip], Stroke::new(0.8_f32, theme::GRID_LINE));

                        let lbl_pos = Pos2::new(
                            center.x + (radius + 14.0) * a.cos(),
                            center.y + (radius + 14.0) * a.sin(),
                        );
                        let align = if a.cos() > 0.25 {
                            Align2::LEFT_CENTER
                        } else if a.cos() < -0.25 {
                            Align2::RIGHT_CENTER
                        } else if a.sin() < 0.0 {
                            Align2::CENTER_BOTTOM
                        } else {
                            Align2::CENTER_TOP
                        };
                        painter.text(
                            lbl_pos,
                            align,
                            format!("{label} ({val:.0})"),
                            FontId::proportional(10.0),
                            readable_on_dark(*col),
                        );
                    }

                    // Optional Friend polygon (only draw when friend has non-zero Energy on >= 1 axis)
                    let friend_has_radar = axes
                        .iter()
                        .any(|(_, _, _, fe)| fe.is_some_and(|v| v > 0.5));
                    if ev.friend_name.is_some() && friend_has_radar && axes.len() >= 3 {
                        let fpoly: Vec<Pos2> = axes
                            .iter()
                            .enumerate()
                            .map(|(i, (_, _, _, fe))| {
                                let frac = (fe.unwrap_or(0.0) / radar_max_e).clamp(0.0, 1.04) as f32;
                                let a = angle_for(i);
                                Pos2::new(
                                    center.x + radius * frac * a.cos(),
                                    center.y + radius * frac * a.sin(),
                                )
                            })
                            .collect();
                        painter.add(Shape::closed_line(
                            fpoly,
                            Stroke::new(1.6_f32, theme::YELLOW),
                        ));
                    }

                    // Player polygon
                    if axes.len() >= 3 {
                        let ppoly: Vec<Pos2> = axes
                            .iter()
                            .enumerate()
                            .map(|(i, (_, _, val, _))| {
                                let frac = (*val / radar_max_e).clamp(0.0, 1.04) as f32;
                                let a = angle_for(i);
                                Pos2::new(
                                    center.x + radius * frac * a.cos(),
                                    center.y + radius * frac * a.sin(),
                                )
                            })
                            .collect();
                        let accent = readable_on_dark(hex_to_color32(
                            &ev.overall_rank_color,
                            theme::LOG_TEXT,
                        ));
                        let fill =
                            Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 55);
                        // Fan triangles from center so concave star-shaped radar polygons tessellate cleanly.
                        for i in 0..ppoly.len() {
                            let a = ppoly[i];
                            let b = ppoly[(i + 1) % ppoly.len()];
                            painter.add(Shape::convex_polygon(
                                vec![center, a, b],
                                fill,
                                Stroke::NONE,
                            ));
                        }
                        painter.add(Shape::closed_line(
                            ppoly.clone(),
                            Stroke::new(2.0_f32, accent),
                        ));
                        for &pt in &ppoly {
                            painter.circle_filled(pt, 3.2, accent);
                        }
                    }
                });
            },
        );
    };

    let render_breakdown = |ui: &mut egui::Ui, actions: &mut BenchmarksActions, w: f32| {
        let card_inner_w = (w - 22.0).max(200.0);
        ui.allocate_ui_with_layout(
            Vec2::new(w, 0.0),
            Layout::top_down(Align::LEFT),
            |ui| {
                ui.set_max_width(w);
                card_frame().show(ui, |ui| {
                    ui.set_width(card_inner_w);
                    ui.set_max_width(card_inner_w);
                    theme::centered_row(ui, card_inner_w, theme::TOOLBAR_CONTROL_H, |ui| {
                        ui.label(theme::bold_text(
                            "Subcategory Bottlenecks (Weakest First)",
                            12.5,
                            theme::TEXT_PRIMARY,
                        ));
                        if let Some(ref fname) = ev.friend_name {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                ui.label(
                                    RichText::new(format!("{fname} mark"))
                                        .color(theme::TEXT_MUTED)
                                        .size(10.5),
                                )
                                .on_hover_text(format!(
                                    "Yellow vertical tick on each bar shows {fname}'s subcategory Energy"
                                ));
                                let (tick_rect, _) =
                                    ui.allocate_exact_size(Vec2::new(4.0, 11.0), Sense::hover());
                                ui.painter().line_segment(
                                    [
                                        Pos2::new(tick_rect.center().x, tick_rect.top()),
                                        Pos2::new(tick_rect.center().x, tick_rect.bottom()),
                                    ],
                                    Stroke::new(2.0_f32, theme::YELLOW),
                                );
                            });
                        }
                    });
                    ui.add_space(6.0);

                    let mut sorted_subs: Vec<usize> = (0..ev.subcategories.len()).collect();
                    sorted_subs.sort_by(|&a, &b| {
                        ev.subcategories[a]
                            .energy
                            .total_cmp(&ev.subcategories[b].energy)
                    });

                    for si in sorted_subs {
                        let sub = &ev.subcategories[si];
                        let scol = readable_on_dark(hex_to_color32(
                            &sub.subcategory_color,
                            theme::LOG_TEXT,
                        ));
                        let best_push = sub
                            .scenario_indices
                            .iter()
                            .map(|&i| &ev.scenarios[i])
                            .max_by_key(|s| s.potential.score);

                        ui.horizontal(|ui| {
                            ui.label(theme::bold_text(
                                format!("{} · {}", sub.category_name, sub.subcategory_name),
                                11.2,
                                scol,
                            ));
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if let Some(bp) = best_push
                                    && theme::play_icon_button(ui, 18.0)
                                        .on_hover_text(format!("Play '{}'", bp.name))
                                        .clicked()
                                {
                                    actions.play_scenario = Some(bp.name.clone());
                                }
                                ui.label(theme::bold_text(
                                    format!("{} ({:.0}E)", sub.rank_name, sub.energy),
                                    11.0,
                                    theme::TEXT_PRIMARY,
                                ));
                            });
                        });

                        let bw = card_inner_w.max(120.0);
                        let (brect, bresp) =
                            ui.allocate_exact_size(Vec2::new(bw, 8.0), Sense::hover());
                        ui.painter().rect_filled(
                            brect,
                            CornerRadius::same(3),
                            theme::SURFACE_COLOR,
                        );
                        let frac = (sub.energy / bar_max_e).clamp(0.0, 1.0) as f32;
                        if frac > 0.005 {
                            let frect =
                                Rect::from_min_size(brect.min, Vec2::new(bw * frac, brect.height()));
                            ui.painter()
                                .rect_filled(frect, CornerRadius::same(3), scol);
                        }
                        // When scores exceed the pack's max tier (e.g. Master 408E..500E vs 400E cap),
                        // show a subtle vertical tier-ceiling tick so relative bottlenecks remain clear.
                        if bar_max_e > tier_cap_e + 1.0 {
                            let cap_x = brect.left() + bw * (tier_cap_e / bar_max_e) as f32;
                            ui.painter().line_segment(
                                [
                                    Pos2::new(cap_x, brect.top()),
                                    Pos2::new(cap_x, brect.bottom()),
                                ],
                                Stroke::new(
                                    1.0_f32,
                                    Color32::from_rgba_unmultiplied(228, 228, 234, 110),
                                ),
                            );
                        }
                        // Only render friend tick when friend has real Energy (> 0.5E), preventing
                        // misleading yellow left-border caps on unranked subcategories.
                        if let Some(fe) = sub.friend_energy
                            && fe > 0.5
                        {
                            let fx = brect.left() + bw * (fe / bar_max_e).clamp(0.0, 1.0) as f32;
                            ui.painter().line_segment(
                                [
                                    Pos2::new(fx, brect.top() - 1.0),
                                    Pos2::new(fx, brect.bottom() + 1.0),
                                ],
                                Stroke::new(2.0_f32, theme::YELLOW),
                            );
                        }
                        if let Some(ref fname) = ev.friend_name {
                            let f_str = match sub.friend_energy {
                                Some(fe) if fe > 0.5 => format!("{fname}: {fe:.0}E"),
                                _ => format!("{fname}: Unranked"),
                            };
                            bresp.on_hover_text(format!(
                                "{} · You {:.0}E · {f_str}",
                                sub.subcategory_name, sub.energy
                            ));
                        }
                        ui.add_space(6.0);
                    }
                });
            },
        );
    };

    if side_by_side {
        let half = (avail_w - 8.0) * 0.5;
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            render_radar(ui, state, half);
            render_breakdown(ui, actions, half);
        });
    } else {
        render_radar(ui, state, avail_w);
        ui.add_space(6.0);
        render_breakdown(ui, actions, avail_w);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rank_history_filter_validation_catches_bad_dates_and_cm_ranges() {
        assert_eq!(validate_history_filters("", "", "", ""), None);
        assert_eq!(
            validate_history_filters("30", "45.5", "2026-11-01", "2026-12-09"),
            None
        );
        assert!(validate_history_filters("-5", "", "", "").is_some());
        assert!(validate_history_filters("abc", "", "", "").is_some());
        assert!(validate_history_filters("50", "30", "", "").is_some());
        assert!(validate_history_filters("", "", "2026-02-30", "").is_some());
        assert!(validate_history_filters("", "", "11/12/2026", "").is_some());
        assert!(validate_history_filters("", "", "2026-12-10", "2026-12-01").is_some());
    }

    #[test]
    fn rank_history_date_presets_compute_exact_iso_dates() {
        let anchor = chrono::NaiveDate::from_ymd_opt(2026, 12, 9).unwrap();
        assert_eq!(preset_start_date(anchor, 7), "2026-12-02");
        assert_eq!(preset_start_date(anchor, 30), "2026-11-09");
        assert_eq!(preset_start_date(anchor, 90), "2026-09-10");
        assert_eq!(active_history_preset(anchor, "", ""), HistoryDatePreset::All);
        assert_eq!(
            active_history_preset(anchor, "2026-12-02", ""),
            HistoryDatePreset::Days7
        );
        assert_eq!(
            active_history_preset(anchor, "2026-11-09", ""),
            HistoryDatePreset::Days30
        );
        assert_eq!(
            active_history_preset(anchor, "2026-09-10", ""),
            HistoryDatePreset::Days90
        );
        assert_eq!(
            active_history_preset(anchor, "2026-11-01", "2026-12-01"),
            HistoryDatePreset::Custom
        );
    }

    #[test]
    fn format_history_timestamp_renders_compact_month_day_time() {
        assert_eq!(
            format_history_timestamp("2026-12-08T18:10:00"),
            "Dec 8 · 18:10"
        );
        assert_eq!(format_history_timestamp("2026-01-05"), "Jan 5");
    }

    #[test]
    fn format_history_axis_dates_omits_year_within_same_year_and_shows_across_years() {
        assert_eq!(
            format_history_axis_dates("2026-11-12T10:00:00", "2026-12-08T18:10:00"),
            ("Nov 12".to_string(), "Dec 8".to_string())
        );
        assert_eq!(
            format_history_axis_dates("2025-12-15T09:00:00", "2026-01-08T18:10:00"),
            ("Dec 15, 2025".to_string(), "Jan 8, 2026".to_string())
        );
    }
}
