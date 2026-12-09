//! Aimer Twin & Aiming DNA dashboard view.
//!
//! Renders native `egui::Painter` charts matching KovaaKs Tracker's dark theme:
//! - User Aiming DNA diverging horizontal bar chart across core aiming disciplines
//! - Offline Friend Twins (`Exact Twins`, `Aim-DNA / Style`, `Evil Twins / Nemeses`)
//! - Live Global Search (`Exact Twin`, `Pro Mentor (+1.2)`, `Padawan (-1.2)`) across KovaaK's
//! - Interactive Head-to-Head shape overlay chart and clickable scenario breakdown

use egui::{
    Align, Color32, CornerRadius, FontId, Frame, Layout, Margin, Pos2, Rect, RichText, Sense,
    Stroke, Vec2,
};

use crate::scoring::format_with_commas;
use crate::twin::{
    FriendTwinReport, FriendTwinRow, GlobalHuntMode, GlobalTwinReport, GlobalTwinRow,
    HeadToHeadRow, SubtagComparison, UserAimDna,
};
use crate::ui::theme;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TwinSourceTab {
    #[default]
    Friends,
    Global,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FriendArchetype {
    #[default]
    Exact,
    AimDna,
    Nemesis,
}

#[derive(Debug, Clone, Default)]
pub struct TwinViewState {
    pub source: TwinSourceTab,
    pub friend_archetype: FriendArchetype,
    pub selected_friend: Option<String>,
    pub selected_global: Option<String>,
    pub global_mode: GlobalHuntMode,
    pub strangers_only: bool,
    pub show_modifiers: bool,
    pub dna_collapsed: bool,
    pub dna_collapse_initialized: bool,
    pub friend_filter: String,
}

#[derive(Debug, Clone, Default)]
pub struct GlobalHuntUiStatus {
    pub running: bool,
    pub stage: String,
    pub current: usize,
    pub total: usize,
    pub error: Option<String>,
}

#[derive(Debug, Default)]
pub struct TwinActions {
    pub start_global_hunt: Option<(GlobalHuntMode, bool)>,
    pub cancel_global_hunt: bool,
    pub jump_to_scenario: Option<String>,
    pub play_scenario: Option<String>,
}

fn format_top_pct(rank: i64, entries: i64) -> String {
    let pct = (rank as f64 / entries.max(1) as f64) * 100.0;
    if pct < 0.1 {
        format!("{pct:.3}%")
    } else if pct < 1.0 {
        format!("{pct:.2}%")
    } else {
        format!("{pct:.1}%")
    }
}

fn format_gap(diff: f64) -> String {
    if diff.abs() < 0.05 {
        "Even".to_string()
    } else if diff > 0.0 {
        format!("You +{diff:.2}")
    } else {
        format!("Them +{:.2}", -diff)
    }
}

fn card_frame() -> Frame {
    Frame::new()
        .fill(theme::INPUT_BG)
        .stroke(Stroke::new(1.0_f32, theme::BORDER_COLOR))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(10, 8))
}

/// Render the complete Aimer Twin dashboard inside the main central panel.
pub fn render_twin_view(
    ui: &mut egui::Ui,
    friend_report: &FriendTwinReport,
    global_report: Option<&GlobalTwinReport>,
    global_status: &GlobalHuntUiStatus,
    state: &mut TwinViewState,
) -> TwinActions {
    let mut actions = TwinActions::default();
    let content_w = (ui.available_width() - ui.spacing().scroll.allocated_width()).max(260.0);

    egui::ScrollArea::vertical()
        .id_salt("aimer_twin_main_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_width(content_w);
            ui.set_max_width(content_w);

            if friend_report.user_dna.played_count < 5 {
                card_frame().show(ui, |ui| {
                    ui.set_width((content_w - 22.0).max(200.0));
                    ui.label(theme::bold_text(
                        "Not enough played scenarios yet",
                        13.0,
                        theme::TEXT_PRIMARY,
                    ));
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(
                            "Sync at least 5 played scenarios (click Refresh in the header) to build your Aiming DNA and match against friends or global players.",
                        )
                        .color(theme::TEXT_SECONDARY)
                        .size(12.0),
                    );
                });
                return;
            }

            // Auto-collapse the tall DNA chart once on real accounts with >8 core subtags
            // so the actionable Head-to-Head scenarios stay above the fold (users can expand anytime).
            if !state.dna_collapse_initialized {
                let core_cnt = friend_report
                    .user_dna
                    .subtags
                    .iter()
                    .filter(|s| s.is_core)
                    .count();
                if core_cnt > 8 {
                    state.dna_collapsed = true;
                }
                state.dna_collapse_initialized = true;
            }

            // 1. User Aiming DNA Card (collapsible so twin comparison gets extra room when desired)
            render_user_dna_card(
                ui,
                content_w,
                &friend_report.user_dna,
                &mut state.show_modifiers,
                &mut state.dna_collapsed,
            );
            ui.add_space(8.0);

            // 2. Source & archetype segmented controls
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                let friends_label = format!("Friends ({})", friend_report.qualified_friends);
                let global_label = if global_status.running {
                    "Global Search (Scanning...)".to_string()
                } else if let Some(rep) = global_report {
                    format!("Global Search ({} verified)", rep.results.len())
                } else {
                    "Global Search (2.3M+)".to_string()
                };
                let source_opts: &[(TwinSourceTab, &str, Color32)] = &[
                    (TwinSourceTab::Friends, &friends_label, theme::NEUTRAL_ACCENT),
                    (TwinSourceTab::Global, &global_label, theme::NEUTRAL_ACCENT),
                ];
                theme::segmented_control(ui, source_opts, &mut state.source, true);

                if state.source == TwinSourceTab::Friends {
                    let nem_label = format!("Evil Twins ({})", friend_report.nemeses.len());
                    let arch_opts: &[(FriendArchetype, &str, Color32)] = &[
                        (FriendArchetype::Exact, "Exact Twins", theme::NEUTRAL_ACCENT),
                        (FriendArchetype::AimDna, "Aim-DNA / Style", theme::NEUTRAL_ACCENT),
                        (FriendArchetype::Nemesis, &nem_label, theme::NEUTRAL_ACCENT),
                    ];
                    theme::segmented_control(ui, arch_opts, &mut state.friend_archetype, true);
                }
            });
            ui.add_space(6.0);

            // 3. Body: Friends or Global
            match state.source {
                TwinSourceTab::Friends => {
                    render_friends_section(ui, content_w, friend_report, state, &mut actions);
                }
                TwinSourceTab::Global => {
                    render_global_section(
                        ui,
                        content_w,
                        global_report,
                        global_status,
                        state,
                        &mut actions,
                    );
                }
            }
            ui.add_space(8.0);
        });

    actions
}

fn render_user_dna_card(
    ui: &mut egui::Ui,
    content_w: f32,
    dna: &UserAimDna,
    show_modifiers: &mut bool,
    collapsed: &mut bool,
) {
    card_frame().show(ui, |ui| {
        let inner_w = (content_w - 22.0).max(200.0);
        ui.set_width(inner_w);
        ui.set_max_width(inner_w);

        let render_dna_hdr = |ui: &mut egui::Ui,
                              show_modifiers: &mut bool,
                              collapsed: &mut bool| {
            let toggle_resp = theme::disclosure_chevron_button(
                ui,
                !*collapsed,
                20.0,
                "Toggle Your Aiming DNA",
            )
            .on_hover_text(if *collapsed {
                "Expand Your Aiming DNA chart"
            } else {
                "Collapse Your Aiming DNA chart for more comparison space"
            });
            if toggle_resp.clicked() {
                *collapsed = !*collapsed;
            }
            ui.label(theme::bold_text(
                "Your Aiming DNA",
                13.5,
                theme::TEXT_PRIMARY,
            ));
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!(
                    "All {} played  ·  Expected: @1k Top {:.1}% · @10k Top {:.1}% · @100k Top {:.2}%",
                    format_with_commas(dna.played_count as i64),
                    dna.top_pct_at_1k,
                    dna.top_pct_at_10k,
                    dna.top_pct_at_100k,
                ))
                .color(theme::TEXT_SECONDARY)
                .size(11.3),
            )
            .on_hover_text(
                "Global Aiming DNA across all your played scenarios (logit skill offset vs. your own baseline: + stronger, − weaker)",
            );
            if !*collapsed {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    theme::styled_checkbox(ui, show_modifiers, "Show modifiers");
                });
            }
        };
        if inner_w >= 680.0 {
            theme::centered_row(ui, inner_w, 22.0, |ui| {
                render_dna_hdr(ui, show_modifiers, collapsed);
            });
        } else {
            ui.horizontal_wrapped(|ui| {
                render_dna_hdr(ui, show_modifiers, collapsed);
            });
        }
        if *collapsed {
            let core: Vec<_> = dna.subtags.iter().filter(|s| s.is_core).collect();
            if let (Some(best), Some(worst)) = (core.first(), core.last())
                && core.len() >= 2
            {
                ui.add_space(3.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.add_space(24.0);
                    ui.label(RichText::new("Strongest:").color(theme::TEXT_MUTED).size(10.8));
                    ui.label(theme::bold_text(
                        format!("{} ({:+.2})", best.label, best.residual),
                        10.8,
                        theme::AUTOPLAY_GREEN,
                    ));
                    ui.label(RichText::new("·  Weakest:").color(theme::TEXT_MUTED).size(10.8));
                    ui.label(theme::bold_text(
                        format!("{} ({:+.2})", worst.label, worst.residual),
                        10.8,
                        theme::PRIMARY_RED,
                    ));
                    ui.label(
                        RichText::new(format!("·  {} categories (click › to expand)", core.len()))
                            .color(theme::TEXT_MUTED)
                            .size(10.5),
                    );
                });
            }
            return;
        }
        ui.add_space(6.0);

        let visible: Vec<_> = dna
            .subtags
            .iter()
            .filter(|s| *show_modifiers || s.is_core)
            .collect();
        if visible.is_empty() {
            ui.label(
                RichText::new("Play scenarios across more aim categories to populate your subtag profile.")
                    .color(theme::TEXT_SECONDARY)
                    .size(11.5),
            );
            return;
        }

        let max_abs = visible
            .iter()
            .map(|s| s.residual.abs())
            .fold(0.5_f64, f64::max) as f32;

        // 2-column compact bar grid on wide viewports so the DNA card stays sleek & scannable!
        let two_cols = inner_w >= 760.0 && visible.len() >= 6;
        if two_cols {
            let half = visible.len().div_ceil(2);
            let col_w = ((inner_w - 16.0) * 0.5).max(200.0);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 16.0;
                ui.vertical(|ui| {
                    ui.set_width(col_w);
                    for s in &visible[..half] {
                        paint_dna_bar_row(ui, col_w, s.label, s.is_core, s.count, s.residual, max_abs);
                    }
                });
                ui.vertical(|ui| {
                    ui.set_width(col_w);
                    for s in &visible[half..] {
                        paint_dna_bar_row(ui, col_w, s.label, s.is_core, s.count, s.residual, max_abs);
                    }
                });
            });
        } else {
            for s in &visible {
                paint_dna_bar_row(ui, inner_w, s.label, s.is_core, s.count, s.residual, max_abs);
            }
        }
    });
}

fn paint_dna_bar_row(
    ui: &mut egui::Ui,
    row_w: f32,
    label: &str,
    is_core: bool,
    count: usize,
    residual: f64,
    max_abs: f32,
) {
    let row_h = 20.0_f32;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(row_w, row_h), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let painter = ui.painter();
    if resp.hovered() {
        painter.rect_filled(rect, CornerRadius::same(3), theme::SURFACE_HOVER);
    }

    let label_w = 122.0_f32.min(row_w * 0.42);
    let val_w = 54.0_f32;
    let bar_left = rect.left() + label_w + 6.0;
    let bar_right = (rect.right() - val_w - 6.0).max(bar_left + 40.0);
    let bar_mid = (bar_left + bar_right) * 0.5;
    let half_span = ((bar_right - bar_left) * 0.5 - 2.0).max(4.0);

    let label_color = if is_core {
        theme::TEXT_PRIMARY
    } else {
        theme::TEXT_SECONDARY
    };
    painter.text(
        Pos2::new(rect.left() + 4.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        FontId::proportional(11.5),
        label_color,
    );

    // Subtle track & center zero line.
    let track = Rect::from_min_max(
        Pos2::new(bar_left, rect.center().y - 5.0),
        Pos2::new(bar_right, rect.center().y + 5.0),
    );
    painter.rect_filled(track, CornerRadius::same(2), theme::SURFACE_COLOR);
    painter.line_segment(
        [
            Pos2::new(bar_mid, rect.top() + 3.0),
            Pos2::new(bar_mid, rect.bottom() - 3.0),
        ],
        Stroke::new(1.0_f32, theme::BORDER_COLOR),
    );

    let norm = ((residual as f32) / max_abs).clamp(-1.0, 1.0);
    let bar_len = (norm.abs() * half_span).max(2.0);
    let (x0, x1, color) = if residual >= 0.0 {
        (bar_mid, bar_mid + bar_len, theme::AUTOPLAY_GREEN)
    } else {
        (bar_mid - bar_len, bar_mid, theme::PRIMARY_RED)
    };
    let bar_rect = Rect::from_min_max(
        Pos2::new(x0, rect.center().y - 4.5),
        Pos2::new(x1, rect.center().y + 4.5),
    );
    painter.rect_filled(bar_rect, CornerRadius::same(2), color);

    painter.text(
        Pos2::new(rect.right() - 4.0, rect.center().y),
        egui::Align2::RIGHT_CENTER,
        format!("{residual:+.2}"),
        FontId::proportional(11.2),
        color,
    );

    resp.on_hover_text(format!(
        "{label}: {residual:+.3} logits relative to your population curve ({count} played scenarios)"
    ));
}

fn render_friends_section(
    ui: &mut egui::Ui,
    content_w: f32,
    report: &FriendTwinReport,
    state: &mut TwinViewState,
    actions: &mut TwinActions,
) {
    let list: &[FriendTwinRow] = match state.friend_archetype {
        FriendArchetype::Exact => &report.exact_twins,
        FriendArchetype::AimDna => &report.dna_twins,
        FriendArchetype::Nemesis => &report.nemeses,
    };

    if list.is_empty() {
        card_frame().show(ui, |ui| {
            ui.set_width((content_w - 22.0).max(200.0));
            let msg = match state.friend_archetype {
                FriendArchetype::Nemesis => {
                    "No polar-opposite Evil Twins found among your qualified friends (none have negative Aim-DNA correlation)."
                }
                _ => {
                    "No friends currently have >= 25 shared scenarios across 3+ aim categories. Sync more scenarios or try Global Search."
                }
            };
            ui.label(RichText::new(msg).color(theme::TEXT_SECONDARY).size(12.0));
        });
        return;
    }

    // Ensure selection points to a valid entry in the active list.
    let selected_idx = state
        .selected_friend
        .as_deref()
        .and_then(|name| list.iter().position(|r| r.friend == name))
        .unwrap_or(0);
    let selected_row = &list[selected_idx];

    let gap = 10.0;
    if content_w >= 900.0 {
        let left_w = ((content_w - gap) * 0.48).max(330.0);
        let right_w = (content_w - gap - left_w).max(320.0);
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            ui.vertical(|ui| {
                ui.set_width(left_w);
                ui.set_max_width(left_w);
                render_friend_rankings_card(
                    ui,
                    left_w,
                    true,
                    list,
                    state.friend_archetype,
                    selected_idx,
                    &mut state.selected_friend,
                    &mut state.friend_filter,
                );
            });
            ui.vertical(|ui| {
                ui.set_width(right_w);
                ui.set_max_width(right_w);
                render_friend_spotlight_card(
                    ui,
                    right_w,
                    selected_row,
                    state.friend_archetype,
                    actions,
                );
            });
        });
    } else {
        render_friend_rankings_card(
            ui,
            content_w,
            false,
            list,
            state.friend_archetype,
            selected_idx,
            &mut state.selected_friend,
            &mut state.friend_filter,
        );
        ui.add_space(10.0);
        render_friend_spotlight_card(
            ui,
            content_w,
            selected_row,
            state.friend_archetype,
            actions,
        );
    }
}

/// Horizontal padding and inter-column gap shared by the Aimer Twin rankings tables.
const RANKINGS_ROW_PAD_X: f32 = 4.0;
const RANKINGS_COL_GAP: f32 = 4.0;

#[derive(Debug, Clone, Copy, PartialEq)]
struct FriendRankingsCols {
    rank: f32,
    name: f32,
    score: f32,
    shared: f32,
    gap: f32,
    rmse: f32,
    dna: f32,
}

impl FriendRankingsCols {
    fn compute(row_w: f32) -> Self {
        let usable = (row_w - 2.0 * RANKINGS_ROW_PAD_X - 6.0 * RANKINGS_COL_GAP).max(120.0);
        let base = [22.0_f32, 54.0, 48.0, 50.0, 42.0, 52.0];
        let fixed_sum: f32 = base.iter().sum();
        let min_name = 64.0_f32;
        let scale = if usable >= fixed_sum + min_name {
            1.0
        } else {
            ((usable - min_name).max(80.0) / fixed_sum).clamp(0.55, 1.0)
        };
        let rank = (base[0] * scale).floor();
        let score = (base[1] * scale).floor();
        let shared = (base[2] * scale).floor();
        let gap = (base[3] * scale).floor();
        let rmse = (base[4] * scale).floor();
        let dna = (base[5] * scale).floor();
        let name = (usable - (rank + score + shared + gap + rmse + dna)).max(40.0);
        Self {
            rank,
            name,
            score,
            shared,
            gap,
            rmse,
            dna,
        }
    }

    #[cfg(test)]
    fn total_outer_width(self) -> f32 {
        2.0 * RANKINGS_ROW_PAD_X
            + 6.0 * RANKINGS_COL_GAP
            + self.rank
            + self.name
            + self.score
            + self.shared
            + self.gap
            + self.rmse
            + self.dna
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct GlobalRankingsCols {
    rank: f32,
    name: f32,
    score: f32,
    live: f32,
    gap: f32,
    rmse: f32,
    resid: f32,
    dna: f32,
}

impl GlobalRankingsCols {
    fn compute(row_w: f32) -> Self {
        let usable = (row_w - 2.0 * RANKINGS_ROW_PAD_X - 7.0 * RANKINGS_COL_GAP).max(140.0);
        let base = [20.0_f32, 44.0, 36.0, 46.0, 40.0, 48.0, 46.0];
        let fixed_sum: f32 = base.iter().sum();
        let min_name = 72.0_f32;
        let scale = if usable >= fixed_sum + min_name {
            1.0
        } else {
            ((usable - min_name).max(96.0) / fixed_sum).clamp(0.55, 1.0)
        };
        let rank = (base[0] * scale).floor();
        let score = (base[1] * scale).floor();
        let live = (base[2] * scale).floor();
        let gap = (base[3] * scale).floor();
        let rmse = (base[4] * scale).floor();
        let resid = (base[5] * scale).floor();
        let dna = (base[6] * scale).floor();
        let name = (usable - (rank + score + live + gap + rmse + resid + dna)).max(40.0);
        Self {
            rank,
            name,
            score,
            live,
            gap,
            rmse,
            resid,
            dna,
        }
    }

    #[cfg(test)]
    fn total_outer_width(self) -> f32 {
        2.0 * RANKINGS_ROW_PAD_X
            + 7.0 * RANKINGS_COL_GAP
            + self.rank
            + self.name
            + self.score
            + self.live
            + self.gap
            + self.rmse
            + self.resid
            + self.dna
    }
}

const H2H_ROW_PAD_X: f32 = 2.0;
const H2H_COL_GAP: f32 = 4.0;

#[derive(Debug, Clone, Copy, PartialEq)]
struct HeadToHeadCols {
    play: f32,
    name: f32,
    rank: f32,
}

impl HeadToHeadCols {
    fn compute(row_w: f32) -> Self {
        let play = 18.0_f32;
        let usable = (row_w - 2.0 * H2H_ROW_PAD_X - 3.0 * H2H_COL_GAP - play).max(120.0);
        let rank = 104.0_f32.min(((usable - 80.0) * 0.5).max(58.0)).floor();
        let name = (usable - rank * 2.0).max(50.0);
        Self { play, name, rank }
    }

    #[cfg(test)]
    fn total_outer_width(self) -> f32 {
        2.0 * H2H_ROW_PAD_X + 3.0 * H2H_COL_GAP + self.play + self.name + self.rank * 2.0
    }
}

fn add_aligned_row_cell(
    ui: &mut egui::Ui,
    w: f32,
    h: f32,
    align_right: bool,
    text: impl Into<egui::WidgetText>,
) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, h), Sense::empty());
    let layout = if align_right {
        Layout::right_to_left(Align::Center)
    } else {
        Layout::left_to_right(Align::Center)
    };
    let mut cell = ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(layout));
    cell.add(
        egui::Label::new(text)
            .truncate()
            .selectable(false)
            .sense(Sense::empty()),
    );
}

fn add_aligned_header_cell(
    ui: &mut egui::Ui,
    w: f32,
    h: f32,
    align_right: bool,
    text: RichText,
    tooltip: Option<&str>,
) {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, h), Sense::hover());
    let layout = if align_right {
        Layout::right_to_left(Align::Center)
    } else {
        Layout::left_to_right(Align::Center)
    };
    let mut cell = ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(layout));
    cell.add(
        egui::Label::new(text)
            .truncate()
            .selectable(false)
            .sense(Sense::empty()),
    );
    if let Some(tip) = tooltip {
        resp.on_hover_text(tip);
    }
}

#[allow(clippy::too_many_arguments)]
fn render_friend_rankings_card(
    ui: &mut egui::Ui,
    outer_w: f32,
    side_by_side: bool,
    list: &[FriendTwinRow],
    archetype: FriendArchetype,
    selected_idx: usize,
    selected_name: &mut Option<String>,
    friend_filter: &mut String,
) {
    let (title, score_hdr, score_tip, accent) = match archetype {
        FriendArchetype::Exact => (
            "Exact Twins",
            "Exact",
            "Combined skill-proximity and Aim-DNA shape similarity score (higher = closer overall twin).",
            theme::LOG_TEXT,
        ),
        FriendArchetype::AimDna => (
            "Aim-DNA / Style Twins",
            "DNA",
            "Relative Aim-DNA shape match regardless of overall skill tier.",
            theme::YELLOW,
        ),
        FriendArchetype::Nemesis => (
            "Evil Twins / Nemeses",
            "Nemesis",
            "Same skill tier with polar-opposite aiming strengths and weaknesses.",
            theme::PRIMARY_RED,
        ),
    };

    card_frame().show(ui, |ui| {
        let inner_w = (outer_w - 22.0).max(200.0);
        ui.set_width(inner_w);
        ui.set_max_width(inner_w);

        let needle = friend_filter.trim().to_lowercase();
        let filtered_rows: Vec<(usize, &FriendTwinRow)> = list
            .iter()
            .enumerate()
            .filter(|(_, r)| needle.is_empty() || r.friend.to_lowercase().contains(&needle))
            .collect();

        // Consistent 26px header with Find friend filter across ALL friend archetypes
        // (Exact, Aim-DNA, Evil Twins) so headers and table rows never shift vertically.
        theme::centered_row(ui, inner_w, theme::TOOLBAR_CONTROL_H, |ui| {
            ui.label(theme::bold_text(title, 12.5, theme::TEXT_PRIMARY));
            let count_txt = if needle.is_empty() {
                format!("({})", list.len())
            } else {
                format!("({}/{})", filtered_rows.len(), list.len())
            };
            ui.label(RichText::new(count_txt).color(theme::TEXT_MUTED).size(11.0));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 3.0;
                if !friend_filter.is_empty()
                    && theme::compact_clear_button(ui, "Clear friend filter").clicked()
                {
                    friend_filter.clear();
                }
                ui.add(
                    egui::TextEdit::singleline(friend_filter)
                        .desired_width(124.0)
                        .margin(Margin::symmetric(6, 4))
                        .hint_text("Find friend..."),
                );
            });
        });
        ui.add_space(5.0);

        // Reserve space for the vertical ScrollArea bar and share exact row width & columns
        // between header and rows so labels align pixel-for-pixel and never exceed the highlight rect.
        let scroll_bar_w = ui.spacing().scroll.allocated_width().max(10.0);
        let row_w = (inner_w - scroll_bar_w).max(180.0);
        let cols = FriendRankingsCols::compute(row_w);

        // Header row
        let (hdr_rect, _) = ui.allocate_exact_size(Vec2::new(row_w, 16.0), Sense::hover());
        let mut hdr = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(hdr_rect.shrink2(Vec2::new(RANKINGS_ROW_PAD_X, 0.0)))
                .layout(Layout::left_to_right(Align::Center)),
        );
        hdr.spacing_mut().item_spacing.x = RANKINGS_COL_GAP;
        add_aligned_header_cell(
            &mut hdr,
            cols.rank,
            16.0,
            true,
            theme::bold_text("#", 10.5, theme::TEXT_SECONDARY),
            None,
        );
        add_aligned_header_cell(
            &mut hdr,
            cols.name,
            16.0,
            false,
            theme::bold_text("Friend", 10.5, theme::TEXT_SECONDARY),
            None,
        );
        add_aligned_header_cell(
            &mut hdr,
            cols.score,
            16.0,
            true,
            theme::bold_text(score_hdr, 10.5, accent),
            Some(score_tip),
        );
        add_aligned_header_cell(
            &mut hdr,
            cols.shared,
            16.0,
            true,
            theme::bold_text("Shared", 10.5, theme::TEXT_SECONDARY),
            Some("Number of leaderboards where both you and this friend have synced ranks."),
        );
        add_aligned_header_cell(
            &mut hdr,
            cols.gap,
            16.0,
            true,
            theme::bold_text("Gap", 10.5, theme::TEXT_SECONDARY),
            Some("Mean logit rank gap across shared scenarios (+ = you rank higher, - = they rank higher)."),
        );
        add_aligned_header_cell(
            &mut hdr,
            cols.rmse,
            16.0,
            true,
            theme::bold_text("Spread", 10.5, theme::TEXT_SECONDARY),
            Some("Rank spread (RMSE in log-odds) across shared scenarios — lower means closer head-to-head ranks."),
        );
        add_aligned_header_cell(
            &mut hdr,
            cols.dna,
            16.0,
            true,
            theme::bold_text("Style", 10.5, theme::TEXT_SECONDARY),
            Some("Aim-DNA style match (cosine similarity: +1.0 = identical strengths, -1.0 = opposite)."),
        );
        ui.separator();

        if filtered_rows.is_empty() {
            ui.add_space(12.0);
            ui.label(
                RichText::new("No friends match that filter.")
                    .color(theme::TEXT_SECONDARY)
                    .size(11.5),
            );
            return;
        }

        // Keep left rankings card silhouette balanced beside the Spotlight card across all
        // archetypes (including shorter Evil Twins lists) when laid out side-by-side.
        let mut scroll = egui::ScrollArea::vertical()
            .id_salt(("friend_twin_list", archetype as u8))
            .max_height(460.0);
        if side_by_side {
            scroll = scroll
                .min_scrolled_height(460.0)
                .auto_shrink([false, false]);
        } else {
            scroll = scroll.auto_shrink([false, true]);
        }
        scroll.show(ui, |ui| {
                for (vis_idx, &(orig_idx, row)) in filtered_rows.iter().enumerate() {
                    let is_sel = orig_idx == selected_idx;
                    let (rect, resp) =
                        ui.allocate_exact_size(Vec2::new(row_w, 25.0), Sense::click());
                    resp.widget_info(|| {
                        egui::WidgetInfo::selected(
                            egui::WidgetType::SelectableLabel,
                            true,
                            is_sel,
                            &row.friend,
                        )
                    });
                    if resp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    let bg = if is_sel {
                        theme::ROW_SELECT_BG
                    } else if resp.hovered() {
                        theme::SURFACE_HOVER
                    } else if vis_idx % 2 == 1 {
                        theme::ROW_ALT_BG
                    } else {
                        Color32::TRANSPARENT
                    };
                    if bg != Color32::TRANSPARENT {
                        ui.painter().rect_filled(rect, CornerRadius::same(3), bg);
                    }
                    if is_sel {
                        ui.painter().rect_stroke(
                            rect,
                            CornerRadius::same(3),
                            Stroke::new(1.0_f32, theme::ROW_SELECT_BORDER),
                            egui::StrokeKind::Inside,
                        );
                    }

                    let score_val = match archetype {
                        FriendArchetype::Exact => row.exact_score,
                        FriendArchetype::AimDna => row.dna_score,
                        FriendArchetype::Nemesis => row.nemesis_score,
                    };
                    let dna_str = row
                        .dna_cos
                        .map(|c| format!("{c:+.2}"))
                        .unwrap_or_else(|| "—".to_string());
                    let dna_col = match row.dna_cos {
                        Some(c) if c >= 0.45 => theme::AUTOPLAY_GREEN,
                        Some(c) if c <= -0.25 => theme::PRIMARY_RED,
                        _ => theme::TEXT_SECONDARY,
                    };

                    let mut child = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(rect.shrink2(Vec2::new(RANKINGS_ROW_PAD_X, 2.0)))
                            .layout(Layout::left_to_right(Align::Center)),
                    );
                    child.spacing_mut().item_spacing.x = RANKINGS_COL_GAP;
                    add_aligned_row_cell(
                        &mut child,
                        cols.rank,
                        20.0,
                        true,
                        RichText::new(format!("{}", orig_idx + 1))
                            .color(theme::TEXT_MUTED)
                            .size(11.0),
                    );
                    add_aligned_row_cell(
                        &mut child,
                        cols.name,
                        20.0,
                        false,
                        theme::bold_text(&row.friend, 11.5, theme::TEXT_PRIMARY),
                    );
                    add_aligned_row_cell(
                        &mut child,
                        cols.score,
                        20.0,
                        true,
                        theme::bold_text(format!("{score_val:.1}"), 11.5, accent),
                    );
                    add_aligned_row_cell(
                        &mut child,
                        cols.shared,
                        20.0,
                        true,
                        RichText::new(format_with_commas(row.overlap as i64))
                            .color(theme::TEXT_SECONDARY)
                            .size(11.0),
                    );
                    add_aligned_row_cell(
                        &mut child,
                        cols.gap,
                        20.0,
                        true,
                        RichText::new(format!("{:+.2}", row.mean_logit_diff))
                            .color(theme::TEXT_SECONDARY)
                            .size(11.0),
                    );
                    add_aligned_row_cell(
                        &mut child,
                        cols.rmse,
                        20.0,
                        true,
                        RichText::new(format!("{:.2}", row.rmse_logit))
                            .color(theme::TEXT_SECONDARY)
                            .size(11.0),
                    );
                    add_aligned_row_cell(
                        &mut child,
                        cols.dna,
                        20.0,
                        true,
                        RichText::new(dna_str).color(dna_col).size(11.2),
                    );

                    if resp.clicked() {
                        *selected_name = Some(row.friend.clone());
                    }
                }
            });
    });
}

fn render_friend_spotlight_card(
    ui: &mut egui::Ui,
    outer_w: f32,
    row: &FriendTwinRow,
    archetype: FriendArchetype,
    actions: &mut TwinActions,
) {
    // Keep opponent comparison accent consistent (Blue = You, Orange = Other Player)
    // across Exact Twins, Aim-DNA, Evil Twins, and Global Search.
    let other_color = theme::ORANGE;

    card_frame().show(ui, |ui| {
        let inner_w = (outer_w - 22.0).max(200.0);
        ui.set_width(inner_w);
        ui.set_max_width(inner_w);

        let dna_txt = row
            .dna_cos
            .map(|c| format!("{c:+.2}"))
            .unwrap_or_else(|| "n/a".to_string());
        let render_spot_hdr = |ui: &mut egui::Ui| {
            ui.label(theme::bold_text(&row.friend, 14.0, other_color));
            ui.add_space(4.0);
            ui.add(
                egui::Label::new(
                    RichText::new(format!(
                        "{} shared · {} · Style {} · Spread {:.2}",
                        format_with_commas(row.overlap as i64),
                        format_gap(row.mean_logit_diff),
                        dna_txt,
                        row.rmse_logit,
                    ))
                    .color(theme::TEXT_SECONDARY)
                    .size(11.2),
                )
                .truncate(),
            )
            .on_hover_text(format!(
                "Model details — RMSE: {:.2} · Residual r: {:+.2} · Aim-DNA cosine: {}",
                row.rmse_logit, row.resid_corr, dna_txt,
            ));
        };
        if inner_w >= 420.0 {
            theme::centered_row(ui, inner_w, theme::TOOLBAR_CONTROL_H, |ui| {
                render_spot_hdr(ui);
            });
        } else {
            ui.horizontal_wrapped(|ui| {
                render_spot_hdr(ui);
            });
        }
        ui.add_space(5.0);

        paint_subtag_comparison_chart(
            ui,
            inner_w,
            &row.subtag_comparison,
            row.overlap,
            "You",
            &row.friend,
            theme::LOG_TEXT,
            other_color,
        );
        ui.add_space(8.0);

        let (h2h_title, h2h_rows) = match archetype {
            FriendArchetype::Nemesis => (
                "Biggest Opposite Swings (click scenario to open in Tracker)",
                row.divergent_scenarios.as_slice(),
            ),
            _ => (
                "Closest Shared Ranks (click scenario to open in Tracker)",
                row.closest_scenarios.as_slice(),
            ),
        };
        render_head_to_head_table(
            ui,
            inner_w,
            h2h_title,
            h2h_rows,
            &row.friend,
            other_color,
            actions,
        );
    });
}

fn render_global_section(
    ui: &mut egui::Ui,
    content_w: f32,
    report: Option<&GlobalTwinReport>,
    status: &GlobalHuntUiStatus,
    state: &mut TwinViewState,
    actions: &mut TwinActions,
) {
    // Control bar card
    card_frame().show(ui, |ui| {
        let inner_w = (content_w - 22.0).max(200.0);
        ui.set_width(inner_w);
        ui.set_max_width(inner_w);

        let render_global_controls =
            |ui: &mut egui::Ui, state: &mut TwinViewState, actions: &mut TwinActions| {
                ui.label(theme::bold_text("Mode:", 11.5, theme::TEXT_SECONDARY));
                let mode_opts: &[(GlobalHuntMode, &str, Color32)] = &[
                    (GlobalHuntMode::Exact, GlobalHuntMode::Exact.label(), theme::NEUTRAL_ACCENT),
                    (
                        GlobalHuntMode::Mentor,
                        GlobalHuntMode::Mentor.label(),
                        theme::NEUTRAL_ACCENT,
                    ),
                    (
                        GlobalHuntMode::Padawan,
                        GlobalHuntMode::Padawan.label(),
                        theme::NEUTRAL_ACCENT,
                    ),
                ];
                theme::segmented_control(ui, mode_opts, &mut state.global_mode, !status.running);
                ui.add_space(6.0);
                theme::styled_checkbox(ui, &mut state.strangers_only, "Strangers only");

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if status.running {
                        if theme::icon_button(
                            ui,
                            theme::ButtonIcon::Stop,
                            Some("Stop Scan"),
                            theme::ButtonStyle::danger_outline(),
                        )
                        .clicked()
                        {
                            actions.cancel_global_hunt = true;
                        }
                    } else if theme::action_button(
                        ui,
                        "Scan Global Leaderboards",
                        theme::PRIMARY_RED,
                        true,
                    )
                    .on_hover_text(
                        "Scans ~26 diverse anchors around your rank (or shifted rank), screens top global players, and verifies live ranks via public KovaaK's API (no login needed).",
                    )
                    .clicked()
                    {
                        actions.start_global_hunt = Some((state.global_mode, state.strangers_only));
                    }
                });
            };
        if inner_w >= 640.0 {
            theme::centered_row(ui, inner_w, 28.0, |ui| {
                render_global_controls(ui, state, actions);
            });
        } else {
            ui.horizontal_wrapped(|ui| {
                render_global_controls(ui, state, actions);
            });
        }

        if status.running {
            ui.add_space(6.0);
            let frac = if status.total > 0 {
                (status.current as f32 / status.total as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            ui.add(
                egui::ProgressBar::new(frac)
                    .desired_width(inner_w)
                    .text(status.stage.as_str()),
            );
        } else if let Some(err) = &status.error {
            ui.add_space(4.0);
            ui.label(RichText::new(err).color(theme::PRIMARY_RED).size(11.5));
        } else if let Some(rep) = report {
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!(
                    "Last scan ({}): {} anchors · {} unique players spotted · {} screened · {} live-verified.",
                    rep.mode.label(),
                    rep.anchors_scanned,
                    format_with_commas(rep.unique_players_seen as i64),
                    rep.candidates_screened,
                    rep.live_verified_count,
                ))
                .color(theme::TEXT_SECONDARY)
                .size(11.2),
            );
        } else {
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "Find your closest aiming twin across all ~2.3M KovaaK's accounts using public leaderboard neighborhood co-occurrence + live rank verification (~60s).",
                )
                .color(theme::TEXT_SECONDARY)
                .size(11.5),
            );
        }
    });

    let Some(rep) = report else {
        if !status.running {
            ui.add_space(10.0);
            render_global_empty_guide(ui, content_w, state.global_mode);
        }
        return;
    };
    if rep.results.is_empty() {
        ui.add_space(10.0);
        card_frame().show(ui, |ui| {
            ui.set_width((content_w - 22.0).max(200.0));
            ui.label(
                RichText::new("No live-verified global matches met the overlap threshold for this scan. Try toggling 'Strangers only' or running another mode.")
                    .color(theme::TEXT_SECONDARY)
                    .size(12.0),
            );
        });
        return;
    }

    ui.add_space(8.0);

    let selected_idx = state
        .selected_global
        .as_deref()
        .and_then(|u| rep.results.iter().position(|r| r.webapp_username == u))
        .unwrap_or(0);
    let selected_row = &rep.results[selected_idx];

    let gap = 10.0;
    if content_w >= 920.0 {
        let left_w = ((content_w - gap) * 0.48).max(340.0);
        let right_w = (content_w - gap - left_w).max(320.0);
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            ui.vertical(|ui| {
                ui.set_width(left_w);
                ui.set_max_width(left_w);
                render_global_rankings_card(
                    ui,
                    left_w,
                    rep,
                    selected_idx,
                    &mut state.selected_global,
                );
            });
            ui.vertical(|ui| {
                ui.set_width(right_w);
                ui.set_max_width(right_w);
                render_global_spotlight_card(ui, right_w, selected_row, rep.mode, actions);
            });
        });
    } else {
        render_global_rankings_card(
            ui,
            content_w,
            rep,
            selected_idx,
            &mut state.selected_global,
        );
        ui.add_space(10.0);
        render_global_spotlight_card(ui, content_w, selected_row, rep.mode, actions);
    }
}

fn render_global_rankings_card(
    ui: &mut egui::Ui,
    outer_w: f32,
    rep: &GlobalTwinReport,
    selected_idx: usize,
    selected_user: &mut Option<String>,
) {
    card_frame().show(ui, |ui| {
        let inner_w = (outer_w - 22.0).max(200.0);
        ui.set_width(inner_w);
        ui.set_max_width(inner_w);

        ui.label(theme::bold_text(
            format!("Live-Verified Global Matches — {}", rep.mode.label()),
            12.5,
            theme::TEXT_PRIMARY,
        ));
        ui.add_space(6.0);

        let cols = GlobalRankingsCols::compute(inner_w);

        let (hdr_rect, _) = ui.allocate_exact_size(Vec2::new(inner_w, 16.0), Sense::hover());
        let mut hdr = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(hdr_rect.shrink2(Vec2::new(RANKINGS_ROW_PAD_X, 0.0)))
                .layout(Layout::left_to_right(Align::Center)),
        );
        hdr.spacing_mut().item_spacing.x = RANKINGS_COL_GAP;
        add_aligned_header_cell(
            &mut hdr,
            cols.rank,
            16.0,
            true,
            theme::bold_text("#", 10.5, theme::TEXT_SECONDARY),
            None,
        );
        add_aligned_header_cell(
            &mut hdr,
            cols.name,
            16.0,
            false,
            theme::bold_text("Player", 10.5, theme::TEXT_SECONDARY),
            None,
        );
        add_aligned_header_cell(
            &mut hdr,
            cols.score,
            16.0,
            true,
            theme::bold_text("Match", 10.5, theme::ORANGE),
            Some("Composite live-verified twin match score."),
        );
        add_aligned_header_cell(
            &mut hdr,
            cols.live,
            16.0,
            true,
            theme::bold_text("Live", 10.5, theme::TEXT_SECONDARY),
            Some("Number of anchor leaderboards verified live."),
        );
        add_aligned_header_cell(
            &mut hdr,
            cols.gap,
            16.0,
            true,
            theme::bold_text("Gap", 10.5, theme::TEXT_SECONDARY),
            Some("Mean logit rank gap across live-verified anchors."),
        );
        add_aligned_header_cell(
            &mut hdr,
            cols.rmse,
            16.0,
            true,
            theme::bold_text("Spread", 10.5, theme::TEXT_SECONDARY),
            Some("Rank spread (RMSE in log-odds) across verified anchors — lower means closer ranks."),
        );
        add_aligned_header_cell(
            &mut hdr,
            cols.resid,
            16.0,
            true,
            theme::bold_text("Corr", 10.5, theme::TEXT_SECONDARY),
            Some("Scenario-by-scenario residual strength correlation (Resid r)."),
        );
        add_aligned_header_cell(
            &mut hdr,
            cols.dna,
            16.0,
            true,
            theme::bold_text("Style", 10.5, theme::TEXT_SECONDARY),
            Some("Aim-DNA style match (sub-tag cosine similarity)."),
        );
        ui.separator();

        for (i, row) in rep.results.iter().enumerate() {
            let is_sel = i == selected_idx;
            let (rect, resp) = ui.allocate_exact_size(Vec2::new(inner_w, 26.0), Sense::click());
            resp.widget_info(|| {
                egui::WidgetInfo::selected(
                    egui::WidgetType::SelectableLabel,
                    true,
                    is_sel,
                    &row.webapp_username,
                )
            });
            if resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            let bg = if is_sel {
                theme::ROW_SELECT_BG
            } else if resp.hovered() {
                theme::SURFACE_HOVER
            } else if i % 2 == 1 {
                theme::ROW_ALT_BG
            } else {
                Color32::TRANSPARENT
            };
            if bg != Color32::TRANSPARENT {
                ui.painter().rect_filled(rect, CornerRadius::same(3), bg);
            }
            if is_sel {
                ui.painter().rect_stroke(
                    rect,
                    CornerRadius::same(3),
                    Stroke::new(1.0_f32, theme::ROW_SELECT_BORDER),
                    egui::StrokeKind::Inside,
                );
            }

            let mut child = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(rect.shrink2(Vec2::new(RANKINGS_ROW_PAD_X, 2.0)))
                    .layout(Layout::left_to_right(Align::Center)),
            );
            child.spacing_mut().item_spacing.x = RANKINGS_COL_GAP;
            add_aligned_row_cell(
                &mut child,
                cols.rank,
                20.0,
                true,
                RichText::new(format!("{}", i + 1))
                    .color(theme::TEXT_MUTED)
                    .size(11.0),
            );
            let mut name_job = egui::text::LayoutJob::default();
            name_job.append(
                &row.webapp_username,
                0.0,
                egui::TextFormat::simple(
                    FontId::new(11.5, theme::bold_family()),
                    theme::TEXT_PRIMARY,
                ),
            );
            if row.is_friend {
                name_job.append(
                    " [F]",
                    0.0,
                    egui::TextFormat::simple(FontId::proportional(10.5), theme::TEXT_MUTED),
                );
            }
            add_aligned_row_cell(&mut child, cols.name, 20.0, false, name_job);
            add_aligned_row_cell(
                &mut child,
                cols.score,
                20.0,
                true,
                theme::bold_text(format!("{:.1}", row.live_exact_score), 11.5, theme::ORANGE),
            );
            add_aligned_row_cell(
                &mut child,
                cols.live,
                20.0,
                true,
                RichText::new(format!("{}", row.live_shared))
                    .color(theme::TEXT_SECONDARY)
                    .size(11.0),
            );
            add_aligned_row_cell(
                &mut child,
                cols.gap,
                20.0,
                true,
                RichText::new(
                    row.live_mean_diff
                        .map(|v| format!("{v:+.2}"))
                        .unwrap_or_else(|| "—".to_string()),
                )
                .color(theme::TEXT_SECONDARY)
                .size(11.0),
            );
            add_aligned_row_cell(
                &mut child,
                cols.rmse,
                20.0,
                true,
                RichText::new(
                    row.live_rmse
                        .map(|v| format!("{v:.2}"))
                        .unwrap_or_else(|| "—".to_string()),
                )
                .color(theme::TEXT_SECONDARY)
                .size(11.0),
            );
            add_aligned_row_cell(
                &mut child,
                cols.resid,
                20.0,
                true,
                RichText::new(
                    row.live_resid_corr
                        .map(|v| format!("{v:+.2}"))
                        .unwrap_or_else(|| "—".to_string()),
                )
                .color(theme::TEXT_SECONDARY)
                .size(11.0),
            );
            let best_dna = row.live_dna_cos.or(row.tp_dna_cos);
            let dna_col = match best_dna {
                Some(c) if c >= 0.35 => theme::AUTOPLAY_GREEN,
                Some(c) if c <= -0.25 => theme::PRIMARY_RED,
                _ => theme::TEXT_SECONDARY,
            };
            add_aligned_row_cell(
                &mut child,
                cols.dna,
                20.0,
                true,
                RichText::new(
                    best_dna
                        .map(|v| format!("{v:+.2}"))
                        .unwrap_or_else(|| "—".to_string()),
                )
                .color(dna_col)
                .size(11.2),
            );

            if resp.clicked() {
                *selected_user = Some(row.webapp_username.clone());
            }
        }
        ui.add_space(4.0);
        ui.label(
            RichText::new("[F] = already on your friends list · Click any player for live head-to-head ranks")
                .color(theme::TEXT_SECONDARY)
                .size(10.5),
        );
    });
}

fn render_global_spotlight_card(
    ui: &mut egui::Ui,
    outer_w: f32,
    row: &GlobalTwinRow,
    mode: GlobalHuntMode,
    actions: &mut TwinActions,
) {
    card_frame().show(ui, |ui| {
        let inner_w = (outer_w - 22.0).max(200.0);
        ui.set_width(inner_w);
        ui.set_max_width(inner_w);

        ui.horizontal_wrapped(|ui| {
            ui.label(theme::bold_text(&row.webapp_username, 14.5, theme::ORANGE));
            let badge = if row.is_friend { "Friend" } else { "Stranger" };
            let (badge_fill, badge_stroke, badge_fg) = if row.is_friend {
                (
                    theme::SEGMENT_ACTIVE_BG,
                    theme::SEGMENT_ACTIVE_BORDER,
                    theme::TEXT_PRIMARY,
                )
            } else {
                (
                    theme::SURFACE_COLOR,
                    theme::BORDER_COLOR,
                    theme::TEXT_SECONDARY,
                )
            };
            Frame::new()
                .fill(badge_fill)
                .stroke(Stroke::new(1.0_f32, badge_stroke))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::symmetric(6, 1))
                .show(ui, |ui| {
                    ui.label(theme::bold_text(badge, 10.0, badge_fg));
                });
            ui.label(
                RichText::new(format!(
                    "{} total played · {} live verified ({} total shared)",
                    format_with_commas(row.total_played_reported as i64),
                    row.live_shared,
                    row.tp_shared,
                ))
                .color(theme::TEXT_SECONDARY)
                .size(11.2),
            );
        });
        ui.add_space(3.0);

        let gap_txt = row
            .live_mean_diff
            .map(format_gap)
            .unwrap_or_else(|| "n/a".to_string());
        let rmse_txt = row
            .live_rmse
            .map(|v| format!("{v:.2}"))
            .unwrap_or_else(|| "n/a".to_string());
        let rc_txt = row
            .live_resid_corr
            .map(|v| format!("{v:+.2}"))
            .unwrap_or_else(|| "n/a".to_string());
        let live_cos_txt = row
            .live_dna_cos
            .map(|v| format!("{v:+.2}"))
            .unwrap_or_else(|| "n/a".to_string());
        let tp_cos_txt = row
            .tp_dna_cos
            .map(|v| format!("{v:+.2}"))
            .unwrap_or_else(|| "n/a".to_string());

        ui.label(
            RichText::new(format!(
                "Mode: {} · {} · Style {} · Spread {}",
                mode.label(),
                gap_txt,
                live_cos_txt,
                rmse_txt,
            ))
            .color(theme::TEXT_SECONDARY)
            .size(11.0),
        )
        .on_hover_text(format!(
            "Model details — RMSE: {} · Live residual r: {} · Live DNA: {} · Broad DNA: {}",
            rmse_txt, rc_txt, live_cos_txt, tp_cos_txt,
        ));
        ui.add_space(4.0);

        paint_subtag_comparison_chart(
            ui,
            inner_w,
            &row.subtag_comparison,
            row.tp_shared.max(row.live_shared),
            "You",
            &row.webapp_username,
            theme::LOG_TEXT,
            theme::ORANGE,
        );
        ui.add_space(6.0);

        render_head_to_head_table(
            ui,
            inner_w,
            "Live-Verified Head-to-Head Ranks (click scenario to open in Tracker)",
            &row.sample_live_pairs,
            &row.webapp_username,
            theme::ORANGE,
            actions,
        );
    });
}

#[allow(clippy::too_many_arguments)]
fn paint_subtag_comparison_chart(
    ui: &mut egui::Ui,
    width: f32,
    rows: &[SubtagComparison],
    shared_count: usize,
    user_label: &str,
    other_label: &str,
    user_color: Color32,
    other_color: Color32,
) {
    if rows.is_empty() {
        ui.label(
            RichText::new("Not enough shared tagged scenarios for a subtag shape overlay.")
                .color(theme::TEXT_SECONDARY)
                .size(11.2),
        );
        return;
    }

    ui.horizontal_wrapped(|ui| {
        ui.label(theme::bold_text(
            format!("Relative DNA ({} shared)", format_with_commas(shared_count as i64)),
            11.5,
            theme::TEXT_PRIMARY,
        ))
        .on_hover_text(
            "Computed strictly across scenarios shared by both players (so values can differ slightly from your global Aiming DNA across all played scenarios)",
        );
        ui.add_space(6.0);
        let (dot_rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
        ui.painter()
            .circle_filled(dot_rect.center(), 4.0, user_color);
        ui.label(theme::bold_text(user_label, 10.5, user_color));
        ui.add_space(4.0);
        let (dia_rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
        let dc = dia_rect.center();
        let dd = 4.2_f32;
        ui.painter().add(egui::Shape::convex_polygon(
            vec![
                Pos2::new(dc.x, dc.y - dd),
                Pos2::new(dc.x + dd, dc.y),
                Pos2::new(dc.x, dc.y + dd),
                Pos2::new(dc.x - dd, dc.y),
            ],
            other_color,
            Stroke::NONE,
        ));
        ui.label(theme::bold_text(other_label, 10.5, other_color));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(
                RichText::new("− weaker · + stronger")
                    .color(theme::TEXT_MUTED)
                    .size(10.0),
            );
        });
    });
    ui.add_space(3.0);

    let max_abs = rows
        .iter()
        .map(|r| r.user_resid.abs().max(r.other_resid.abs()))
        .fold(0.5_f64, f64::max) as f32;

    for r in rows {
        let row_h = 18.0_f32;
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, row_h), Sense::hover());
        if !ui.is_rect_visible(rect) {
            continue;
        }
        let painter = ui.painter();
        if resp.hovered() {
            painter.rect_filled(rect, CornerRadius::same(2), theme::SURFACE_HOVER);
        }

        let label_w = 114.0_f32.min(width * 0.36);
        let right_w = 88.0_f32.min(width * 0.32);
        let track_l = rect.left() + label_w + 6.0;
        let track_r = (rect.right() - right_w - 6.0).max(track_l + 24.0);
        let mid = (track_l + track_r) * 0.5;
        let half_span = ((track_r - track_l) * 0.5 - 6.0).max(6.0);
        let cy = rect.center().y;

        painter.text(
            Pos2::new(rect.left() + 2.0, cy),
            egui::Align2::LEFT_CENTER,
            r.label,
            FontId::proportional(11.0),
            theme::TEXT_PRIMARY,
        );

        // Baseline + center zero tick.
        painter.line_segment(
            [Pos2::new(track_l, cy), Pos2::new(track_r, cy)],
            Stroke::new(1.0_f32, theme::SURFACE_COLOR),
        );
        painter.line_segment(
            [Pos2::new(mid, rect.top() + 3.0), Pos2::new(mid, rect.bottom() - 3.0)],
            Stroke::new(1.0_f32, theme::BORDER_COLOR),
        );

        let ux = mid + ((r.user_resid as f32 / max_abs).clamp(-1.0, 1.0)) * half_span;
        let ox = mid + ((r.other_resid as f32 / max_abs).clamp(-1.0, 1.0)) * half_span;

        // Connecting gap bar between You and Other.
        painter.line_segment(
            [Pos2::new(ux, cy), Pos2::new(ox, cy)],
            Stroke::new(2.0_f32, Color32::from_rgba_unmultiplied(168, 170, 182, 110)),
        );

        // User circle marker
        painter.circle_filled(Pos2::new(ux, cy), 4.2, user_color);

        // Other diamond marker
        let d = 4.6_f32;
        let diamond = vec![
            Pos2::new(ox, cy - d),
            Pos2::new(ox + d, cy),
            Pos2::new(ox, cy + d),
            Pos2::new(ox - d, cy),
        ];
        painter.add(egui::Shape::convex_polygon(
            diamond,
            other_color,
            Stroke::NONE,
        ));

        painter.text(
            Pos2::new(rect.right() - 2.0, cy),
            egui::Align2::RIGHT_CENTER,
            format!("{:+.2} / {:+.2}", r.user_resid, r.other_resid),
            FontId::proportional(10.5),
            theme::TEXT_SECONDARY,
        );

        resp.on_hover_text(format!(
            "{} ({} shared): {} {:+.3} vs {} {:+.3} (delta {:+.3})",
            r.label,
            r.shared_count,
            user_label,
            r.user_resid,
            other_label,
            r.other_resid,
            r.user_resid - r.other_resid
        ));
    }
}

fn render_global_empty_guide(ui: &mut egui::Ui, content_w: f32, active_mode: GlobalHuntMode) {
    let cards: &[(GlobalHuntMode, &str, &str, Color32)] = &[
        (
            GlobalHuntMode::Exact,
            "Exact Twin",
            "Scans ~26 diverse anchor leaderboards right around your own ranks to find players matching both your skill tier and your Aim-DNA shape.",
            theme::TEXT_PRIMARY,
        ),
        (
            GlobalHuntMode::Mentor,
            "Pro Mentor",
            "Searches ~1 tier above your ranks (+1.2 logit) to surface stronger aimers who share your exact style so you can study their playlists & scores.",
            theme::TEXT_PRIMARY,
        ),
        (
            GlobalHuntMode::Padawan,
            "Padawan",
            "Searches ~1 tier below your ranks (-1.2 logit) to spot rising players developing the same aim profile as yours.",
            theme::TEXT_PRIMARY,
        ),
    ];

    let gap = 10.0;
    if content_w >= 760.0 {
        let card_w = ((content_w - gap * 2.0) / 3.0).max(200.0);
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for &(mode, title, desc, accent) in cards {
                let is_active = mode == active_mode;
                ui.vertical(|ui| {
                    ui.set_width(card_w);
                    ui.set_max_width(card_w);
                    Frame::new()
                        .fill(if is_active {
                            theme::ROW_SELECT_BG
                        } else {
                            theme::INPUT_BG
                        })
                        .stroke(Stroke::new(
                            1.0_f32,
                            if is_active {
                                theme::ROW_SELECT_BORDER
                            } else {
                                theme::BORDER_COLOR
                            },
                        ))
                        .corner_radius(CornerRadius::same(4))
                        .inner_margin(Margin::symmetric(12, 10))
                        .show(ui, |ui| {
                            let inner_w = (card_w - 26.0).max(160.0);
                            ui.set_width(inner_w);
                            ui.set_max_width(inner_w);
                            ui.set_min_height(92.0);
                            ui.horizontal(|ui| {
                                ui.label(theme::bold_text(title, 12.5, accent));
                                if is_active {
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        ui.label(
                                            RichText::new("Selected")
                                                .color(theme::TEXT_SECONDARY)
                                                .size(10.5),
                                        );
                                    });
                                }
                            });
                            ui.add_space(5.0);
                            ui.label(RichText::new(desc).color(theme::TEXT_SECONDARY).size(11.3));
                        });
                });
            }
        });
    } else {
        for &(mode, title, desc, accent) in cards {
            let is_active = mode == active_mode;
            Frame::new()
                .fill(if is_active {
                    theme::ROW_SELECT_BG
                } else {
                    theme::INPUT_BG
                })
                .stroke(Stroke::new(
                    1.0_f32,
                    if is_active {
                        theme::ROW_SELECT_BORDER
                    } else {
                        theme::BORDER_COLOR
                    },
                ))
                .corner_radius(CornerRadius::same(4))
                .inner_margin(Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_width((content_w - 26.0).max(200.0));
                    ui.label(theme::bold_text(title, 12.0, accent));
                    ui.add_space(3.0);
                    ui.label(RichText::new(desc).color(theme::TEXT_SECONDARY).size(11.2));
                });
            ui.add_space(6.0);
        }
    }
}

fn render_head_to_head_table(
    ui: &mut egui::Ui,
    width: f32,
    title: &str,
    rows: &[HeadToHeadRow],
    other_name: &str,
    other_color: Color32,
    actions: &mut TwinActions,
) {
    ui.label(theme::bold_text(title, 11.5, theme::TEXT_PRIMARY));
    ui.add_space(4.0);
    if rows.is_empty() {
        ui.label(
            RichText::new("No head-to-head scenario rows available.")
                .color(theme::TEXT_SECONDARY)
                .size(11.0),
        );
        return;
    }

    let cols = HeadToHeadCols::compute(width);

    let (hdr_rect, _) = ui.allocate_exact_size(Vec2::new(width, 16.0), Sense::hover());
    let mut hdr = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(hdr_rect.shrink2(Vec2::new(H2H_ROW_PAD_X, 0.0)))
            .layout(Layout::left_to_right(Align::Center)),
    );
    hdr.spacing_mut().item_spacing.x = H2H_COL_GAP;
    add_aligned_header_cell(&mut hdr, cols.play, 16.0, false, RichText::new(""), None);
    add_aligned_header_cell(
        &mut hdr,
        cols.name,
        16.0,
        false,
        theme::bold_text("Scenario", 10.5, theme::TEXT_SECONDARY),
        None,
    );
    add_aligned_header_cell(
        &mut hdr,
        cols.rank,
        16.0,
        true,
        theme::bold_text("Your Rank", 10.5, theme::LOG_TEXT),
        None,
    );
    add_aligned_header_cell(
        &mut hdr,
        cols.rank,
        16.0,
        true,
        theme::bold_text(other_name, 10.5, other_color),
        None,
    );
    ui.separator();

    for (i, r) in rows.iter().take(12).enumerate() {
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 22.0), Sense::click());
        resp.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &r.scenario_name)
        });
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            ui.painter()
                .rect_filled(rect, CornerRadius::same(2), theme::SURFACE_HOVER);
        } else if i % 2 == 1 {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(2), theme::ROW_ALT_BG);
        }

        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect.shrink2(Vec2::new(H2H_ROW_PAD_X, 1.0)))
                .layout(Layout::left_to_right(Align::Center)),
        );
        child.spacing_mut().item_spacing.x = H2H_COL_GAP;
        let mut play_clicked = false;
        if theme::play_icon_button(&mut child, cols.play)
            .on_hover_text(format!("Launch {} in KovaaK's", r.scenario_name))
            .clicked()
        {
            play_clicked = true;
            actions.play_scenario = Some(r.scenario_name.clone());
        }
        add_aligned_row_cell(
            &mut child,
            cols.name,
            18.0,
            false,
            RichText::new(&r.scenario_name)
                .color(theme::TEXT_PRIMARY)
                .size(11.0),
        );
        add_aligned_row_cell(
            &mut child,
            cols.rank,
            18.0,
            true,
            RichText::new(format!(
                "#{} ({})",
                format_with_commas(r.user_rank),
                format_top_pct(r.user_rank, r.entries),
            ))
            .color(theme::TEXT_PRIMARY)
            .size(10.8),
        );
        let other_better = r.other_rank < r.user_rank;
        add_aligned_row_cell(
            &mut child,
            cols.rank,
            18.0,
            true,
            RichText::new(format!(
                "#{} ({})",
                format_with_commas(r.other_rank),
                format_top_pct(r.other_rank, r.entries),
            ))
            .color(if other_better {
                other_color
            } else {
                theme::AUTOPLAY_GREEN
            })
            .size(10.8),
        );

        let clicked = resp.clicked();
        resp.on_hover_text(format!(
            "{} ({} entries) — click to jump to Tracker table",
            r.scenario_name,
            format_with_commas(r.entries)
        ));
        if clicked && !play_clicked {
            actions.jump_to_scenario = Some(r.scenario_name.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn twin_rankings_and_h2h_columns_never_overflow_row_width() {
        for w in [280.0_f32, 340.0, 410.0, 520.0, 740.0, 1100.0] {
            let f = FriendRankingsCols::compute(w);
            assert!(
                f.total_outer_width() <= w + 0.5,
                "FriendRankingsCols overflowed at width {w}: total={}",
                f.total_outer_width()
            );
            assert!(f.name >= 40.0);

            let g = GlobalRankingsCols::compute(w);
            assert!(
                g.total_outer_width() <= w + 0.5,
                "GlobalRankingsCols overflowed at width {w}: total={}",
                g.total_outer_width()
            );
            assert!(g.name >= 40.0);

            let h = HeadToHeadCols::compute(w);
            assert!(
                h.total_outer_width() <= w + 0.5,
                "HeadToHeadCols overflowed at width {w}: total={}",
                h.total_outer_width()
            );
            assert!(h.name >= 50.0);
        }
    }
}
