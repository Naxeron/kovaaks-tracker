//! Interactive Analytics & Calibration dashboard + 7-day popularity sparkline painter.
//!
//! Renders native theme-matched charts using `egui::Painter` with zero extra crate dependencies:
//! - Session KPI cards (24h climb, pts/hour velocity, hit rate, model realization)
//! - Interactive Opportunity Map (Current % vs log10 Entries with fitted skill curve overlay,
//!   stratified full-cloud sampling, and Linear / Logit X-axis toggle)
//! - Predicted vs. Actual Calibration scatter plot + Recent Synced Runs timeline
//! - 7-day scenario popularity sparkline (for the Potential Inspector)

use std::time::{SystemTime, UNIX_EPOCH};

use egui::{
    Align, Color32, CornerRadius, FontId, Frame, Layout, Margin, Pos2, Rect, RichText, Sense,
    Shape, Stroke, Vec2,
};

use crate::db::ScoreEventRecord;
use crate::potential::{FittedCurveSummary, logit, sigmoid};
use crate::scoring::format_with_commas;
use crate::table::TableRow;
use crate::ui::theme;
use crate::worker::AnalyticsSnapshot;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OpportunityFilter {
    #[default]
    All,
    Played,
    Unplayed,
}

#[derive(Debug, Default)]
pub struct AnalyticsActions {
    pub select_scenario: Option<String>,
    pub play_scenario: Option<String>,
    pub inspect_in_tracker: Option<String>,
    pub jump_to_table: Option<String>,
}

/// Rolling inactivity timeout (45 min) separating distinct playing sessions.
pub const SESSION_INACTIVITY_GAP_SECS: i64 = 45 * 60;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CalibrationMetrics {
    pub climb_24h: i64,
    pub synced_runs_24h: usize,
    pub session_clean_runs_24h: u32,
    pub session_duration_secs_24h: f64,
    pub pts_per_hour_24h: Option<f64>,
    pub active_session_climb: i64,
    pub active_session_runs: usize,
    pub active_session_hits: usize,
    pub active_session_span_secs: i64,
    pub active_session_pts_per_hour: Option<f64>,
    pub total_logged_events: usize,
    pub total_climb_pts: i64,
    pub played_attempts: usize,
    pub played_gains: usize,
    pub played_hit_rate_pct: Option<f64>,
    pub unplayed_events: usize,
    pub unplayed_realization_pct: Option<f64>,
    pub positive_realization_pct: Option<f64>,
}

/// Pure summary calculator for session velocity and model calibration KPIs.
pub fn compute_calibration_metrics(
    snapshot: &AnalyticsSnapshot,
    now_unix: i64,
) -> CalibrationMetrics {
    let cutoff_24h = now_unix - 86_400;
    let mut m = CalibrationMetrics {
        session_clean_runs_24h: snapshot.session_runs_24h,
        session_duration_secs_24h: snapshot.session_duration_secs_24h,
        total_logged_events: snapshot.local_run_events.len(),
        ..Default::default()
    };

    let mut unpl_pred_sum = 0.0f64;
    let mut unpl_act_sum = 0.0f64;
    let mut pos_pred_sum = 0.0f64;
    let mut pos_act_sum = 0.0f64;

    for ev in &snapshot.local_run_events {
        m.total_climb_pts += ev.climb_points_delta;
        if ev.recorded_at >= cutoff_24h {
            m.climb_24h += ev.climb_points_delta;
            m.synced_runs_24h += 1;
        }
        if ev.rank_before.is_none() {
            m.unplayed_events += 1;
            if let Some(pred) = ev.potential_before
                && pred > 0
            {
                unpl_pred_sum += pred as f64;
                unpl_act_sum += ev.climb_points_delta.max(0) as f64;
            }
        } else {
            m.played_attempts += 1;
            if ev.climb_points_delta > 0 {
                m.played_gains += 1;
            }
        }
        if ev.climb_points_delta > 0
            && let Some(pred) = ev.potential_before
            && pred > 0
        {
            pos_pred_sum += pred as f64;
            pos_act_sum += ev.climb_points_delta as f64;
        }
    }

    if m.session_duration_secs_24h >= 30.0 {
        m.pts_per_hour_24h = Some(m.climb_24h as f64 / (m.session_duration_secs_24h / 3600.0));
    }
    if m.played_attempts > 0 {
        m.played_hit_rate_pct = Some(m.played_gains as f64 / m.played_attempts as f64 * 100.0);
    }
    if unpl_pred_sum > 0.0 {
        m.unplayed_realization_pct = Some(unpl_act_sum / unpl_pred_sum * 100.0);
    }
    if pos_pred_sum > 0.0 {
        m.positive_realization_pct = Some(pos_act_sum / pos_pred_sum * 100.0);
    }

    // Active rolling session: contiguous newest-first local_run events within 45 min of now / each other.
    let mut session_newest: Option<i64> = None;
    let mut session_oldest: Option<i64> = None;
    let mut prev_ts: Option<i64> = None;
    for ev in &snapshot.local_run_events {
        let ts = ev.recorded_at;
        if let Some(prev) = prev_ts {
            if (prev - ts) > SESSION_INACTIVITY_GAP_SECS || ts > prev + 300 {
                break;
            }
        } else if (now_unix - ts) > SESSION_INACTIVITY_GAP_SECS || (ts - now_unix) > 300 {
            break;
        }
        session_newest.get_or_insert(ts);
        session_oldest = Some(ts);
        prev_ts = Some(ts);
        m.active_session_climb += ev.climb_points_delta;
        m.active_session_runs += 1;
        if ev.climb_points_delta > 0 {
            m.active_session_hits += 1;
        }
    }
    if let (Some(newest), Some(oldest)) = (session_newest, session_oldest)
        && m.active_session_runs > 0
    {
        let span = ((newest - oldest).max(0) + 60).max((m.active_session_runs as i64) * 45);
        m.active_session_span_secs = span;
        if m.active_session_runs >= 2 && span >= 60 {
            m.active_session_pts_per_hour =
                Some(m.active_session_climb as f64 / (span as f64 / 3600.0));
        }
    }
    m
}

/// Format a crisp post-run banner message when a local KovaaK's run syncs.
pub fn format_run_feedback_banner(ev: &ScoreEventRecord) -> (String, Color32) {
    if ev.rank_before.is_none() {
        let mut msg = format!(
            "{}: first rank #{} (+{} pts)",
            ev.scenario_name,
            format_with_commas(ev.rank_after),
            format_with_commas(ev.climb_points_delta)
        );
        if let Some(pred) = ev.potential_before
            && pred > 0
        {
            msg.push_str(&format!(" · pred {}", format_with_commas(pred)));
        }
        (msg, theme::AUTOPLAY_GREEN)
    } else if ev.climb_points_delta > 0 {
        let old_r = ev.rank_before.unwrap_or(ev.rank_after);
        let msg = format!(
            "{}: #{} -> #{} (+{} climb pts!)",
            ev.scenario_name,
            format_with_commas(old_r),
            format_with_commas(ev.rank_after),
            format_with_commas(ev.climb_points_delta)
        );
        (msg, theme::AUTOPLAY_GREEN)
    } else {
        let msg = format!(
            "{}: #{} (no PB yet · run #{})",
            ev.scenario_name,
            format_with_commas(ev.rank_after),
            ev.recent_runs_count.max(1)
        );
        (msg, theme::TEXT_SECONDARY)
    }
}

/// Render the full Analytics & Calibration view inside the main card.
pub fn render_analytics_view(
    ui: &mut egui::Ui,
    all_rows: &[TableRow],
    fitted_curve: &FittedCurveSummary,
    snapshot: &AnalyticsSnapshot,
    selected_scenario: Option<&str>,
    opp_filter: &mut OpportunityFilter,
    opp_logit_x: &mut bool,
) -> AnalyticsActions {
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    render_analytics_view_at(
        ui,
        all_rows,
        fitted_curve,
        snapshot,
        selected_scenario,
        opp_filter,
        opp_logit_x,
        now_unix,
    )
}

/// Render the full Analytics & Calibration view anchored at `now_unix` (for deterministic captures).
#[allow(clippy::too_many_arguments)]
pub fn render_analytics_view_at(
    ui: &mut egui::Ui,
    all_rows: &[TableRow],
    fitted_curve: &FittedCurveSummary,
    snapshot: &AnalyticsSnapshot,
    selected_scenario: Option<&str>,
    opp_filter: &mut OpportunityFilter,
    opp_logit_x: &mut bool,
    now_unix: i64,
) -> AnalyticsActions {
    let mut actions = AnalyticsActions::default();
    let metrics = compute_calibration_metrics(snapshot, now_unix);

    // Dynamically allocate vertical space so 1200x800 fits all 3 dashboard tiers cleanly
    // without micro-scrolling, while smaller viewports scroll smoothly without squashing charts.
    let total_avail_h = ui.available_height();
    let content_w = (ui.available_width() - ui.spacing().scroll.allocated_width()).max(240.0);
    let kpi_rows_h = if content_w >= 640.0 { 68.0 } else { 138.0 };
    let opp_chrome_h = if selected_scenario.is_some() { 118.0 } else { 82.0 };
    let charts_budget_h = (total_avail_h - kpi_rows_h - 14.0).max(420.0);
    let opp_plot_h = ((charts_budget_h - opp_chrome_h) * 0.40).clamp(140.0, 380.0);
    let bottom_card_h = (charts_budget_h - (opp_plot_h + opp_chrome_h + 44.0)).clamp(184.0, 360.0);

    egui::ScrollArea::vertical()
        .id_salt("analytics_main_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_width(content_w);
            ui.set_max_width(content_w);

            // 1. Full-width responsive KPI strip (4x1 wide, 2x2 narrow)
            render_kpi_strip(ui, content_w, &metrics);
            ui.add_space(8.0);

            // 2. Interactive Opportunity Map (with inline Selected Scenario bar)
            render_opportunity_map_card(
                ui,
                content_w,
                all_rows,
                fitted_curve,
                selected_scenario,
                opp_filter,
                opp_logit_x,
                opp_plot_h,
                &mut actions,
            );
            ui.add_space(8.0);

            // 3. Bottom row: Calibration scatter (left) + Live synced gains feed (right)
            let gap = 10.0;
            if content_w >= 660.0 {
                let left_w = ((content_w - gap) * 0.56).max(280.0);
                let right_w = (content_w - gap - left_w).max(220.0);
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    ui.vertical(|ui| {
                        ui.set_width(left_w);
                        ui.set_max_width(left_w);
                        render_calibration_card(
                            ui,
                            &snapshot.local_run_events,
                            &metrics,
                            bottom_card_h,
                            &mut actions,
                        );
                    });
                    ui.vertical(|ui| {
                        ui.set_width(right_w);
                        ui.set_max_width(right_w);
                        render_recent_gains_card(
                            ui,
                            &snapshot.local_run_events,
                            selected_scenario,
                            now_unix,
                            bottom_card_h,
                            &mut actions,
                        );
                    });
                });
            } else {
                render_calibration_card(
                    ui,
                    &snapshot.local_run_events,
                    &metrics,
                    230.0,
                    &mut actions,
                );
                ui.add_space(8.0);
                render_recent_gains_card(
                    ui,
                    &snapshot.local_run_events,
                    selected_scenario,
                    now_unix,
                    220.0,
                    &mut actions,
                );
            }
        });

    actions
}

fn render_kpi_strip(ui: &mut egui::Ui, content_w: f32, m: &CalibrationMetrics) {
    let gap = 8.0;

    let climb_24h_str = if m.climb_24h >= 0 {
        format!("+{}", format_with_commas(m.climb_24h))
    } else {
        format_with_commas(m.climb_24h)
    };
    let climb_24h_sub = format!(
        "{} synced · {} clean runs",
        m.synced_runs_24h, m.session_clean_runs_24h
    );

    let vel_str = match m.pts_per_hour_24h {
        Some(v) => format!("{}/hr", format_with_commas(v.round() as i64)),
        None => "—".to_string(),
    };
    let vel_sub = if m.session_duration_secs_24h > 0.0 {
        format!("{:.1} min active (24h)", m.session_duration_secs_24h / 60.0)
    } else {
        "Play a run to track velocity".to_string()
    };

    let all_climb_str = if m.total_climb_pts >= 0 {
        format!("+{}", format_with_commas(m.total_climb_pts))
    } else {
        format_with_commas(m.total_climb_pts)
    };
    let hit_sub = match m.played_hit_rate_pct {
        Some(r) => format!("{} runs · {:.0}% PB hit rate", m.total_logged_events, r),
        None => format!("{} logged local runs", m.total_logged_events),
    };

    let cal_str = match (m.unplayed_realization_pct, m.positive_realization_pct) {
        (Some(u), _) => format!("{u:.0}% realized"),
        (None, Some(p)) => format!("{p:.0}% realized"),
        (None, None) => "Collecting...".to_string(),
    };
    let cal_sub = if m.unplayed_events > 0 {
        format!("First-run realization ({} runs)", m.unplayed_events)
    } else if m.played_gains > 0 {
        format!("Actual vs. predicted ({} PBs)", m.played_gains)
    } else {
        "Needs synced local runs".to_string()
    };

    let climb_color = if m.climb_24h > 0 {
        theme::AUTOPLAY_GREEN
    } else {
        theme::TEXT_PRIMARY
    };

    if content_w >= 640.0 {
        let card_w = ((content_w - gap * 3.0) * 0.25).max(120.0);
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            kpi_card(ui, card_w, "24H CLIMB POINTS", &climb_24h_str, &climb_24h_sub, climb_color);
            kpi_card(ui, card_w, "24H VELOCITY", &vel_str, &vel_sub, theme::TEXT_PRIMARY);
            kpi_card(ui, card_w, "LOGGED CLIMB (ALL)", &all_climb_str, &hit_sub, theme::TEXT_PRIMARY);
            kpi_card(ui, card_w, "PREDICTION ACCURACY", &cal_str, &cal_sub, theme::TEXT_PRIMARY);
        });
    } else {
        let card_w = ((content_w - gap) * 0.5).max(110.0);
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            kpi_card(ui, card_w, "24H CLIMB POINTS", &climb_24h_str, &climb_24h_sub, climb_color);
            kpi_card(ui, card_w, "24H VELOCITY", &vel_str, &vel_sub, theme::TEXT_PRIMARY);
        });
        ui.add_space(6.0);
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            kpi_card(ui, card_w, "LOGGED CLIMB (ALL)", &all_climb_str, &hit_sub, theme::TEXT_PRIMARY);
            kpi_card(ui, card_w, "PREDICTION ACCURACY", &cal_str, &cal_sub, theme::TEXT_PRIMARY);
        });
    }
}

fn kpi_card(
    ui: &mut egui::Ui,
    outer_width: f32,
    label: &str,
    value: &str,
    subtitle: &str,
    val_color: Color32,
) {
    ui.allocate_ui_with_layout(
        Vec2::new(outer_width, 60.0),
        Layout::top_down(Align::LEFT),
        |ui| {
            Frame::new()
                .fill(theme::INPUT_BG)
                .stroke(Stroke::new(1.0_f32, theme::BORDER_COLOR))
                .corner_radius(CornerRadius::same(4))
                .inner_margin(Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    let inner_w = (outer_width - 22.0).max(80.0);
                    ui.set_width(inner_w);
                    ui.set_max_width(inner_w);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 1.5;
                        ui.add(
                            egui::Label::new(theme::bold_text(label, 9.8, theme::TEXT_MUTED))
                                .truncate(),
                        );
                        ui.add(
                            egui::Label::new(theme::bold_text(value, 15.5, val_color)).truncate(),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(subtitle)
                                    .color(theme::TEXT_SECONDARY)
                                    .size(10.5),
                            )
                            .truncate(),
                        );
                    });
                });
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn render_opportunity_map_card(
    ui: &mut egui::Ui,
    content_w: f32,
    all_rows: &[TableRow],
    curve: &FittedCurveSummary,
    selected_scenario: Option<&str>,
    opp_filter: &mut OpportunityFilter,
    opp_logit_x: &mut bool,
    plot_h: f32,
    actions: &mut AnalyticsActions,
) {
    Frame::new()
        .fill(theme::INPUT_BG)
        .stroke(Stroke::new(1.0_f32, theme::BORDER_COLOR))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            let inner_w = (content_w - 22.0).max(200.0);
            ui.set_width(inner_w);
            ui.set_max_width(inner_w);

            let opp_seg_opts: &[(OpportunityFilter, &str, Color32)] = &[
                (OpportunityFilter::All, "All", theme::NEUTRAL_ACCENT),
                (OpportunityFilter::Played, "Played", theme::NEUTRAL_ACCENT),
                (OpportunityFilter::Unplayed, "Unplayed", theme::NEUTRAL_ACCENT),
            ];
            let scale_seg_opts: &[(bool, &str, Color32)] = &[
                (false, "Linear", theme::NEUTRAL_ACCENT),
                (true, "Tail", theme::NEUTRAL_ACCENT),
            ];

            if inner_w >= 760.0 {
                theme::centered_row(ui, inner_w, theme::TOOLBAR_CONTROL_H, |ui| {
                    ui.label(theme::bold_text(
                        "Opportunity Map",
                        13.0,
                        theme::TEXT_PRIMARY,
                    ));
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "Entries (log) vs. Percentile · Left of green curve = quick wins",
                            )
                            .color(theme::TEXT_SECONDARY)
                            .size(11.0),
                        )
                        .truncate(),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        theme::segmented_control(ui, opp_seg_opts, opp_filter, true);
                        ui.add_space(6.0);
                        ui.scope(|ui| {
                            theme::segmented_control(ui, scale_seg_opts, opp_logit_x, true);
                        })
                        .response
                        .on_hover_text(
                            "X-axis scale: Tail (log-odds) expands the 90%–99.9% top percentiles; Linear spaces 0%–100% evenly",
                        );
                    });
                });
            } else {
                ui.horizontal_wrapped(|ui| {
                    ui.label(theme::bold_text(
                        "Opportunity Map",
                        13.0,
                        theme::TEXT_PRIMARY,
                    ));
                    ui.scope(|ui| {
                        theme::segmented_control(ui, scale_seg_opts, opp_logit_x, true);
                    })
                    .response
                    .on_hover_text(
                        "X-axis scale: Tail (log-odds) expands the 90%–99.9% top percentiles; Linear spaces 0%–100% evenly",
                    );
                    theme::segmented_control(ui, opp_seg_opts, opp_filter, true);
                });
            }
            ui.add_space(6.0);

            // Stratified sampling: always include the top 1,800 highest-Potential targets
            // plus up to 1,200 evenly strided remaining scenarios so both sides of your
            // fitted green skill curve stay visible without dropping below 60 FPS.
            let mut matching: Vec<usize> = all_rows
                .iter()
                .enumerate()
                .filter(|(_, r)| {
                    if r.is_zombie || r.entries <= 0 || r.potential_breakdown.is_unsynced_played {
                        return false;
                    }
                    match *opp_filter {
                        OpportunityFilter::All => true,
                        OpportunityFilter::Played => r.my_rank.is_some(),
                        OpportunityFilter::Unplayed => r.my_rank.is_none(),
                    }
                })
                .map(|(i, _)| i)
                .collect();

            let total_matching = matching.len();
            const TOP_BY_POTENTIAL: usize = 1_800;
            const STRATIFIED_CONTEXT: usize = 1_200;
            let mut candidates: Vec<usize> = if matching.len() > TOP_BY_POTENTIAL + STRATIFIED_CONTEXT {
                matching.select_nth_unstable_by(TOP_BY_POTENTIAL, |&a, &b| {
                    all_rows[b]
                        .potential_breakdown
                        .final_potential
                        .cmp(&all_rows[a].potential_breakdown.final_potential)
                });
                let mut picked: Vec<usize> = Vec::with_capacity(TOP_BY_POTENTIAL + STRATIFIED_CONTEXT + 1);
                picked.extend_from_slice(&matching[..TOP_BY_POTENTIAL]);
                let rest = &matching[TOP_BY_POTENTIAL..];
                let step = (rest.len() / STRATIFIED_CONTEXT).max(1);
                for &idx in rest.iter().step_by(step).take(STRATIFIED_CONTEXT) {
                    picked.push(idx);
                }
                if let Some(sel) = selected_scenario
                    && let Some(sel_idx) = all_rows.iter().position(|r| r.scenario_name == sel)
                    && !picked.contains(&sel_idx)
                {
                    picked.push(sel_idx);
                }
                picked
            } else {
                matching
            };

            // Paint lowest potential first so high-value green dots sit cleanly on top.
            candidates.sort_unstable_by_key(|&i| all_rows[i].potential_breakdown.final_potential);

            let plot_w = inner_w.max(200.0);
            let (outer_rect, resp) =
                ui.allocate_exact_size(Vec2::new(plot_w, plot_h), Sense::click());
            let painter = ui.painter_at(outer_rect);

            let pad_left = 48.0;
            let pad_right = 14.0;
            let pad_top = 10.0;
            let pad_bottom = 24.0;
            let plot_rect = Rect::from_min_max(
                Pos2::new(outer_rect.left() + pad_left, outer_rect.top() + pad_top),
                Pos2::new(outer_rect.right() - pad_right, outer_rect.bottom() - pad_bottom),
            );

            painter.rect_filled(plot_rect, CornerRadius::same(3), theme::BG_COLOR);
            painter.rect_stroke(
                plot_rect,
                CornerRadius::same(3),
                Stroke::new(1.0_f32, theme::BORDER_COLOR),
                egui::StrokeKind::Inside,
            );

            // Compute log10(entries) range.
            let mut min_log = 2.0f64;
            let mut max_log = 5.6f64;
            if !candidates.is_empty() {
                let mut lo = f64::INFINITY;
                let mut hi = f64::NEG_INFINITY;
                for &i in &candidates {
                    let le = (all_rows[i].entries.max(1) as f64).log10();
                    lo = lo.min(le);
                    hi = hi.max(le);
                }
                min_log = (lo - 0.1).max(1.5);
                max_log = (hi + 0.15).max(min_log + 1.0);
            }

            // Dedicated UNPL lane with clean breathing gap before the percentile axis.
            let show_unpl_lane = *opp_filter != OpportunityFilter::Played;
            let unpl_divider_x = plot_rect.left() + 54.0;
            let pct_left_x = if show_unpl_lane {
                unpl_divider_x + 14.0
            } else {
                plot_rect.left() + 6.0
            };
            let pct_w = (plot_rect.right() - 6.0 - pct_left_x).max(40.0);

            // Prevent thousands of unplayed dots from fusing into a solid pillar inside the UNPL lane:
            // keep the top 140 highest-potential unplayed scenarios plus an evenly strided background sample.
            const UNPL_TOP_CAP: usize = 140;
            const UNPL_BG_CAP: usize = 90;
            let unpl_total = candidates
                .iter()
                .filter(|&&i| all_rows[i].potential_breakdown.current_pct.is_none())
                .count();
            if unpl_total > UNPL_TOP_CAP + UNPL_BG_CAP {
                let mut unpl: Vec<usize> = Vec::with_capacity(unpl_total);
                let mut played: Vec<usize> = Vec::with_capacity(candidates.len() - unpl_total);
                for &idx in &candidates {
                    if all_rows[idx].potential_breakdown.current_pct.is_none() {
                        unpl.push(idx);
                    } else {
                        played.push(idx);
                    }
                }
                // `candidates` is already sorted ascending by potential, so the top-potential unplayed sit at the end.
                let split = unpl.len().saturating_sub(UNPL_TOP_CAP);
                let bg_slice = &unpl[..split];
                let step = (bg_slice.len() / UNPL_BG_CAP).max(1);
                let mut kept_unpl: Vec<usize> = Vec::with_capacity(UNPL_TOP_CAP + UNPL_BG_CAP + 1);
                for &idx in bg_slice.iter().step_by(step).take(UNPL_BG_CAP) {
                    kept_unpl.push(idx);
                }
                kept_unpl.extend_from_slice(&unpl[split..]);
                if let Some(sel) = selected_scenario
                    && let Some(&sel_idx) =
                        unpl.iter().find(|&&i| all_rows[i].scenario_name == sel)
                    && !kept_unpl.contains(&sel_idx)
                {
                    kept_unpl.push(sel_idx);
                }
                played.extend(kept_unpl);
                played.sort_unstable_by_key(|&i| all_rows[i].potential_breakdown.final_potential);
                candidates = played;
            }
            let unpl_dense = unpl_total > 120;

            // Logit X maps 20%..99.6% linearly in log-odds space so the 90%..99.5% region expands cleanly!
            const LOGIT_MIN: f64 = -1.3863; // logit(0.20)
            const LOGIT_MAX: f64 = 5.5175; // logit(0.996)
            let use_logit = *opp_logit_x;

            let x_for_pct = |pct: f64| -> f32 {
                let frac = if use_logit {
                    let l = logit((pct / 100.0).clamp(0.05, 0.999));
                    ((l - LOGIT_MIN) / (LOGIT_MAX - LOGIT_MIN)).clamp(0.0, 1.0)
                } else {
                    (pct / 100.0).clamp(0.0, 1.0)
                };
                pct_left_x + pct_w * (frac as f32)
            };
            let y_for_log = |le: f64| -> f32 {
                let t = ((le - min_log) / (max_log - min_log)).clamp(0.0, 1.0) as f32;
                plot_rect.bottom() - t * plot_rect.height()
            };

            // Horizontal log-scale gridlines & Y ticks.
            let y_ticks: &[(f64, &str)] = &[
                (2.0, "100"),
                (2.69897, "500"),
                (3.0, "1k"),
                (3.69897, "5k"),
                (4.0, "10k"),
                (4.69897, "50k"),
                (5.0, "100k"),
                (5.69897, "500k"),
            ];
            let axis_font = FontId::proportional(10.5);
            for &(le, lbl) in y_ticks {
                if le < min_log - 0.01 || le > max_log + 0.01 {
                    continue;
                }
                let y = y_for_log(le);
                painter.line_segment(
                    [Pos2::new(plot_rect.left(), y), Pos2::new(plot_rect.right(), y)],
                    Stroke::new(1.0_f32, theme::GRID_LINE),
                );
                painter.text(
                    Pos2::new(plot_rect.left() - 6.0, y),
                    egui::Align2::RIGHT_CENTER,
                    lbl,
                    axis_font.clone(),
                    theme::TEXT_SECONDARY,
                );
            }

            // Vertical UNPL lane divider & X ticks.
            if show_unpl_lane {
                painter.line_segment(
                    [
                        Pos2::new(unpl_divider_x, plot_rect.top()),
                        Pos2::new(unpl_divider_x, plot_rect.bottom()),
                    ],
                    Stroke::new(1.0_f32, theme::BORDER_COLOR),
                );
                painter.text(
                    Pos2::new((plot_rect.left() + unpl_divider_x) * 0.5, plot_rect.bottom() + 12.0),
                    egui::Align2::CENTER_CENTER,
                    "UNPL",
                    axis_font.clone(),
                    theme::PRIMARY_RED,
                );
            }

            let x_ticks: &[(f64, &str)] = if use_logit {
                if pct_w >= 420.0 {
                    &[
                        (25.0, "25%"),
                        (50.0, "50%"),
                        (75.0, "75%"),
                        (90.0, "90%"),
                        (95.0, "95%"),
                        (98.0, "98%"),
                        (99.0, "99%"),
                        (99.5, "99.5%"),
                    ]
                } else {
                    &[
                        (25.0, "25%"),
                        (50.0, "50%"),
                        (75.0, "75%"),
                        (90.0, "90%"),
                        (98.0, "98%"),
                        (99.5, "99.5%"),
                    ]
                }
            } else {
                &[
                    (0.0, "0%"),
                    (25.0, "25%"),
                    (50.0, "50%"),
                    (75.0, "75%"),
                    (100.0, "100%"),
                ]
            };
            for &(pct_tick, lbl) in x_ticks {
                let x = x_for_pct(pct_tick);
                painter.line_segment(
                    [Pos2::new(x, plot_rect.top()), Pos2::new(x, plot_rect.bottom())],
                    Stroke::new(1.0_f32, theme::GRID_LINE),
                );
                painter.text(
                    Pos2::new(x, plot_rect.bottom() + 12.0),
                    egui::Align2::CENTER_CENTER,
                    lbl,
                    axis_font.clone(),
                    theme::TEXT_SECONDARY,
                );
            }

            // Fitted logit-population skill curve overlay (straight diagonal on Logit X!).
            if curve.sample_count >= 5 {
                let steps = 48;
                let mut curve_pts = Vec::with_capacity(steps + 1);
                for s in 0..=steps {
                    let le = min_log + (max_log - min_log) * (s as f64 / steps as f64);
                    let pct = sigmoid(curve.intercept + curve.slope * le) * 100.0;
                    curve_pts.push(Pos2::new(x_for_pct(pct), y_for_log(le)));
                }
                painter.add(Shape::line(
                    curve_pts,
                    Stroke::new(
                        2.0_f32,
                        Color32::from_rgba_unmultiplied(46, 204, 113, 200),
                    ),
                ));
            }

            // Paint dots & run pointer hit-testing.
            let pointer_pos = resp.hover_pos();
            let mut hovered: Option<(usize, Pos2, f32)> = None;
            let mut selected_pos: Option<Pos2> = None;

            for &idx in &candidates {
                let row = &all_rows[idx];
                let bd = &row.potential_breakdown;
                let le = (row.entries.max(1) as f64).log10();
                let y = y_for_log(le);
                let is_unpl = bd.current_pct.is_none();
                let x = match bd.current_pct {
                    Some(pct) => x_for_pct(pct),
                    None => {
                        let hash = row
                            .lid
                            .bytes()
                            .fold(2166136261u32, |acc, b| acc.wrapping_mul(16777619) ^ u32::from(b));
                        let frac = (hash % 1000) as f32 / 1000.0;
                        plot_rect.left()
                            + 5.0
                            + frac * ((unpl_divider_x - plot_rect.left()) - 10.0).max(4.0)
                    }
                };
                let pos = Pos2::new(x, y);
                let pot = bd.final_potential;

                let (base_rgb, base_alpha, base_r): ((u8, u8, u8), u8, f32) = if pot >= 2_500 {
                    ((46, 204, 113), 225, 3.8_f32)
                } else if pot >= 800 {
                    ((251, 191, 36), 195, 3.0_f32)
                } else if pot >= 250 {
                    ((96, 165, 250), 150, 2.5_f32)
                } else {
                    ((120, 124, 146), 100, 2.0_f32)
                };
                let (alpha, radius) = if is_unpl && unpl_dense {
                    (((base_alpha as f32) * 0.68).round() as u8, (base_r * 0.80).max(1.8))
                } else {
                    (base_alpha, base_r)
                };
                let color = Color32::from_rgba_unmultiplied(base_rgb.0, base_rgb.1, base_rgb.2, alpha);

                painter.circle_filled(pos, radius, color);

                if selected_scenario == Some(row.scenario_name.as_str()) {
                    selected_pos = Some(pos);
                }

                if let Some(p) = pointer_pos {
                    let d = p.distance(pos);
                    if d <= 10.0 {
                        let better = match hovered {
                            None => true,
                            Some((prev_idx, _, prev_d)) => {
                                d < prev_d - 1.5
                                    || ((d - prev_d).abs() <= 1.5
                                        && pot
                                            > all_rows[prev_idx].potential_breakdown.final_potential)
                            }
                        };
                        if better {
                            hovered = Some((idx, pos, d));
                        }
                    }
                }
            }

            if let Some(sel_p) = selected_pos {
                painter.circle_stroke(sel_p, 6.0_f32, Stroke::new(2.0_f32, theme::PRIMARY_RED));
            }

            if let Some((h_idx, h_pos, _)) = hovered {
                let row = &all_rows[h_idx];
                let bd = &row.potential_breakdown;
                painter.circle_stroke(h_pos, 6.5_f32, Stroke::new(1.8_f32, Color32::WHITE));
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);

                if resp.double_clicked() {
                    actions.select_scenario = Some(row.scenario_name.clone());
                    actions.play_scenario = Some(row.scenario_name.clone());
                } else if resp.clicked() {
                    actions.select_scenario = Some(row.scenario_name.clone());
                }

                egui::show_tooltip_at_pointer(
                    ui.ctx(),
                    ui.layer_id(),
                    egui::Id::new("opp_map_hover_tooltip"),
                    |ui| {
                        ui.label(theme::bold_text(&row.scenario_name, 12.5, theme::TEXT_PRIMARY));
                        let pos_str = match (row.my_rank, bd.current_pct) {
                            (Some(r), Some(p)) => {
                                format!("Rank #{} ({p:.1}%)", format_with_commas(r))
                            }
                            _ => "Unplayed".to_string(),
                        };
                        ui.label(
                            RichText::new(format!(
                                "Entries: {} · {pos_str}",
                                format_with_commas(row.entries)
                            ))
                            .color(theme::TEXT_SECONDARY)
                            .size(11.5),
                        );
                        ui.label(
                            RichText::new(format!(
                                "Potential: {} (Target {:.1}%)",
                                format_with_commas(bd.final_potential),
                                bd.expected_pct
                            ))
                            .color(theme::AUTOPLAY_GREEN)
                            .size(11.5),
                        );
                        ui.label(
                            RichText::new("Click to inspect · Double-click to play")
                                .color(theme::TEXT_SECONDARY)
                                .size(10.5),
                        );
                    },
                );
            }

            // Legend footer
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                legend_dot(ui, theme::AUTOPLAY_GREEN, "High (>=2.5k)");
                legend_dot(ui, theme::YELLOW, "Medium (800-2.5k)");
                legend_dot(ui, theme::LOG_TEXT, "Low (250-800)");
                legend_dot(
                    ui,
                    Color32::from_rgba_unmultiplied(120, 124, 146, 180),
                    "Baseline/Crushed (<250)",
                );
                ui.label(
                    RichText::new(format!(
                        "Showing {} of {} scenarios",
                        format_with_commas(candidates.len() as i64),
                        format_with_commas(total_matching as i64)
                    ))
                    .color(theme::TEXT_MUTED)
                    .size(10.5),
                );
            });

            // Inline Selected Scenario bar (replaces the need for the side Inspector on Analytics).
            if let Some(sel_name) = selected_scenario
                && let Some(sel_row) = all_rows.iter().find(|r| r.scenario_name == sel_name)
            {
                let bd = &sel_row.potential_breakdown;
                let pot_col = if bd.is_unsynced_played {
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
                let rank_txt = match (sel_row.my_rank, bd.current_pct) {
                    (Some(r), Some(p)) => format!(
                        "#{} ({:.2}%)",
                        format_with_commas(r),
                        p
                    ),
                    _ if bd.is_unsynced_played => "Unsynced".to_string(),
                    _ => "Unplayed".to_string(),
                };
                ui.add_space(5.0);
                let sel_bar_w = (inner_w - 22.0).max(160.0);
                Frame::new()
                    .fill(theme::SURFACE_COLOR)
                    .stroke(Stroke::new(1.0_f32, theme::BORDER_COLOR))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(Margin::symmetric(10, 5))
                    .show(ui, |ui| {
                        ui.set_min_width(sel_bar_w);
                        ui.set_max_width(sel_bar_w);
                        ui.allocate_ui_with_layout(
                            Vec2::new(sel_bar_w, theme::TOOLBAR_CONTROL_H),
                            Layout::right_to_left(Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                if theme::compact_secondary_button(ui, "Inspect in Tracker", true)
                                    .on_hover_text(
                                        "Jump to this scenario in the Tracker tab and open the Scenario Inspector",
                                    )
                                    .clicked()
                                {
                                    actions.inspect_in_tracker = Some(sel_row.scenario_name.clone());
                                }
                                if theme::compact_play_button(ui, "Play", true)
                                    .on_hover_text("Launch this scenario in KovaaK's")
                                    .clicked()
                                {
                                    actions.play_scenario = Some(sel_row.scenario_name.clone());
                                }
                                let left_w = ui.available_width().max(80.0);
                                theme::centered_row(ui, left_w, theme::TOOLBAR_CONTROL_H, |ui| {
                                    ui.set_max_width(left_w);
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    ui.label(
                                        RichText::new("Selected:")
                                            .color(theme::TEXT_MUTED)
                                            .size(11.0),
                                    );
                                    ui.add(
                                        egui::Label::new(theme::bold_text(
                                            &sel_row.scenario_name,
                                            11.5,
                                            theme::TEXT_PRIMARY,
                                        ))
                                        .truncate(),
                                    );
                                    ui.label(
                                        RichText::new(format!(
                                            "· {} entries · {rank_txt}",
                                            format_with_commas(sel_row.entries),
                                        ))
                                        .color(theme::TEXT_SECONDARY)
                                        .size(11.0),
                                    );
                                    ui.label(theme::bold_text(
                                        format!(
                                            "· Climb Score {}",
                                            format_with_commas(bd.final_potential)
                                        ),
                                        11.2,
                                        pot_col,
                                    ));
                                });
                            },
                        );
                    });
            }
        });
}

fn legend_dot(ui: &mut egui::Ui, color: Color32, text: &str) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        let (r, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
        ui.painter().circle_filled(r.center(), 3.5_f32, color);
        ui.label(RichText::new(text).color(theme::TEXT_SECONDARY).size(10.8));
    });
}

fn render_calibration_card(
    ui: &mut egui::Ui,
    events: &[ScoreEventRecord],
    metrics: &CalibrationMetrics,
    height: f32,
    actions: &mut AnalyticsActions,
) {
    Frame::new()
        .fill(theme::INPUT_BG)
        .stroke(Stroke::new(1.0_f32, theme::BORDER_COLOR))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            ui.set_min_height(height);
            ui.horizontal(|ui| {
                ui.label(theme::bold_text(
                    "Predicted vs. Actual Climb",
                    13.0,
                    theme::TEXT_PRIMARY,
                ));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let note = match metrics.positive_realization_pct {
                        Some(r) => format!("All positive = {r:.0}% realized"),
                        None => "Diagonal = 100%".to_string(),
                    };
                    ui.label(RichText::new(note).color(theme::TEXT_SECONDARY).size(10.5))
                        .on_hover_text(
                            "Ratio of actual climb points gained to predicted Climb Score across all positive-gain runs (the top KPI tracks first-run unplayed realization when available)",
                        );
                });
            });
            ui.add_space(6.0);

            let valid: Vec<&ScoreEventRecord> = events
                .iter()
                .filter(|ev| ev.potential_before.is_some_and(|p| p > 0))
                .collect();

            let plot_h = (height - 78.0).max(94.0);
            let plot_w = ui.available_width().max(180.0);
            let (outer_rect, resp) =
                ui.allocate_exact_size(Vec2::new(plot_w, plot_h), Sense::click());
            let painter = ui.painter_at(outer_rect);

            let pad_left = 44.0;
            let pad_right = 12.0;
            let pad_top = 8.0;
            let pad_bottom = 22.0;
            let plot_rect = Rect::from_min_max(
                Pos2::new(outer_rect.left() + pad_left, outer_rect.top() + pad_top),
                Pos2::new(outer_rect.right() - pad_right, outer_rect.bottom() - pad_bottom),
            );
            painter.rect_filled(plot_rect, CornerRadius::same(3), theme::BG_COLOR);
            painter.rect_stroke(
                plot_rect,
                CornerRadius::same(3),
                Stroke::new(1.0_f32, theme::BORDER_COLOR),
                egui::StrokeKind::Inside,
            );

            if valid.is_empty() {
                painter.text(
                    plot_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "Play scenarios with KovaaK's open to populate calibration data",
                    FontId::proportional(11.5),
                    theme::TEXT_SECONDARY,
                );
                return;
            }

            let mut max_val = 1000.0f64;
            for ev in &valid {
                max_val = max_val
                    .max(ev.potential_before.unwrap_or(0) as f64)
                    .max(ev.climb_points_delta.max(0) as f64);
            }
            max_val *= 1.08;
            let max_sqrt = max_val.sqrt();

            let x_for = |v: f64| -> f32 {
                let t = (v.max(0.0).sqrt() / max_sqrt).clamp(0.0, 1.0) as f32;
                plot_rect.left() + t * plot_rect.width()
            };
            let y_for = |v: f64| -> f32 {
                let t = (v.max(0.0).sqrt() / max_sqrt).clamp(0.0, 1.0) as f32;
                plot_rect.bottom() - t * plot_rect.height()
            };

            let axis_font = FontId::proportional(10.0);
            for frac in [0.0, 0.25, 0.5, 0.75, 1.0] {
                let v = (frac * max_sqrt).powi(2);
                let x = plot_rect.left() + frac as f32 * plot_rect.width();
                let y = plot_rect.bottom() - frac as f32 * plot_rect.height();
                painter.line_segment(
                    [Pos2::new(x, plot_rect.top()), Pos2::new(x, plot_rect.bottom())],
                    Stroke::new(1.0_f32, theme::GRID_LINE),
                );
                painter.line_segment(
                    [Pos2::new(plot_rect.left(), y), Pos2::new(plot_rect.right(), y)],
                    Stroke::new(1.0_f32, theme::GRID_LINE),
                );
                let lbl = compact_pts(v.round() as i64);
                painter.text(
                    Pos2::new(plot_rect.left() - 5.0, y),
                    egui::Align2::RIGHT_CENTER,
                    &lbl,
                    axis_font.clone(),
                    theme::TEXT_SECONDARY,
                );
                painter.text(
                    Pos2::new(x, plot_rect.bottom() + 11.0),
                    egui::Align2::CENTER_CENTER,
                    &lbl,
                    axis_font.clone(),
                    theme::TEXT_SECONDARY,
                );
            }

            // Diagonal y = x perfect-calibration reference line + subtle axis labels.
            painter.line_segment(
                [
                    Pos2::new(plot_rect.left(), plot_rect.bottom()),
                    Pos2::new(plot_rect.right(), plot_rect.top()),
                ],
                Stroke::new(
                    1.2_f32,
                    Color32::from_rgba_unmultiplied(168, 170, 182, 110),
                ),
            );
            painter.text(
                Pos2::new(plot_rect.left() + 6.0, plot_rect.top() + 5.0),
                egui::Align2::LEFT_TOP,
                "Actual ↑",
                FontId::proportional(9.5),
                theme::TEXT_MUTED,
            );
            painter.text(
                Pos2::new(plot_rect.right() - 6.0, plot_rect.bottom() - 4.0),
                egui::Align2::RIGHT_BOTTOM,
                "Predicted →",
                FontId::proportional(9.5),
                theme::TEXT_MUTED,
            );
            painter.text(
                Pos2::new(plot_rect.right() - 10.0, plot_rect.top() + 14.0),
                egui::Align2::RIGHT_TOP,
                "y = x",
                FontId::proportional(9.5),
                theme::TEXT_MUTED,
            );

            let pointer = resp.hover_pos();
            let mut hovered: Option<(&ScoreEventRecord, Pos2, f32)> = None;
            for ev in &valid {
                let pred = ev.potential_before.unwrap_or(0) as f64;
                let act = ev.climb_points_delta.max(0) as f64;
                let pos = Pos2::new(x_for(pred), y_for(act));
                let color = if ev.rank_before.is_none() {
                    theme::AUTOPLAY_GREEN
                } else if ev.climb_points_delta > 0 {
                    theme::PRIMARY_RED
                } else {
                    Color32::from_rgba_unmultiplied(140, 144, 164, 150)
                };
                let radius = if ev.climb_points_delta > 0 { 4.2_f32 } else { 3.0_f32 };
                painter.circle_filled(pos, radius, color);

                if let Some(p) = pointer {
                    let d = p.distance(pos);
                    if d <= 10.0 && hovered.is_none_or(|(_, _, bd)| d < bd) {
                        hovered = Some((ev, pos, d));
                    }
                }
            }

            if let Some((ev, pos, _)) = hovered {
                painter.circle_stroke(pos, 6.5_f32, Stroke::new(1.6_f32, Color32::WHITE));
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                if resp.clicked() {
                    actions.select_scenario = Some(ev.scenario_name.clone());
                }
                egui::show_tooltip_at_pointer(
                    ui.ctx(),
                    ui.layer_id(),
                    egui::Id::new("cal_chart_hover_tooltip"),
                    |ui| {
                        ui.label(theme::bold_text(&ev.scenario_name, 12.0, theme::TEXT_PRIMARY));
                        ui.label(
                            RichText::new(format!(
                                "Predicted: {}  |  Actual: {} climb pts",
                                format_with_commas(ev.potential_before.unwrap_or(0)),
                                format_signed_pts(ev.climb_points_delta)
                            ))
                            .color(if ev.climb_points_delta > 0 {
                                theme::AUTOPLAY_GREEN
                            } else {
                                theme::TEXT_SECONDARY
                            })
                            .size(11.2),
                        );
                        let rank_txt = match ev.rank_before {
                            Some(old) => format!(
                                "#{} → #{}",
                                format_with_commas(old),
                                format_with_commas(ev.rank_after)
                            ),
                            None => format!("UNPL → #{}", format_with_commas(ev.rank_after)),
                        };
                        let dur_txt = match ev.recent_duration_secs {
                            Some(d) => format!(" · {d:.0}s"),
                            None => String::new(),
                        };
                        ui.label(
                            RichText::new(format!(
                                "{rank_txt} · {} run(s){dur_txt}",
                                ev.recent_runs_count.max(1)
                            ))
                            .color(theme::TEXT_SECONDARY)
                            .size(10.8),
                        );
                    },
                );
            }

            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                legend_dot(ui, theme::AUTOPLAY_GREEN, "First-run unplayed");
                legend_dot(ui, theme::PRIMARY_RED, "Played PB climb");
                legend_dot(ui, theme::TEXT_SECONDARY, "Zero-gain run");
            });
        });
}

fn render_recent_gains_card(
    ui: &mut egui::Ui,
    events: &[ScoreEventRecord],
    selected_scenario: Option<&str>,
    now_unix: i64,
    height: f32,
    actions: &mut AnalyticsActions,
) {
    Frame::new()
        .fill(theme::INPUT_BG)
        .stroke(Stroke::new(1.0_f32, theme::BORDER_COLOR))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            ui.set_min_height(height);
            ui.horizontal(|ui| {
                ui.label(theme::bold_text(
                    "Recent Synced Runs",
                    13.0,
                    theme::TEXT_PRIMARY,
                ));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("{} logged", events.len()))
                            .color(theme::TEXT_MUTED)
                            .size(10.8),
                    );
                });
            });
            ui.add_space(6.0);

            let scroll_h = (height - 30.0).max(110.0);
            if events.is_empty() {
                ui.add_space(24.0);
                ui.label(
                    RichText::new("No local runs synced yet.")
                        .color(theme::TEXT_SECONDARY)
                        .size(11.5),
                );
                return;
            }

            // Reserve scrollbar gutter so right-aligned point deltas never collide with the thumb.
            let scroll_bar_w = ui.spacing().scroll.allocated_width().max(12.0);
            let row_w = (ui.available_width() - scroll_bar_w).max(160.0);

            egui::ScrollArea::vertical()
                .id_salt("recent_gains_feed_scroll")
                .max_height(scroll_h)
                .min_scrolled_height(scroll_h)
                .show(ui, |ui| {
                    ui.set_width(row_w);
                    ui.set_max_width(row_w);
                    ui.spacing_mut().item_spacing.y = 3.0;
                    for (i, ev) in events.iter().take(60).enumerate() {
                        if i > 0 {
                            let (sep_r, _) =
                                ui.allocate_exact_size(Vec2::new(row_w, 3.0), Sense::hover());
                            ui.painter().line_segment(
                                [
                                    Pos2::new(sep_r.left(), sep_r.center().y),
                                    Pos2::new(sep_r.right(), sep_r.center().y),
                                ],
                                Stroke::new(1.0_f32, theme::GRID_LINE),
                            );
                        }
                        let is_sel = selected_scenario == Some(ev.scenario_name.as_str());
                        let (row_rect, row_resp) =
                            ui.allocate_exact_size(Vec2::new(row_w, 36.0), Sense::click());
                        row_resp.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::WidgetType::SelectableLabel,
                                true,
                                is_sel,
                                &ev.scenario_name,
                            )
                        });
                        if row_resp.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if is_sel {
                            ui.painter().rect(
                                row_rect,
                                CornerRadius::same(3),
                                theme::ROW_SELECT_BG,
                                Stroke::new(1.0_f32, theme::ROW_SELECT_BORDER),
                                egui::StrokeKind::Inside,
                            );
                        } else if row_resp.hovered() {
                            ui.painter().rect_filled(
                                row_rect,
                                CornerRadius::same(3),
                                theme::SURFACE_HOVER,
                            );
                        }

                        let mut play_clicked = false;
                        let mut child = ui.new_child(
                            egui::UiBuilder::new()
                                .max_rect(row_rect.shrink2(Vec2::new(4.0, 2.0)))
                                .layout(Layout::left_to_right(Align::Center)),
                        );
                        child.spacing_mut().item_spacing.x = 5.0;
                        if theme::play_icon_button(&mut child, 20.0)
                            .on_hover_text(format!("Launch {} in KovaaK's", ev.scenario_name))
                            .clicked()
                        {
                            play_clicked = true;
                            actions.play_scenario = Some(ev.scenario_name.clone());
                        }

                        let text_w = (child.available_width()).max(80.0);
                        child.vertical(|ui| {
                            ui.set_width(text_w);
                            ui.spacing_mut().item_spacing.y = 1.0;
                            ui.horizontal(|ui| {
                                let pts_str =
                                    format!("{} pts", format_signed_pts(ev.climb_points_delta));
                                let col = if ev.climb_points_delta > 0 {
                                    theme::AUTOPLAY_GREEN
                                } else if ev.climb_points_delta < 0 {
                                    theme::ORANGE
                                } else {
                                    theme::TEXT_SECONDARY
                                };
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.add(
                                        egui::Label::new(theme::bold_text(&pts_str, 11.2, col))
                                            .selectable(false)
                                            .sense(Sense::empty()),
                                    );
                                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                        ui.add(
                                            egui::Label::new(theme::bold_text(
                                                &ev.scenario_name,
                                                11.2,
                                                theme::TEXT_PRIMARY,
                                            ))
                                            .truncate()
                                            .selectable(false)
                                            .sense(Sense::empty()),
                                        );
                                    });
                                });
                            });
                            let rank_txt = match ev.rank_before {
                                Some(old) => format!(
                                    "#{} → #{}",
                                    format_with_commas(old),
                                    format_with_commas(ev.rank_after)
                                ),
                                None => {
                                    format!("UNPL → #{}", format_with_commas(ev.rank_after))
                                }
                            };
                            let pred_txt = match ev.potential_before {
                                Some(p) => format!(" · est {}", format_with_commas(p)),
                                None => String::new(),
                            };
                            let dur_txt = match ev.recent_duration_secs {
                                Some(d) => format!(" · {d:.0}s"),
                                None => String::new(),
                            };
                            let age_txt = format_relative_age(now_unix - ev.recorded_at);
                            ui.horizontal(|ui| {
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(age_txt)
                                                .color(theme::TEXT_MUTED)
                                                .size(10.2),
                                        )
                                        .selectable(false)
                                        .sense(Sense::empty()),
                                    );
                                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(format!(
                                                    "{rank_txt}{pred_txt}{dur_txt}"
                                                ))
                                                .color(theme::TEXT_SECONDARY)
                                                .size(10.3),
                                            )
                                            .truncate()
                                            .selectable(false)
                                            .sense(Sense::empty()),
                                        );
                                    });
                                });
                            });
                        });

                        if !play_clicked {
                            if row_resp.double_clicked() {
                                actions.select_scenario = Some(ev.scenario_name.clone());
                                actions.play_scenario = Some(ev.scenario_name.clone());
                            } else if row_resp.clicked() {
                                actions.select_scenario = Some(ev.scenario_name.clone());
                            }
                        }
                    }
                });
        });
}

/// Paint a compact 7-day popularity sparkline for the Potential Inspector from `history_series`.
pub fn paint_popularity_sparkline(
    ui: &mut egui::Ui,
    points: &[(String, u32)],
    new_24h: i64,
    trend_per_day: f64,
) {
    let w = ui.available_width().max(120.0);
    let h = 48.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, h), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(4), theme::INPUT_BG);
    painter.rect_stroke(
        rect,
        CornerRadius::same(4),
        Stroke::new(1.0_f32, theme::BORDER_COLOR),
        egui::StrokeKind::Inside,
    );

    if points.len() < 2 {
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "No 7-day history samples",
            FontId::proportional(10.8),
            theme::TEXT_SECONDARY,
        );
        return;
    }

    let min_v = points.iter().map(|(_, c)| *c).min().unwrap_or(0) as f64;
    let max_v = points.iter().map(|(_, c)| *c).max().unwrap_or(0) as f64;
    let span = (max_v - min_v).max(1.0);

    // Reserve a dedicated left Y-range gutter so min/max labels (e.g. "1.1M", "96k") never
    // collide with the plotted sparkline stroke.
    let gutter_w = 38.0;
    let gutter_x = rect.left() + gutter_w;
    let pad_l = gutter_w + 5.0;
    let pad_r = 7.0;
    let pad_y = 7.0;
    let inner_w = (rect.width() - pad_l - pad_r).max(12.0);
    let inner_h = (rect.height() - pad_y * 2.0).max(8.0);

    painter.line_segment(
        [
            Pos2::new(gutter_x, rect.top() + 3.0),
            Pos2::new(gutter_x, rect.bottom() - 3.0),
        ],
        Stroke::new(1.0_f32, theme::GRID_LINE),
    );
    painter.text(
        Pos2::new(gutter_x - 4.0, rect.top() + 4.0),
        egui::Align2::RIGHT_TOP,
        compact_pts(max_v.round() as i64),
        FontId::proportional(9.5),
        theme::TEXT_MUTED,
    );
    painter.text(
        Pos2::new(gutter_x - 4.0, rect.bottom() - 4.0),
        egui::Align2::RIGHT_BOTTOM,
        compact_pts(min_v.round() as i64),
        FontId::proportional(9.5),
        theme::TEXT_MUTED,
    );

    let n = points.len();
    let pts: Vec<Pos2> = points
        .iter()
        .enumerate()
        .map(|(i, &(_, c))| {
            let x = rect.left() + pad_l + inner_w * (i as f32 / (n - 1).max(1) as f32);
            let frac = ((c as f64 - min_v) / span).clamp(0.0, 1.0) as f32;
            let y = rect.bottom() - pad_y - frac * inner_h;
            Pos2::new(x, y)
        })
        .collect();

    painter.add(Shape::line(pts.clone(), Stroke::new(1.8_f32, theme::LOG_TEXT)));

    if let Some(pointer) = resp.hover_pos() {
        let mut nearest: Option<(usize, Pos2, f32)> = None;
        for (i, &pt) in pts.iter().enumerate() {
            let d = (pointer.x - pt.x).abs();
            if d <= 12.0 && nearest.is_none_or(|(_, _, bd)| d < bd) {
                nearest = Some((i, pt, d));
            }
        }
        if let Some((idx, pt, _)) = nearest {
            painter.circle_filled(pt, 3.2, Color32::WHITE);
            painter.circle_stroke(pt, 5.0, Stroke::new(1.4_f32, theme::LOG_TEXT));
            let (ts, count) = &points[idx];
            let ts_short = ts.get(..16).unwrap_or(ts.as_str()).replace('T', " ");
            egui::show_tooltip_at_pointer(
                ui.ctx(),
                ui.layer_id(),
                egui::Id::new("pop_sparkline_tip"),
                |ui| {
                    ui.label(theme::bold_text(
                        format!("{} entries", format_with_commas(*count as i64)),
                        11.5,
                        theme::TEXT_PRIMARY,
                    ));
                    ui.label(RichText::new(ts_short).color(theme::TEXT_SECONDARY).size(10.5));
                },
            );
        }
    }

    let first_c = points.first().map(|(_, c)| *c as i64).unwrap_or(0);
    let last_c = points.last().map(|(_, c)| *c as i64).unwrap_or(0);
    let total_delta = last_c - first_c;
    let caption = format!(
        "{} samples · 7d {} · 24h {} ({:+.1}/d)",
        points.len(),
        format_signed_pts(total_delta),
        format_signed_pts(new_24h),
        trend_per_day
    );
    ui.add_space(2.0);
    ui.label(
        RichText::new(caption)
            .color(theme::TEXT_SECONDARY)
            .size(10.5),
    );
}

fn compact_pts(v: i64) -> String {
    if v >= 1_000_000 {
        format!("{:.1}M", v as f64 / 1_000_000.0)
    } else if v >= 10_000 {
        format!("{:.0}k", v as f64 / 1_000.0)
    } else if v >= 1_000 {
        format!("{:.1}k", v as f64 / 1_000.0)
    } else {
        v.to_string()
    }
}

fn format_signed_pts(v: i64) -> String {
    if v > 0 {
        format!("+{}", format_with_commas(v))
    } else {
        format_with_commas(v)
    }
}

fn format_relative_age(secs: i64) -> String {
    if secs < 60 {
        "just now".to_string()
    } else if secs < 3_600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86_400 {
        format!("{}h ago", secs / 3_600)
    } else {
        format!("{}d ago", secs / 86_400)
    }
}
