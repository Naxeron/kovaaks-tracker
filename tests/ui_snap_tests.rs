//! Headless `egui_kittest` + `wgpu` visual rendering & interaction tests.
//!
//! Run with:
//!   cargo test --features ui-snap --test ui_snap_tests

use std::collections::HashSet;

use egui::Vec2;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use kovaaks_tracker::ui::headless::{HeadlessModal, HeadlessViewOptions};
use kovaaks_tracker::ui::twin::TwinSourceTab;
use kovaaks_tracker::ui::{ActiveTab, KovaaksApp};
use tempfile::TempDir;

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

    // Click the "Inspector" chip inside the Aimer Twin header.
    harness
        .query_all_by_label("Inspector")
        .next()
        .expect("Inspector toggle chip should be queryable")
        .simulate_click();
    harness.run_steps(3);
    assert!(harness.state().is_inspector_open());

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

    let twin_tab_bounds = narrow
        .query_all_by_label("Aimer Twin")
        .next()
        .expect("Aimer Twin tab should exist")
        .raw_bounds()
        .expect("Aimer Twin tab should have bounds");

    // Collect every header-row node strictly to the right of the tabs (y < 45).
    let mut min_right_action_x0 = f64::INFINITY;
    for child in narrow.node().query_all(by().recursive(false)) {
        if let Some(r) = child.raw_bounds()
            && r.y0 < 45.0
            && r.x0 > twin_tab_bounds.x0 + 40.0
            && r.x1 <= 800.0
            && child.label().as_deref() != Some("Aimer Twin")
        {
            min_right_action_x0 = min_right_action_x0.min(r.x0);
        }
    }
    assert!(
        min_right_action_x0.is_finite(),
        "expected right-aligned header buttons"
    );
    assert!(
        twin_tab_bounds.x1 < min_right_action_x0,
        "Header overlap at 800px: Aimer Twin ends at {:.1} but right actions start at {:.1}",
        twin_tab_bounds.x1,
        min_right_action_x0
    );
    narrow.state_mut().shutdown_background();

    // 2. Twin Friends & Twin Global at 1200x800: verify no text/widget clips past viewport right edge.
    let mut wide = build_wgpu_harness(&scratch, Vec2::new(1200.0, 800.0), 1.0, false);
    for (label, source) in [
        ("twin-friends", TwinSourceTab::Friends),
        ("twin-global", TwinSourceTab::Global),
    ] {
        wide.state_mut().apply_headless_view(&HeadlessViewOptions {
            tab: ActiveTab::AimerTwin,
            twin_source: source,
            ..Default::default()
        });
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
    }
    wide.state_mut().shutdown_background();
}
