//! Headless `egui_kittest` + `wgpu` visual rendering & interaction tests.
//!
//! Run with:
//!   cargo test --features ui-snap --test ui_snap_tests

use std::collections::HashSet;

use egui::{CursorIcon, Key, Pos2, Vec2};
use egui::accesskit::Role;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use kovaaks_tracker::ui::benchmarks::BenchmarkSubTab;
use kovaaks_tracker::ui::headless::{HeadlessModal, HeadlessViewOptions};
use kovaaks_tracker::ui::twin::{FriendArchetype, TwinSourceTab};
use kovaaks_tracker::ui::ui_probe::{
    audit_clickable_surfaces, click_pos, collect_nodes, find_node, hover_pos, press_key,
    probe_rect_cursors, right_click_pos, type_text_at,
};
use kovaaks_tracker::ui::{ActiveTab, AutoplayScope, KovaaksApp};
use tempfile::TempDir;

fn build_cpu_harness(scratch: &TempDir, size: Vec2) -> Harness<'static, KovaaksApp> {
    let app = KovaaksApp::new_headless_demo(scratch.path());
    let mut theme_applied = false;
    Harness::builder()
        .with_size(size)
        .with_max_steps(8)
        .build_state(
            move |ctx, app: &mut KovaaksApp| {
                if !theme_applied {
                    KovaaksApp::apply_headless_theme(ctx, false);
                    theme_applied = true;
                    ctx.request_repaint();
                    return;
                }
                app.render_ui(ctx);
            },
            app,
        )
}

fn build_wgpu_harness(
    scratch: &TempDir,
    size: Vec2,
    ppp: f32,
    debug_boxes: bool,
) -> Harness<'static, KovaaksApp> {
    let app = KovaaksApp::new_headless_demo(scratch.path());
    let mut theme_applied = false;
    Harness::builder()
        .with_size(size)
        .with_pixels_per_point(ppp)
        .with_max_steps(8)
        .wgpu()
        .build_state(
            move |ctx, app: &mut KovaaksApp| {
                if !theme_applied {
                    KovaaksApp::apply_headless_theme(ctx, debug_boxes);
                    theme_applied = true;
                    // `ctx.set_fonts` takes effect at the start of the next frame.
                    ctx.request_repaint();
                    return;
                }
                app.render_ui(ctx);
            },
            app,
        )
}

fn assert_non_trivial_image(
    harness: &mut Harness<'_, KovaaksApp>,
    expected_w: u32,
    expected_h: u32,
    out_png: Option<&std::path::Path>,
) {
    let img = harness.render().expect("wgpu headless render should succeed");
    assert_eq!(img.dimensions(), (expected_w, expected_h));

    // Sample a grid across the frame to verify multiple distinct opaque UI colors were painted.
    let mut distinct_rgb: HashSet<[u8; 3]> = HashSet::new();
    let mut opaque_samples = 0usize;
    let step_x = (expected_w / 40).max(1);
    let step_y = (expected_h / 30).max(1);
    for y in (0..expected_h).step_by(step_y as usize) {
        for x in (0..expected_w).step_by(step_x as usize) {
            let p = img.get_pixel(x, y).0;
            if p[3] > 200 {
                opaque_samples += 1;
                distinct_rgb.insert([p[0], p[1], p[2]]);
            }
        }
    }
    assert!(
        opaque_samples > 100,
        "expected mostly opaque rendered UI pixels, got {opaque_samples}"
    );
    assert!(
        distinct_rgb.len() >= 6,
        "expected rich multi-color UI frame, saw only {} distinct sampled colors",
        distinct_rgb.len()
    );

    if let Some(path) = out_png {
        img.save(path).expect("saving rendered PNG should succeed");
        let meta = std::fs::metadata(path).expect("PNG file should exist");
        assert!(meta.len() > 2_000, "PNG looks unexpectedly small ({} bytes)", meta.len());
    }
}

#[test]
fn wgpu_renders_all_primary_views_to_png_headlessly() {
    let scratch = TempDir::new().unwrap();
    let mut harness = build_wgpu_harness(&scratch, Vec2::new(1200.0, 800.0), 1.0, false);

    let views = [
        ("tracker", HeadlessViewOptions::default()),
        (
            "inspector",
            HeadlessViewOptions {
                inspector_open: true,
                ..Default::default()
            },
        ),
        (
            "analytics",
            HeadlessViewOptions {
                tab: ActiveTab::Analytics,
                ..Default::default()
            },
        ),
        (
            "twin_friends",
            HeadlessViewOptions {
                tab: ActiveTab::AimerTwin,
                twin_source: TwinSourceTab::Friends,
                ..Default::default()
            },
        ),
        (
            "twin_global",
            HeadlessViewOptions {
                tab: ActiveTab::AimerTwin,
                twin_source: TwinSourceTab::Global,
                ..Default::default()
            },
        ),
        (
            "benchmarks_sheet",
            HeadlessViewOptions {
                tab: ActiveTab::Benchmarks,
                benchmark_sub_tab: BenchmarkSubTab::Sheet,
                ..Default::default()
            },
        ),
        (
            "benchmarks_potential",
            HeadlessViewOptions {
                tab: ActiveTab::Benchmarks,
                benchmark_sub_tab: BenchmarkSubTab::Potential,
                ..Default::default()
            },
        ),
        (
            "benchmarks_easy_wins",
            HeadlessViewOptions {
                tab: ActiveTab::Benchmarks,
                benchmark_sub_tab: BenchmarkSubTab::EasyWins,
                ..Default::default()
            },
        ),
        (
            "benchmarks_history",
            HeadlessViewOptions {
                tab: ActiveTab::Benchmarks,
                benchmark_sub_tab: BenchmarkSubTab::History,
                ..Default::default()
            },
        ),
        (
            "benchmarks_radar",
            HeadlessViewOptions {
                tab: ActiveTab::Benchmarks,
                benchmark_sub_tab: BenchmarkSubTab::Radar,
                ..Default::default()
            },
        ),
        (
            "settings",
            HeadlessViewOptions {
                modal: Some(HeadlessModal::Settings),
                ..Default::default()
            },
        ),
    ];

    for (name, opts) in &views {
        harness.state_mut().apply_headless_view(opts);
        harness.run_steps(3);
        let out_path = scratch.path().join(format!("{name}.png"));
        assert_non_trivial_image(&mut harness, 1200, 800, Some(&out_path));
    }

    harness.state_mut().shutdown_background();
}

#[test]
fn wgpu_supports_hidpi_scaling_and_interactive_tab_clicks() {
    let scratch = TempDir::new().unwrap();
    let mut harness = build_wgpu_harness(&scratch, Vec2::new(800.0, 600.0), 1.5, true);
    harness.run_steps(2);

    assert_eq!(harness.state().active_tab(), ActiveTab::Tracker);
    assert_non_trivial_image(&mut harness, 1200, 900, None);

    // Click the "Analytics" tab button through kittest / AccessKit.
    harness
        .query_all_by_label("Analytics")
        .next()
        .expect("Analytics tab button should be queryable")
        .simulate_click();
    harness.run_steps(3);
    assert_eq!(harness.state().active_tab(), ActiveTab::Analytics);
    assert_non_trivial_image(&mut harness, 1200, 900, None);

    // Click the "Aimer Twin" tab button.
    harness
        .query_all_by_label("Aimer Twin")
        .next()
        .expect("Aimer Twin tab button should be queryable")
        .simulate_click();
    harness.run_steps(3);
    assert_eq!(harness.state().active_tab(), ActiveTab::AimerTwin);
    assert_non_trivial_image(&mut harness, 1200, 900, None);

    // Inspector toggle is scoped exclusively to the Tracker tab (never clutters Analytics or Aimer Twin).
    assert!(
        harness.query_all_by_label("Inspector").next().is_none(),
        "Inspector toggle must not appear on the Aimer Twin tab"
    );

    // Switch back to Tracker and toggle the Inspector there.
    harness
        .query_all_by_label("Tracker")
        .next()
        .expect("Tracker tab button should be queryable")
        .simulate_click();
    harness.run_steps(3);
    assert_eq!(harness.state().active_tab(), ActiveTab::Tracker);

    harness
        .query_all_by_label("Inspector")
        .next()
        .expect("Inspector toggle should be queryable on Tracker tab")
        .simulate_click();
    harness.run_steps(3);
    assert!(harness.state().is_inspector_open());

    // Switching to Analytics keeps the Inspector hidden from the viewport while preserving user preference.
    harness
        .query_all_by_label("Analytics")
        .next()
        .expect("Analytics tab button should be queryable")
        .simulate_click();
    harness.run_steps(3);
    assert!(
        harness.query_all_by_label("Inspector").next().is_none(),
        "Inspector toggle must not appear on the Analytics tab"
    );
    assert!(
        find_node(&harness, "Scenario Inspector").is_none(),
        "Scenario Inspector side panel must stay hidden on Analytics"
    );

    harness.state_mut().shutdown_background();
}

#[test]
fn header_and_twin_views_have_no_overlap_or_right_edge_clipping() {
    use egui_kittest::kittest::by;

    let scratch = TempDir::new().unwrap();

    // 1. Minimum window width (800x600) with Autoplay active ("Autoplay: Smart"):
    //    ensure header nav tabs never overlap right-side action buttons.
    let mut narrow = build_wgpu_harness(&scratch, Vec2::new(800.0, 600.0), 1.0, false);
    narrow.state_mut().apply_headless_view(&HeadlessViewOptions {
        tab: ActiveTab::AimerTwin,
        autoplay_active: true,
        ..Default::default()
    });
    narrow.run_steps(3);

    let bench_tab_bounds = narrow
        .query_all_by_label("Benchmarks")
        .next()
        .expect("Benchmarks tab should exist")
        .raw_bounds()
        .expect("Benchmarks tab should have bounds");

    // Collect every header-row node strictly to the right of the tabs (y < 45).
    let mut min_right_action_x0 = f64::INFINITY;
    for child in narrow.node().query_all(by().recursive(false)) {
        if let Some(r) = child.raw_bounds()
            && r.y0 < 45.0
            && r.x0 > bench_tab_bounds.x0 + 40.0
            && r.x1 <= 800.0
            && child.label().as_deref() != Some("Benchmarks")
        {
            min_right_action_x0 = min_right_action_x0.min(r.x0);
        }
    }
    assert!(
        min_right_action_x0.is_finite(),
        "expected right-aligned header buttons"
    );
    assert!(
        bench_tab_bounds.x1 < min_right_action_x0,
        "Header overlap at 800px: Benchmarks ends at {:.1} but right actions start at {:.1}",
        bench_tab_bounds.x1,
        min_right_action_x0
    );
    narrow.state_mut().shutdown_background();

    // 2. Twin & Benchmarks views at 1200x800: verify no text/widget clips past viewport right edge.
    let mut wide = build_wgpu_harness(&scratch, Vec2::new(1200.0, 800.0), 1.0, false);
    for (label, opts) in [
        (
            "twin-friends",
            HeadlessViewOptions {
                tab: ActiveTab::AimerTwin,
                twin_source: TwinSourceTab::Friends,
                ..Default::default()
            },
        ),
        (
            "twin-global",
            HeadlessViewOptions {
                tab: ActiveTab::AimerTwin,
                twin_source: TwinSourceTab::Global,
                ..Default::default()
            },
        ),
        (
            "benchmarks-sheet",
            HeadlessViewOptions {
                tab: ActiveTab::Benchmarks,
                benchmark_sub_tab: BenchmarkSubTab::Sheet,
                ..Default::default()
            },
        ),
        (
            "benchmarks-potential",
            HeadlessViewOptions {
                tab: ActiveTab::Benchmarks,
                benchmark_sub_tab: BenchmarkSubTab::Potential,
                ..Default::default()
            },
        ),
        (
            "benchmarks-easy-wins",
            HeadlessViewOptions {
                tab: ActiveTab::Benchmarks,
                benchmark_sub_tab: BenchmarkSubTab::EasyWins,
                ..Default::default()
            },
        ),
        (
            "benchmarks-sheet",
            HeadlessViewOptions {
                tab: ActiveTab::Benchmarks,
                benchmark_sub_tab: BenchmarkSubTab::Sheet,
                ..Default::default()
            },
        ),
        (
            "benchmarks-potential",
            HeadlessViewOptions {
                tab: ActiveTab::Benchmarks,
                benchmark_sub_tab: BenchmarkSubTab::Potential,
                ..Default::default()
            },
        ),
        (
            "benchmarks-easy-wins",
            HeadlessViewOptions {
                tab: ActiveTab::Benchmarks,
                benchmark_sub_tab: BenchmarkSubTab::EasyWins,
                ..Default::default()
            },
        ),
        (
            "benchmarks-history",
            HeadlessViewOptions {
                tab: ActiveTab::Benchmarks,
                benchmark_sub_tab: BenchmarkSubTab::History,
                ..Default::default()
            },
        ),
        (
            "benchmarks-radar",
            HeadlessViewOptions {
                tab: ActiveTab::Benchmarks,
                benchmark_sub_tab: BenchmarkSubTab::Radar,
                ..Default::default()
            },
        ),
    ] {
        wide.state_mut().apply_headless_view(&opts);
        wide.run_steps(3);

        for node in wide.node().query_all(by()) {
            if let Some(r) = node.raw_bounds() {
                assert!(
                    r.x1 <= 1200.5,
                    "{label}: node {:?} {:?} overflowed right viewport edge (x1={:.1})",
                    node.role(),
                    node.label().or_else(|| node.value()),
                    r.x1
                );
            }
        }
        if label == "benchmarks-sheet" {
            let elite = find_node(&wide, "Elite (Unofficial)")
                .expect("Benchmarks Elite difficulty chip should exist");
            let sync = find_node(&wide, "Sync").expect("Benchmarks Sync button should exist");
            let packs = find_node(&wide, "Packs").expect("Benchmarks Packs menu should exist");
            assert!(
                elite.rect.right() <= sync.rect.left() + 1.0,
                "Benchmarks Row 1 difficulty control overlapped Sync button ({:.1} > {:.1})",
                elite.rect.right(),
                sync.rect.left()
            );
            assert!(
                sync.rect.right() <= packs.rect.left() + 1.0,
                "Benchmarks Row 1 Sync button overlapped Packs button ({:.1} > {:.1})",
                sync.rect.right(),
                packs.rect.left()
            );
            let radar = find_node(&wide, "Radar & Balance")
                .expect("Benchmarks Radar sub-tab should exist");
            let playlist = find_node(&wide, "Playlist")
                .expect("Benchmarks Playlist action button should exist");
            assert!(
                radar.rect.right() <= playlist.rect.left() + 1.0,
                "Benchmarks sub-tab bar overlapped Playlist button ({:.1} > {:.1})",
                radar.rect.right(),
                playlist.rect.left()
            );
        }
        if label == "benchmarks-easy-wins" {
            assert!(
                find_node(&wide, "Elite (Unofficial)").is_none(),
                "Cross-pack Easy Wins view must hide single-pack difficulty selector"
            );
            assert!(
                find_node(&wide, "Playlist").is_none(),
                "Cross-pack Easy Wins view must hide single-pack Playlist button"
            );
        }
    }
    wide.state_mut().shutdown_background();

    // 3. Benchmarks Hero at 1024x720 wraps cleanly to 2 rows so Play never clips friend label.
    let mut medium = build_cpu_harness(&scratch, Vec2::new(1024.0, 720.0));
    medium.state_mut().apply_headless_view(&HeadlessViewOptions {
        tab: ActiveTab::Benchmarks,
        benchmark_sub_tab: BenchmarkSubTab::Sheet,
        ..Default::default()
    });
    medium.run_steps(3);
    let play_btn = collect_nodes(&medium)
        .into_iter()
        .find(|n| n.role == Role::Button && n.label.as_deref() == Some("Play") && n.rect.width() > 40.0)
        .expect("Benchmarks Hero Play button should exist at 1024px");
    let vs_friend = find_node(&medium, "vs RiddBTW")
        .expect("Benchmarks Hero friend comparison label should exist at 1024px");
    assert!(
        !play_btn.rect.intersects(vs_friend.rect),
        "Benchmarks Hero Play button ({:?}) overlapped friend label ({:?}) at 1024px",
        play_btn.rect,
        vs_friend.rect
    );
    medium.state_mut().shutdown_background();
}

#[test]
fn all_views_pass_automated_clickable_surface_audit() {
    let scratch = TempDir::new().unwrap();
    let mut harness = build_cpu_harness(&scratch, Vec2::new(1200.0, 800.0));

    let presets = [
        ("tracker", HeadlessViewOptions::default()),
        (
            "inspector",
            HeadlessViewOptions {
                inspector_open: true,
                ..Default::default()
            },
        ),
        (
            "analytics",
            HeadlessViewOptions {
                tab: ActiveTab::Analytics,
                ..Default::default()
            },
        ),
        (
            "twin-friends-exact",
            HeadlessViewOptions {
                tab: ActiveTab::AimerTwin,
                twin_source: TwinSourceTab::Friends,
                twin_archetype: FriendArchetype::Exact,
                ..Default::default()
            },
        ),
        (
            "twin-friends-dna",
            HeadlessViewOptions {
                tab: ActiveTab::AimerTwin,
                twin_source: TwinSourceTab::Friends,
                twin_archetype: FriendArchetype::AimDna,
                ..Default::default()
            },
        ),
        (
            "twin-friends-nemesis",
            HeadlessViewOptions {
                tab: ActiveTab::AimerTwin,
                twin_source: TwinSourceTab::Friends,
                twin_archetype: FriendArchetype::Nemesis,
                ..Default::default()
            },
        ),
        (
            "twin-global",
            HeadlessViewOptions {
                tab: ActiveTab::AimerTwin,
                twin_source: TwinSourceTab::Global,
                ..Default::default()
            },
        ),
        (
            "benchmarks-sheet",
            HeadlessViewOptions {
                tab: ActiveTab::Benchmarks,
                benchmark_sub_tab: BenchmarkSubTab::Sheet,
                ..Default::default()
            },
        ),
        (
            "benchmarks-potential",
            HeadlessViewOptions {
                tab: ActiveTab::Benchmarks,
                benchmark_sub_tab: BenchmarkSubTab::Potential,
                ..Default::default()
            },
        ),
        (
            "benchmarks-easy-wins",
            HeadlessViewOptions {
                tab: ActiveTab::Benchmarks,
                benchmark_sub_tab: BenchmarkSubTab::EasyWins,
                ..Default::default()
            },
        ),
        (
            "settings",
            HeadlessViewOptions {
                modal: Some(HeadlessModal::Settings),
                ..Default::default()
            },
        ),
        (
            "login",
            HeadlessViewOptions {
                modal: Some(HeadlessModal::Login),
                ..Default::default()
            },
        ),
        (
            "columns",
            HeadlessViewOptions {
                modal: Some(HeadlessModal::ColumnMenu(None)),
                ..Default::default()
            },
        ),
        (
            "logs",
            HeadlessViewOptions {
                log_open: true,
                ..Default::default()
            },
        ),
    ];

    for (name, opts) in &presets {
        harness.state_mut().apply_headless_view(opts);
        harness.run_steps(3);
        let issues = audit_clickable_surfaces(&mut harness);
        assert!(
            issues.is_empty(),
            "view {name:?} failed clickable-surface audit:\n{}",
            issues
                .iter()
                .map(|i| format!("  - {i}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    harness.state_mut().shutdown_background();
}

#[test]
fn twin_player_and_h2h_rows_accept_clicks_everywhere_with_pointing_hand() {
    let scratch = TempDir::new().unwrap();
    let mut harness = build_cpu_harness(&scratch, Vec2::new(1200.0, 800.0));
    harness.state_mut().apply_headless_view(&HeadlessViewOptions {
        tab: ActiveTab::AimerTwin,
        twin_source: TwinSourceTab::Friends,
        ..Default::default()
    });
    harness.run_steps(3);

    // 1. Friends list: hover multiple points across RiddBTW's row (including right over
    //    the text label) and assert PointingHand everywhere—never CursorIcon::Text.
    let ridd_row = find_node(&harness, "RiddBTW").expect("RiddBTW row should exist");
    let ridd_label = collect_nodes(&harness)
        .into_iter()
        .find(|n| n.role == Role::Label && n.value.as_deref() == Some("RiddBTW"))
        .expect("RiddBTW text label should exist");
    for sample in probe_rect_cursors(&mut harness, ridd_row.rect)
        .into_iter()
        .filter(|s| s.name != "below+2px")
    {
        assert_eq!(
            sample.cursor,
            CursorIcon::PointingHand,
            "RiddBTW row sample {:?} at {:?} should show PointingHand",
            sample.name,
            sample.pos
        );
    }
    assert_eq!(
        hover_pos(&mut harness, ridd_label.rect.center(), 2),
        CursorIcon::PointingHand,
        "hovering directly on RiddBTW's text must show PointingHand, not Text"
    );

    // Click directly on the player name text center (previously swallowed by selectable Label).
    click_pos(&mut harness, ridd_label.rect.center());
    assert_eq!(
        harness.state().selected_twin_friend(),
        Some("RiddBTW"),
        "clicking directly on RiddBTW's text must select RiddBTW"
    );

    // Click on the right-hand stats column of Bardoz's row to verify full-row clickability.
    let bardoz_row = find_node(&harness, "Bardoz").expect("Bardoz row should exist");
    let right_col_pos = Pos2::new(bardoz_row.rect.right() - 20.0, bardoz_row.rect.center().y);
    assert_eq!(
        hover_pos(&mut harness, right_col_pos, 2),
        CursorIcon::PointingHand
    );
    click_pos(&mut harness, right_col_pos);
    assert_eq!(harness.state().selected_twin_friend(), Some("Bardoz"));

    // Toggle "Show modifiers" checkbox by clicking its text label; cursor must be PointingHand.
    let show_mod = collect_nodes(&harness)
        .into_iter()
        .find(|n| n.role == Role::Label && n.value.as_deref() == Some("Show modifiers"))
        .expect("Show modifiers label should exist");
    assert_eq!(
        hover_pos(&mut harness, show_mod.rect.center(), 2),
        CursorIcon::PointingHand
    );
    assert!(!harness.state().twin_show_modifiers());
    click_pos(&mut harness, show_mod.rect.center());
    assert!(harness.state().twin_show_modifiers());

    // 2. Global Twins tab: click chip, probe & click kairu_fps right on its text label.
    let global_chip =
        find_node(&harness, "Global Search").expect("Global Search chip should exist");
    click_pos(&mut harness, global_chip.rect.center());
    assert_eq!(harness.state().twin_source(), TwinSourceTab::Global);

    let kairu_row = find_node(&harness, "kairu_fps").expect("kairu_fps row should exist");
    let kairu_label = collect_nodes(&harness)
        .into_iter()
        .find(|n| n.role == Role::Label && n.value.as_deref() == Some("kairu_fps"))
        .expect("kairu_fps label should exist");
    assert_eq!(
        hover_pos(&mut harness, kairu_label.rect.center(), 2),
        CursorIcon::PointingHand
    );
    assert_eq!(
        hover_pos(
            &mut harness,
            Pos2::new(kairu_row.rect.right() - 20.0, kairu_row.rect.center().y),
            2
        ),
        CursorIcon::PointingHand
    );
    click_pos(&mut harness, kairu_label.rect.center());
    assert_eq!(
        harness.state().selected_twin_global(),
        Some("kairu_fps"),
        "clicking kairu_fps text must select kairu_fps in Global Twins"
    );

    // 3. Head-to-Head scenario row: hover shows PointingHand (never Text) and clicking jumps
    //    back to the Tracker tab with that scenario selected.
    let h2h_row = find_node(&harness, "ww3t Voltaic").expect("ww3t Voltaic H2H row should exist");
    assert_eq!(
        hover_pos(&mut harness, h2h_row.rect.center(), 2),
        CursorIcon::PointingHand
    );
    click_pos(&mut harness, h2h_row.rect.center());
    assert_eq!(harness.state().active_tab(), ActiveTab::Tracker);
    assert_eq!(
        harness.state().selected_scenario_name(),
        Some("ww3t Voltaic")
    );

    harness.state_mut().shutdown_background();
}

#[test]
fn interactive_tracker_workflows_search_sort_right_click_and_modals() {
    let scratch = TempDir::new().unwrap();
    let mut harness = build_cpu_harness(&scratch, Vec2::new(1200.0, 800.0));
    harness.run_steps(3);

    // 1. Table cell cursor is Default (never CursorIcon::Text) and clicking selects the row.
    let ww3t_cell = find_node(&harness, "ww3t Voltaic").expect("ww3t Voltaic row should exist");
    assert_eq!(
        hover_pos(&mut harness, ww3t_cell.rect.center(), 2),
        CursorIcon::Default
    );
    click_pos(&mut harness, ww3t_cell.rect.center());
    assert_eq!(
        harness.state().selected_scenario_name(),
        Some("ww3t Voltaic")
    );

    // 2. Hovering "Next Rank:" shows Help cursor (not Text).
    let next_rank = find_node(&harness, "Next Rank:").expect("Next Rank label should exist");
    assert_eq!(
        hover_pos(&mut harness, next_rank.rect.center(), 2),
        CursorIcon::Help
    );

    // 3. Clicking a sortable column header updates sort state; right-clicking opens column picker
    //    and Escape dismisses it.
    let initial_sort = harness.state().sort_state();
    let entries_hdr = find_node(&harness, "Entries").expect("Entries header should exist");
    assert_eq!(
        hover_pos(&mut harness, entries_hdr.rect.center(), 2),
        CursorIcon::PointingHand
    );
    click_pos(&mut harness, entries_hdr.rect.center());
    assert_ne!(harness.state().sort_state(), initial_sort);

    let climb_hdr = find_node(&harness, "Climb Score").expect("Climb Score header should exist");
    right_click_pos(&mut harness, climb_hdr.rect.center());
    assert!(harness.state().is_column_menu_open());
    press_key(&mut harness, Key::Escape);
    assert!(!harness.state().is_column_menu_open());

    // 4. Typing in the Filter search input narrows the table rows live.
    let search_input = collect_nodes(&harness)
        .into_iter()
        .find(|n| n.role == Role::TextInput)
        .expect("Filter search TextInput should exist");
    let before_count = harness.state().filtered_row_count();
    type_text_at(&mut harness, search_input.rect.center(), "Voltaic");
    assert_eq!(harness.state().search_query(), "Voltaic");
    assert!(
        harness.state().filtered_row_count() > 0
            && harness.state().filtered_row_count() < before_count
    );

    // 5. Clicking the Settings gear button opens Settings modal; Escape closes it.
    let settings_btn = find_node(&harness, "Settings").expect("Settings button should exist");
    assert_eq!(
        hover_pos(&mut harness, settings_btn.rect.center(), 2),
        CursorIcon::PointingHand
    );
    click_pos(&mut harness, settings_btn.rect.center());
    assert!(harness.state().is_settings_modal_open());
    press_key(&mut harness, Key::Escape);
    assert!(!harness.state().is_settings_modal_open());

    // 6. Discoverable "Columns" button toggles the column picker popover cleanly.
    let cols_btn = find_node(&harness, "Columns (").expect("Columns button should exist");
    assert_eq!(
        hover_pos(&mut harness, cols_btn.rect.center(), 2),
        CursorIcon::PointingHand
    );
    click_pos(&mut harness, cols_btn.rect.center());
    assert!(harness.state().is_column_menu_open());
    press_key(&mut harness, Key::Escape);
    assert!(!harness.state().is_column_menu_open());

    // 7. Clear search via inline "Clear" button restores full row count.
    let clear_btn = find_node(&harness, "Clear").expect("Search Clear button should exist");
    click_pos(&mut harness, clear_btn.rect.center());
    assert_eq!(harness.state().search_query(), "");
    assert_eq!(harness.state().filtered_row_count(), before_count);

    // 8. Keyboard shortcuts: I toggles Inspector on Tracker, 2/3/1 switch tabs, ArrowDown moves row.
    assert!(!harness.state().is_inspector_open());
    press_key(&mut harness, Key::I);
    assert!(harness.state().is_inspector_open());
    assert!(find_node(&harness, "Scenario Inspector").is_some());

    // Tab 2 (Analytics) hides the Inspector panel and shows the inline "Inspect in Tracker" action.
    press_key(&mut harness, Key::Num2);
    assert_eq!(harness.state().active_tab(), ActiveTab::Analytics);
    assert!(find_node(&harness, "Scenario Inspector").is_none());

    let inspect_btn = find_node(&harness, "Inspect in Tracker")
        .expect("Analytics inline Selected Scenario bar should show Inspect in Tracker");
    click_pos(&mut harness, inspect_btn.rect.center());
    assert_eq!(harness.state().active_tab(), ActiveTab::Tracker);
    assert!(harness.state().is_inspector_open());
    assert!(find_node(&harness, "Scenario Inspector").is_some());

    // ArrowDown navigates selection to the next filtered row.
    let sel_before = harness.state().selected_scenario_name().map(str::to_owned);
    press_key(&mut harness, Key::ArrowDown);
    assert_ne!(
        harness.state().selected_scenario_name().map(str::to_owned),
        sel_before
    );

    // Tab 4 switches to Benchmarks and hides Inspector.
    press_key(&mut harness, Key::Num4);
    assert_eq!(harness.state().active_tab(), ActiveTab::Benchmarks);
    assert!(find_node(&harness, "Scenario Inspector").is_none());
    assert!(
        find_node(&harness, "Bench Autoplay").is_none(),
        "Duplicate Bench Autoplay button should be unified into header Autoplay"
    );
    press_key(&mut harness, Key::Num1);
    assert_eq!(harness.state().active_tab(), ActiveTab::Tracker);

    harness.state_mut().shutdown_background();
}

#[test]
fn unified_header_autoplay_respects_benchmark_context_and_shows_global_banner() {
    let scratch = TempDir::new().unwrap();
    let mut harness = build_cpu_harness(&scratch, Vec2::new(1200.0, 800.0));
    harness.state_mut().apply_headless_view(&HeadlessViewOptions {
        tab: ActiveTab::Benchmarks,
        benchmark_sub_tab: BenchmarkSubTab::Sheet,
        ..Default::default()
    });
    harness.run_steps(3);

    // Header Autoplay adapts to the active synced benchmark without needing a second button.
    let auto_btn = find_node(&harness, "Autoplay Bench")
        .expect("Header should label Autoplay Bench when viewing a synced benchmark");
    click_pos(&mut harness, auto_btn.rect.center());
    assert!(harness.state().is_autoplay_active());
    assert_eq!(
        harness.state().autoplay_scope(),
        AutoplayScope::ActiveBenchmark
    );

    // Global active Autoplay banner renders on Benchmarks with Skip and Stop controls.
    assert!(
        find_node(&harness, "Autoplay · Benchmark").is_some(),
        "Active Autoplay banner should appear on Benchmarks tab"
    );
    let stop_btn = find_node(&harness, "Stop")
        .expect("Active Autoplay banner should provide Stop button");
    click_pos(&mut harness, stop_btn.rect.center());
    assert!(!harness.state().is_autoplay_active());

    harness.state_mut().shutdown_background();
}

#[test]
fn p2_settings_tabs_help_modal_tracker_filters_and_benchmarks_polish() {
    let scratch = TempDir::new().unwrap();
    let mut harness = build_cpu_harness(&scratch, Vec2::new(1200.0, 800.0));
    harness.run_steps(3);

    // 1. Tracker mutually exclusive Play scope segmented control (All | Played | Unplayed).
    let total_rows = harness.state().filtered_row_count();
    assert!(total_rows > 0);
    let played_btn = find_node(&harness, "Played").expect("Played scope button should exist");
    click_pos(&mut harness, played_btn.rect.center());
    let played_rows = harness.state().filtered_row_count();
    assert!(played_rows > 0 && played_rows < total_rows);

    let unplayed_btn = find_node(&harness, "Unplayed").expect("Unplayed scope button should exist");
    click_pos(&mut harness, unplayed_btn.rect.center());
    let unplayed_rows = harness.state().filtered_row_count();
    assert!(unplayed_rows > 0 && unplayed_rows < total_rows);
    assert_eq!(
        played_rows + unplayed_rows,
        total_rows,
        "Played and Unplayed must be mutually exclusive partitions of All"
    );

    let all_btn = find_node(&harness, "All").expect("All scope button should exist");
    click_pos(&mut harness, all_btn.rect.center());
    assert_eq!(harness.state().filtered_row_count(), total_rows);

    // 2. Footer Help button opens Shortcuts & Metric Glossary modal; Esc closes it.
    let help_btn = find_node(&harness, "Help").expect("Footer Help button should exist");
    click_pos(&mut harness, help_btn.rect.center());
    assert!(harness.state().is_help_modal_open());
    assert!(find_node(&harness, "KEYBOARD SHORTCUTS").is_some());
    assert!(find_node(&harness, "METRIC GLOSSARY").is_some());
    press_key(&mut harness, Key::Escape);
    assert!(!harness.state().is_help_modal_open());

    // 3. Clickable quiet footer last-run chip jumps back to Tracker and selects that scenario.
    press_key(&mut harness, Key::Num2);
    assert_eq!(harness.state().active_tab(), ActiveTab::Analytics);
    let run_chip = find_node(&harness, "1w4ts reload: #312 (+418 pts)")
        .expect("Footer last-run chip should be accessible and clickable");
    click_pos(&mut harness, run_chip.rect.center());
    assert_eq!(harness.state().active_tab(), ActiveTab::Tracker);
    assert_eq!(
        harness.state().selected_scenario_name(),
        Some("1w4ts reload")
    );

    // 4. Settings modal uses 3 tabs with clean switching.
    let settings_btn = find_node(&harness, "Settings").expect("Settings button should exist");
    click_pos(&mut harness, settings_btn.rect.center());
    assert!(harness.state().is_settings_modal_open());
    assert!(find_node(&harness, "Account & Data").is_some());
    assert!(find_node(&harness, "Autoplay").is_some());
    let bench_tab =
        find_node(&harness, "Benchmarks & Display").expect("Benchmarks & Display tab should exist");
    click_pos(&mut harness, bench_tab.rect.center());
    assert!(
        find_node(&harness, "Mouse DPI (for CSV cm/360)").is_some(),
        "Switching to Benchmarks & Display tab should show Mouse DPI setting"
    );
    let cancel_btn = find_node(&harness, "Cancel").expect("Settings Cancel button should exist");
    click_pos(&mut harness, cancel_btn.rect.center());
    assert!(!harness.state().is_settings_modal_open());

    // 5. Benchmarks Push Queue boost activates Tracker "Bench Boost +50%" pill, which links back.
    harness.state_mut().apply_headless_view(&HeadlessViewOptions {
        tab: ActiveTab::Benchmarks,
        benchmark_sub_tab: BenchmarkSubTab::Potential,
        ..Default::default()
    });
    harness.run_steps(3);
    let boost_50 = find_node(&harness, "50%").expect("Benchmark Boost 50% control should exist");
    click_pos(&mut harness, boost_50.rect.center());
    press_key(&mut harness, Key::Num1);
    assert_eq!(harness.state().active_tab(), ActiveTab::Tracker);
    let boost_pill = find_node(&harness, "Bench Boost +50%")
        .expect("Tracker Session Assistant should show active Bench Boost pill");
    click_pos(&mut harness, boost_pill.rect.center());
    assert_eq!(harness.state().active_tab(), ActiveTab::Benchmarks);

    // 6. Benchmarks Radar shows friend tick legend; Rank History shows date presets & historical note.
    harness.state_mut().apply_headless_view(&HeadlessViewOptions {
        tab: ActiveTab::Benchmarks,
        benchmark_sub_tab: BenchmarkSubTab::Radar,
        ..Default::default()
    });
    harness.run_steps(3);
    assert!(
        find_node(&harness, "RiddBTW mark").is_some(),
        "Subcategory Bottlenecks should render friend tick legend"
    );

    harness.state_mut().apply_headless_view(&HeadlessViewOptions {
        tab: ActiveTab::Benchmarks,
        benchmark_sub_tab: BenchmarkSubTab::History,
        ..Default::default()
    });
    harness.run_steps(3);
    assert!(find_node(&harness, "7d").is_some());
    assert!(find_node(&harness, "30d").is_some());
    assert!(find_node(&harness, "90d").is_some());
    assert!(
        find_node(&harness, "Historical rank & Energy at time of PB").is_some(),
        "Rank History log should clarify ranks are historical at time of PB"
    );

    harness.state_mut().shutdown_background();
}

#[test]
fn critique_pass_visual_craft_settings_stability_shortcuts_and_slim_hero() {
    let scratch = TempDir::new().unwrap();
    let mut harness = build_cpu_harness(&scratch, Vec2::new(1200.0, 800.0));
    harness.run_steps(3);

    // 1. Pressing `L` toggles the Activity Log drawer cleanly from any tab.
    assert!(!harness.state().is_log_open());
    press_key(&mut harness, Key::L);
    assert!(harness.state().is_log_open(), "`L` should open Activity Log");
    press_key(&mut harness, Key::L);
    assert!(!harness.state().is_log_open(), "`L` should close Activity Log");

    // 2. Settings modal stays vertically locked (no tab-bar or Cancel/Save jump) across all 3 tabs
    //    and exposes unified Queue Scope on the Autoplay tab.
    let settings_btn = find_node(&harness, "Settings").expect("Settings button should exist");
    click_pos(&mut harness, settings_btn.rect.center());
    assert!(harness.state().is_settings_modal_open());
    let tab_y_account = find_node(&harness, "Account & Data")
        .expect("Account & Data tab should exist")
        .rect
        .top();
    let save_y_account = find_node(&harness, "Save")
        .expect("Save button should exist")
        .rect
        .top();

    let autoplay_tab = collect_nodes(&harness)
        .into_iter()
        .find(|n| n.label.as_deref() == Some("Autoplay") && n.rect.top() > 100.0)
        .expect("Settings Autoplay tab should exist");
    click_pos(&mut harness, autoplay_tab.rect.center());
    assert!(
        find_node(&harness, "Tracker Queue").is_some(),
        "Settings Autoplay tab should expose Queue Scope control"
    );
    let tab_y_autoplay = find_node(&harness, "Account & Data").unwrap().rect.top();
    let save_y_autoplay = find_node(&harness, "Save").unwrap().rect.top();
    assert!(
        (tab_y_account - tab_y_autoplay).abs() < 1.5
            && (save_y_account - save_y_autoplay).abs() < 1.5,
        "Settings modal jumped vertically on Autoplay tab (tab {tab_y_account:.1}->{tab_y_autoplay:.1}, save {save_y_account:.1}->{save_y_autoplay:.1})"
    );

    let bench_tab = find_node(&harness, "Benchmarks & Display").unwrap();
    click_pos(&mut harness, bench_tab.rect.center());
    let tab_y_bench = find_node(&harness, "Account & Data").unwrap().rect.top();
    let save_y_bench = find_node(&harness, "Save").unwrap().rect.top();
    assert!(
        (tab_y_account - tab_y_bench).abs() < 1.5 && (save_y_account - save_y_bench).abs() < 1.5,
        "Settings modal jumped vertically on Benchmarks & Display tab"
    );
    press_key(&mut harness, Key::Escape);
    assert!(!harness.state().is_settings_modal_open());

    // 3. Help modal fits all shortcut rows and Close button strictly inside its frame.
    let help_btn = find_node(&harness, "Help").expect("Help button should exist");
    click_pos(&mut harness, help_btn.rect.center());
    assert!(harness.state().is_help_modal_open());
    assert!(find_node(&harness, "Toggle Activity Log drawer").is_some());
    let close_btn = find_node(&harness, "Close").expect("Help Close button should exist");
    assert!(
        close_btn.rect.right() <= 960.0,
        "Help Close button should not clip past modal edge (right={:.1})",
        close_btn.rect.right()
    );
    press_key(&mut harness, Key::Escape);

    // 4. Analytics exposes neutral Linear | Tail segmented control and visible calibration legend.
    press_key(&mut harness, Key::Num2);
    assert_eq!(harness.state().active_tab(), ActiveTab::Analytics);
    assert!(find_node(&harness, "Linear").is_some());
    assert!(find_node(&harness, "Tail").is_some());
    let cal_legend = find_node(&harness, "First-run unplayed")
        .expect("Calibration 3-dot legend should be visible above the fold");
    assert!(
        cal_legend.rect.bottom() <= 775.0,
        "Calibration legend should sit inside the 800px viewport (bottom={:.1})",
        cal_legend.rect.bottom()
    );

    // 5. Benchmarks uses full Hero Card on Sheet only (with above-the-fold What-If tip)
    //    and a slim 1-line summary bar on Push Queue, Rank History, and Radar.
    harness.state_mut().apply_headless_view(&HeadlessViewOptions {
        tab: ActiveTab::Benchmarks,
        benchmark_sub_tab: BenchmarkSubTab::Sheet,
        ..Default::default()
    });
    harness.run_steps(3);
    assert!(find_node(&harness, "OVERALL RANK").is_some());
    assert!(
        find_node(&harness, "What-If simulation").is_some(),
        "Sheet should surface What-If micro-hint above the table"
    );

    for sub in [
        BenchmarkSubTab::Potential,
        BenchmarkSubTab::History,
        BenchmarkSubTab::Radar,
    ] {
        harness.state_mut().apply_headless_view(&HeadlessViewOptions {
            tab: ActiveTab::Benchmarks,
            benchmark_sub_tab: sub,
            ..Default::default()
        });
        harness.run_steps(3);
        assert!(
            find_node(&harness, "OVERALL RANK").is_none(),
            "Secondary sub-tab {sub:?} should use slim summary strip instead of tall Hero Card"
        );
        assert!(
            find_node(&harness, "Next Push:").is_some(),
            "Secondary sub-tab {sub:?} should show slim Next Push strip"
        );
    }

    // 6. Aimer Twin "Show modifiers" checkbox renders to the left of its label (never flipped in RTL).
    harness.state_mut().apply_headless_view(&HeadlessViewOptions {
        tab: ActiveTab::AimerTwin,
        twin_source: TwinSourceTab::Friends,
        ..Default::default()
    });
    harness.run_steps(3);
    let mod_box = collect_nodes(&harness)
        .into_iter()
        .find(|n| n.role == Role::CheckBox && n.label.as_deref() == Some("Show modifiers"))
        .expect("Show modifiers checkbox should exist");
    let mod_lbl = collect_nodes(&harness)
        .into_iter()
        .find(|n| n.role == Role::Label && n.value.as_deref() == Some("Show modifiers"))
        .expect("Show modifiers label should exist");
    assert!(
        mod_box.rect.right() <= mod_lbl.rect.left() + 1.0,
        "Show modifiers checkbox ({:?}) must render left of its label ({:?})",
        mod_box.rect,
        mod_lbl.rect
    );

    harness.state_mut().shutdown_background();
}

#[test]
fn critique_pass_two_edge_cases_settings_empty_state_compact_and_what_if() {
    let scratch = TempDir::new().unwrap();

    // 1. Settings modal at 800x600 fits strictly inside the viewport (no top/bottom clipping)
    //    and keeps Cancel/Save vertically locked across all 3 tabs.
    let mut small = build_cpu_harness(&scratch, Vec2::new(800.0, 600.0));
    small.state_mut().apply_headless_view(&HeadlessViewOptions {
        modal: Some(HeadlessModal::Settings),
        ..Default::default()
    });
    small.run_steps(4);
    let title_node = find_node(&small, "Settings").expect("Settings title should exist");
    let save_node = find_node(&small, "Save").expect("Settings Save button should exist");
    let cancel_node = find_node(&small, "Cancel").expect("Settings Cancel button should exist");
    assert!(
        title_node.rect.top() >= 4.0,
        "Settings modal clipped top at 800x600 (title top={:.1})",
        title_node.rect.top()
    );
    assert!(
        save_node.rect.bottom() <= 596.0 && cancel_node.rect.bottom() <= 596.0,
        "Settings modal clipped footer at 800x600 (save bottom={:.1}, cancel bottom={:.1})",
        save_node.rect.bottom(),
        cancel_node.rect.bottom()
    );
    let save_y_800 = save_node.rect.top();
    let autoplay_tab = collect_nodes(&small)
        .into_iter()
        .find(|n| n.label.as_deref() == Some("Autoplay") && n.rect.top() > 45.0)
        .expect("Settings Autoplay tab should exist at 800x600");
    click_pos(&mut small, autoplay_tab.rect.center());
    let save_y_800_auto = find_node(&small, "Save").unwrap().rect.top();
    assert!(
        (save_y_800 - save_y_800_auto).abs() < 1.5,
        "Settings Save jumped at 800x600 ({save_y_800:.1} -> {save_y_800_auto:.1})"
    );
    press_key(&mut small, Key::Escape);

    // 2. Compact 800x600 Tracker keeps the Autoplay options chevron visible without overlapping
    //    header tabs, and keeps Session + Climb Mode on a single horizontal row.
    small.state_mut().apply_headless_view(&HeadlessViewOptions {
        tab: ActiveTab::Tracker,
        autoplay_active: true,
        ..Default::default()
    });
    small.run_steps(4);
    let bench_tab = find_node(&small, "Benchmarks").expect("Benchmarks tab should exist");
    let header_chevron = collect_nodes(&small)
        .into_iter()
        .find(|n| {
            n.role == Role::Button
                && n.label.as_deref() == Some("Toggle")
                && n.rect.top() < 45.0
                && n.rect.left() > bench_tab.rect.right()
        })
        .expect("Autoplay options chevron should remain visible at 800x600");
    assert!(
        bench_tab.rect.right() < header_chevron.rect.left(),
        "Header chevron overlapped Benchmarks tab at 800x600"
    );
    let climb_mode_lbl = find_node(&small, "Climb Mode:").expect("Climb Mode label should exist");
    let balanced_btn = find_node(&small, "Balanced").expect("Balanced preset should exist");
    let session_lbl = collect_nodes(&small)
        .into_iter()
        .find(|n| {
            n.role == Role::Label
                && n.value.as_deref().is_some_and(|v| {
                    v.starts_with("Session:") || v.starts_with("24h Climb:") || v.starts_with("Assistant:")
                })
        })
        .expect("Session/Assistant label should exist");
    assert!(
        (session_lbl.rect.center().y - balanced_btn.rect.center().y).abs() < 8.0
            && (climb_mode_lbl.rect.center().y - balanced_btn.rect.center().y).abs() < 8.0,
        "Session and Climb Mode should stay on one horizontal row at 800x600 (session y={:.1}, balanced y={:.1})",
        session_lbl.rect.center().y,
        balanced_btn.rect.center().y
    );
    small.state_mut().shutdown_background();

    // 3. Tracker empty search shows filtered Point Ceiling = 0 alongside 0 rows + centered empty
    //    state with 1-click Reset Filters button that restores all rows.
    let mut wide = build_cpu_harness(&scratch, Vec2::new(1200.0, 800.0));
    wide.run_steps(3);
    let initial_rows = wide.state().filtered_row_count();
    assert!(initial_rows > 0, "demo fixture should have rows");
    let search_input = collect_nodes(&wide)
        .into_iter()
        .find(|n| n.role == Role::TextInput)
        .expect("Tracker search input should exist");
    type_text_at(&mut wide, search_input.rect.center(), "zzzz-no-match");
    assert_eq!(wide.state().filtered_row_count(), 0);
    assert!(
        find_node(&wide, "0 rows").is_some(),
        "KPI strip should report 0 rows"
    );
    let ceiling_lbl = find_node(&wide, "Point Ceiling:").expect("Point Ceiling label should exist");
    let zero_val = collect_nodes(&wide)
        .into_iter()
        .find(|n| {
            n.role == Role::Label
                && n.value.as_deref() == Some("0")
                && (n.rect.center().y - ceiling_lbl.rect.center().y).abs() < 6.0
                && n.rect.left() >= ceiling_lbl.rect.right() - 2.0
        });
    assert!(
        zero_val.is_some(),
        "Filtered Point Ceiling should read 0 when 0 rows match"
    );
    assert!(
        find_node(&wide, "No scenarios match \"zzzz-no-match\"").is_some(),
        "Empty table should display clear no-match heading"
    );
    let reset_btn = find_node(&wide, "Reset Filters")
        .expect("Empty state should expose Reset Filters action");
    click_pos(&mut wide, reset_btn.rect.center());
    assert_eq!(
        wide.state().filtered_row_count(),
        initial_rows,
        "Clicking Reset Filters in empty state should restore all scenarios"
    );

    // 4. Benchmarks Sheet uses vector-icon Playlist button (no Unicode ▶) and auto-focuses
    //    What-If inline Score TextEdit on click.
    wide.state_mut().apply_headless_view(&HeadlessViewOptions {
        tab: ActiveTab::Benchmarks,
        benchmark_sub_tab: BenchmarkSubTab::Sheet,
        ..Default::default()
    });
    wide.run_steps(3);
    let playlist_btn = find_node(&wide, "Playlist").expect("Playlist button should exist");
    assert!(
        !playlist_btn
            .label
            .as_deref()
            .unwrap_or_default()
            .contains('▶'),
        "Playlist button must use vector Play icon, not Unicode ▶"
    );
    let edit_score_btn = collect_nodes(&wide)
        .into_iter()
        .find(|n| {
            n.role == Role::Button
                && n.label
                    .as_deref()
                    .is_some_and(|l| l.starts_with("Edit ") && l.ends_with(" score"))
        })
        .expect("Score cell button should exist on Benchmarks Sheet");
    click_pos(&mut wide, edit_score_btn.rect.center());
    assert!(
        wide.ctx.wants_keyboard_input(),
        "Clicking a Benchmarks Score cell should auto-focus the inline What-If input"
    );
    press_key(&mut wide, Key::Escape);
    assert!(
        !wide.ctx.wants_keyboard_input(),
        "Pressing Escape should exit What-If inline editing"
    );

    wide.state_mut().shutdown_background();
}

#[test]
fn benchmarks_narrow_bounds_stable_subtabs_and_instant_footer_toggles() {
    let scratch = TempDir::new().unwrap();

    // 1. Benchmarks sub-tab picker stays vertically locked (0px jump) across all 5 sub-tabs
    //    at both 1200x800 and 800x600, and no widget overflows the 800px outer card border.
    for (w, h) in [(1200.0_f32, 800.0_f32), (800.0_f32, 600.0_f32)] {
        let mut harness = build_cpu_harness(&scratch, Vec2::new(w, h));
        harness.state_mut().apply_headless_view(&HeadlessViewOptions {
            tab: ActiveTab::Benchmarks,
            benchmark_sub_tab: BenchmarkSubTab::Sheet,
            ..Default::default()
        });
        harness.run_steps(3);
        let baseline_y = find_node(&harness, "Sheet")
            .expect("Sheet sub-tab should exist")
            .rect
            .top();

        for sub in [
            BenchmarkSubTab::Sheet,
            BenchmarkSubTab::Potential,
            BenchmarkSubTab::EasyWins,
            BenchmarkSubTab::History,
            BenchmarkSubTab::Radar,
            BenchmarkSubTab::Sheet,
        ] {
            harness.state_mut().apply_headless_view(&HeadlessViewOptions {
                tab: ActiveTab::Benchmarks,
                benchmark_sub_tab: sub,
                ..Default::default()
            });
            harness.run_steps(3);
            let sheet_y = find_node(&harness, "Sheet")
                .expect("Sheet sub-tab should exist")
                .rect
                .top();
            assert!(
                (sheet_y - baseline_y).abs() < 0.5,
                "Benchmarks sub-tab bar jumped on {sub:?} at {w}x{h}: baseline={baseline_y:.1}, got={sheet_y:.1}"
            );

            // Ensure no visible button/control overflows past the right edge of the viewport.
            for node in collect_nodes(&harness) {
                if node.rect.width() > 0.0 && node.rect.height() > 0.0 {
                    assert!(
                        node.rect.right() <= w + 1.0,
                        "Benchmarks {sub:?} widget {:?} overflowed {w}x{h} right edge (right={:.1})",
                        node.label.as_deref().or(node.value.as_deref()),
                        node.rect.right()
                    );
                }
            }
        }
        harness.state_mut().shutdown_background();
    }

    // 2. Clicking footer [Log] and [Help] buttons never shifts them off-screen even on the
    //    very first click frame (single step) and immediately schedules repaint so eframe
    //    never waits for a mouse move or key press.
    let mut harness = build_cpu_harness(&scratch, Vec2::new(1200.0, 800.0));
    harness.run_steps(3);

    let log_before = find_node(&harness, "Log").expect("Log button should exist").rect;
    let help_before = find_node(&harness, "Help").expect("Help button should exist").rect;
    assert!(log_before.bottom() <= 796.0 && help_before.bottom() <= 796.0);

    // Simulate an exact single click (move, press, release — single step per event, no extra settling).
    let click_single_frame = |h: &mut Harness<'_, KovaaksApp>, pos: Pos2| {
        h.input_mut().events.push(egui::Event::PointerMoved(pos));
        h.step();
        h.input_mut().events.push(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        h.step();
        h.input_mut().events.push(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        h.step();
    };

    // Open Log drawer — check IMMEDIATELY on the click frame (before any mouse move/keypress).
    click_single_frame(&mut harness, log_before.center());
    assert!(harness.state().is_log_open(), "Log should open on click");
    let log_after_open = find_node(&harness, "Log")
        .expect("Log button must stay visible immediately after opening drawer")
        .rect;
    let help_after_open = find_node(&harness, "Help")
        .expect("Help button must stay visible immediately after opening drawer")
        .rect;
    assert!(
        (log_after_open.top() - log_before.top()).abs() < 0.5
            && log_after_open.bottom() <= 796.0,
        "Log button shifted/clipped on open frame: before={log_before:?}, after={log_after_open:?}"
    );
    assert!(
        (help_after_open.top() - help_before.top()).abs() < 0.5
            && help_after_open.bottom() <= 796.0,
        "Help button shifted/clipped on open frame: before={help_before:?}, after={help_after_open:?}"
    );
    assert!(
        find_node(&harness, "ACTIVITY LOG").is_some(),
        "Activity Log drawer should render immediately on the click frame"
    );

    // Close Log drawer — check IMMEDIATELY on the click frame.
    click_single_frame(&mut harness, log_after_open.center());
    assert!(!harness.state().is_log_open(), "Log should close on click");
    let log_after_close = find_node(&harness, "Log")
        .expect("Log button must stay visible immediately after closing drawer")
        .rect;
    let help_after_close = find_node(&harness, "Help")
        .expect("Help button must stay visible immediately after closing drawer")
        .rect;
    assert!(
        (log_after_close.top() - log_before.top()).abs() < 0.5
            && (help_after_close.top() - help_before.top()).abs() < 0.5,
        "Footer buttons shifted when closing log drawer"
    );

    // Open Help modal, verify immediate repaint is scheduled so eframe settles the centered
    // window without waiting for mouse movement, then click Close and verify instant dismissal.
    click_single_frame(&mut harness, help_after_close.center());
    assert!(harness.state().is_help_modal_open(), "Help modal should open on click");
    assert!(
        harness.ctx.has_requested_repaint(),
        "Opening Help should request an immediate repaint"
    );
    harness.step();
    assert!(find_node(&harness, "Shortcuts & Metric Glossary").is_some());
    let close_btn = collect_nodes(&harness)
        .into_iter()
        .find(|n| n.role == Role::Button && n.label.as_deref() == Some("Close") && n.rect.top() > 300.0)
        .expect("Help footer Close button should exist");
    click_single_frame(&mut harness, close_btn.rect.center());
    assert!(!harness.state().is_help_modal_open(), "Help modal should close on click");
    assert!(
        harness.ctx.has_requested_repaint(),
        "Closing Help should request an immediate repaint"
    );
    harness.step();
    assert!(find_node(&harness, "Shortcuts & Metric Glossary").is_none());
    let log_final = find_node(&harness, "Log").expect("Log button should stay visible").rect;
    let help_final = find_node(&harness, "Help").expect("Help button should stay visible").rect;
    assert!(
        (log_final.top() - log_before.top()).abs() < 0.5
            && (help_final.top() - help_before.top()).abs() < 0.5
    );

    harness.state_mut().shutdown_background();
}

#[test]
fn ui_consistency_centering_sizing_easy_wins_and_evil_twins() {
    let scratch = TempDir::new().unwrap();
    let mut harness = build_cpu_harness(&scratch, Vec2::new(1200.0, 800.0));

    // 1. Benchmarks Sheet with Autoplay active:
    //    - Autoplay banner text aligns vertically with Skip & Stop (exact 26px height)
    //    - Row 2 pack selector, Sync, and Packs all share exact 26px height & same centerline
    //    - Hero Summary Play button and friend dropdown align cleanly on the Hero centerline
    //    - Footer Log, Help, and status chip share exact 26px height & same centerline
    harness.state_mut().apply_headless_view(&HeadlessViewOptions {
        tab: ActiveTab::Benchmarks,
        benchmark_sub_tab: BenchmarkSubTab::Sheet,
        autoplay_active: true,
        ..Default::default()
    });
    harness.run_steps(3);

    let auto_lbl = find_node(&harness, "Autoplay · Tracker").expect("Autoplay label should exist");
    let skip_btn = find_node(&harness, "Skip").expect("Autoplay Skip button should exist");
    let stop_btn = find_node(&harness, "Stop").expect("Autoplay Stop button should exist");
    assert!((skip_btn.rect.height() - 26.0).abs() < 0.5);
    assert!((stop_btn.rect.height() - 26.0).abs() < 0.5);
    assert!(
        (auto_lbl.rect.center().y - skip_btn.rect.center().y).abs() <= 1.5
            && (skip_btn.rect.center().y - stop_btn.rect.center().y).abs() <= 0.5,
        "Autoplay banner text/buttons misaligned: lbl={:.1}, skip={:.1}, stop={:.1}",
        auto_lbl.rect.center().y,
        skip_btn.rect.center().y,
        stop_btn.rect.center().y
    );

    let pack_combo = collect_nodes(&harness)
        .into_iter()
        .find(|n| n.role == Role::ComboBox && n.label.as_deref().is_some_and(|l| l.contains("Voltaic")))
        .expect("Benchmark pack select dropdown should exist");
    let sync_btn = find_node(&harness, "Sync").expect("Sync button should exist");
    let packs_sheet = find_node(&harness, "Packs").expect("Packs menu button should exist");
    assert!(
        (pack_combo.rect.height() - 26.0).abs() < 0.5
            && (sync_btn.rect.height() - 26.0).abs() < 0.5
            && (packs_sheet.rect.height() - 26.0).abs() < 0.5,
        "Benchmarks Row 2 heights mismatched: combo={:.1}, sync={:.1}, packs={:.1}",
        pack_combo.rect.height(),
        sync_btn.rect.height(),
        packs_sheet.rect.height()
    );
    assert!(
        (pack_combo.rect.center().y - sync_btn.rect.center().y).abs() <= 0.5
            && (sync_btn.rect.center().y - packs_sheet.rect.center().y).abs() <= 0.5,
        "Benchmarks Row 2 vertical centers misaligned: combo={:.1}, sync={:.1}, packs={:.1}",
        pack_combo.rect.center().y,
        sync_btn.rect.center().y,
        packs_sheet.rect.center().y
    );

    let hero_pill = find_node(&harness, "OVERALL RANK").expect("Hero rank pill should exist");
    let hero_play = collect_nodes(&harness)
        .into_iter()
        .find(|n| n.role == Role::Button && n.label.as_deref() == Some("Play") && n.rect.width() > 40.0)
        .expect("Hero Play button should exist");
    assert!(
        (hero_pill.rect.center().y - hero_play.rect.center().y).abs() <= 2.5,
        "Hero OVERALL RANK pill ({:.1}) and Play button ({:.1}) should share centerline",
        hero_pill.rect.center().y,
        hero_play.rect.center().y
    );

    let log_btn = find_node(&harness, "Log").expect("Footer Log button should exist");
    let help_btn = find_node(&harness, "Help").expect("Footer Help button should exist");
    let run_chip =
        find_node(&harness, "1w4ts reload: #312 (+418 pts)").expect("Footer run chip should exist");
    assert!(
        (log_btn.rect.height() - 26.0).abs() < 0.5
            && (help_btn.rect.height() - 26.0).abs() < 0.5
            && (run_chip.rect.height() - 26.0).abs() < 0.5,
        "Footer controls should share exact 26px height: log={:.1}, help={:.1}, chip={:.1}",
        log_btn.rect.height(),
        help_btn.rect.height(),
        run_chip.rect.height()
    );
    assert!(
        (log_btn.rect.center().y - run_chip.rect.center().y).abs() <= 0.5,
        "Footer status chip center ({:.1}) misaligned with Log ({:.1})",
        run_chip.rect.center().y,
        log_btn.rect.center().y
    );

    // 2. Benchmarks Push Queue slim hero strip: Play and friend dropdown share height & centerline.
    harness.state_mut().apply_headless_view(&HeadlessViewOptions {
        tab: ActiveTab::Benchmarks,
        benchmark_sub_tab: BenchmarkSubTab::Potential,
        autoplay_active: true,
        ..Default::default()
    });
    harness.run_steps(3);
    let slim_play = collect_nodes(&harness)
        .into_iter()
        .find(|n| n.role == Role::Button && n.label.as_deref() == Some("Play") && n.rect.width() > 40.0)
        .expect("Slim hero Play button should exist");
    let slim_friend = collect_nodes(&harness)
        .into_iter()
        .find(|n| n.role == Role::ComboBox && n.rect.top() > 170.0 && n.rect.top() < 230.0)
        .expect("Slim hero Compare Friend dropdown should exist");
    assert!(
        (slim_play.rect.height() - 26.0).abs() < 0.5
            && (slim_friend.rect.height() - 26.0).abs() < 0.5
            && (slim_play.rect.center().y - slim_friend.rect.center().y).abs() <= 0.5,
        "Slim hero Play ({:?}) and Compare Friend ({:?}) must match height & vertical center",
        slim_play.rect,
        slim_friend.rect
    );
    let slim_strip_y = slim_play.rect.center().y;

    // 3. Benchmarks Easy Wins keeps Packs pinned in the exact same Row 2 slot and renders a
    //    matching slim All Packs summary strip at the same Y cadence as Push Queue.
    harness.state_mut().apply_headless_view(&HeadlessViewOptions {
        tab: ActiveTab::Benchmarks,
        benchmark_sub_tab: BenchmarkSubTab::EasyWins,
        autoplay_active: true,
        ..Default::default()
    });
    harness.run_steps(3);
    let packs_ew = find_node(&harness, "Packs").expect("Easy Wins Packs button should exist");
    assert!(
        (packs_ew.rect.top() - packs_sheet.rect.top()).abs() <= 0.5
            && (packs_ew.rect.right() - packs_sheet.rect.right()).abs() <= 1.0,
        "Easy Wins Packs button should stay anchored in Row 2: sheet={:?}, easy_wins={:?}",
        packs_sheet.rect,
        packs_ew.rect
    );
    let all_packs_badge =
        find_node(&harness, "All Packs").expect("Easy Wins slim summary badge should exist");
    assert!(
        (all_packs_badge.rect.center().y - slim_strip_y).abs() <= 1.5,
        "Easy Wins summary strip ({:.1}) should align with Push Queue slim strip ({:.1})",
        all_packs_badge.rect.center().y,
        slim_strip_y
    );

    // 4. Analytics Opportunity Map Selected bar: text, Play, and Inspect in Tracker share height & center.
    harness.state_mut().apply_headless_view(&HeadlessViewOptions {
        tab: ActiveTab::Analytics,
        autoplay_active: true,
        ..Default::default()
    });
    harness.run_steps(3);
    let sel_lbl = find_node(&harness, "Selected:").expect("Analytics Selected label should exist");
    let ana_play = collect_nodes(&harness)
        .into_iter()
        .find(|n| {
            n.role == Role::Button
                && n.label.as_deref() == Some("Play")
                && n.rect.top() > 350.0
                && n.rect.width() > 40.0
        })
        .expect("Analytics Selected Play button should exist");
    let ana_inspect =
        find_node(&harness, "Inspect in Tracker").expect("Inspect in Tracker button should exist");
    assert!(
        (ana_play.rect.height() - 26.0).abs() < 0.5
            && (ana_inspect.rect.height() - 26.0).abs() < 0.5
            && (sel_lbl.rect.center().y - ana_play.rect.center().y).abs() <= 1.5
            && (ana_play.rect.center().y - ana_inspect.rect.center().y).abs() <= 0.5,
        "Analytics Selected bar misaligned: lbl={:?}, play={:?}, inspect={:?}",
        sel_lbl.rect,
        ana_play.rect,
        ana_inspect.rect
    );

    // 5. Aimer Twin Evil Twins keeps identical header geometry (Find friend input + table/spotlight
    //    header Y alignment) compared to Exact Twins and Aim-DNA.
    let mut header_positions: Vec<(FriendArchetype, f32, f32)> = Vec::new();
    for arch in [
        FriendArchetype::Exact,
        FriendArchetype::AimDna,
        FriendArchetype::Nemesis,
    ] {
        harness.state_mut().apply_headless_view(&HeadlessViewOptions {
            tab: ActiveTab::AimerTwin,
            twin_source: TwinSourceTab::Friends,
            twin_archetype: arch,
            ..Default::default()
        });
        harness.run_steps(3);
        let find_input = collect_nodes(&harness)
            .into_iter()
            .find(|n| n.role == Role::TextInput)
            .unwrap_or_else(|| panic!("Find friend input must stay visible on {arch:?}"));
        let rel_dna = find_node(&harness, "Relative DNA")
            .unwrap_or_else(|| panic!("Relative DNA header should exist on {arch:?}"));
        header_positions.push((arch, find_input.rect.center().y, rel_dna.rect.top()));
    }
    let (_, ref_input_y, ref_dna_y) = header_positions[0];
    for (arch, input_y, dna_y) in &header_positions[1..] {
        assert!(
            (input_y - ref_input_y).abs() <= 1.0 && (dna_y - ref_dna_y).abs() <= 1.0,
            "Aimer Twin {arch:?} shifted vertically vs Exact: input {ref_input_y:.1}->{input_y:.1}, dna {ref_dna_y:.1}->{dna_y:.1}"
        );
    }

    harness.state_mut().shutdown_background();
}

#[test]
fn readme_polish_and_gallery_renders_deterministically() {
    let views = [
        (
            "inspector",
            HeadlessViewOptions {
                tab: ActiveTab::Tracker,
                inspector_open: true,
                ..Default::default()
            },
        ),
        (
            "analytics",
            HeadlessViewOptions {
                tab: ActiveTab::Analytics,
                ..Default::default()
            },
        ),
        (
            "twin-friends",
            HeadlessViewOptions {
                tab: ActiveTab::AimerTwin,
                twin_source: TwinSourceTab::Friends,
                ..Default::default()
            },
        ),
        (
            "benchmarks",
            HeadlessViewOptions {
                tab: ActiveTab::Benchmarks,
                benchmark_sub_tab: BenchmarkSubTab::Sheet,
                ..Default::default()
            },
        ),
    ];

    let render_pass = || -> Vec<(&'static str, Vec<u8>)> {
        let scratch = TempDir::new().unwrap();
        let mut harness = build_wgpu_harness(&scratch, Vec2::new(1440.0, 860.0), 1.25, false);
        harness.state_mut().apply_readme_polish();

        let mut frames = Vec::with_capacity(views.len());
        for (name, opts) in &views {
            harness.state_mut().apply_headless_view(opts);
            harness.run_steps(3);

            if *name == "inspector" {
                assert_eq!(
                    harness.state().selected_scenario_name(),
                    Some("1w4ts reload"),
                    "README polish should select 1w4ts reload for the Scenario Inspector"
                );
                assert!(
                    find_node(&harness, "Loaded cache - 30 scenarios").is_some(),
                    "README status bar should show clean scenario count"
                );
                assert!(
                    find_node(&harness, "(demo fixture)").is_none(),
                    "README status bar must omit internal '(demo fixture)' label"
                );
                assert!(
                    find_node(&harness, "1w4ts reload: #4,820 (+418 pts)").is_some(),
                    "README run chip should match the table rank (#4,820)"
                );
            }

            let img = harness
                .render()
                .expect("wgpu headless render should succeed");
            assert_eq!(img.dimensions(), (1800, 1075));
            frames.push((*name, img.into_raw()));
        }

        harness.state_mut().shutdown_background();
        frames
    };

    let pass_a = render_pass();
    let pass_b = render_pass();
    for ((name_a, bytes_a), (name_b, bytes_b)) in pass_a.iter().zip(pass_b.iter()) {
        assert_eq!(name_a, name_b);
        assert_eq!(
            bytes_a, bytes_b,
            "README view '{name_a}' was not pixel-identical across two fresh headless instances"
        );
    }
}
