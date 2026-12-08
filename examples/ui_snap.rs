//! Headless PNG snapshot & layout inspection CLI for KovaaK's Scenario Tracker.
//!
//! Renders any tab, modal, side panel, viewport size, or interactive state directly to PNGs
//! using `egui_kittest` + headless `wgpu` — zero OS windows, zero manual screenshotting.
//!
//! Examples:
//!   cargo run --features ui-snap --example ui_snap -- --all
//!   cargo run --features ui-snap --example ui_snap -- --view tracker --size 1200x800 --out target/ui_snap/tracker.png
//!   cargo run --features ui-snap --example ui_snap -- --view analytics --size 800x600 --debug-boxes --dump-tree
//!   cargo run --features ui-snap --example ui_snap -- --view tracker --data-dir data --out target/ui_snap/real_tracker.png

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use egui::Vec2;
use egui_kittest::Harness;
use egui_kittest::kittest::{Node, Queryable, by};
use kovaaks_tracker::ui::headless::{HeadlessModal, HeadlessViewOptions};
use kovaaks_tracker::ui::twin::{FriendArchetype, TwinSourceTab};
use kovaaks_tracker::ui::{ActiveTab, KovaaksApp};
use tempfile::TempDir;

struct CliArgs {
    all: bool,
    view: String,
    size: Vec2,
    ppp: f32,
    out: Option<PathBuf>,
    out_dir: PathBuf,
    data_dir: Option<PathBuf>,
    inspector: Option<bool>,
    logs: Option<bool>,
    autoplay: bool,
    modal: Option<HeadlessModal>,
    twin_archetype: Option<FriendArchetype>,
    search: Option<String>,
    select: Option<String>,
    clicks: Vec<String>,
    hover: Option<String>,
    debug_boxes: bool,
    dump_tree: bool,
    steps: usize,
}

impl Default for CliArgs {
    fn default() -> Self {
        Self {
            all: false,
            view: "tracker".to_string(),
            size: Vec2::new(1200.0, 800.0),
            ppp: 1.0,
            out: None,
            out_dir: PathBuf::from("target/ui_snap"),
            data_dir: None,
            inspector: None,
            logs: None,
            autoplay: false,
            modal: None,
            twin_archetype: None,
            search: None,
            select: None,
            clicks: Vec::new(),
            hover: None,
            debug_boxes: false,
            dump_tree: false,
            steps: 3,
        }
    }
}

const ALL_VIEWS: &[&str] = &[
    "tracker",
    "inspector",
    "analytics",
    "twin-friends",
    "twin-global",
    "settings",
    "login",
    "columns",
    "logs",
];

fn print_usage() {
    eprintln!(
        "\
Headless UI snapshot renderer for KovaaK's Scenario Tracker (egui_kittest + wgpu)

USAGE:
  cargo run --features ui-snap --example ui_snap -- [OPTIONS]

PRESET VIEWS (--view <name> | --all):
  tracker         Main Tracker table & filter bars (default)
  inspector       Tracker tab with right-hand Potential Inspector open
  analytics       Climb Analytics & Calibration dashboard
  twin-friends    Aimer Twin Finder (Friends sub-view)
  twin-global     Aimer Twin Finder (Global sub-view)
  settings        Settings modal over Tracker
  login           Login modal over Tracker
  columns         Column-visibility right-click picker over Tracker
  logs            Collapsible footer logs drawer expanded

OPTIONS:
  --all                     Render all preset views into --out-dir in one pass
  --view <NAME>             Preset view to render (default: tracker)
  --size <W>x<H>            Viewport logical size (default: 1200x800)
  --ppp <FLOAT>             Pixels per point / HiDPI scale (default: 1.0)
  --out <FILE.png>          Output PNG path (single-view mode)
  --out-dir <DIR>           Output directory (default: target/ui_snap)
  --data-dir <DIR>          Read-only data directory (e.g. data/) instead of demo fixture
  --inspector               Force right-hand Potential Inspector open
  --logs                    Force footer log drawer open
  --autoplay                Enable Smart Autoplay banner state
  --modal <NAME>            Open modal/popup: login | settings | columns
  --twin-archetype <NAME>   Friend twin archetype: exact | aimdna | nemesis
  --search <TEXT>           Set Tracker search box text
  --select <SCENARIO>       Select scenario by exact name or substring
  --click <LABEL>           Simulate clicking a widget by label (repeatable)
  --hover <LABEL>           Hover a widget by label before capturing PNG
  --debug-boxes             Draw egui interactive/layout debug bounding overlays
  --dump-tree               Print AccessKit widget tree + bounding rects to stdout
  --steps <N>               Extra frames to settle layout before capture (default: 3)
  -h, --help                Show this help"
    );
}

fn parse_size(raw: &str) -> Result<Vec2, String> {
    let lower = raw.to_ascii_lowercase();
    let Some((w_str, h_str)) = lower.split_once('x') else {
        return Err(format!("invalid --size '{raw}', expected WxH (e.g. 1200x800)"));
    };
    let w: f32 = w_str
        .parse()
        .map_err(|_| format!("invalid width in --size '{raw}'"))?;
    let h: f32 = h_str
        .parse()
        .map_err(|_| format!("invalid height in --size '{raw}'"))?;
    if w < 200.0 || h < 200.0 || w > 8192.0 || h > 8192.0 {
        return Err(format!(
            "out-of-range --size '{raw}' (expected 200..=8192 for both dimensions)"
        ));
    }
    Ok(Vec2::new(w, h))
}

fn parse_modal(raw: &str) -> Result<HeadlessModal, String> {
    match raw.to_ascii_lowercase().as_str() {
        "login" => Ok(HeadlessModal::Login),
        "settings" => Ok(HeadlessModal::Settings),
        "columns" | "column" | "column-menu" => Ok(HeadlessModal::ColumnMenu(None)),
        _ => Err(format!(
            "unknown --modal '{raw}' (expected: login, settings, columns)"
        )),
    }
}

fn parse_archetype(raw: &str) -> Result<FriendArchetype, String> {
    match raw.to_ascii_lowercase().as_str() {
        "exact" => Ok(FriendArchetype::Exact),
        "aimdna" | "aim-dna" | "dna" => Ok(FriendArchetype::AimDna),
        "nemesis" | "evil" => Ok(FriendArchetype::Nemesis),
        _ => Err(format!(
            "unknown --twin-archetype '{raw}' (expected: exact, aimdna, nemesis)"
        )),
    }
}

fn parse_args() -> Result<Option<CliArgs>, String> {
    let mut cli = CliArgs::default();
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let next_val = |flag: &str, iter: &mut std::iter::Skip<std::env::Args>| -> Result<String, String> {
            iter.next()
                .ok_or_else(|| format!("missing value for {flag}"))
        };
        match arg.as_str() {
            "-h" | "--help" => {
                print_usage();
                return Ok(None);
            }
            "--all" => cli.all = true,
            "--view" => cli.view = next_val("--view", &mut it)?,
            "--size" => cli.size = parse_size(&next_val("--size", &mut it)?)?,
            "--ppp" => {
                let raw = next_val("--ppp", &mut it)?;
                let ppp: f32 = raw
                    .parse()
                    .map_err(|_| format!("invalid --ppp '{raw}'"))?;
                if !(0.5..=4.0).contains(&ppp) {
                    return Err(format!("--ppp '{raw}' must be within 0.5..=4.0"));
                }
                cli.ppp = ppp;
            }
            "--out" => cli.out = Some(PathBuf::from(next_val("--out", &mut it)?)),
            "--out-dir" => cli.out_dir = PathBuf::from(next_val("--out-dir", &mut it)?),
            "--data-dir" => cli.data_dir = Some(PathBuf::from(next_val("--data-dir", &mut it)?)),
            "--inspector" => cli.inspector = Some(true),
            "--logs" => cli.logs = Some(true),
            "--autoplay" => cli.autoplay = true,
            "--modal" => cli.modal = Some(parse_modal(&next_val("--modal", &mut it)?)?),
            "--twin-archetype" => {
                cli.twin_archetype = Some(parse_archetype(&next_val("--twin-archetype", &mut it)?)?)
            }
            "--search" => cli.search = Some(next_val("--search", &mut it)?),
            "--select" => cli.select = Some(next_val("--select", &mut it)?),
            "--click" => cli.clicks.push(next_val("--click", &mut it)?),
            "--hover" => cli.hover = Some(next_val("--hover", &mut it)?),
            "--debug-boxes" => cli.debug_boxes = true,
            "--dump-tree" => cli.dump_tree = true,
            "--steps" => {
                let raw = next_val("--steps", &mut it)?;
                cli.steps = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --steps '{raw}'"))?
                    .clamp(1, 30);
            }
            other => {
                return Err(format!("unknown argument '{other}' (use --help for usage)"));
            }
        }
    }
    Ok(Some(cli))
}

fn preset_options(view: &str, cli: &CliArgs) -> Result<HeadlessViewOptions, String> {
    let mut opts = match view.to_ascii_lowercase().as_str() {
        "tracker" => HeadlessViewOptions {
            tab: ActiveTab::Tracker,
            ..Default::default()
        },
        "inspector" | "tracker-inspector" => HeadlessViewOptions {
            tab: ActiveTab::Tracker,
            inspector_open: true,
            ..Default::default()
        },
        "analytics" => HeadlessViewOptions {
            tab: ActiveTab::Analytics,
            ..Default::default()
        },
        "twin" | "twin-friends" | "aimer-twin" => HeadlessViewOptions {
            tab: ActiveTab::AimerTwin,
            twin_source: TwinSourceTab::Friends,
            ..Default::default()
        },
        "twin-global" => HeadlessViewOptions {
            tab: ActiveTab::AimerTwin,
            twin_source: TwinSourceTab::Global,
            ..Default::default()
        },
        "settings" => HeadlessViewOptions {
            tab: ActiveTab::Tracker,
            modal: Some(HeadlessModal::Settings),
            ..Default::default()
        },
        "login" => HeadlessViewOptions {
            tab: ActiveTab::Tracker,
            modal: Some(HeadlessModal::Login),
            ..Default::default()
        },
        "columns" | "column-menu" => HeadlessViewOptions {
            tab: ActiveTab::Tracker,
            modal: Some(HeadlessModal::ColumnMenu(None)),
            ..Default::default()
        },
        "logs" => HeadlessViewOptions {
            tab: ActiveTab::Tracker,
            log_open: true,
            ..Default::default()
        },
        _ => {
            return Err(format!(
                "unknown --view '{view}' (valid: {})",
                ALL_VIEWS.join(", ")
            ));
        }
    };

    if let Some(v) = cli.inspector {
        opts.inspector_open = v;
    }
    if let Some(v) = cli.logs {
        opts.log_open = v;
    }
    if cli.autoplay {
        opts.autoplay_active = true;
    }
    if let Some(modal) = cli.modal {
        opts.modal = Some(modal);
    }
    if let Some(arch) = cli.twin_archetype {
        opts.twin_archetype = arch;
    }
    if cli.search.is_some() {
        opts.search_query = cli.search.clone();
    }
    if cli.select.is_some() {
        opts.selected_scenario = cli.select.clone();
    }
    Ok(opts)
}

fn dump_accesskit_tree(out: &mut impl Write, node: Node<'_>, depth: usize) -> io::Result<()> {
    let indent = "  ".repeat(depth);
    let role = format!("{:?}", node.role());
    let label = node.label().map(|s| format!(" {s:?}")).unwrap_or_default();
    let val = node.value().map(|s| format!(" val={s:?}")).unwrap_or_default();
    let bounds = node
        .raw_bounds()
        .map(|r| {
            format!(
                " [x={:.0}..{:.0}, y={:.0}..{:.0}, w={:.0}, h={:.0}]",
                r.x0,
                r.x1,
                r.y0,
                r.y1,
                r.x1 - r.x0,
                r.y1 - r.y0
            )
        })
        .unwrap_or_default();
    if !label.is_empty() || !val.is_empty() || depth <= 1 {
        writeln!(out, "{indent}{role}{label}{val}{bounds}")?;
    }
    for child in node.query_all(by().recursive(false)) {
        dump_accesskit_tree(out, child, depth + 1)?;
    }
    Ok(())
}

fn find_widget<'t, 'n>(harness: &'n Harness<'t, KovaaksApp>, label: &'t str) -> Option<Node<'t>>
where
    'n: 't,
{
    harness
        .query_all_by_label(label)
        .next()
        .or_else(|| harness.query_all_by_label_contains(label).next())
}

fn save_rendered_frame(
    harness: &mut Harness<'_, KovaaksApp>,
    out_path: &Path,
) -> Result<(u32, u32), String> {
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("failed creating {}: {e}", parent.display()))?;
    }
    let image = harness
        .render()
        .map_err(|e| format!("wgpu render failed: {e}"))?;
    let dims = image.dimensions();
    image
        .save(out_path)
        .map_err(|e| format!("failed saving PNG to {}: {e}", out_path.display()))?;
    Ok(dims)
}

fn run(cli: CliArgs) -> Result<(), String> {
    let scratch = TempDir::new().map_err(|e| format!("failed creating temp dir: {e}"))?;
    let mut app = match &cli.data_dir {
        Some(dir) => KovaaksApp::new_headless_from_data_dir(dir, scratch.path())?,
        None => KovaaksApp::new_headless_demo(scratch.path()),
    };

    let views: Vec<(&str, PathBuf)> = if cli.all {
        ALL_VIEWS
            .iter()
            .map(|&v| (v, cli.out_dir.join(format!("{v}.png"))))
            .collect()
    } else {
        let out_path = cli
            .out
            .clone()
            .unwrap_or_else(|| cli.out_dir.join(format!("{}.png", cli.view)));
        vec![(cli.view.as_str(), out_path)]
    };

    // Apply initial preset before constructing the Harness so frame 0 renders the requested view.
    let first_opts = preset_options(views[0].0, &cli)?;
    app.apply_headless_view(&first_opts);

    let debug_boxes = cli.debug_boxes;
    let mut theme_applied = false;
    let mut harness = Harness::builder()
        .with_size(cli.size)
        .with_pixels_per_point(cli.ppp)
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
        );

    for (idx, (view_name, out_path)) in views.iter().enumerate() {
        if idx > 0 {
            let opts = preset_options(view_name, &cli)?;
            harness.state_mut().apply_headless_view(&opts);
        }
        harness.run_steps(cli.steps);

        if !cli.all {
            for label in &cli.clicks {
                let target = find_widget(&harness, label)
                    .ok_or_else(|| format!("--click target not found: {label:?}"))?;
                target.simulate_click();
                harness.run_steps(2);
            }
            if let Some(ref label) = cli.hover {
                let target = find_widget(&harness, label)
                    .ok_or_else(|| format!("--hover target not found: {label:?}"))?;
                target.hover();
                harness.run_steps(3);
            }
        }

        let (w, h) = save_rendered_frame(&mut harness, out_path)?;
        let mut stdout = io::stdout().lock();
        let _ = writeln!(
            stdout,
            "Rendered {view_name:<12} -> {} ({w}x{h}px @ {:.2}x)",
            out_path.display(),
            cli.ppp
        );

        if cli.dump_tree {
            let _ = writeln!(stdout, "=== AccessKit tree ({view_name}) ===");
            let _ = dump_accesskit_tree(&mut stdout, harness.node(), 0);
        }
    }

    harness.state_mut().shutdown_background();
    Ok(())
}

fn main() -> ExitCode {
    match parse_args() {
        Ok(None) => ExitCode::SUCCESS,
        Ok(Some(cli)) => match run(cli) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("ui_snap error: {err}");
                ExitCode::FAILURE
            }
        },
        Err(err) => {
            eprintln!("ui_snap argument error: {err}");
            ExitCode::FAILURE
        }
    }
}
