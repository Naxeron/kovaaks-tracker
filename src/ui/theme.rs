//! Dark visual theme, system font loading, and crisp vector icons for KovaaKs Tracker.

use std::f32::consts::TAU;
use std::fs;
use std::sync::Arc;

use egui::{
    Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Pos2, Rect, RichText,
    Sense, Shadow, Stroke, Style, TextStyle, Vec2, Visuals,
};

pub const BG_COLOR: Color32 = Color32::from_rgb(30, 30, 38); // #1e1e26
pub const INPUT_BG: Color32 = Color32::from_rgb(22, 22, 29); // #16161d
pub const SURFACE_COLOR: Color32 = Color32::from_rgb(36, 37, 48); // #242530
pub const HEADER_ROW_BG: Color32 = Color32::from_rgb(32, 33, 43); // #20212b
pub const SURFACE_HOVER: Color32 = Color32::from_rgb(48, 50, 65); // #303241
pub const SEGMENT_BG: Color32 = Color32::from_rgb(20, 21, 28); // #14151c
pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(228, 228, 234); // #e4e4ea
pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(168, 170, 182); // #a8aab6
pub const TEXT_MUTED: Color32 = Color32::from_rgb(126, 129, 148); // #7e8194
pub const BORDER_COLOR: Color32 = Color32::from_rgb(63, 64, 80); // #3f4050
pub const GRID_LINE: Color32 = Color32::from_rgba_premultiplied(50, 51, 64, 255);
pub const PRIMARY_RED: Color32 = Color32::from_rgb(242, 66, 93); // #f2425d
pub const ORANGE: Color32 = Color32::from_rgb(245, 158, 11); // #f59e0b
pub const YELLOW: Color32 = Color32::from_rgb(251, 191, 36); // #fbbf24
pub const AUTOPLAY_GREEN: Color32 = Color32::from_rgb(46, 204, 113); // #2ecc71
pub const ZOMBIE_TEXT: Color32 = Color32::from_rgb(90, 92, 110); // #5a5c6e
pub const LOG_BG: Color32 = Color32::from_rgb(12, 12, 16);
pub const LOG_TEXT: Color32 = Color32::from_rgb(96, 165, 250); // #60a5fa
pub const ROW_ALT_BG: Color32 = Color32::from_rgb(40, 41, 53);
/// Calm elevated slate fill/border for selected rows across Tracker and Aimer Twin.
pub const ROW_SELECT_BG: Color32 = Color32::from_rgb(46, 50, 66);
pub const ROW_SELECT_BORDER: Color32 = Color32::from_rgb(86, 92, 118);
/// Restrained neutral active state for segmented controls & tabs (avoids multi-accent rainbow noise).
pub const NEUTRAL_ACCENT: Color32 = Color32::from_rgb(120, 124, 148);
pub const SEGMENT_ACTIVE_BG: Color32 = Color32::from_rgb(52, 55, 70);
pub const SEGMENT_ACTIVE_BORDER: Color32 = Color32::from_rgb(90, 94, 118);

/// Unified height for in-page toolbar buttons, segmented controls, filter chips, dropdowns,
/// and status bar controls so sibling widgets on any bar align pixel-for-pixel.
pub const TOOLBAR_CONTROL_H: f32 = 26.0;

/// Allocate a full-width horizontal row of fixed `height` with `Align::Center` so labels placed
/// before taller controls (buttons, segmented controls, dropdowns) share the exact same vertical
/// centerline instead of anchoring to egui's 18px default row height.
pub fn centered_row<R>(
    ui: &mut egui::Ui,
    width: f32,
    height: f32,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    ui.allocate_ui_with_layout(
        Vec2::new(width.max(1.0), height),
        egui::Layout::left_to_right(egui::Align::Center),
        add_contents,
    )
}

/// Crisp custom-painted inline status/rank badge with optically centered text (22px tall).
pub fn inline_badge(
    ui: &mut egui::Ui,
    label: &str,
    fill: Color32,
    border: Color32,
    fg: Color32,
) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(
        label.to_string(),
        FontId::new(11.5, bold_family()),
        Color32::PLACEHOLDER,
    );
    let pad_x = 8.0;
    let total_w = (galley.size().x + pad_x * 2.0).ceil();
    let total_h = 22.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(total_w, total_h), Sense::hover());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, label));
    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(4),
        fill,
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    let text_pos = Pos2::new(
        rect.center().x - galley.size().x * 0.5,
        rect.center().y - galley.size().y * 0.5,
    );
    painter.galley(text_pos, galley, fg);
    resp
}

const BOLD_FAMILY_NAME: &str = "Bold";

pub fn bold_family() -> FontFamily {
    FontFamily::Name(BOLD_FAMILY_NAME.into())
}

pub fn bold_text(text: impl Into<String>, size: f32, color: Color32) -> RichText {
    RichText::new(text)
        .font(FontId::new(size, bold_family()))
        .color(color)
}

fn first_existing_font(candidates: &[&str]) -> Option<Vec<u8>> {
    for path in candidates {
        if let Ok(bytes) = fs::read(path)
            && !bytes.is_empty()
        {
            return Some(bytes);
        }
    }
    None
}

fn load_matched_font_pair(pairs: &[(&[&str], &[&str])]) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    for &(reg_paths, bold_paths) in pairs {
        if let Some(reg) = first_existing_font(reg_paths) {
            let bold = first_existing_font(bold_paths);
            if bold.is_some() {
                return (Some(reg), bold);
            }
        }
    }
    let reg = pairs
        .iter()
        .find_map(|&(reg_paths, _)| first_existing_font(reg_paths));
    let bold = pairs
        .iter()
        .find_map(|&(_, bold_paths)| first_existing_font(bold_paths));
    (reg, bold)
}

fn configure_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    #[cfg(target_os = "windows")]
    let (font_pairs, symbol_groups) = (
        &[
            (
                &[r"C:\Windows\Fonts\segoeui.ttf"][..],
                &[r"C:\Windows\Fonts\seguisb.ttf", r"C:\Windows\Fonts\segoeuib.ttf"][..],
            ),
            (
                &[r"C:\Windows\Fonts\arial.ttf"][..],
                &[r"C:\Windows\Fonts\arialbd.ttf"][..],
            ),
        ][..],
        &[
            &[r"C:\Windows\Fonts\seguisym.ttf"][..],
            &[r"C:\Windows\Fonts\seguiemj.ttf"][..],
        ][..],
    );

    #[cfg(target_os = "macos")]
    let (font_pairs, symbol_groups) = (
        &[
            (&["/System/Library/Fonts/SFNS.ttf"][..], &["/System/Library/Fonts/SFNS.ttf"][..]),
            (
                &["/System/Library/Fonts/Helvetica.ttc"][..],
                &["/System/Library/Fonts/Helvetica.ttc"][..],
            ),
        ][..],
        &[&["/System/Library/Fonts/Apple Symbols.ttf"][..]][..],
    );

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let (font_pairs, symbol_groups) = (
        &[
            (
                &[
                    "/usr/share/fonts/inter/Inter-Regular.ttf",
                    "/usr/share/fonts/TTF/Inter-Regular.ttf",
                    "/usr/share/fonts/truetype/inter/Inter-Regular.ttf",
                    "/usr/share/fonts/opentype/inter/Inter-Regular.otf",
                ][..],
                &[
                    "/usr/share/fonts/inter/Inter-SemiBold.ttf",
                    "/usr/share/fonts/TTF/Inter-SemiBold.ttf",
                    "/usr/share/fonts/truetype/inter/Inter-SemiBold.ttf",
                    "/usr/share/fonts/opentype/inter/Inter-SemiBold.otf",
                ][..],
            ),
            (
                &[
                    "/usr/share/fonts/noto/NotoSans-Regular.ttf",
                    "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
                ][..],
                &[
                    "/usr/share/fonts/noto/NotoSans-SemiBold.ttf",
                    "/usr/share/fonts/noto/NotoSans-Bold.ttf",
                    "/usr/share/fonts/truetype/noto/NotoSans-SemiBold.ttf",
                    "/usr/share/fonts/truetype/noto/NotoSans-Bold.ttf",
                ][..],
            ),
            (
                &[
                    "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
                    "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
                    "/usr/share/fonts/truetype/liberation2/LiberationSans-Regular.ttf",
                ][..],
                &[
                    "/usr/share/fonts/liberation/LiberationSans-Bold.ttf",
                    "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
                    "/usr/share/fonts/truetype/liberation2/LiberationSans-Bold.ttf",
                ][..],
            ),
            (
                &[
                    "/usr/share/fonts/dejavu/DejaVuSans.ttf",
                    "/usr/share/fonts/TTF/DejaVuSans.ttf",
                    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
                ][..],
                &[
                    "/usr/share/fonts/dejavu/DejaVuSans-Bold.ttf",
                    "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf",
                    "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
                ][..],
            ),
        ][..],
        &[
            &[
                "/usr/share/fonts/noto/NotoSansSymbols2-Regular.ttf",
                "/usr/share/fonts/truetype/noto/NotoSansSymbols2-Regular.ttf",
            ][..],
            &[
                "/usr/share/fonts/noto/NotoSansSymbols-Regular.ttf",
                "/usr/share/fonts/truetype/noto/NotoSansSymbols-Regular.ttf",
            ][..],
            &[
                "/usr/share/fonts/dejavu/DejaVuSans.ttf",
                "/usr/share/fonts/TTF/DejaVuSans.ttf",
                "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            ][..],
        ][..],
    );

    let (regular_bytes, bold_bytes) = load_matched_font_pair(font_pairs);

    if let Some(bytes) = regular_bytes {
        fonts
            .font_data
            .insert("sys_regular".to_owned(), Arc::new(FontData::from_owned(bytes)));
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, "sys_regular".to_owned());
    }

    let mut bold_chain = Vec::new();
    if let Some(bytes) = bold_bytes {
        fonts
            .font_data
            .insert("sys_bold".to_owned(), Arc::new(FontData::from_owned(bytes)));
        bold_chain.push("sys_bold".to_owned());
    }
    if let Some(prop) = fonts.families.get(&FontFamily::Proportional) {
        bold_chain.extend(prop.iter().cloned());
    }

    // Add distinct symbol fallbacks to Proportional, Bold, AND Monospace so scenario names
    // with Unicode glyphs (e.g. `✦`, `★`, `◆`) render cleanly in both the table and log drawer.
    for (idx, group) in symbol_groups.iter().enumerate() {
        if let Some(bytes) = first_existing_font(group) {
            let key = format!("sys_symbols_{idx}");
            fonts
                .font_data
                .insert(key.clone(), Arc::new(FontData::from_owned(bytes)));
            fonts
                .families
                .entry(FontFamily::Proportional)
                .or_default()
                .push(key.clone());
            fonts
                .families
                .entry(FontFamily::Monospace)
                .or_default()
                .push(key.clone());
            bold_chain.push(key);
        }
    }

    fonts.families.insert(bold_family(), bold_chain);
    ctx.set_fonts(fonts);
}

pub fn apply_theme(ctx: &egui::Context) {
    configure_fonts(ctx);

    let mut visuals = Visuals::dark();
    visuals.panel_fill = BG_COLOR;
    visuals.window_fill = SURFACE_COLOR;
    visuals.window_stroke = Stroke::new(1.0_f32, BORDER_COLOR);
    visuals.window_corner_radius = CornerRadius::same(8);
    visuals.window_shadow = Shadow {
        offset: [0, 8],
        blur: 24,
        spread: 0,
        color: Color32::from_black_alpha(150),
    };
    visuals.popup_shadow = Shadow {
        offset: [0, 4],
        blur: 14,
        spread: 0,
        color: Color32::from_black_alpha(140),
    };
    visuals.extreme_bg_color = INPUT_BG;
    visuals.faint_bg_color = ROW_ALT_BG;
    visuals.override_text_color = Some(TEXT_PRIMARY);
    visuals.selection.bg_fill = ROW_SELECT_BG;
    visuals.selection.stroke = Stroke::new(1.0_f32, ROW_SELECT_BORDER);

    visuals.widgets.noninteractive.bg_fill = SURFACE_COLOR;
    visuals.widgets.noninteractive.weak_bg_fill = SURFACE_COLOR;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER_COLOR);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);

    // Scrollbar handles use `bg_fill`, while standard buttons/menus use `weak_bg_fill`.
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(56, 58, 74);
    visuals.widgets.inactive.weak_bg_fill = SURFACE_COLOR;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_COLOR);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(4);

    visuals.widgets.hovered.bg_fill = Color32::from_rgb(64, 67, 86);
    visuals.widgets.hovered.weak_bg_fill = SURFACE_HOVER;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, TEXT_SECONDARY);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(4);

    visuals.widgets.active.bg_fill = Color32::from_rgb(90, 94, 120);
    visuals.widgets.active.weak_bg_fill = Color32::from_rgb(56, 58, 74);
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, PRIMARY_RED);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    visuals.widgets.active.corner_radius = CornerRadius::same(4);

    let mut style = Style {
        visuals,
        ..Style::default()
    };
    // Prevent read-only UI labels (titles, stats, Inspector values, status text) from flashing
    // a text-selection I-beam cursor on hover. Editable inputs and the Log viewer remain selectable.
    style.interaction.selectable_labels = false;
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(12.0, 6.0);
    style.spacing.text_edit_width = 240.0;

    // Always-visible solid scrollbars (used by log drawer & modal fallback scroll).
    // Keep handle_min_length compact so egui 0.31's center-expanded handle never overshoots.
    let mut scroll = egui::style::ScrollStyle::solid();
    scroll.bar_width = 8.0;
    scroll.bar_inner_margin = 3.0;
    scroll.bar_outer_margin = 2.0;
    scroll.handle_min_length = 14.0;
    style.spacing.scroll = scroll;

    // Use integer point sizes separated by >= 1.0pt so epaint's pixel-rounded
    // FontImplCache never aliases e.g. 11.5pt Proportional into 12.0pt Proportional
    // while Bold 12.0pt gets distinct metrics (which shifts bold text down by 1px).
    style
        .text_styles
        .insert(TextStyle::Body, FontId::proportional(13.0));
    style
        .text_styles
        .insert(TextStyle::Button, FontId::proportional(12.0));
    style
        .text_styles
        .insert(TextStyle::Small, FontId::proportional(11.0));
    style
        .text_styles
        .insert(TextStyle::Monospace, FontId::monospace(11.0));
    style
        .text_styles
        .insert(TextStyle::Heading, FontId::new(18.0, bold_family()));

    ctx.set_style(style);
}

#[derive(Debug, Clone, Copy)]
pub enum ButtonIcon {
    Play,
    Refresh,
    Stop,
    Gear,
    ChevronRight,
    ChevronDown,
    Close,
    Columns,
    Sidebar,
    Help,
}

fn draw_vector_icon(painter: &egui::Painter, center: Pos2, size: f32, icon: ButtonIcon, color: Color32) {
    match icon {
        ButtonIcon::Play => {
            let r = size * 0.36;
            let pts = vec![
                Pos2::new(center.x - r * 0.65, center.y - r),
                Pos2::new(center.x + r * 1.05, center.y),
                Pos2::new(center.x - r * 0.65, center.y + r),
            ];
            painter.add(egui::Shape::convex_polygon(pts, color, Stroke::NONE));
        }
        ButtonIcon::Stop => {
            let half = size * 0.30;
            let rect = Rect::from_center_size(center, Vec2::splat(half * 2.0));
            painter.rect_filled(rect, CornerRadius::same(1), color);
        }
        ButtonIcon::Refresh => {
            let r = size * 0.36;
            let stroke = Stroke::new(1.5_f32, color);
            let steps = 14;
            let start = -0.35 * TAU;
            let end = 0.42 * TAU;
            let mut pts = Vec::with_capacity(steps + 1);
            for i in 0..=steps {
                let a = start + (end - start) * (i as f32 / steps as f32);
                pts.push(Pos2::new(center.x + r * a.cos(), center.y + r * a.sin()));
            }
            painter.add(egui::Shape::line(pts, stroke));
            // Arrowhead at the start of the arc
            let tip = Pos2::new(center.x + r * start.cos(), center.y + r * start.sin());
            let head = vec![
                Pos2::new(tip.x + 3.2, tip.y - 1.0),
                Pos2::new(tip.x - 1.5, tip.y - 3.0),
                Pos2::new(tip.x - 1.5, tip.y + 2.5),
            ];
            painter.add(egui::Shape::convex_polygon(head, color, Stroke::NONE));
        }
        ButtonIcon::Gear => {
            let r_outer = size * 0.36;
            let r_inner = size * 0.19;
            let stroke = Stroke::new(1.6_f32, color);
            painter.circle_stroke(center, r_inner + 0.5, stroke);
            let teeth = 8;
            for i in 0..teeth {
                let a = (i as f32 / teeth as f32) * TAU;
                let p0 = Pos2::new(
                    center.x + (r_inner + 1.0) * a.cos(),
                    center.y + (r_inner + 1.0) * a.sin(),
                );
                let p1 = Pos2::new(
                    center.x + (r_outer + 1.0) * a.cos(),
                    center.y + (r_outer + 1.0) * a.sin(),
                );
                painter.line_segment([p0, p1], Stroke::new(2.0_f32, color));
            }
        }
        ButtonIcon::ChevronRight => {
            let r = size * 0.30;
            let stroke = Stroke::new(1.6_f32, color);
            let pts = vec![
                Pos2::new(center.x - r * 0.45, center.y - r),
                Pos2::new(center.x + r * 0.55, center.y),
                Pos2::new(center.x - r * 0.45, center.y + r),
            ];
            painter.add(egui::Shape::line(pts, stroke));
        }
        ButtonIcon::ChevronDown => {
            let r = size * 0.30;
            let stroke = Stroke::new(1.6_f32, color);
            let pts = vec![
                Pos2::new(center.x - r, center.y - r * 0.40),
                Pos2::new(center.x, center.y + r * 0.55),
                Pos2::new(center.x + r, center.y - r * 0.40),
            ];
            painter.add(egui::Shape::line(pts, stroke));
        }
        ButtonIcon::Close => {
            let r = size * 0.34;
            let stroke = Stroke::new(1.6_f32, color);
            painter.line_segment(
                [Pos2::new(center.x - r, center.y - r), Pos2::new(center.x + r, center.y + r)],
                stroke,
            );
            painter.line_segment(
                [Pos2::new(center.x + r, center.y - r), Pos2::new(center.x - r, center.y + r)],
                stroke,
            );
        }
        ButtonIcon::Columns => {
            let half = size * 0.38;
            let stroke = Stroke::new(1.3_f32, color);
            let outer = Rect::from_center_size(center, Vec2::new(half * 2.1, half * 1.8));
            painter.rect_stroke(outer, CornerRadius::same(2), stroke, egui::StrokeKind::Inside);
            let third = outer.width() / 3.0;
            for step in [1.0, 2.0] {
                let x = outer.left() + third * step;
                painter.line_segment([Pos2::new(x, outer.top() + 1.0), Pos2::new(x, outer.bottom() - 1.0)], stroke);
            }
        }
        ButtonIcon::Sidebar => {
            let half = size * 0.38;
            let stroke = Stroke::new(1.3_f32, color);
            let outer = Rect::from_center_size(center, Vec2::new(half * 2.1, half * 1.8));
            painter.rect_stroke(outer, CornerRadius::same(2), stroke, egui::StrokeKind::Inside);
            let split_x = outer.right() - outer.width() * 0.36;
            painter.line_segment(
                [Pos2::new(split_x, outer.top() + 1.0), Pos2::new(split_x, outer.bottom() - 1.0)],
                stroke,
            );
            let pane = Rect::from_min_max(
                Pos2::new(split_x + 1.0, outer.top() + 1.5),
                Pos2::new(outer.right() - 1.5, outer.bottom() - 1.5),
            );
            painter.rect_filled(pane, CornerRadius::ZERO, color.gamma_multiply(0.45));
        }
        ButtonIcon::Help => {
            let r = size * 0.42;
            painter.circle_stroke(center, r, Stroke::new(1.3_f32, color));
            let galley = painter.layout_no_wrap(
                "?".to_string(),
                FontId::new((size * 0.68).max(9.0), bold_family()),
                color,
            );
            painter.galley(
                Pos2::new(
                    center.x - galley.size().x * 0.5,
                    center.y - galley.size().y * 0.5,
                ),
                galley,
                color,
            );
        }
    }
}

/// Visual styling for [`icon_button`].
#[derive(Debug, Clone, Copy)]
pub struct ButtonStyle {
    pub fill: Color32,
    pub border: Stroke,
    pub fg: Color32,
    pub bold: bool,
    pub enabled: bool,
}

impl ButtonStyle {
    pub fn solid(fill: Color32) -> Self {
        Self {
            fill,
            border: Stroke::NONE,
            fg: Color32::WHITE,
            bold: true,
            enabled: true,
        }
    }

    pub fn danger_outline() -> Self {
        Self {
            fill: Color32::TRANSPARENT,
            border: Stroke::new(1.0_f32, PRIMARY_RED),
            fg: PRIMARY_RED,
            bold: true,
            enabled: true,
        }
    }

    pub fn subtle() -> Self {
        Self {
            fill: Color32::TRANSPARENT,
            border: Stroke::new(1.0_f32, BORDER_COLOR),
            fg: TEXT_PRIMARY,
            bold: false,
            enabled: true,
        }
    }

    pub fn accent_outline(accent: Color32) -> Self {
        Self {
            fill: Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 20),
            border: Stroke::new(1.0_f32, accent.gamma_multiply(0.85)),
            fg: accent,
            bold: true,
            enabled: true,
        }
    }
}

/// Custom-painted button combining a crisp vector icon and optional bold label.
pub fn icon_button(
    ui: &mut egui::Ui,
    icon: ButtonIcon,
    label: Option<&str>,
    style: ButtonStyle,
) -> egui::Response {
    let ButtonStyle {
        fill,
        border,
        fg,
        bold,
        enabled,
    } = style;
    let icon_size = 13.0;
    let pad_x = if label.is_some() { 11.0 } else { 9.0 };
    let pad_y = 6.0;
    let gap = 6.0;

    let galley = label.map(|text| {
        let font = if bold {
            FontId::new(12.0, bold_family())
        } else {
            FontId::proportional(12.0)
        };
        ui.painter()
            .layout_no_wrap(text.to_string(), font, Color32::PLACEHOLDER)
    });

    let text_w = galley.as_ref().map(|g| g.size().x).unwrap_or(0.0);
    let text_h = galley.as_ref().map(|g| g.size().y).unwrap_or(icon_size);
    let total_w = pad_x * 2.0 + icon_size + if label.is_some() { gap + text_w } else { 0.0 };
    let total_h = (text_h.max(icon_size) + pad_y * 2.0).max(28.0);

    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(total_w, total_h), sense);
    resp.widget_info(|| {
        let accessible_label = label.unwrap_or(match icon {
            ButtonIcon::Play => "Play",
            ButtonIcon::Refresh => "Refresh",
            ButtonIcon::Stop => "Stop",
            ButtonIcon::Gear => "Settings",
            ButtonIcon::ChevronRight | ButtonIcon::ChevronDown => "Toggle",
            ButtonIcon::Close => "Close",
            ButtonIcon::Columns => "Columns",
            ButtonIcon::Sidebar => "Inspector",
            ButtonIcon::Help => "Help",
        });
        egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, accessible_label)
    });
    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let bg = if !enabled {
        fill.gamma_multiply(0.5)
    } else if resp.is_pointer_button_down_on() {
        if fill == Color32::TRANSPARENT {
            SURFACE_HOVER
        } else {
            fill.gamma_multiply(0.85)
        }
    } else if resp.hovered() {
        if fill == Color32::TRANSPARENT {
            if border.color == PRIMARY_RED {
                PRIMARY_RED
            } else {
                SURFACE_HOVER
            }
        } else {
            fill.linear_multiply(1.08)
        }
    } else {
        fill
    };

    let active_fg = if enabled && resp.hovered() && fill == Color32::TRANSPARENT && border.color == PRIMARY_RED {
        Color32::WHITE
    } else if !enabled {
        fg.gamma_multiply(0.5)
    } else {
        fg
    };

    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(4),
        bg,
        border,
        egui::StrokeKind::Inside,
    );

    let icon_center = Pos2::new(rect.left() + pad_x + icon_size * 0.5, rect.center().y);
    draw_vector_icon(painter, icon_center, icon_size, icon, active_fg);

    if let Some(g) = galley {
        let text_pos = Pos2::new(
            rect.left() + pad_x + icon_size + gap,
            rect.center().y - g.size().y * 0.5,
        );
        painter.galley(text_pos, g, active_fg);
    }

    resp
}

/// Draw the iconic KovaaKs Tracker crosshair logo (`⌖`) with crisp vector lines.
pub fn paint_crosshair(ui: &mut egui::Ui, size: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let c = rect.center();
    let r = size * 0.30;
    let arm = size * 0.46;
    let stroke = Stroke::new(1.6_f32, color);
    let p = ui.painter();
    p.circle_stroke(c, r, stroke);
    p.line_segment(
        [Pos2::new(c.x - arm, c.y), Pos2::new(c.x - r * 0.45, c.y)],
        stroke,
    );
    p.line_segment(
        [Pos2::new(c.x + r * 0.45, c.y), Pos2::new(c.x + arm, c.y)],
        stroke,
    );
    p.line_segment(
        [Pos2::new(c.x, c.y - arm), Pos2::new(c.x, c.y - r * 0.45)],
        stroke,
    );
    p.line_segment(
        [Pos2::new(c.x, c.y + r * 0.45), Pos2::new(c.x, c.y + arm)],
        stroke,
    );
}

/// Draw a crisp solid upward/downward sort triangle (never produces missing-glyph tofu).
pub fn paint_sort_arrow(ui: &mut egui::Ui, ascending: bool, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(9.0, 10.0), Sense::hover());
    let c = rect.center();
    let pts = if ascending {
        vec![
            Pos2::new(c.x, c.y - 3.2),
            Pos2::new(c.x - 4.0, c.y + 3.0),
            Pos2::new(c.x + 4.0, c.y + 3.0),
        ]
    } else {
        vec![
            Pos2::new(c.x - 4.0, c.y - 3.0),
            Pos2::new(c.x + 4.0, c.y - 3.0),
            Pos2::new(c.x, c.y + 3.2),
        ]
    };
    ui.painter()
        .add(egui::Shape::convex_polygon(pts, color, Stroke::NONE));
}

/// Interactive circular vector play button with clear launch affordance and green hover semantics.
///
/// Uses a circular ring around an optically centered play triangle so row launch triggers never
/// masquerade as tree-disclosure chevrons (`›`/`⌄`).
pub fn play_icon_button(ui: &mut egui::Ui, hit_size: f32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(hit_size), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "Play"));
    let hovered = resp.hovered();
    let pressed = resp.is_pointer_button_down_on();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let painter = ui.painter();
    let c = rect.center();
    let ring_r = (hit_size * 0.39).clamp(6.8, 9.5);
    let (ring_fill, ring_stroke, tri_color) = if pressed {
        (
            Color32::from_rgba_unmultiplied(46, 204, 113, 62),
            Stroke::new(1.1_f32, AUTOPLAY_GREEN),
            AUTOPLAY_GREEN,
        )
    } else if hovered {
        (
            Color32::from_rgba_unmultiplied(46, 204, 113, 34),
            Stroke::new(1.1_f32, AUTOPLAY_GREEN.gamma_multiply(0.9)),
            AUTOPLAY_GREEN,
        )
    } else {
        (
            Color32::from_rgba_unmultiplied(22, 22, 29, 130),
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(126, 129, 148, 95)),
            TEXT_SECONDARY,
        )
    };
    painter.circle(c, ring_r, ring_fill, ring_stroke);
    // Optically nudge play triangle slightly right inside the circular frame.
    let r = (ring_r * 0.44).max(3.2);
    let ox = r * 0.18;
    let pts = vec![
        Pos2::new(c.x - r * 0.65 + ox, c.y - r),
        Pos2::new(c.x + r * 0.95 + ox, c.y),
        Pos2::new(c.x - r * 0.65 + ox, c.y + r),
    ];
    painter.add(egui::Shape::convex_polygon(pts, tri_color, Stroke::NONE));
    resp
}

/// Interactive stroked chevron button (`›`/`⌄`) for collapsible sections (distinct from Play icons).
pub fn disclosure_chevron_button(
    ui: &mut egui::Ui,
    expanded: bool,
    hit_size: f32,
    accessible_label: &str,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(hit_size), Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Button, true, expanded, accessible_label)
    });
    let hovered = resp.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        ui.painter()
            .rect_filled(rect, CornerRadius::same(4), SURFACE_HOVER);
    }
    let icon = if expanded {
        ButtonIcon::ChevronDown
    } else {
        ButtonIcon::ChevronRight
    };
    let fg = if hovered { TEXT_PRIMARY } else { TEXT_SECONDARY };
    draw_vector_icon(ui.painter(), rect.center(), (hit_size * 0.62).max(11.0), icon, fg);
    resp
}

/// Draw a crisp vector status icon (green checkmark or amber cross) replacing raw Unicode `✓`/`✗`.
pub fn paint_status_icon(ui: &mut egui::Ui, ok: bool, size: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let c = rect.center();
    let p = ui.painter();
    if ok {
        let s = Stroke::new(1.7_f32, AUTOPLAY_GREEN);
        let p1 = Pos2::new(c.x - size * 0.30, c.y + size * 0.02);
        let p2 = Pos2::new(c.x - size * 0.06, c.y + size * 0.26);
        let p3 = Pos2::new(c.x + size * 0.34, c.y - size * 0.24);
        p.line_segment([p1, p2], s);
        p.line_segment([p2, p3], s);
    } else {
        let s = Stroke::new(1.6_f32, ORANGE);
        let r = size * 0.26;
        p.line_segment([Pos2::new(c.x - r, c.y - r), Pos2::new(c.x + r, c.y + r)], s);
        p.line_segment([Pos2::new(c.x + r, c.y - r), Pos2::new(c.x - r, c.y + r)], s);
    }
}

/// Paint a tiny vector pencil affordance inside an inline-editable cell (e.g. What-If Score).
pub fn paint_edit_pencil(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let r = size * 0.36;
    let stroke = Stroke::new(1.25_f32, color);
    // Diagonal barrel from bottom-left to top-right
    painter.line_segment(
        [Pos2::new(center.x - r * 0.75, center.y + r * 0.75), Pos2::new(center.x + r * 0.65, center.y - r * 0.65)],
        stroke,
    );
    // Tip tick at bottom-left
    painter.line_segment(
        [Pos2::new(center.x - r * 0.95, center.y + r * 0.95), Pos2::new(center.x - r * 0.35, center.y + r * 0.85)],
        Stroke::new(1.1_f32, color),
    );
    // Small cap perpendicular tick near top-right
    painter.line_segment(
        [Pos2::new(center.x + r * 0.25, center.y - r * 0.85), Pos2::new(center.x + r * 0.85, center.y - r * 0.25)],
        Stroke::new(1.1_f32, color),
    );
}

/// Compact inline clear (`×`) icon button for search inputs.
pub fn compact_clear_button(ui: &mut egui::Ui, tooltip: &str) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(20.0), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "Clear"));
    let hovered = resp.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        ui.painter()
            .rect_filled(rect, CornerRadius::same(4), SURFACE_HOVER);
    }
    draw_vector_icon(
        ui.painter(),
        rect.center(),
        10.5,
        ButtonIcon::Close,
        if hovered { Color32::WHITE } else { TEXT_MUTED },
    );
    resp.on_hover_text(tooltip)
}

/// Convert an sRGB channel (0..=255) to WCAG 2.1 linear light intensity.
fn srgb_to_linear(ch: u8) -> f32 {
    let v = f32::from(ch) / 255.0;
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

/// WCAG 2.1 relative luminance in `[0.0, 1.0]`.
pub fn relative_luminance(c: Color32) -> f32 {
    0.2126 * srgb_to_linear(c.r())
        + 0.7152 * srgb_to_linear(c.g())
        + 0.0722 * srgb_to_linear(c.b())
}

/// WCAG 2.1 contrast ratio between two opaque colors (range `1.0..=21.0`).
pub fn wcag_contrast_ratio(a: Color32, b: Color32) -> f32 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// Lift a dark/saturated domain color toward white until it reaches WCAG AA (`>= 4.5:1`)
/// text contrast on `bg` (defaults cleanly for dark card surfaces like `#242530`).
pub fn wcag_readable_on_dark(c: Color32, bg: Color32) -> Color32 {
    const TARGET_RATIO: f32 = 4.6;
    if wcag_contrast_ratio(c, bg) >= TARGET_RATIO {
        return c;
    }
    let mut lo = 0.0_f32;
    let mut hi = 1.0_f32;
    for _ in 0..14 {
        let mid = (lo + hi) * 0.5;
        let cand = Color32::from_rgb(
            (f32::from(c.r()) + (255.0 - f32::from(c.r())) * mid).round() as u8,
            (f32::from(c.g()) + (255.0 - f32::from(c.g())) * mid).round() as u8,
            (f32::from(c.b()) + (255.0 - f32::from(c.b())) * mid).round() as u8,
        );
        if wcag_contrast_ratio(cand, bg) >= TARGET_RATIO {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    Color32::from_rgb(
        (f32::from(c.r()) + (255.0 - f32::from(c.r())) * hi).round() as u8,
        (f32::from(c.g()) + (255.0 - f32::from(c.g())) * hi).round() as u8,
        (f32::from(c.b()) + (255.0 - f32::from(c.b())) * hi).round() as u8,
    )
}

/// Interactive crisp vector crosshair inspect icon button (replaces raw Unicode `⌖`).
pub fn inspect_icon_button(ui: &mut egui::Ui, hit_size: f32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(hit_size), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "Inspect"));
    let hovered = resp.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let painter = ui.painter();
    if hovered {
        painter.rect_filled(rect, CornerRadius::same(4), SURFACE_HOVER);
    }
    let color = if hovered { Color32::WHITE } else { TEXT_SECONDARY };
    let c = rect.center();
    let r = (hit_size * 0.22).max(4.0);
    let arm = r + 2.4;
    let stroke = Stroke::new(1.3_f32, color);
    painter.circle_stroke(c, r, stroke);
    painter.line_segment([Pos2::new(c.x - arm, c.y), Pos2::new(c.x - r * 0.45, c.y)], stroke);
    painter.line_segment([Pos2::new(c.x + r * 0.45, c.y), Pos2::new(c.x + arm, c.y)], stroke);
    painter.line_segment([Pos2::new(c.x, c.y - arm), Pos2::new(c.x, c.y - r * 0.45)], stroke);
    painter.line_segment([Pos2::new(c.x, c.y + r * 0.45), Pos2::new(c.x, c.y + arm)], stroke);
    resp
}

/// Draw a subtle dashed underline beneath `rect` (for interactive hover-tooltip triggers).
pub fn paint_dashed_underline(painter: &egui::Painter, rect: Rect, color: Color32) {
    let y = rect.bottom() - 0.5;
    let stroke = Stroke::new(1.0_f32, color);
    let mut x = rect.left();
    while x < rect.right() {
        let x2 = (x + 3.0).min(rect.right());
        painter.line_segment([Pos2::new(x, y), Pos2::new(x2, y)], stroke);
        x += 5.5;
    }
}

/// Contrast-aware ink color for text painted over a solid `accent` fill.
pub fn ink_on_accent(accent: Color32) -> Color32 {
    let luma = 0.299 * f32::from(accent.r())
        + 0.587 * f32::from(accent.g())
        + 0.114 * f32::from(accent.b());
    if luma > 150.0 {
        Color32::from_rgb(20, 20, 28)
    } else {
        Color32::WHITE
    }
}

/// Top-level navigation tab with a clean active underline & soft tint (distinct from filter chips).
pub fn nav_tab(ui: &mut egui::Ui, label: &str, active: bool, accent: Color32) -> bool {
    let font = if active {
        FontId::new(12.5, bold_family())
    } else {
        FontId::proportional(12.5)
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font, Color32::PLACEHOLDER);
    let pad_x = 12.0;
    let total_w = galley.size().x + pad_x * 2.0;
    let total_h = 28.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(total_w, total_h), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Button, true, active, label));
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let bg = if active {
        Color32::from_rgba_unmultiplied(255, 255, 255, 14)
    } else if resp.hovered() {
        SURFACE_HOVER
    } else {
        Color32::TRANSPARENT
    };
    let fg = if active {
        Color32::WHITE
    } else if resp.hovered() {
        TEXT_PRIMARY
    } else {
        TEXT_SECONDARY
    };

    let painter = ui.painter();
    if bg != Color32::TRANSPARENT {
        painter.rect_filled(rect, CornerRadius::same(5), bg);
    }
    if active {
        let bar = Rect::from_min_max(
            Pos2::new(rect.left() + 8.0, rect.bottom() - 2.5),
            Pos2::new(rect.right() - 8.0, rect.bottom() - 0.5),
        );
        painter.rect_filled(bar, CornerRadius::same(1), accent);
    }
    let text_pos = Pos2::new(
        rect.center().x - galley.size().x * 0.5,
        rect.center().y - galley.size().y * 0.5 - if active { 1.0 } else { 0.0 },
    );
    painter.galley(text_pos, galley, fg);

    resp.clicked()
}

/// Joined 1-of-N segmented control inside a dark recessed track (for radio modes & sub-views).
///
/// Computes its exact intrinsic width upfront and renders options strictly left-to-right so
/// it hugs its contents tightly even when placed inside a `Layout::right_to_left` toolbar.
pub fn segmented_control<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    options: &[(T, &str, Color32)],
    current: &mut T,
    enabled: bool,
) -> bool {
    let mut changed = false;
    let pad_x = 9.0;
    let gap = 2.0;
    let seg_h = 22.0;
    let frame_pad = 2.0;

    let items: Vec<(T, &str, Color32, bool, std::sync::Arc<egui::Galley>, f32)> = options
        .iter()
        .map(|&(val, label, accent)| {
            let is_active = *current == val;
            let font = if is_active {
                FontId::new(11.5, bold_family())
            } else {
                FontId::proportional(11.5)
            };
            let galley = ui
                .painter()
                .layout_no_wrap(label.to_string(), font, Color32::PLACEHOLDER);
            let w = (galley.size().x + pad_x * 2.0).ceil();
            (val, label, accent, is_active, galley, w)
        })
        .collect();

    let inner_w: f32 = items.iter().map(|i| i.5).sum::<f32>()
        + gap * items.len().saturating_sub(1) as f32;
    let outer_size = Vec2::new(inner_w + frame_pad * 2.0, seg_h + frame_pad * 2.0);
    let (outer_rect, _) = ui.allocate_exact_size(outer_size, Sense::hover());

    ui.painter().rect(
        outer_rect,
        CornerRadius::same(5),
        SEGMENT_BG,
        Stroke::new(1.0_f32, BORDER_COLOR),
        egui::StrokeKind::Inside,
    );

    let mut x = outer_rect.left() + frame_pad;
    let y = outer_rect.top() + frame_pad;
    for (idx, (val, label, accent, is_active, galley, w)) in items.into_iter().enumerate() {
        let rect = Rect::from_min_size(Pos2::new(x, y), Vec2::new(w, seg_h));
        let sense = if enabled { Sense::click() } else { Sense::hover() };
        let resp = ui.interact(rect, ui.id().with(("seg_opt", idx, label)), sense);
        resp.widget_info(|| {
            egui::WidgetInfo::selected(egui::WidgetType::Button, enabled, is_active, label)
        });
        if enabled && resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }

        let (fill, stroke, fg) = if is_active {
            if enabled {
                if accent == NEUTRAL_ACCENT {
                    (
                        SEGMENT_ACTIVE_BG,
                        Stroke::new(1.0_f32, SEGMENT_ACTIVE_BORDER),
                        Color32::WHITE,
                    )
                } else {
                    (
                        Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 40),
                        Stroke::new(1.0_f32, accent.gamma_multiply(0.85)),
                        Color32::WHITE,
                    )
                }
            } else {
                (SURFACE_COLOR, Stroke::new(1.0_f32, BORDER_COLOR), TEXT_MUTED)
            }
        } else if enabled && resp.hovered() {
            (SURFACE_HOVER, Stroke::NONE, TEXT_PRIMARY)
        } else {
            (
                Color32::TRANSPARENT,
                Stroke::NONE,
                if enabled { TEXT_SECONDARY } else { TEXT_MUTED },
            )
        };

        let painter = ui.painter();
        if fill != Color32::TRANSPARENT || stroke != Stroke::NONE {
            painter.rect(
                rect,
                CornerRadius::same(3),
                fill,
                stroke,
                egui::StrokeKind::Inside,
            );
        }
        let text_pos = Pos2::new(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        );
        painter.galley(text_pos, galley, fg);

        if enabled && resp.clicked() && !is_active {
            *current = val;
            changed = true;
        }
        x += w + gap;
    }

    changed
}

/// Multi-select filter toggle chip: quiet neutral outline when OFF (never looks active),
/// and restrained semantic tint + status dot when ON so active filters stand out cleanly.
pub fn filter_chip(
    ui: &mut egui::Ui,
    label: &str,
    active: &mut bool,
    accent: Color32,
) -> bool {
    let font = if *active {
        FontId::new(12.0, bold_family())
    } else {
        FontId::proportional(12.0)
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font, Color32::PLACEHOLDER);
    let dot_r = 3.0_f32;
    let dot_lead = if *active { dot_r * 2.0 + 5.0 } else { 0.0 };
    let pad_x = 9.0;
    let total_w = pad_x * 2.0 + dot_lead + galley.size().x;
    let total_h = 26.0;

    let (rect, resp) = ui.allocate_exact_size(Vec2::new(total_w, total_h), Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Button, true, *active, label)
    });
    let hovered = resp.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let (fill, stroke_col, fg) = if *active {
        let alpha = if hovered { 50 } else { 36 };
        (
            Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), alpha),
            accent.gamma_multiply(0.85),
            Color32::WHITE,
        )
    } else if hovered {
        (SURFACE_HOVER, ROW_SELECT_BORDER, TEXT_PRIMARY)
    } else {
        (Color32::TRANSPARENT, BORDER_COLOR, TEXT_SECONDARY)
    };

    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(4),
        fill,
        Stroke::new(1.0_f32, stroke_col),
        egui::StrokeKind::Inside,
    );

    if *active {
        let dot_center = Pos2::new(rect.left() + pad_x + dot_r, rect.center().y);
        painter.circle_filled(dot_center, dot_r, accent);
    }
    let text_pos = Pos2::new(
        rect.left() + pad_x + dot_lead,
        rect.center().y - galley.size().y * 0.5,
    );
    painter.galley(text_pos, galley, fg);

    if resp.clicked() {
        *active = !*active;
        return true;
    }
    false
}

/// Compact toolbar menu button (`label` + crisp vector chevron) with a dark popup anchored below it.
pub fn dropdown_menu_button(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    label: &str,
    tooltip: &str,
    min_popup_w: f32,
    add_contents: impl FnOnce(&mut egui::Ui),
) -> egui::Response {
    let popup_id = ui.make_persistent_id(id_salt);
    let is_open = ui.memory(|m| m.is_popup_open(popup_id));
    let font = FontId::proportional(11.5);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font, Color32::PLACEHOLDER);
    let pad_l = 10.0;
    let pad_r = 8.0;
    let gap = 5.0;
    let icon_size = 11.0;
    let total_w = (pad_l + galley.size().x + gap + icon_size + pad_r).ceil();
    let total_h = TOOLBAR_CONTROL_H;

    let (rect, resp) = ui.allocate_exact_size(Vec2::new(total_w, total_h), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
    let hovered = resp.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let (fill, border_col, fg) = if is_open || resp.is_pointer_button_down_on() {
        (SEGMENT_ACTIVE_BG, SEGMENT_ACTIVE_BORDER, Color32::WHITE)
    } else if hovered {
        (SURFACE_HOVER, ROW_SELECT_BORDER, Color32::WHITE)
    } else {
        (Color32::TRANSPARENT, BORDER_COLOR, TEXT_PRIMARY)
    };

    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(4),
        fill,
        Stroke::new(1.0_f32, border_col),
        egui::StrokeKind::Inside,
    );
    let text_pos = Pos2::new(
        rect.left() + pad_l,
        rect.center().y - galley.size().y * 0.5,
    );
    painter.galley(text_pos, galley, fg);
    let icon_center = Pos2::new(rect.right() - pad_r - icon_size * 0.5, rect.center().y);
    draw_vector_icon(painter, icon_center, icon_size, ButtonIcon::ChevronDown, fg);

    let resp = resp.on_hover_text(tooltip);
    if resp.clicked() {
        ui.memory_mut(|m| m.toggle_popup(popup_id));
    }
    egui::popup::popup_below_widget(
        ui,
        popup_id,
        &resp,
        egui::PopupCloseBehavior::CloseOnClickOutside,
        |ui| {
            ui.set_min_width(min_popup_w);
            ui.spacing_mut().item_spacing = Vec2::new(4.0, 2.0);
            add_contents(ui);
        },
    );
    resp
}

/// Fixed-width select dropdown (`26px` tall, recessed dark fill, crisp vector chevron, truncated
/// label) that matches `segmented_control` and `dropdown_menu_button` pixel-for-pixel.
#[allow(clippy::too_many_arguments)]
pub fn select_dropdown(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    selected_label: &str,
    bold: bool,
    is_placeholder: bool,
    width: f32,
    tooltip: &str,
    min_popup_w: f32,
    add_contents: impl FnOnce(&mut egui::Ui),
) -> egui::Response {
    let popup_id = ui.make_persistent_id(id_salt);
    let is_open = ui.memory(|m| m.is_popup_open(popup_id));
    let total_w = width.max(80.0);
    let total_h = TOOLBAR_CONTROL_H;
    let pad_l = 10.0;
    let pad_r = 8.0;
    let gap = 6.0;
    let icon_size = 11.0;

    let (rect, resp) = ui.allocate_exact_size(Vec2::new(total_w, total_h), Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::ComboBox, true, selected_label)
    });
    let hovered = resp.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let (fill, border_col, fg, chevron_fg) = if is_open || resp.is_pointer_button_down_on() {
        (
            SEGMENT_ACTIVE_BG,
            SEGMENT_ACTIVE_BORDER,
            Color32::WHITE,
            Color32::WHITE,
        )
    } else if hovered {
        (
            SURFACE_HOVER,
            ROW_SELECT_BORDER,
            Color32::WHITE,
            Color32::WHITE,
        )
    } else {
        (
            INPUT_BG,
            BORDER_COLOR,
            if is_placeholder { TEXT_SECONDARY } else { TEXT_PRIMARY },
            TEXT_SECONDARY,
        )
    };

    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(4),
        fill,
        Stroke::new(1.0_f32, border_col),
        egui::StrokeKind::Inside,
    );

    let label_max_w = (total_w - pad_l - pad_r - gap - icon_size).max(20.0);
    let font = if bold {
        FontId::new(11.8, bold_family())
    } else {
        FontId::proportional(11.5)
    };
    let mut job = egui::text::LayoutJob::single_section(
        selected_label.to_string(),
        egui::TextFormat::simple(font, fg),
    );
    job.wrap = egui::text::TextWrapping {
        max_width: label_max_w,
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    let galley = painter.layout_job(job);
    let text_pos = Pos2::new(
        rect.left() + pad_l,
        rect.center().y - galley.size().y * 0.5,
    );
    painter.galley(text_pos, galley, fg);

    let icon_center = Pos2::new(rect.right() - pad_r - icon_size * 0.5, rect.center().y);
    draw_vector_icon(painter, icon_center, icon_size, ButtonIcon::ChevronDown, chevron_fg);

    let resp = if tooltip.is_empty() {
        resp
    } else {
        resp.on_hover_text(tooltip)
    };
    if resp.clicked() {
        ui.memory_mut(|m| m.toggle_popup(popup_id));
    }
    egui::popup::popup_below_widget(
        ui,
        popup_id,
        &resp,
        egui::PopupCloseBehavior::CloseOnClickOutside,
        |ui| {
            ui.set_min_width(min_popup_w.max(total_w));
            ui.spacing_mut().item_spacing = Vec2::new(4.0, 2.0);
            add_contents(ui);
        },
    );
    resp
}

/// Full-width clickable row inside a dropdown popover menu.
pub fn popup_menu_item(ui: &mut egui::Ui, label: &str, enabled: bool) -> egui::Response {
    let w = ui.available_width().max(160.0);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 24.0), sense);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        ui.painter()
            .rect_filled(rect, CornerRadius::same(3), SURFACE_HOVER);
    }
    let fg = if enabled { TEXT_PRIMARY } else { TEXT_MUTED };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::proportional(11.8), fg);
    let pos = Pos2::new(rect.left() + 8.0, rect.center().y - galley.size().y * 0.5);
    ui.painter().galley(pos, galley, fg);
    resp
}

/// Full-width selectable radio/check item inside a dropdown popover menu.
pub fn popup_menu_check_item(
    ui: &mut egui::Ui,
    label: &str,
    selected: bool,
    enabled: bool,
) -> egui::Response {
    let w = ui.available_width().max(160.0);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 24.0), sense);
    resp.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Button, enabled, selected, label)
    });
    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        ui.painter()
            .rect_filled(rect, CornerRadius::same(3), SURFACE_HOVER);
    }
    let dot_c = Pos2::new(rect.left() + 10.0, rect.center().y);
    if selected {
        ui.painter().circle_filled(
            dot_c,
            3.0,
            if enabled { AUTOPLAY_GREEN } else { TEXT_MUTED },
        );
    }
    let fg = if !enabled {
        TEXT_MUTED
    } else if selected {
        Color32::WHITE
    } else {
        TEXT_PRIMARY
    };
    let font = if selected {
        FontId::new(11.8, bold_family())
    } else {
        FontId::proportional(11.8)
    };
    let galley = ui.painter().layout_no_wrap(label.to_string(), font, fg);
    let pos = Pos2::new(rect.left() + 20.0, rect.center().y - galley.size().y * 0.5);
    ui.painter().galley(pos, galley, fg);
    resp
}

/// Compact secondary button (`26px` tall, matching `segmented_control` & `dropdown_menu_button`)
/// for dense toolbars, banners, inspector actions, and chart footers.
pub fn compact_secondary_button(ui: &mut egui::Ui, label: &str, enabled: bool) -> egui::Response {
    let pad_x = 10.0;
    let galley = ui.painter().layout_no_wrap(
        label.to_string(),
        FontId::proportional(11.5),
        Color32::PLACEHOLDER,
    );
    let total_w = (pad_x * 2.0 + galley.size().x).ceil();
    let total_h = TOOLBAR_CONTROL_H;
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(total_w, total_h), sense);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    let hovered = enabled && resp.hovered();
    let pressed = enabled && resp.is_pointer_button_down_on();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let (fill, border_col, fg) = if !enabled {
        (Color32::TRANSPARENT, BORDER_COLOR.gamma_multiply(0.6), TEXT_MUTED)
    } else if pressed {
        (SEGMENT_ACTIVE_BG, SEGMENT_ACTIVE_BORDER, Color32::WHITE)
    } else if hovered {
        (SURFACE_HOVER, ROW_SELECT_BORDER, Color32::WHITE)
    } else {
        (Color32::TRANSPARENT, BORDER_COLOR, TEXT_PRIMARY)
    };
    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(4),
        fill,
        Stroke::new(1.0_f32, border_col),
        egui::StrokeKind::Inside,
    );
    let text_pos = Pos2::new(
        rect.center().x - galley.size().x * 0.5,
        rect.center().y - galley.size().y * 0.5,
    );
    painter.galley(text_pos, galley, fg);
    resp
}

/// Compact outlined secondary button (`26px` tall) with a crisp vector icon on the left.
pub fn compact_secondary_icon_button(
    ui: &mut egui::Ui,
    icon: ButtonIcon,
    label: &str,
    enabled: bool,
) -> egui::Response {
    let icon_size = 11.5;
    let pad_x = 9.0;
    let gap = 5.5;
    let galley = ui.painter().layout_no_wrap(
        label.to_string(),
        FontId::proportional(11.5),
        Color32::PLACEHOLDER,
    );
    let total_w = (pad_x * 2.0 + icon_size + gap + galley.size().x).ceil();
    let total_h = TOOLBAR_CONTROL_H;
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(total_w, total_h), sense);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let hovered = enabled && resp.hovered();
    let pressed = enabled && resp.is_pointer_button_down_on();
    let (fill, border_col, fg) = if !enabled {
        (Color32::TRANSPARENT, BORDER_COLOR.gamma_multiply(0.6), TEXT_MUTED)
    } else if pressed {
        (SEGMENT_ACTIVE_BG, SEGMENT_ACTIVE_BORDER, Color32::WHITE)
    } else if hovered {
        (SURFACE_HOVER, ROW_SELECT_BORDER, Color32::WHITE)
    } else {
        (Color32::TRANSPARENT, BORDER_COLOR, TEXT_PRIMARY)
    };
    let icon_fg = if !enabled {
        TEXT_MUTED
    } else if matches!(icon, ButtonIcon::Play) && hovered {
        AUTOPLAY_GREEN
    } else if matches!(icon, ButtonIcon::Play) {
        TEXT_SECONDARY
    } else {
        fg
    };
    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(4),
        fill,
        Stroke::new(1.0_f32, border_col),
        egui::StrokeKind::Inside,
    );
    let icon_c = Pos2::new(rect.left() + pad_x + icon_size * 0.5, rect.center().y);
    draw_vector_icon(painter, icon_c, icon_size, icon, icon_fg);
    let text_pos = Pos2::new(
        rect.left() + pad_x + icon_size + gap,
        rect.center().y - galley.size().y * 0.5,
    );
    painter.galley(text_pos, galley, fg);
    resp
}

/// Compact solid accent button (`26px` tall) for inline CTAs inside toolbars and cards.
pub fn compact_action_button(
    ui: &mut egui::Ui,
    label: &str,
    fill: Color32,
    enabled: bool,
) -> egui::Response {
    let pad_x = 10.0;
    let galley = ui.painter().layout_no_wrap(
        label.to_string(),
        FontId::new(11.5, bold_family()),
        Color32::PLACEHOLDER,
    );
    let total_w = (pad_x * 2.0 + galley.size().x).ceil();
    let total_h = TOOLBAR_CONTROL_H;
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(total_w, total_h), sense);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let bg = if !enabled {
        SURFACE_COLOR
    } else if resp.is_pointer_button_down_on() {
        fill.gamma_multiply(0.85)
    } else if resp.hovered() {
        fill.linear_multiply(1.06)
    } else {
        fill
    };
    let fg = if enabled {
        ink_on_accent(fill)
    } else {
        TEXT_MUTED
    };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(4), bg);
    let text_pos = Pos2::new(
        rect.center().x - galley.size().x * 0.5,
        rect.center().y - galley.size().y * 0.5,
    );
    painter.galley(text_pos, galley, fg);
    resp
}

/// Compact solid green Play button (`26px` tall) with crisp vector play icon,
/// matching `compact_secondary_button`, `segmented_control`, and `select_dropdown`.
pub fn compact_play_button(ui: &mut egui::Ui, label: &str, enabled: bool) -> egui::Response {
    let icon_size = 11.5;
    let pad_x = 10.0;
    let gap = 5.5;
    let galley = ui.painter().layout_no_wrap(
        label.to_string(),
        FontId::new(11.5, bold_family()),
        Color32::PLACEHOLDER,
    );
    let total_w = (pad_x * 2.0 + icon_size + gap + galley.size().x).ceil();
    let total_h = TOOLBAR_CONTROL_H;
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(total_w, total_h), sense);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let fill = if !enabled {
        SURFACE_COLOR
    } else if resp.is_pointer_button_down_on() {
        AUTOPLAY_GREEN.gamma_multiply(0.85)
    } else if resp.hovered() {
        AUTOPLAY_GREEN.linear_multiply(1.06)
    } else {
        AUTOPLAY_GREEN
    };
    let fg = if enabled { Color32::WHITE } else { TEXT_MUTED };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(4), fill);
    let icon_c = Pos2::new(rect.left() + pad_x + icon_size * 0.5, rect.center().y);
    draw_vector_icon(painter, icon_c, icon_size, ButtonIcon::Play, fg);
    let text_pos = Pos2::new(
        rect.left() + pad_x + icon_size + gap,
        rect.center().y - galley.size().y * 0.5,
    );
    painter.galley(text_pos, galley, fg);
    resp
}

/// Neutral elevated slate checkbox fill (reserves `PRIMARY_RED` strictly for primary CTAs).
pub const CHECKBOX_ACTIVE_BG: Color32 = Color32::from_rgb(76, 84, 112);
pub const CHECKBOX_ACTIVE_HOVER: Color32 = Color32::from_rgb(90, 99, 130);
pub const CHECKBOX_ACTIVE_BORDER: Color32 = Color32::from_rgb(116, 126, 158);

/// Crisp custom-drawn checkbox with neutral elevated slate fill and vector checkmark.
pub fn styled_checkbox(ui: &mut egui::Ui, checked: &mut bool, label: &str) -> egui::Response {
    styled_checkbox_enabled(ui, checked, label, true)
}

/// Custom-drawn checkbox that can be visually dimmed and non-interactive when `enabled` is false.
///
/// Allocates its exact intrinsic width and always lays out `[box] label` left-to-right even when
/// placed inside a `Layout::right_to_left` toolbar.
pub fn styled_checkbox_enabled(
    ui: &mut egui::Ui,
    checked: &mut bool,
    label: &str,
    enabled: bool,
) -> egui::Response {
    let box_size = 16.0;
    let gap = 8.0;
    let label_galley = ui.painter().layout_no_wrap(
        label.to_string(),
        FontId::proportional(12.0),
        Color32::PLACEHOLDER,
    );
    let total_w = (box_size + gap + label_galley.size().x).ceil();
    let total_h = box_size.max(label_galley.size().y).ceil();
    ui.allocate_ui_with_layout(
        Vec2::new(total_w, total_h),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = gap;
            let sense = if enabled { Sense::click() } else { Sense::hover() };
            let (box_rect, box_resp) = ui.allocate_exact_size(Vec2::splat(box_size), sense);
            box_resp.widget_info(|| {
                egui::WidgetInfo::selected(egui::WidgetType::Checkbox, enabled, *checked, label)
            });
            let label_color = if enabled { TEXT_PRIMARY } else { TEXT_MUTED };
            let lbl_resp = ui.add(
                egui::Label::new(RichText::new(label).color(label_color).size(12.0))
                    .selectable(false)
                    .sense(sense),
            );
            let resp = box_resp.union(lbl_resp);
            if enabled && resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if enabled && resp.clicked() {
                *checked = !*checked;
            }

            let fill = if !enabled {
                if *checked {
                    Color32::from_rgb(56, 60, 78)
                } else {
                    INPUT_BG
                }
            } else if *checked {
                if resp.hovered() {
                    CHECKBOX_ACTIVE_HOVER
                } else {
                    CHECKBOX_ACTIVE_BG
                }
            } else if resp.hovered() {
                SURFACE_HOVER
            } else {
                INPUT_BG
            };
            let border_color = if !enabled {
                BORDER_COLOR.gamma_multiply(0.6)
            } else if *checked {
                CHECKBOX_ACTIVE_BORDER
            } else if resp.hovered() {
                TEXT_SECONDARY
            } else {
                Color32::from_rgb(76, 78, 98)
            };
            let p = ui.painter();
            p.rect(
                box_rect,
                CornerRadius::same(3),
                fill,
                Stroke::new(1.0_f32, border_color),
                egui::StrokeKind::Inside,
            );
            if *checked {
                let c = box_rect.center();
                let check_stroke = Stroke::new(
                    1.8_f32,
                    if enabled { Color32::WHITE } else { TEXT_MUTED },
                );
                let p1 = Pos2::new(c.x - 4.0, c.y + 0.2);
                let p2 = Pos2::new(c.x - 1.2, c.y + 3.2);
                let p3 = Pos2::new(c.x + 4.2, c.y - 3.0);
                p.line_segment([p1, p2], check_stroke);
                p.line_segment([p2, p3], check_stroke);
            }
            resp
        },
    )
    .inner
}

/// Compact 26px toolbar button with a vector icon and label (matches `filter_chip` height).
pub fn toolbar_toggle_button(
    ui: &mut egui::Ui,
    icon: ButtonIcon,
    label: &str,
    active: bool,
    accent: Color32,
) -> egui::Response {
    let icon_size = 13.0;
    let pad_x = 9.0;
    let gap = 6.0;
    let font = if active {
        FontId::new(12.0, bold_family())
    } else {
        FontId::proportional(12.0)
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font, Color32::PLACEHOLDER);
    let total_w = pad_x * 2.0 + icon_size + gap + galley.size().x;
    let total_h = 26.0;

    let (rect, resp) = ui.allocate_exact_size(Vec2::new(total_w, total_h), Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Button, true, active, label)
    });
    let hovered = resp.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let (fill, stroke_col, fg) = if active {
        (
            Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 36),
            accent.gamma_multiply(0.9),
            Color32::WHITE,
        )
    } else if hovered {
        (SURFACE_HOVER, TEXT_SECONDARY, TEXT_PRIMARY)
    } else {
        (Color32::TRANSPARENT, BORDER_COLOR, TEXT_SECONDARY)
    };

    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(4),
        fill,
        Stroke::new(1.0_f32, stroke_col),
        egui::StrokeKind::Inside,
    );
    let icon_center = Pos2::new(rect.left() + pad_x + icon_size * 0.5, rect.center().y);
    let icon_color = if active {
        if accent == SEGMENT_ACTIVE_BORDER {
            Color32::WHITE
        } else {
            accent
        }
    } else {
        fg
    };
    draw_vector_icon(painter, icon_center, icon_size, icon, icon_color);
    let text_pos = Pos2::new(
        rect.left() + pad_x + icon_size + gap,
        rect.center().y - galley.size().y * 0.5,
    );
    painter.galley(text_pos, galley, fg);
    resp
}

/// Compact borderless icon button for modal close (`×`).
pub fn modal_close_button(ui: &mut egui::Ui, enabled: bool) -> egui::Response {
    icon_button(
        ui,
        ButtonIcon::Close,
        None,
        ButtonStyle {
            fill: Color32::TRANSPARENT,
            border: Stroke::NONE,
            fg: TEXT_SECONDARY,
            bold: false,
            enabled,
        },
    )
}

/// Solid accent action button (Modal Submit).
pub fn action_button(
    ui: &mut egui::Ui,
    label: &str,
    fill: Color32,
    enabled: bool,
) -> egui::Response {
    let btn = egui::Button::new(bold_text(label, 12.0, Color32::WHITE))
        .fill(fill)
        .stroke(Stroke::NONE)
        .min_size(Vec2::new(0.0, 28.0))
        .corner_radius(CornerRadius::same(4));
    ui.add_enabled(enabled, btn)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Secondary subtle outline button (Cancel, Forget password, Clear).
pub fn secondary_button(ui: &mut egui::Ui, label: &str, enabled: bool) -> egui::Response {
    let btn = egui::Button::new(RichText::new(label).color(TEXT_PRIMARY).size(12.0))
        .fill(Color32::TRANSPARENT)
        .stroke(Stroke::new(1.0_f32, BORDER_COLOR))
        .min_size(Vec2::new(0.0, 28.0))
        .corner_radius(CornerRadius::same(4));
    ui.add_enabled(enabled, btn)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// State of a single row in the table column-visibility menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnMenuItemState {
    /// Interactive toggleable column.
    Toggleable { visible: bool },
    /// Permanently visible column (e.g. `Scenario`).
    Pinned,
    /// Temporarily hidden because no currently filtered rows have values in this column.
    AutoHidden { configured_visible: bool },
}

/// Full-width styled menu item with a crisp vector checkbox, fixed text rail,
/// full-row rounded hover highlight, and optional subtle right-aligned status tag.
pub fn column_menu_item(
    ui: &mut egui::Ui,
    label: &str,
    state: ColumnMenuItemState,
) -> egui::Response {
    let width = ui.available_width().max(196.0);
    let height = 22.0;
    let enabled = matches!(state, ColumnMenuItemState::Toggleable { .. });
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (row_rect, resp) = ui.allocate_exact_size(Vec2::new(width, height), sense);
    resp.widget_info(|| {
        let checked = matches!(
            state,
            ColumnMenuItemState::Pinned | ColumnMenuItemState::Toggleable { visible: true }
        );
        egui::WidgetInfo::selected(egui::WidgetType::Checkbox, enabled, checked, label)
    });

    let hovered = enabled && resp.hovered();
    let pressed = enabled && resp.is_pointer_button_down_on();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let painter = ui.painter();

    // Full-row rounded hover/active fill
    if pressed {
        painter.rect_filled(
            row_rect,
            CornerRadius::same(4),
            Color32::from_rgb(56, 58, 74),
        );
    } else if hovered {
        painter.rect_filled(row_rect, CornerRadius::same(4), SURFACE_HOVER);
    }

    // Crisp vector checkbox on a fixed left rail
    let box_size = 14.0;
    let box_rect = Rect::from_min_size(
        Pos2::new(row_rect.left() + 8.0, row_rect.center().y - box_size * 0.5),
        Vec2::splat(box_size),
    );

    let (box_fill, box_border, check_color, draw_dash) = match state {
        ColumnMenuItemState::Toggleable { visible: true } => (
            if hovered {
                CHECKBOX_ACTIVE_HOVER
            } else {
                CHECKBOX_ACTIVE_BG
            },
            CHECKBOX_ACTIVE_BORDER,
            Some(Color32::WHITE),
            false,
        ),
        ColumnMenuItemState::Toggleable { visible: false } => (
            if hovered {
                Color32::from_rgb(30, 31, 41)
            } else {
                INPUT_BG
            },
            if hovered {
                TEXT_SECONDARY
            } else {
                Color32::from_rgb(76, 78, 98)
            },
            None,
            false,
        ),
        ColumnMenuItemState::Pinned => (
            Color32::from_rgb(56, 58, 74),
            Color32::from_rgb(76, 78, 98),
            Some(TEXT_SECONDARY),
            false,
        ),
        ColumnMenuItemState::AutoHidden { configured_visible } => (
            Color32::from_rgb(28, 29, 38),
            Color32::from_rgb(54, 56, 70),
            None,
            configured_visible,
        ),
    };

    painter.rect(
        box_rect,
        CornerRadius::same(3),
        box_fill,
        Stroke::new(1.0_f32, box_border),
        egui::StrokeKind::Inside,
    );

    if let Some(ink) = check_color {
        let c = box_rect.center();
        let stroke = Stroke::new(1.7_f32, ink);
        let p1 = Pos2::new(c.x - 3.5, c.y + 0.2);
        let p2 = Pos2::new(c.x - 1.0, c.y + 2.8);
        let p3 = Pos2::new(c.x + 3.6, c.y - 2.6);
        painter.line_segment([p1, p2], stroke);
        painter.line_segment([p2, p3], stroke);
    } else if draw_dash {
        let c = box_rect.center();
        painter.line_segment(
            [Pos2::new(c.x - 3.2, c.y), Pos2::new(c.x + 3.2, c.y)],
            Stroke::new(1.5_f32, ZOMBIE_TEXT),
        );
    }

    // Label text on fixed X rail
    let text_color = match state {
        ColumnMenuItemState::Toggleable { visible: true } => {
            if hovered {
                Color32::WHITE
            } else {
                TEXT_PRIMARY
            }
        }
        ColumnMenuItemState::Toggleable { visible: false } => {
            if hovered {
                TEXT_PRIMARY
            } else {
                TEXT_SECONDARY
            }
        }
        ColumnMenuItemState::Pinned => TEXT_SECONDARY,
        ColumnMenuItemState::AutoHidden { .. } => Color32::from_rgb(104, 106, 122),
    };

    let text_galley = painter.layout_no_wrap(
        label.to_string(),
        FontId::proportional(12.0),
        text_color,
    );
    let text_pos = Pos2::new(
        box_rect.right() + 9.0,
        row_rect.center().y - text_galley.size().y * 0.5,
    );
    painter.galley(text_pos, text_galley, text_color);

    // Optional right-aligned subtle badge for locked or auto-hidden rows
    let badge_text = match state {
        ColumnMenuItemState::Pinned => Some("Pinned"),
        ColumnMenuItemState::AutoHidden { .. } => Some("filtered"),
        ColumnMenuItemState::Toggleable { .. } => None,
    };
    if let Some(tag) = badge_text {
        let tag_color = Color32::from_rgb(112, 114, 130);
        let tag_galley = painter.layout_no_wrap(
            tag.to_string(),
            FontId::proportional(10.0),
            tag_color,
        );
        let pad_x = 5.0;
        let pill_w = tag_galley.size().x + pad_x * 2.0;
        let pill_h = (tag_galley.size().y + 2.0).min(height - 6.0);
        let pill_rect = Rect::from_min_size(
            Pos2::new(row_rect.right() - 8.0 - pill_w, row_rect.center().y - pill_h * 0.5),
            Vec2::new(pill_w, pill_h),
        );
        painter.rect(
            pill_rect,
            CornerRadius::same(3),
            Color32::from_rgb(28, 29, 38),
            Stroke::new(1.0_f32, Color32::from_rgb(52, 54, 68)),
            egui::StrokeKind::Inside,
        );
        painter.galley(
            Pos2::new(
                pill_rect.center().x - tag_galley.size().x * 0.5,
                pill_rect.center().y - tag_galley.size().y * 0.5,
            ),
            tag_galley,
            tag_color,
        );
    }

    resp
}

/// Compact pill link button used inside popup headers (e.g. `All` / `None`).
pub fn compact_menu_action(ui: &mut egui::Ui, label: &str, enabled: bool) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(
        label.to_string(),
        FontId::proportional(11.0),
        Color32::PLACEHOLDER,
    );
    let size = Vec2::new(galley.size().x + 10.0, 20.0);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    let hovered = enabled && resp.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let fill = if hovered {
        SURFACE_HOVER
    } else {
        Color32::TRANSPARENT
    };
    let fg = if !enabled {
        ZOMBIE_TEXT
    } else if hovered {
        Color32::WHITE
    } else {
        TEXT_SECONDARY
    };
    ui.painter().rect_filled(rect, CornerRadius::same(4), fill);
    ui.painter().galley(
        Pos2::new(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        fg,
    );
    resp
}

/// Compact accent-tinted pill button (e.g. active Benchmark Boost indicator).
pub fn accent_pill_button(ui: &mut egui::Ui, label: &str, accent: Color32) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(
        label.to_string(),
        FontId::new(10.5, bold_family()),
        Color32::PLACEHOLDER,
    );
    let size = Vec2::new((galley.size().x + 14.0).ceil(), 20.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let fill = if resp.is_pointer_button_down_on() {
        Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 44)
    } else if resp.hovered() {
        Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 30)
    } else {
        Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 18)
    };
    let border = if resp.hovered() {
        accent.gamma_multiply(0.9)
    } else {
        accent.gamma_multiply(0.55)
    };
    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(4),
        fill,
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    painter.galley(
        Pos2::new(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        accent,
    );
    resp
}

/// Quiet interactive status-bar chip (`26px` tall, matching `Log`/`Help`) with a small semantic
/// dot, baseline-aligned primary text + muted age suffix, and graceful truncation at `max_width`.
pub fn status_chip_button(
    ui: &mut egui::Ui,
    dot_color: Color32,
    label: &str,
    suffix: Option<&str>,
    clickable: bool,
    max_width: f32,
) -> egui::Response {
    let font = FontId::proportional(11.0);
    let suffix_galley = suffix.map(|s| {
        ui.painter()
            .layout_no_wrap(s.to_string(), font.clone(), TEXT_MUTED)
    });
    let pad_x = 9.0;
    let dot_d = 6.0;
    let dot_gap = 6.0;
    let suffix_gap = 8.0;
    let suffix_reserve = suffix_galley
        .as_ref()
        .map(|g| suffix_gap + g.size().x)
        .unwrap_or(0.0);
    let chrome_w = pad_x * 2.0 + dot_d + dot_gap + suffix_reserve;
    let avail_label_w = (max_width - chrome_w).max(60.0);

    let mut main_job = egui::text::LayoutJob::single_section(
        label.to_string(),
        egui::TextFormat::simple(font, TEXT_PRIMARY),
    );
    main_job.wrap = egui::text::TextWrapping {
        max_width: avail_label_w,
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    let main_galley = ui.painter().layout_job(main_job);

    let total_w = (chrome_w + main_galley.size().x).min(max_width.max(chrome_w + 60.0));
    let size = Vec2::new(total_w.ceil(), TOOLBAR_CONTROL_H);
    let sense = if clickable { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, clickable, label));
    let hovered = clickable && resp.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let fill = if clickable && resp.is_pointer_button_down_on() {
        SEGMENT_ACTIVE_BG
    } else if hovered {
        SURFACE_HOVER
    } else {
        INPUT_BG
    };
    let border = if hovered {
        ROW_SELECT_BORDER
    } else {
        BORDER_COLOR
    };
    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(4),
        fill,
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    let dot_center = Pos2::new(rect.left() + pad_x + dot_d * 0.5, rect.center().y);
    painter.circle_filled(dot_center, dot_d * 0.5, dot_color);
    let text_x = rect.left() + pad_x + dot_d + dot_gap;
    let main_w = main_galley.size().x;
    let main_h = main_galley.size().y;
    let text_y = rect.center().y - main_h * 0.5;
    painter.galley(Pos2::new(text_x, text_y), main_galley, TEXT_PRIMARY);
    if let Some(sg) = suffix_galley {
        // Same font size & Y coordinate guarantees exact glyph baseline alignment.
        painter.galley(
            Pos2::new(text_x + main_w + suffix_gap, text_y),
            sg,
            TEXT_MUTED,
        );
    }
    resp
}

/// Compute a vertical scrollbar thumb rect that always stays strictly inside `track_rect`,
/// even when `content_height >> viewport_height` (e.g. 15,000+ virtual table rows).
pub fn clamped_vthumb_rect(
    track_rect: Rect,
    content_height: f32,
    viewport_height: f32,
    offset_y: f32,
    min_thumb_len: f32,
) -> Rect {
    let track_h = track_rect.height().max(1.0);
    let min_len = min_thumb_len.min(track_h);
    let ratio = if content_height > 0.0 {
        (viewport_height / content_height).clamp(0.0, 1.0)
    } else {
        1.0
    };
    let thumb_h = (track_h * ratio).clamp(min_len, track_h);
    let max_offset = (content_height - viewport_height).max(1.0);
    let frac = (offset_y / max_offset).clamp(0.0, 1.0);
    let thumb_top = track_rect.top() + frac * (track_h - thumb_h);
    Rect::from_min_size(
        Pos2::new(track_rect.left(), thumb_top),
        Vec2::new(track_rect.width(), thumb_h),
    )
}

/// Paint and drive an interactive, strictly-clamped vertical scrollbar for an egui `ScrollArea`.
/// Avoids egui 0.31's `handle_min_length` center-expansion bug where long tables poke the thumb
/// upward into the table header or past the bottom border.
pub fn paint_clamped_vscrollbar(
    ui: &mut egui::Ui,
    gutter_rect: Rect,
    scroll_id: egui::Id,
    content_height: f32,
    viewport_height: f32,
    current_offset_y: f32,
) {
    let painter = ui.painter();
    painter.rect_filled(
        gutter_rect,
        CornerRadius {
            nw: 0,
            ne: 0,
            sw: 0,
            se: 3,
        },
        Color32::from_rgb(26, 27, 36),
    );
    painter.line_segment(
        [gutter_rect.left_top(), gutter_rect.left_bottom()],
        Stroke::new(1.0_f32, GRID_LINE),
    );

    if content_height <= viewport_height + 1.0 || gutter_rect.height() < 16.0 {
        return;
    }

    let pad_x = ((gutter_rect.width() - 7.0) * 0.5).max(2.0);
    let track_rect = Rect::from_min_max(
        Pos2::new(gutter_rect.left() + pad_x, gutter_rect.top() + 3.0),
        Pos2::new(gutter_rect.right() - pad_x, gutter_rect.bottom() - 3.0),
    );
    if track_rect.height() < 12.0 {
        return;
    }

    let min_thumb_len = 28.0;
    let mut thumb_rect = clamped_vthumb_rect(
        track_rect,
        content_height,
        viewport_height,
        current_offset_y,
        min_thumb_len,
    );

    let bar_id = scroll_id.with("__clamped_vbar");
    let grab_id = scroll_id.with("__clamped_vbar_grab");
    let resp = ui.interact(gutter_rect, bar_id, Sense::click_and_drag());

    let max_offset = (content_height - viewport_height).max(1.0);
    let travel = (track_rect.height() - thumb_rect.height()).max(1.0);

    if (resp.drag_started() || resp.clicked())
        && let Some(pos) = resp.interact_pointer_pos()
    {
        let grab = if thumb_rect.contains(pos) {
            pos.y - thumb_rect.top()
        } else {
            thumb_rect.height() * 0.5
        };
        ui.data_mut(|d| d.insert_temp(grab_id, grab));
    }

    if (resp.dragged() || resp.clicked())
        && let Some(pos) = resp.interact_pointer_pos()
    {
        let grab = ui
            .data(|d| d.get_temp::<f32>(grab_id))
            .unwrap_or(thumb_rect.height() * 0.5);
        let new_top =
            (pos.y - grab).clamp(track_rect.top(), track_rect.bottom() - thumb_rect.height());
        let new_offset = ((new_top - track_rect.top()) / travel) * max_offset;
        if let Some(mut state) = egui::scroll_area::State::load(ui.ctx(), scroll_id) {
            state.offset.y = new_offset;
            state.store(ui.ctx(), scroll_id);
            ui.ctx().request_repaint();
        }
        thumb_rect = clamped_vthumb_rect(
            track_rect,
            content_height,
            viewport_height,
            new_offset,
            min_thumb_len,
        );
    } else if !resp.dragged() {
        ui.data_mut(|d| d.remove_temp::<f32>(grab_id));
    }

    let thumb_hovered = resp.hovered()
        && ui.input(|i| {
            i.pointer
                .latest_pos()
                .is_some_and(|p| thumb_rect.expand(3.0).contains(p))
        });
    if resp.hovered() || resp.dragged() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let thumb_color = if resp.dragged() {
        Color32::from_rgb(122, 126, 158)
    } else if thumb_hovered {
        Color32::from_rgb(94, 98, 126)
    } else {
        Color32::from_rgb(68, 71, 92)
    };

    let painter = ui.painter();
    painter.rect_filled(track_rect, CornerRadius::same(4), INPUT_BG);
    painter.rect_filled(thumb_rect, CornerRadius::same(4), thumb_color);
}

/// Dim translucent backdrop behind centered modals that absorbs clicks outside the dialog.
pub fn modal_backdrop(ctx: &egui::Context, id: &str) {
    let screen = ctx.screen_rect();
    egui::Area::new(egui::Id::new(id))
        .order(egui::Order::Middle)
        .fixed_pos(screen.min)
        .interactable(true)
        .show(ctx, |ui| {
            let (_rect, _resp) = ui.allocate_exact_size(screen.size(), Sense::click());
            ui.painter()
                .rect_filled(screen, CornerRadius::ZERO, Color32::from_black_alpha(170));
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Align, Layout, Margin};

    #[test]
    fn bold_and_regular_stats_labels_share_exact_baseline_across_dpi_scales() {
        for ppp in [1.0_f32, 1.25, 1.5, 2.0] {
            let ctx = egui::Context::default();
            apply_theme(&ctx);
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1200.0, 800.0))),
                ..Default::default()
            };
            ctx.set_pixels_per_point(ppp);

            let mut baselines: Vec<(&str, Rect, f32, f32, f32)> = Vec::new();
            let _ = ctx.run(input, |ctx| {
                // Render header, footer, and small text first (same pass order as KovaaksApp::update)
                // to catch any FontImplCache aliasing between Small/Button and 12pt stats labels.
                egui::TopBottomPanel::top("hdr").show(ctx, |ui| {
                    ui.label(bold_text("KovaaKs Scenario Tracker", 20.0, PRIMARY_RED));
                    let _ = icon_button(
                        ui,
                        ButtonIcon::Play,
                        Some("Autoplay"),
                        ButtonStyle::solid(ORANGE),
                    );
                });
                egui::TopBottomPanel::bottom("ftr").show(ctx, |ui| {
                    ui.label(RichText::new("Sweeping unchecked").size(12.0));
                    ui.label(RichText::new("small caption").small());
                    ui.label(bold_text("11pt bold", 11.0, TEXT_SECONDARY));
                });
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.allocate_ui_with_layout(
                        Vec2::new(ui.available_width(), 28.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.label(RichText::new("Filter:").color(TEXT_SECONDARY).size(12.0));
                            let mut s = String::new();
                            ui.add(
                                egui::TextEdit::singleline(&mut s)
                                    .desired_width(250.0)
                                    .margin(Margin::symmetric(8, 5)),
                            );

                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                for (tag, rt) in [
                                    (
                                        "rows",
                                        RichText::new("15145 rows")
                                            .color(TEXT_SECONDARY)
                                            .size(12.0),
                                    ),
                                    ("pot_val", bold_text("7,337,058", 12.0, TEXT_PRIMARY)),
                                    (
                                        "pot_lbl",
                                        RichText::new("Potential Points:")
                                            .color(TEXT_SECONDARY)
                                            .size(12.0),
                                    ),
                                    ("pts_val", bold_text("80,878,900", 12.0, TEXT_PRIMARY)),
                                    (
                                        "pts_lbl",
                                        RichText::new("Points:")
                                            .color(TEXT_SECONDARY)
                                            .size(12.0),
                                    ),
                                    ("next_val", bold_text("+724,479", 12.0, TEXT_PRIMARY)),
                                    (
                                        "next_lbl",
                                        RichText::new("Next Rank:")
                                            .color(TEXT_SECONDARY)
                                            .size(12.0),
                                    ),
                                ] {
                                    let (pos, galley, resp) =
                                        egui::Label::new(rt).layout_in_ui(ui);
                                    let g0 = &galley.rows[0].glyphs[0];
                                    let baseline_y = pos.y + g0.pos.y;
                                    baselines.push((
                                        tag,
                                        resp.rect,
                                        baseline_y,
                                        g0.font_ascent,
                                        g0.line_height,
                                    ));
                                }
                            });
                        },
                    );
                });
            });

            assert_eq!(baselines.len(), 7);
            let (ref_tag, ref_rect, ref_baseline, ref_asc, ref_lh) = baselines[0];
            for &(tag, rect, baseline, asc, lh) in &baselines[1..] {
                assert!(
                    (rect.top() - ref_rect.top()).abs() < 1e-3,
                    "ppp={ppp}: {tag} rect.top ({}) != {ref_tag} rect.top ({})",
                    rect.top(),
                    ref_rect.top()
                );
                assert!(
                    (rect.bottom() - ref_rect.bottom()).abs() < 1e-3,
                    "ppp={ppp}: {tag} rect.bottom ({}) != {ref_tag} rect.bottom ({})",
                    rect.bottom(),
                    ref_rect.bottom()
                );
                assert!(
                    (baseline - ref_baseline).abs() < 1e-3,
                    "ppp={ppp}: {tag} baseline_y ({baseline}) != {ref_tag} baseline_y ({ref_baseline}) [asc {asc} vs {ref_asc}, lh {lh} vs {ref_lh}]"
                );
            }
        }
    }

    #[test]
    fn column_menu_items_have_uniform_full_width_and_interactive_sense() {
        let ctx = egui::Context::default();
        apply_theme(&ctx);
        let mut rects = Vec::new();
        let mut senses = Vec::new();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_width(228.0);
                for (name, state) in [
                    ("Scenario", ColumnMenuItemState::Pinned),
                    ("Entry Count", ColumnMenuItemState::Toggleable { visible: true }),
                    ("My Rank", ColumnMenuItemState::Toggleable { visible: false }),
                    (
                        "Friend Rank",
                        ColumnMenuItemState::AutoHidden {
                            configured_visible: true,
                        },
                    ),
                ] {
                    let resp = column_menu_item(ui, name, state);
                    rects.push(resp.rect);
                    senses.push(resp.sense);
                }
            });
        });

        assert_eq!(rects.len(), 4);
        for r in &rects {
            assert!((r.width() - rects[0].width()).abs() < 1e-3);
            assert!((r.left() - rects[0].left()).abs() < 1e-3);
            assert!((r.height() - 22.0).abs() < 1e-3);
        }
        assert!(!senses[0].senses_click(), "Pinned item must not be clickable");
        assert!(senses[1].senses_click(), "Visible toggle item must be clickable");
        assert!(senses[2].senses_click(), "Hidden toggle item must be clickable");
        assert!(
            !senses[3].senses_click(),
            "Auto-hidden item must not be clickable"
        );
    }

    #[test]
    fn wcag_readable_on_dark_lifts_low_contrast_tier_colors_to_aa() {
        let low_contrast_samples = [
            Color32::from_rgb(121, 0, 255),  // Voltaic Nova (#7900ff)
            Color32::from_rgb(48, 86, 152),  // Dark blue ("Baikal")
            Color32::from_rgb(110, 92, 82),  // Muted brown ("Adept")
            Color32::from_rgb(90, 92, 108),  // Dark slate ("Anarchy")
        ];
        for raw in low_contrast_samples {
            let lifted = wcag_readable_on_dark(raw, SURFACE_COLOR);
            let ratio = wcag_contrast_ratio(lifted, SURFACE_COLOR);
            assert!(
                ratio >= 4.5,
                "lifted {raw:?} -> {lifted:?} should meet WCAG AA >= 4.5:1 on SURFACE_COLOR, got {ratio:.2}"
            );
        }
        // Already high-contrast colors stay untouched.
        assert_eq!(wcag_readable_on_dark(YELLOW, SURFACE_COLOR), YELLOW);
    }

    #[test]
    fn styled_checkbox_stays_left_of_label_inside_rtl_layout() {
        let ctx = egui::Context::default();
        apply_theme(&ctx);
        let mut checked = false;
        let mut box_center_x = 0.0_f32;
        let mut outer_right = 0.0_f32;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let resp = styled_checkbox(ui, &mut checked, "Show modifiers");
                    box_center_x = resp.rect.left() + 8.0;
                    outer_right = resp.rect.right();
                });
            });
        });
        assert!(
            outer_right - box_center_x > 40.0,
            "checkbox box should anchor on the left side of its label even in RTL containers"
        );
    }

    #[test]
    fn toolbar_controls_share_exact_uniform_height_and_centered_row_alignment() {
        for ppp in [1.0_f32, 1.25, 1.5, 2.0] {
            let ctx = egui::Context::default();
            apply_theme(&ctx);
            ctx.set_pixels_per_point(ppp);
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1200.0, 800.0))),
                ..Default::default()
            };

            let mut heights: Vec<(&str, f32)> = Vec::new();
            let mut label_cy = 0.0_f32;
            let mut btn_cy = 0.0_f32;
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut seg_val = 0usize;
                    let mut chip_on = false;
                    let seg_r = ui
                        .scope(|ui| {
                            segmented_control(
                                ui,
                                &[(0, "One", NEUTRAL_ACCENT), (1, "Two", NEUTRAL_ACCENT)],
                                &mut seg_val,
                                true,
                            );
                        })
                        .response
                        .rect;
                    heights.push(("segmented_control", seg_r.height()));

                    let chip_r = ui
                        .scope(|ui| {
                            filter_chip(ui, "Chip", &mut chip_on, NEUTRAL_ACCENT);
                        })
                        .response
                        .rect;
                    heights.push(("filter_chip", chip_r.height()));

                    let tog_r = toolbar_toggle_button(
                        ui,
                        ButtonIcon::Help,
                        "Help",
                        false,
                        SEGMENT_ACTIVE_BORDER,
                    )
                    .rect;
                    heights.push(("toolbar_toggle_button", tog_r.height()));

                    let dd_r = dropdown_menu_button(ui, "test_dd", "Packs", "", 140.0, |_| {}).rect;
                    heights.push(("dropdown_menu_button", dd_r.height()));

                    let sel_r = select_dropdown(
                        ui,
                        "test_sel",
                        "Voltaic S5",
                        true,
                        false,
                        180.0,
                        "",
                        180.0,
                        |_| {},
                    )
                    .rect;
                    heights.push(("select_dropdown", sel_r.height()));

                    heights.push((
                        "compact_secondary_button",
                        compact_secondary_button(ui, "Skip", true).rect.height(),
                    ));
                    heights.push((
                        "compact_secondary_icon_button",
                        compact_secondary_icon_button(ui, ButtonIcon::Refresh, "Sync", true)
                            .rect
                            .height(),
                    ));
                    heights.push((
                        "compact_action_button",
                        compact_action_button(ui, "Reset", ORANGE, true).rect.height(),
                    ));
                    heights.push((
                        "compact_play_button",
                        compact_play_button(ui, "Play", true).rect.height(),
                    ));
                    heights.push((
                        "status_chip_button",
                        status_chip_button(
                            ui,
                            AUTOPLAY_GREEN,
                            "Scenario: #100 (+500 pts)",
                            Some("2m ago"),
                            true,
                            400.0,
                        )
                        .rect
                        .height(),
                    ));

                    centered_row(ui, 420.0, TOOLBAR_CONTROL_H, |ui| {
                        let lbl = ui.label(RichText::new("Selected: Scenario").size(11.5));
                        label_cy = lbl.rect.center().y;
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let btn = compact_secondary_button(ui, "Inspect", true);
                            btn_cy = btn.rect.center().y;
                        });
                    });
                });
            });

            for (name, h) in heights {
                assert!(
                    (h - TOOLBAR_CONTROL_H).abs() < 0.5,
                    "ppp={ppp}: {name} height {h:.2} != TOOLBAR_CONTROL_H ({TOOLBAR_CONTROL_H})"
                );
            }
            assert!(
                (label_cy - btn_cy).abs() < 1.0,
                "ppp={ppp}: centered_row misaligned label ({label_cy:.2}) vs button ({btn_cy:.2})"
            );
        }
    }
}
