//! Headless PNG snapshot, interactive probing & layout/cursor audit CLI for KovaaK's Scenario Tracker.
//!
//! Renders any tab, modal, side panel, viewport size, or interactive state directly to PNGs
//! using `egui_kittest` + headless `wgpu` — zero OS windows, zero manual screenshotting.
//!
//! Examples:
//!   cargo run --features ui-snap --example ui_snap -- --all
//!   cargo run --features ui-snap --example ui_snap -- --all --audit --no-png
//!   cargo run --features ui-snap --example ui_snap -- --view twin-friends --probe RiddBTW --no-png
//!   cargo run --features ui-snap --example ui_snap -- --view tracker --right-click Potential --out target/ui_snap/col_menu.png
//!   cargo run --features ui-snap --example ui_snap -- --view tracker --data-dir data --out target/ui_snap/real_tracker.png

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use egui::{Key, Pos2, Vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::{Node, Queryable, by};
use kovaaks_tracker::ui::benchmarks::BenchmarkSubTab;
use kovaaks_tracker::ui::headless::{HeadlessModal, HeadlessViewOptions};
use kovaaks_tracker::ui::twin::{FriendArchetype, TwinSourceTab};
use kovaaks_tracker::ui::ui_probe::{
    UiStateSummary, audit_clickable_surfaces, click_pos, cursor_icon, double_click_pos, find_node,
    hover_pos, parse_egui_key, press_key, probe_rect_cursors, right_click_pos, scroll_at,
    type_text_at,
};
use kovaaks_tracker::ui::{ActiveTab, KovaaksApp};
use tempfile::TempDir;

#[derive(Debug, Clone)]
enum CliAction {
    ClickLabel(String),
    ClickPos(Pos2),
    DoubleClickLabel(String),
    DoubleClickPos(Pos2),
    RightClickLabel(String),
    RightClickPos(Pos2),
    HoverLabel(String),
    HoverPos(Pos2),
    TypeInto { target: Option<String>, text: String },
    PressKey(Key),
    Scroll(Vec2),
    ProbeLabel(String),
}

struct CliArgs {
    all: bool,
    readme: bool,
    view: String,
    size: Vec2,
    size_explicit: bool,
    ppp: f32,
    ppp_explicit: bool,
    out: Option<PathBuf>,
    out_dir: PathBuf,
    out_dir_explicit: bool,
    data_dir: Option<PathBuf>,
    inspector: Option<bool>,
    logs: Option<bool>,
    autoplay: bool,
    modal: Option<HeadlessModal>,
    twin_archetype: Option<FriendArchetype>,
    search: Option<String>,
    select: Option<String>,
    actions: Vec<CliAction>,
    debug_boxes: bool,
    dump_tree: bool,
    audit: bool,
    fail_on_audit: bool,
    no_png: bool,
    steps: usize,
}

impl Default for CliArgs {
    fn default() -> Self {
        Self {
            all: false,
            readme: false,
            view: "tracker".to_string(),
            size: Vec2::new(1200.0, 800.0),
            size_explicit: false,
            ppp: 1.0,
            ppp_explicit: false,
            out: None,
            out_dir: PathBuf::from("target/ui_snap"),
            out_dir_explicit: false,
            data_dir: None,
            inspector: None,
            logs: None,
            autoplay: false,
            modal: None,
            twin_archetype: None,
            search: None,
            select: None,
            actions: Vec::new(),
            debug_boxes: false,
            dump_tree: false,
            audit: false,
            fail_on_audit: false,
            no_png: false,
            steps: 3,
        }
    }
}

/// Canonical screenshot suite rendered by `--readme` (view preset, output filename).
const README_VIEWS: &[(&str, &str)] = &[
    ("inspector", "screenshot_tracker.png"),
    ("analytics", "screenshot_analytics.png"),
    ("twin-friends", "screenshot_twin.png"),
    ("benchmarks", "screenshot_benchmarks.png"),
];

const README_DEFAULT_SIZE: Vec2 = Vec2::new(1440.0, 860.0);
const README_DEFAULT_PPP: f32 = 1.25;

const ALL_VIEWS: &[&str] = &[
    "tracker",
    "inspector",
    "analytics",
    "twin-friends",
    "twin-global",
    "benchmarks",
    "benchmarks-potential",
    "benchmarks-easy-wins",
    "benchmarks-history",
    "benchmarks-radar",
    "settings",
    "login",
    "columns",
    "logs",
];

fn print_usage() {
    eprintln!(
        "\
Headless UI snapshot, interaction & cursor audit tool for KovaaK's Scenario Tracker (egui_kittest)

USAGE:
  cargo run --features ui-snap --example ui_snap -- [OPTIONS]

PRESET VIEWS (--view <name> | --all):
  tracker         Main Tracker table & filter bars (default)
  inspector       Tracker tab with right-hand Potential Inspector open
  analytics       Climb Analytics & Calibration dashboard
  twin-friends    Aimer Twin Finder (Friends sub-view)
  twin-global     Aimer Twin Finder (Global sub-view)
  benchmarks      Benchmarks tab (Interactive Sheet)
  benchmarks-potential Benchmarks tab (Benchmark Potential queue)
  benchmarks-easy-wins Benchmarks tab (Easy Wins & Total Potential ranking)
  benchmarks-history   Benchmarks tab (Live Local-CSV Rank History)
  benchmarks-radar     Benchmarks tab (Radar & Subcategory Balance)
  settings        Settings modal over Tracker
  login           Login modal over Tracker
  columns         Column-visibility right-click picker over Tracker
  logs            Collapsible footer logs drawer expanded

VIEW & OUTPUT OPTIONS:
  --all                     Render/audit all preset views in one pass
  --readme                  Render the polished README screenshot gallery (defaults: docs/assets, 1440x860 @ 1.25x)
  --view <NAME>             Preset view to render (default: tracker)
  --size <W>x<H>            Viewport logical size (default: 1200x800)
  --ppp <FLOAT>             Pixels per point / HiDPI scale (default: 1.0)
  --out <FILE.png>          Output PNG path (single-view mode)
  --out-dir <DIR>           Output directory (default: target/ui_snap)
  --data-dir <DIR>          Read-only data directory (e.g. data/) instead of demo fixture
  --no-png                  Skip wgpu PNG rendering (fast CPU-only probing/auditing)
  --inspector               Force right-hand Potential Inspector open
  --logs                    Force footer log drawer open
  --autoplay                Enable Smart Autoplay banner state
  --modal <NAME>            Open modal/popup: login | settings | columns
  --twin-archetype <NAME>   Friend twin archetype: exact | aimdna | nemesis
  --search <TEXT>           Set Tracker search box text
  --select <SCENARIO>       Select scenario by exact name or substring

INTERACTIVE ACTIONS (executed in CLI order; label supports #N suffix for duplicates):
  --click <LABEL>           Left-click a widget by label/value text
  --click-pos <X,Y>         Left-click at exact logical coordinates
  --double-click <LABEL>    Double-click a widget by label/value text
  --double-click-pos <X,Y>  Double-click at exact logical coordinates
  --right-click <LABEL>     Right-click a widget by label/value text (opens context menus)
  --right-click-pos <X,Y>   Right-click at exact logical coordinates
  --hover <LABEL>           Hover a widget by label/value text & print cursor icon
  --hover-pos <X,Y>         Hover exact logical coordinates & print cursor icon
  --type <LABEL>=<TEXT>     Click target widget and type text (or plain <TEXT> into focused input)
  --key <KEY>               Press key (Escape, Enter, Tab, ArrowDown, etc.)
  --scroll <DY|DX,DY>       Scroll mouse wheel at last pointer position (or viewport center)
  --probe <LABEL>           Multi-point cursor probe across widget rect + below+2px

INSPECTION & AUDITING:
  --audit                   Audit clickable surfaces for click-stealing labels & stray Text cursors
  --fail-on-audit           Exit with status 1 if --audit detects any issues
  --debug-boxes             Draw egui interactive/layout debug bounding overlays
  --dump-tree               Print AccessKit widget tree + bounding rects to stdout
  --steps <N>               Extra frames to settle layout before capture (default: 3)
  -h, --help                Show this help"
    );
}

fn parse_size(raw: &str) -> Result<Vec2, String> {
    let lower = raw.to_ascii_lowercase();
    let Some((w_str, h_str)) = lower.split_once('x') else {
        return Err(format!(
            "invalid --size '{raw}', expected WxH (e.g. 1200x800)"
        ));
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

fn parse_pos(flag: &str, raw: &str) -> Result<Pos2, String> {
    let Some((x_str, y_str)) = raw.split_once(',') else {
        return Err(format!("invalid {flag} '{raw}', expected X,Y (e.g. 200,440)"));
    };
    let x: f32 = x_str
        .trim()
        .parse()
        .map_err(|_| format!("invalid x in {flag} '{raw}'"))?;
    let y: f32 = y_str
        .trim()
        .parse()
        .map_err(|_| format!("invalid y in {flag} '{raw}'"))?;
    Ok(Pos2::new(x, y))
}

fn parse_scroll(raw: &str) -> Result<Vec2, String> {
    if let Some((dx_str, dy_str)) = raw.split_once(',') {
        let dx: f32 = dx_str
            .trim()
            .parse()
            .map_err(|_| format!("invalid dx in --scroll '{raw}'"))?;
        let dy: f32 = dy_str
            .trim()
            .parse()
            .map_err(|_| format!("invalid dy in --scroll '{raw}'"))?;
        Ok(Vec2::new(dx, dy))
    } else {
        let dy: f32 = raw
            .trim()
            .parse()
            .map_err(|_| format!("invalid dy in --scroll '{raw}'"))?;
        Ok(Vec2::new(0.0, dy))
    }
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
        let next_val =
            |flag: &str, iter: &mut std::iter::Skip<std::env::Args>| -> Result<String, String> {
                iter.next()
                    .ok_or_else(|| format!("missing value for {flag}"))
            };
        match arg.as_str() {
            "-h" | "--help" => {
                print_usage();
                return Ok(None);
            }
            "--all" => cli.all = true,
            "--readme" => cli.readme = true,
            "--view" => cli.view = next_val("--view", &mut it)?,
            "--size" => {
                cli.size = parse_size(&next_val("--size", &mut it)?)?;
                cli.size_explicit = true;
            }
            "--ppp" => {
                let raw = next_val("--ppp", &mut it)?;
                let ppp: f32 = raw
                    .parse()
                    .map_err(|_| format!("invalid --ppp '{raw}'"))?;
                if !(0.5..=4.0).contains(&ppp) {
                    return Err(format!("--ppp '{raw}' must be within 0.5..=4.0"));
                }
                cli.ppp = ppp;
                cli.ppp_explicit = true;
            }
            "--out" => cli.out = Some(PathBuf::from(next_val("--out", &mut it)?)),
            "--out-dir" => {
                cli.out_dir = PathBuf::from(next_val("--out-dir", &mut it)?);
                cli.out_dir_explicit = true;
            }
            "--data-dir" => cli.data_dir = Some(PathBuf::from(next_val("--data-dir", &mut it)?)),
            "--inspector" => cli.inspector = Some(true),
            "--logs" => cli.logs = Some(true),
            "--autoplay" => cli.autoplay = true,
            "--modal" => cli.modal = Some(parse_modal(&next_val("--modal", &mut it)?)?),
            "--twin-archetype" => {
                cli.twin_archetype =
                    Some(parse_archetype(&next_val("--twin-archetype", &mut it)?)?)
            }
            "--search" => cli.search = Some(next_val("--search", &mut it)?),
            "--select" => cli.select = Some(next_val("--select", &mut it)?),
            "--click" => cli
                .actions
                .push(CliAction::ClickLabel(next_val("--click", &mut it)?)),
            "--click-pos" => cli.actions.push(CliAction::ClickPos(parse_pos(
                "--click-pos",
                &next_val("--click-pos", &mut it)?,
            )?)),
            "--double-click" => cli.actions.push(CliAction::DoubleClickLabel(next_val(
                "--double-click",
                &mut it,
            )?)),
            "--double-click-pos" => cli.actions.push(CliAction::DoubleClickPos(parse_pos(
                "--double-click-pos",
                &next_val("--double-click-pos", &mut it)?,
            )?)),
            "--right-click" => cli.actions.push(CliAction::RightClickLabel(next_val(
                "--right-click",
                &mut it,
            )?)),
            "--right-click-pos" => cli.actions.push(CliAction::RightClickPos(parse_pos(
                "--right-click-pos",
                &next_val("--right-click-pos", &mut it)?,
            )?)),
            "--hover" => cli
                .actions
                .push(CliAction::HoverLabel(next_val("--hover", &mut it)?)),
            "--hover-pos" => cli.actions.push(CliAction::HoverPos(parse_pos(
                "--hover-pos",
                &next_val("--hover-pos", &mut it)?,
            )?)),
            "--type" => {
                let raw = next_val("--type", &mut it)?;
                let action = match raw.split_once('=') {
                    Some((target, text)) if !target.is_empty() => CliAction::TypeInto {
                        target: Some(target.to_owned()),
                        text: text.to_owned(),
                    },
                    _ => CliAction::TypeInto {
                        target: None,
                        text: raw,
                    },
                };
                cli.actions.push(action);
            }
            "--key" => cli
                .actions
                .push(CliAction::PressKey(parse_egui_key(&next_val(
                    "--key", &mut it,
                )?)?)),
            "--scroll" => cli
                .actions
                .push(CliAction::Scroll(parse_scroll(&next_val(
                    "--scroll", &mut it,
                )?)?)),
            "--probe" => cli
                .actions
                .push(CliAction::ProbeLabel(next_val("--probe", &mut it)?)),
            "--audit" => cli.audit = true,
            "--fail-on-audit" => {
                cli.audit = true;
                cli.fail_on_audit = true;
            }
            "--no-png" => cli.no_png = true,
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
    if cli.readme {
        if !cli.out_dir_explicit {
            cli.out_dir = PathBuf::from("docs/assets");
        }
        if !cli.size_explicit {
            cli.size = README_DEFAULT_SIZE;
        }
        if !cli.ppp_explicit {
            cli.ppp = README_DEFAULT_PPP;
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
        "benchmarks" | "benchmarks-sheet" => HeadlessViewOptions {
            tab: ActiveTab::Benchmarks,
            benchmark_sub_tab: BenchmarkSubTab::Sheet,
            ..Default::default()
        },
        "benchmarks-potential" => HeadlessViewOptions {
            tab: ActiveTab::Benchmarks,
            benchmark_sub_tab: BenchmarkSubTab::Potential,
            ..Default::default()
        },
        "benchmarks-easy-wins" => HeadlessViewOptions {
            tab: ActiveTab::Benchmarks,
            benchmark_sub_tab: BenchmarkSubTab::EasyWins,
            ..Default::default()
        },
        "benchmarks-history" => HeadlessViewOptions {
            tab: ActiveTab::Benchmarks,
            benchmark_sub_tab: BenchmarkSubTab::History,
            ..Default::default()
        },
        "benchmarks-radar" => HeadlessViewOptions {
            tab: ActiveTab::Benchmarks,
            benchmark_sub_tab: BenchmarkSubTab::Radar,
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
    let val = node
        .value()
        .map(|s| format!(" val={s:?}"))
        .unwrap_or_default();
    let click_flag = if node.is_clickable() { " [click]" } else { "" };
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
        writeln!(out, "{indent}{role}{label}{val}{click_flag}{bounds}")?;
    }
    for child in node.query_all(by().recursive(false)) {
        dump_accesskit_tree(out, child, depth + 1)?;
    }
    Ok(())
}

fn save_rendered_frame(
    harness: &mut Harness<'_, KovaaksApp>,
    out_path: &Path,
    scratch_dir: &Path,
) -> Result<((u32, u32), bool), String> {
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
    let tmp_path = scratch_dir.join("rendered_frame.png");
    image
        .save(&tmp_path)
        .map_err(|e| format!("failed encoding PNG to {}: {e}", tmp_path.display()))?;
    let new_bytes = std::fs::read(&tmp_path)
        .map_err(|e| format!("failed reading encoded PNG {}: {e}", tmp_path.display()))?;
    if std::fs::read(out_path).ok().as_deref() == Some(new_bytes.as_slice()) {
        return Ok((dims, false));
    }
    std::fs::write(out_path, &new_bytes)
        .map_err(|e| format!("failed saving PNG to {}: {e}", out_path.display()))?;
    Ok((dims, true))
}

fn run_actions(
    harness: &mut Harness<'_, KovaaksApp>,
    actions: &[CliAction],
    stdout: &mut impl Write,
) -> Result<(), String> {
    let mut last_pos = harness.ctx.screen_rect().center();

    for action in actions {
        let before = UiStateSummary::capture(harness.state());
        match action {
            CliAction::ClickLabel(label) => {
                let node = find_node(harness, label)
                    .ok_or_else(|| format!("--click target not found: {label:?}"))?;
                let pos = node.rect.center();
                last_pos = pos;
                let cur = hover_pos(harness, pos, 2);
                click_pos(harness, pos);
                let diffs = before.diff(&UiStateSummary::capture(harness.state()));
                let _ = writeln!(
                    stdout,
                    "Action click {:?} ({}) @ ({:.1},{:.1}) cursor={:?} changes={:?}",
                    label,
                    node.display_name(),
                    pos.x,
                    pos.y,
                    cur,
                    diffs
                );
            }
            CliAction::ClickPos(pos) => {
                last_pos = *pos;
                let cur = hover_pos(harness, *pos, 2);
                click_pos(harness, *pos);
                let diffs = before.diff(&UiStateSummary::capture(harness.state()));
                let _ = writeln!(
                    stdout,
                    "Action click-pos ({:.1},{:.1}) cursor={:?} changes={:?}",
                    pos.x, pos.y, cur, diffs
                );
            }
            CliAction::DoubleClickLabel(label) => {
                let node = find_node(harness, label)
                    .ok_or_else(|| format!("--double-click target not found: {label:?}"))?;
                let pos = node.rect.center();
                last_pos = pos;
                let cur = hover_pos(harness, pos, 2);
                double_click_pos(harness, pos);
                let diffs = before.diff(&UiStateSummary::capture(harness.state()));
                let _ = writeln!(
                    stdout,
                    "Action double-click {:?} @ ({:.1},{:.1}) cursor={:?} changes={:?}",
                    label, pos.x, pos.y, cur, diffs
                );
            }
            CliAction::DoubleClickPos(pos) => {
                last_pos = *pos;
                let cur = hover_pos(harness, *pos, 2);
                double_click_pos(harness, *pos);
                let diffs = before.diff(&UiStateSummary::capture(harness.state()));
                let _ = writeln!(
                    stdout,
                    "Action double-click-pos ({:.1},{:.1}) cursor={:?} changes={:?}",
                    pos.x, pos.y, cur, diffs
                );
            }
            CliAction::RightClickLabel(label) => {
                let node = find_node(harness, label)
                    .ok_or_else(|| format!("--right-click target not found: {label:?}"))?;
                let pos = node.rect.center();
                last_pos = pos;
                let cur = hover_pos(harness, pos, 2);
                right_click_pos(harness, pos);
                let diffs = before.diff(&UiStateSummary::capture(harness.state()));
                let _ = writeln!(
                    stdout,
                    "Action right-click {:?} @ ({:.1},{:.1}) cursor={:?} changes={:?}",
                    label, pos.x, pos.y, cur, diffs
                );
            }
            CliAction::RightClickPos(pos) => {
                last_pos = *pos;
                let cur = hover_pos(harness, *pos, 2);
                right_click_pos(harness, *pos);
                let diffs = before.diff(&UiStateSummary::capture(harness.state()));
                let _ = writeln!(
                    stdout,
                    "Action right-click-pos ({:.1},{:.1}) cursor={:?} changes={:?}",
                    pos.x, pos.y, cur, diffs
                );
            }
            CliAction::HoverLabel(label) => {
                let node = find_node(harness, label)
                    .ok_or_else(|| format!("--hover target not found: {label:?}"))?;
                let pos = node.rect.center();
                last_pos = pos;
                let cur = hover_pos(harness, pos, 3);
                let _ = writeln!(
                    stdout,
                    "Action hover {:?} ({}) @ ({:.1},{:.1}) rect=[x={:.0}..{:.0}, y={:.0}..{:.0}] cursor={:?}",
                    label,
                    node.display_name(),
                    pos.x,
                    pos.y,
                    node.rect.left(),
                    node.rect.right(),
                    node.rect.top(),
                    node.rect.bottom(),
                    cur
                );
            }
            CliAction::HoverPos(pos) => {
                last_pos = *pos;
                let cur = hover_pos(harness, *pos, 3);
                let _ = writeln!(
                    stdout,
                    "Action hover-pos ({:.1},{:.1}) cursor={:?}",
                    pos.x, pos.y, cur
                );
            }
            CliAction::TypeInto { target, text } => {
                if let Some(label) = target {
                    let node = find_node(harness, label)
                        .ok_or_else(|| format!("--type target not found: {label:?}"))?;
                    let pos = node.rect.center();
                    last_pos = pos;
                    type_text_at(harness, pos, text);
                } else {
                    harness
                        .input_mut()
                        .events
                        .push(egui::Event::Text(text.clone()));
                    harness.run_steps(2);
                }
                let diffs = before.diff(&UiStateSummary::capture(harness.state()));
                let _ = writeln!(
                    stdout,
                    "Action type target={:?} text={:?} cursor={:?} changes={:?}",
                    target,
                    text,
                    cursor_icon(harness),
                    diffs
                );
            }
            CliAction::PressKey(key) => {
                press_key(harness, *key);
                let diffs = before.diff(&UiStateSummary::capture(harness.state()));
                let _ = writeln!(stdout, "Action key {:?} changes={:?}", key, diffs);
            }
            CliAction::Scroll(delta) => {
                scroll_at(harness, last_pos, *delta);
                let _ = writeln!(
                    stdout,
                    "Action scroll ({:.1},{:.1}) @ ({:.1},{:.1})",
                    delta.x, delta.y, last_pos.x, last_pos.y
                );
            }
            CliAction::ProbeLabel(label) => {
                let node = find_node(harness, label)
                    .ok_or_else(|| format!("--probe target not found: {label:?}"))?;
                let samples = probe_rect_cursors(harness, node.rect);
                let _ = writeln!(
                    stdout,
                    "Probe {:?} ({}) [x={:.0}..{:.0}, y={:.0}..{:.0}, click={}]:",
                    label,
                    node.display_name(),
                    node.rect.left(),
                    node.rect.right(),
                    node.rect.top(),
                    node.rect.bottom(),
                    node.clickable
                );
                for s in &samples {
                    let _ = writeln!(
                        stdout,
                        "  {:<12} ({:>5.1},{:>5.1}) -> {:?}",
                        s.name, s.pos.x, s.pos.y, s.cursor
                    );
                }
                if let Some(last) = samples.last() {
                    last_pos = last.pos;
                }
            }
        }
    }
    Ok(())
}

fn run(cli: CliArgs) -> Result<(), String> {
    let scratch = TempDir::new().map_err(|e| format!("failed creating temp dir: {e}"))?;
    let mut app = match &cli.data_dir {
        Some(dir) => KovaaksApp::new_headless_from_data_dir(dir, scratch.path())?,
        None => {
            let mut demo = KovaaksApp::new_headless_demo(scratch.path());
            if cli.readme {
                demo.apply_readme_polish();
            }
            demo
        }
    };

    let views: Vec<(&str, PathBuf)> = if cli.readme {
        README_VIEWS
            .iter()
            .map(|&(view, filename)| (view, cli.out_dir.join(filename)))
            .collect()
    } else if cli.all {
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
    let mut builder = Harness::builder()
        .with_size(cli.size)
        .with_pixels_per_point(cli.ppp)
        .with_max_steps(8);
    if !cli.no_png {
        builder = builder.wgpu();
    }
    let mut harness = builder.build_state(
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

    let mut total_audit_issues = 0usize;

    for (idx, (view_name, out_path)) in views.iter().enumerate() {
        if idx > 0 {
            let opts = preset_options(view_name, &cli)?;
            harness.state_mut().apply_headless_view(&opts);
        }
        harness.run_steps(cli.steps);

        if !cli.all && !cli.readme && !cli.actions.is_empty() {
            let mut stdout = io::stdout().lock();
            run_actions(&mut harness, &cli.actions, &mut stdout)?;
        }

        if cli.audit {
            let issues = audit_clickable_surfaces(&mut harness);
            total_audit_issues += issues.len();
            let mut stdout = io::stdout().lock();
            if issues.is_empty() {
                let _ = writeln!(stdout, "Audit {view_name:<12} -> OK (0 issues)");
            } else {
                let _ = writeln!(
                    stdout,
                    "Audit {view_name:<12} -> {} issue(s):",
                    issues.len()
                );
                for issue in &issues {
                    let _ = writeln!(stdout, "  {issue}");
                }
            }
        }

        if !cli.no_png {
            let ((w, h), changed) = save_rendered_frame(&mut harness, out_path, scratch.path())?;
            let status = if changed { "Rendered" } else { "Unchanged" };
            let mut stdout = io::stdout().lock();
            let _ = writeln!(
                stdout,
                "{status:<9} {view_name:<12} -> {} ({w}x{h}px @ {:.2}x)",
                out_path.display(),
                cli.ppp
            );
        }

        if cli.dump_tree {
            let mut stdout = io::stdout().lock();
            let _ = writeln!(stdout, "=== AccessKit tree ({view_name}) ===");
            let _ = dump_accesskit_tree(&mut stdout, harness.node(), 0);
        }
    }

    harness.state_mut().shutdown_background();

    if cli.fail_on_audit && total_audit_issues > 0 {
        return Err(format!(
            "interaction audit failed with {total_audit_issues} issue(s)"
        ));
    }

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
