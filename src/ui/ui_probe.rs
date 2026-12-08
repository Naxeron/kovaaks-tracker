//! Headless UI interaction primitives & automated hit-test / cursor auditor.
//!
//! Shared between `examples/ui_snap.rs` (CLI inspection/probing) and `tests/ui_snap_tests.rs`
//! (automated interaction regression tests). Compiled only under `--features ui-snap`.

use std::fmt;

use egui::accesskit::Role;
use egui::{CursorIcon, Event, Key, MouseWheelUnit, PointerButton, Pos2, Rect, Vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::{Queryable, by};

use super::twin::{FriendArchetype, TwinSourceTab};
use super::{ActiveTab, KovaaksApp};

/// Snapshot of observable `KovaaksApp` UI state for before/after interaction diffing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiStateSummary {
    pub active_tab: ActiveTab,
    pub selected_scenario: Option<String>,
    pub selected_twin_friend: Option<String>,
    pub selected_twin_global: Option<String>,
    pub twin_source: TwinSourceTab,
    pub twin_archetype: FriendArchetype,
    pub twin_show_modifiers: bool,
    pub twin_strangers_only: bool,
    pub search_query: String,
    pub filtered_rows: usize,
    pub sort_col: usize,
    pub sort_asc: bool,
    pub inspector_open: bool,
    pub log_open: bool,
    pub settings_open: bool,
    pub login_open: bool,
    pub column_menu_open: bool,
    pub autoplay_active: bool,
}

impl UiStateSummary {
    pub fn capture(app: &KovaaksApp) -> Self {
        Self {
            active_tab: app.active_tab(),
            selected_scenario: app.selected_scenario_name().map(str::to_owned),
            selected_twin_friend: app.selected_twin_friend().map(str::to_owned),
            selected_twin_global: app.selected_twin_global().map(str::to_owned),
            twin_source: app.twin_source(),
            twin_archetype: app.twin_archetype(),
            twin_show_modifiers: app.twin_show_modifiers(),
            twin_strangers_only: app.twin_strangers_only(),
            search_query: app.search_query().to_owned(),
            filtered_rows: app.filtered_row_count(),
            sort_col: app.sort_state().0,
            sort_asc: app.sort_state().1,
            inspector_open: app.is_inspector_open(),
            log_open: app.is_log_open(),
            settings_open: app.is_settings_modal_open(),
            login_open: app.is_login_modal_open(),
            column_menu_open: app.is_column_menu_open(),
            autoplay_active: app.is_autoplay_active(),
        }
    }

    pub fn diff(&self, after: &Self) -> Vec<String> {
        let mut changes = Vec::new();
        macro_rules! cmp_field {
            ($field:ident) => {
                if self.$field != after.$field {
                    changes.push(format!(
                        "{}: {:?} -> {:?}",
                        stringify!($field),
                        self.$field,
                        after.$field
                    ));
                }
            };
        }
        cmp_field!(active_tab);
        cmp_field!(selected_scenario);
        cmp_field!(selected_twin_friend);
        cmp_field!(selected_twin_global);
        cmp_field!(twin_source);
        cmp_field!(twin_archetype);
        cmp_field!(twin_show_modifiers);
        cmp_field!(twin_strangers_only);
        cmp_field!(search_query);
        cmp_field!(filtered_rows);
        cmp_field!(sort_col);
        cmp_field!(sort_asc);
        cmp_field!(inspector_open);
        cmp_field!(log_open);
        cmp_field!(settings_open);
        cmp_field!(login_open);
        cmp_field!(column_menu_open);
        cmp_field!(autoplay_active);
        changes
    }
}

/// Owned snapshot of an AccessKit node for hit-test and cursor probing across frame steps.
#[derive(Debug, Clone)]
pub struct NodeSnapshot {
    pub index: usize,
    pub role: Role,
    pub label: Option<String>,
    pub value: Option<String>,
    pub rect: Rect,
    pub clickable: bool,
    pub disabled: bool,
    pub hidden: bool,
}

impl NodeSnapshot {
    pub fn display_name(&self) -> String {
        if let Some(ref lbl) = self.label
            && !lbl.is_empty()
        {
            return format!("{:?} {:?}", self.role, lbl);
        }
        if let Some(ref val) = self.value
            && !val.is_empty()
        {
            return format!("{:?} val={:?}", self.role, val);
        }
        format!("{:?}", self.role)
    }

    pub fn text(&self) -> Option<&str> {
        self.label
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| self.value.as_deref().filter(|s| !s.is_empty()))
    }
}

/// Collect all AccessKit nodes with non-empty bounds in tree (paint) order.
pub fn collect_nodes(harness: &Harness<'_, KovaaksApp>) -> Vec<NodeSnapshot> {
    let mut out = Vec::new();
    for (index, node) in harness.node().query_all(by()).enumerate() {
        let Some(b) = node.raw_bounds() else {
            continue;
        };
        let rect = Rect::from_min_max(
            Pos2::new(b.x0 as f32, b.y0 as f32),
            Pos2::new(b.x1 as f32, b.y1 as f32),
        );
        if rect.width() <= 0.0 || rect.height() <= 0.0 {
            continue;
        }
        out.push(NodeSnapshot {
            index,
            role: node.role(),
            label: node.label(),
            value: node.value(),
            rect,
            clickable: node.is_clickable(),
            disabled: node.is_disabled(),
            hidden: node.is_hidden(),
        });
    }
    out
}

/// Find a widget by label or value text (exact match preferred, then substring).
///
/// Supports optional `#N` suffix (0-based) to disambiguate duplicate matches (e.g. `Viscose#1`).
/// Skips `Role::TextRun` leaf nodes and prefers visible in-viewport nodes.
pub fn find_node(harness: &Harness<'_, KovaaksApp>, raw_query: &str) -> Option<NodeSnapshot> {
    let (query, nth) = match raw_query.rsplit_once('#') {
        Some((prefix, idx_str)) if !prefix.is_empty() => match idx_str.parse::<usize>() {
            Ok(idx) => (prefix, idx),
            Err(_) => (raw_query, 0),
        },
        _ => (raw_query, 0),
    };

    let viewport = harness.ctx.screen_rect();
    let nodes = collect_nodes(harness);
    let in_view = |n: &NodeSnapshot| {
        !n.hidden && n.role != Role::TextRun && viewport.contains(n.rect.center())
    };

    let mut candidates: Vec<NodeSnapshot> = nodes
        .iter()
        .filter(|n| in_view(n) && n.label.as_deref() == Some(query))
        .cloned()
        .collect();
    if candidates.is_empty() {
        candidates = nodes
            .iter()
            .filter(|n| in_view(n) && n.value.as_deref() == Some(query))
            .cloned()
            .collect();
    }
    if candidates.is_empty() {
        candidates = nodes
            .iter()
            .filter(|n| in_view(n) && n.label.as_deref().is_some_and(|s| s.contains(query)))
            .cloned()
            .collect();
    }
    if candidates.is_empty() {
        candidates = nodes
            .iter()
            .filter(|n| in_view(n) && n.value.as_deref().is_some_and(|s| s.contains(query)))
            .cloned()
            .collect();
    }
    candidates.into_iter().nth(nth)
}

/// Current OS cursor icon emitted by `egui` on the last frame.
pub fn cursor_icon(harness: &Harness<'_, KovaaksApp>) -> CursorIcon {
    harness.output().platform_output.cursor_icon
}

/// Move pointer to `pos`, run `steps` frames, and return the resulting `CursorIcon`.
pub fn hover_pos(harness: &mut Harness<'_, KovaaksApp>, pos: Pos2, steps: usize) -> CursorIcon {
    harness.input_mut().events.push(Event::PointerMoved(pos));
    harness.run_steps(steps.max(1));
    cursor_icon(harness)
}

/// Simulate a primary (left) mouse click at `pos` via real `egui` pointer events.
pub fn click_pos(harness: &mut Harness<'_, KovaaksApp>, pos: Pos2) {
    let modifiers = harness.input().modifiers;
    harness.input_mut().events.push(Event::PointerMoved(pos));
    harness.step();
    harness.input_mut().events.push(Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed: true,
        modifiers,
    });
    harness.step();
    harness.input_mut().events.push(Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed: false,
        modifiers,
    });
    harness.run_steps(2);
}

/// Simulate a secondary (right) mouse click at `pos` via real `egui` pointer events.
pub fn right_click_pos(harness: &mut Harness<'_, KovaaksApp>, pos: Pos2) {
    let modifiers = harness.input().modifiers;
    harness.input_mut().events.push(Event::PointerMoved(pos));
    harness.step();
    harness.input_mut().events.push(Event::PointerButton {
        pos,
        button: PointerButton::Secondary,
        pressed: true,
        modifiers,
    });
    harness.step();
    harness.input_mut().events.push(Event::PointerButton {
        pos,
        button: PointerButton::Secondary,
        pressed: false,
        modifiers,
    });
    harness.run_steps(2);
}

/// Simulate a primary double-click at `pos` with tight virtual frame timestamps (`0.02s` spacing)
/// so `egui`'s `0.3s` double-click threshold triggers reliably regardless of `Harness` `step_dt`.
pub fn double_click_pos(harness: &mut Harness<'_, KovaaksApp>, pos: Pos2) {
    let modifiers = harness.input().modifiers;
    let base_time = harness.ctx.input(|i| i.time);

    let step_at = |h: &mut Harness<'_, KovaaksApp>, dt_offset: f64, ev: Event| {
        h.input_mut().time = Some(base_time + dt_offset);
        h.input_mut().events.push(ev);
        h.step();
    };

    step_at(harness, 0.02, Event::PointerMoved(pos));
    step_at(
        harness,
        0.04,
        Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: true,
            modifiers,
        },
    );
    step_at(
        harness,
        0.06,
        Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: false,
            modifiers,
        },
    );
    step_at(
        harness,
        0.10,
        Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: true,
            modifiers,
        },
    );
    step_at(
        harness,
        0.12,
        Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: false,
            modifiers,
        },
    );
    harness.run_steps(2);
}

/// Simulate a primary mouse drag from `from` to `to` across `drag_steps` intermediate frames.
pub fn drag_pos(harness: &mut Harness<'_, KovaaksApp>, from: Pos2, to: Pos2, drag_steps: usize) {
    let modifiers = harness.input().modifiers;
    let steps = drag_steps.max(1);
    harness.input_mut().events.push(Event::PointerMoved(from));
    harness.step();
    harness.input_mut().events.push(Event::PointerButton {
        pos: from,
        button: PointerButton::Primary,
        pressed: true,
        modifiers,
    });
    harness.step();
    for i in 1..=steps {
        let t = i as f32 / steps as f32;
        let p = Pos2::new(from.x + (to.x - from.x) * t, from.y + (to.y - from.y) * t);
        harness.input_mut().events.push(Event::PointerMoved(p));
        harness.step();
    }
    harness.input_mut().events.push(Event::PointerButton {
        pos: to,
        button: PointerButton::Primary,
        pressed: false,
        modifiers,
    });
    harness.run_steps(2);
}

/// Move pointer to `pos` and send a `MouseWheel` scroll delta in logical points.
pub fn scroll_at(harness: &mut Harness<'_, KovaaksApp>, pos: Pos2, delta: Vec2) {
    let modifiers = harness.input().modifiers;
    harness.input_mut().events.push(Event::PointerMoved(pos));
    harness.step();
    harness.input_mut().events.push(Event::MouseWheel {
        unit: MouseWheelUnit::Point,
        delta,
        modifiers,
    });
    harness.run_steps(2);
}

/// Click `pos` to focus a text input and send `Event::Text`.
pub fn type_text_at(harness: &mut Harness<'_, KovaaksApp>, pos: Pos2, text: &str) {
    click_pos(harness, pos);
    harness
        .input_mut()
        .events
        .push(Event::Text(text.to_owned()));
    harness.run_steps(2);
}

/// Press a key and settle for 2 frames.
pub fn press_key(harness: &mut Harness<'_, KovaaksApp>, key: Key) {
    harness.press_key(key);
    harness.run_steps(2);
}

/// Parse a human-readable key name (for CLI scripts).
pub fn parse_egui_key(raw: &str) -> Result<Key, String> {
    match raw.to_ascii_lowercase().as_str() {
        "escape" | "esc" => Ok(Key::Escape),
        "enter" | "return" => Ok(Key::Enter),
        "tab" => Ok(Key::Tab),
        "space" => Ok(Key::Space),
        "backspace" => Ok(Key::Backspace),
        "delete" | "del" => Ok(Key::Delete),
        "up" | "arrowup" => Ok(Key::ArrowUp),
        "down" | "arrowdown" => Ok(Key::ArrowDown),
        "left" | "arrowleft" => Ok(Key::ArrowLeft),
        "right" | "arrowright" => Ok(Key::ArrowRight),
        "home" => Ok(Key::Home),
        "end" => Ok(Key::End),
        "pageup" | "pgup" => Ok(Key::PageUp),
        "pagedown" | "pgdn" => Ok(Key::PageDown),
        other => Err(format!(
            "unsupported --key '{other}' (supported: Escape, Enter, Tab, Space, Backspace, Delete, Up/Down/Left/Right, Home, End, PageUp, PageDown)"
        )),
    }
}

/// One sampled hover point across a widget rect.
#[derive(Debug, Clone)]
pub struct ProbeSample {
    pub name: &'static str,
    pub pos: Pos2,
    pub cursor: CursorIcon,
}

/// Probe multiple interior points of `rect` (plus 2px below its bottom edge) to expose
/// partial occlusion, dead zones, or cursor mismatches (e.g. `Text` over text vs `Default` on edge).
pub fn probe_rect_cursors(harness: &mut Harness<'_, KovaaksApp>, rect: Rect) -> Vec<ProbeSample> {
    let inset_x = (rect.width() * 0.15).clamp(2.0, 12.0);
    let inset_y = (rect.height() * 0.15).clamp(1.0, 4.0);
    let cx = rect.center().x;
    let cy = rect.center().y;
    let points = [
        ("top-inner", Pos2::new(cx, (rect.top() + 1.5).min(cy))),
        ("left-mid", Pos2::new((rect.left() + inset_x).min(cx), cy)),
        ("center", Pos2::new(cx, cy)),
        ("right-mid", Pos2::new((rect.right() - inset_x).max(cx), cy)),
        ("bottom-inner", Pos2::new(cx, (rect.bottom() - 1.5).max(cy))),
        ("below+2px", Pos2::new(cx, rect.bottom() + 2.0)),
    ];
    let _ = inset_y;
    let viewport = harness.ctx.screen_rect();
    let mut samples = Vec::new();
    for (name, pos) in points {
        if !viewport.contains(pos) {
            continue;
        }
        let cursor = hover_pos(harness, pos, 2);
        samples.push(ProbeSample { name, pos, cursor });
    }
    samples
}

/// Category of automated interaction defect detected by [`audit_clickable_surfaces`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuditIssueKind {
    /// A selectable `Role::Label` (`supports Click`) sits on top of a clickable container,
    /// stealing pointer hover/clicks and turning the cursor into `CursorIcon::Text`.
    ClickStealingLabelOverlay,
    /// Hovering a visible clickable non-text-input widget produced `CursorIcon::Text`.
    TextCursorOnClickable,
}

/// A concrete interaction/cursor defect found by the automated UI auditor.
#[derive(Debug, Clone)]
pub struct InteractionAuditIssue {
    pub kind: AuditIssueKind,
    pub target: String,
    pub rect: Rect,
    pub details: String,
}

impl fmt::Display for InteractionAuditIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "[{:?}] {} [x={:.0}..{:.0}, y={:.0}..{:.0}]: {}",
            self.kind,
            self.target,
            self.rect.left(),
            self.rect.right(),
            self.rect.top(),
            self.rect.bottom(),
            self.details
        )
    }
}

fn rect_overlap_ratio(inner: Rect, outer: Rect) -> f32 {
    let inter = inner.intersect(outer);
    if !inter.is_positive() {
        return 0.0;
    }
    let inner_area = (inner.width() * inner.height()).max(1.0);
    (inter.width() * inter.height()) / inner_area
}

/// Automatically audit the current rendered view for click-stealing label overlays and
/// stray `CursorIcon::Text` cursors on clickable controls—with zero hardcoded widget names.
pub fn audit_clickable_surfaces(
    harness: &mut Harness<'_, KovaaksApp>,
) -> Vec<InteractionAuditIssue> {
    let viewport = harness.ctx.screen_rect();
    let nodes = collect_nodes(harness);
    let mut issues = Vec::new();

    // Identify visible clickable containers/controls (excluding static Labels, TextInputs,
    // full-screen modal backdrops, and large ScrollArea containers).
    let is_auditable_clickable = |n: &NodeSnapshot| -> bool {
        if n.hidden || n.disabled || !n.clickable {
            return false;
        }
        if matches!(
            n.role,
            Role::Label
                | Role::TextRun
                | Role::TextInput
                | Role::MultilineTextInput
                | Role::PasswordInput
                | Role::Window
        ) {
            return false;
        }
        // Must be meaningfully inside viewport (not scrolled off-screen).
        if !viewport.contains(n.rect.center()) {
            return false;
        }
        // Exclude full-viewport backdrops, giant ScrollArea containers, and thin <=12px
        // scrollbar tracks or table column resize splitters.
        let covers_viewport =
            n.rect.width() >= viewport.width() * 0.85 && n.rect.height() >= viewport.height() * 0.5;
        let is_giant_container = n.rect.height() >= 180.0 && n.rect.width() >= 200.0;
        let is_thin_track_or_divider = n.rect.width() <= 12.0 || n.rect.height() <= 12.0;
        !covers_viewport && !is_giant_container && !is_thin_track_or_divider
    };

    // Pass 1: Detect selectable `Role::Label` nodes sitting on top of clickable controls.
    let mut flagged_parent_indices = std::collections::HashSet::new();
    for parent in nodes.iter().filter(|n| is_auditable_clickable(n)) {
        let mut stealing_labels: Vec<&NodeSnapshot> = Vec::new();
        for later in nodes.iter().filter(|n| n.index > parent.index) {
            if later.hidden || later.role != Role::Label || !later.clickable {
                continue;
            }
            // Label must be mostly inside parent rect and strictly smaller than parent.
            let overlap = rect_overlap_ratio(later.rect, parent.rect);
            let parent_area = parent.rect.width() * parent.rect.height();
            let label_area = later.rect.width() * later.rect.height();
            if overlap >= 0.65 && label_area < parent_area * 0.98 {
                stealing_labels.push(later);
            }
        }

        if !stealing_labels.is_empty() {
            let sample_label = stealing_labels
                .iter()
                .max_by(|a, b| a.rect.width().total_cmp(&b.rect.width()))
                .copied()
                .unwrap();
            let label_cursor = hover_pos(harness, sample_label.rect.center(), 1);
            // Confirm live hit-test actually lands on the selectable label (filters out
            // labels from a clipped ScrollArea behind a side panel or modal).
            if label_cursor != CursorIcon::Text {
                continue;
            }
            flagged_parent_indices.insert(parent.index);
            let edge_pos = Pos2::new(
                sample_label.rect.center().x,
                (parent.rect.bottom() - 1.5)
                    .clamp(parent.rect.top() + 0.5, parent.rect.bottom() - 0.5),
            );
            let edge_cursor = hover_pos(harness, edge_pos, 1);

            let names: Vec<String> = stealing_labels
                .iter()
                .filter_map(|l| l.value.as_deref().filter(|s| !s.is_empty()))
                .take(4)
                .map(|s| format!("{s:?}"))
                .collect();

            issues.push(InteractionAuditIssue {
                kind: AuditIssueKind::ClickStealingLabelOverlay,
                target: parent.display_name(),
                rect: parent.rect,
                details: format!(
                    "{} selectable Label(s) ({}) overlap clickable rect; hovering {:?} gives {:?} while bottom edge gives {:?}",
                    stealing_labels.len(),
                    names.join(", "),
                    sample_label.value.as_deref().unwrap_or(""),
                    label_cursor,
                    edge_cursor,
                ),
            });
        }
    }

    // Pass 2: Live-hover clickable controls across interior points to detect any remaining
    // `CursorIcon::Text` cursor leaks (skipping points occluded by a later TextInput/Window).
    for node in nodes.iter().filter(|n| is_auditable_clickable(n)) {
        if flagged_parent_indices.contains(&node.index) {
            continue;
        }
        // Check whether a later top-level modal/panel covers the node's center (e.g. a modal
        // open over the Tracker table behind a full-screen backdrop).
        let center = node.rect.center();
        let covered_by_later_modal_or_panel = nodes.iter().any(|later| {
            later.index > node.index
                && !later.hidden
                && later.rect.contains(center)
                && (later.rect.width() >= viewport.width() * 0.85
                    && later.rect.height() >= viewport.height() * 0.5
                    || later.role == Role::Window)
        });
        if covered_by_later_modal_or_panel {
            continue;
        }

        let center_cursor = hover_pos(harness, center, 1);
        // If hovering the widget's own center yields `Default` (e.g. a scrolled-out row
        // clipped past its ScrollArea border), don't flag edge proximity bleed into nearby labels.
        if center_cursor == CursorIcon::Default {
            continue;
        }

        let inset_y = (node.rect.height() * 0.2).clamp(2.0, 5.0);
        let points = [
            (
                "left-mid",
                Pos2::new(
                    (node.rect.left() + (node.rect.width() * 0.2).clamp(2.0, 14.0)).min(center.x),
                    center.y,
                ),
            ),
            (
                "right-mid",
                Pos2::new(
                    (node.rect.right() - (node.rect.width() * 0.2).clamp(2.0, 14.0)).max(center.x),
                    center.y,
                ),
            ),
            (
                "bottom-inner",
                Pos2::new(center.x, (node.rect.bottom() - inset_y).max(center.y)),
            ),
        ];

        let mut text_hits = Vec::new();
        let mut other_cursors = Vec::new();
        if center_cursor == CursorIcon::Text {
            text_hits.push(format!("center({:.0},{:.0})", center.x, center.y));
        } else {
            other_cursors.push(center_cursor);
        }
        for (pt_name, pt) in points {
            if !viewport.contains(pt) {
                continue;
            }
            let covered_by_text_input = nodes.iter().any(|later| {
                later.index > node.index
                    && !later.hidden
                    && matches!(
                        later.role,
                        Role::TextInput | Role::MultilineTextInput | Role::PasswordInput
                    )
                    && later.rect.contains(pt)
            });
            if covered_by_text_input {
                continue;
            }
            let cur = hover_pos(harness, pt, 1);
            if cur == CursorIcon::Text {
                text_hits.push(format!("{pt_name}({:.0},{:.0})", pt.x, pt.y));
            } else if !other_cursors.contains(&cur) {
                other_cursors.push(cur);
            }
        }

        if !text_hits.is_empty() {
            issues.push(InteractionAuditIssue {
                kind: AuditIssueKind::TextCursorOnClickable,
                target: node.display_name(),
                rect: node.rect,
                details: format!(
                    "CursorIcon::Text appeared at [{}]; other sampled points saw {:?}",
                    text_hits.join(", "),
                    other_cursors,
                ),
            });
        }
    }

    // Move pointer back out of the way so follow-up screenshots stay clean.
    hover_pos(harness, Pos2::new(0.0, 0.0), 1);

    issues
}
