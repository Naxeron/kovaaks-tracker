# Development and releases

## Source checkout & building

Install a recent Rust toolchain (`rustup` or your OS package manager).

On Linux, ensure OpenGL/X11/Wayland/D-Bus development headers are installed (on Debian/Ubuntu: `libx11-dev libxkbcommon-dev libwayland-dev libgl1-mesa-dev libdbus-1-dev pkg-config`; on Arch Linux these ship with standard `xorg`/`wayland`/`mesa`/`dbus` packages).

```bash
git clone https://github.com/Naxeron/kovaaks-tracker.git
cd kovaaks-tracker
cargo run --release
```

Pass `--debug` (or set `KOVAAKS_DEBUG=1`) for verbose debug logging. Set `KOVAAKS_DATA_DIR=/path/to/dir` to isolate data/config/cache paths during development.

## Layout

```text
Cargo.toml                Rust desktop application & headless scenario-publisher manifest
src/
  main.rs                 Desktop binary entry point and native window launch
  bin/scenario_publisher.rs Headless CI dataset publisher CLI (builds with --no-default-features)
  lib.rs                  Library root (feature-gated `app` desktop modules + headless core)
  http.rs                 Shared HTTP/2 client, retry/429 handling, accurate entry count helper
  publisher.rs            Sharded scenario discovery, counting, history merging, and GitHub release publisher
  api.rs                  Desktop KovaaKs HTTP API, streaming gzip-JSON decoders, zombie checks
  config.rs               data/config.json loading, legacy migration, atomic saves
  constants.rs            Shared constants, URLs, column metadata, estimation curves
  credentials.rs          Native OS keyring integration (KovaaKsTracker)
  db.rs                   Bundled SQLite WAL cache (data/cache.sqlite)
  eval.rs                 Headless offline Potential formula evaluator and optimizer CLI
  formula_expr.rs         Sandboxed custom Potential formula expression compiler
  logging.rs              File + ring-buffer logger and RSS/peak memory diagnostics
  paths.rs                Runtime data/ resolution and platform Steam stats defaults
  potential.rs            Potential score model, capture odds, and calibration
  rate_limit.rs           Shared 429 cooldown and rolling-window request pacing across workers
  scoring.rs              Rank percentiles, popularity trends, sorting, global points
  stats.rs                Incremental KovaaK's CSV stats parser
  table.rs                Headless table view model, filtering, sorting, global stats
  twin.rs                 Aimer Twin & Aiming DNA similarity engine
  worker.rs               Background refresh, native OS file watcher, auto-sync, rank lookup
  ui/                     egui dark theme, virtualized table, analytics, twin tab, modals, log drawer
tests/
  core_tests.rs           Desktop app unit & integration tests (isolated temp dirs)
  publisher_tests.rs      Headless scenario-publisher integration tests (no GUI/SQLite deps)
.github/workflows/        CI tests, Linux/Windows release binary builds, scenario publishing
data/                     Local settings, logs, SQLite cache (not committed)
target/                   Cargo build output (not committed)
```

## Testing

Run the full Rust test suite (all tests use `tempfile::TempDir` and never touch `data/` or the OS keychain):

```bash
cargo test
```

Verify the headless CI dataset publisher compiles and passes tests without desktop GUI/SQLite dependencies:

```bash
cargo test --no-default-features
```

Run the headless UI rendering and interaction test suite (`egui_kittest` + `wgpu`):

```bash
cargo test --locked --features ui-snap --test ui_snap_tests
```

## Screenshots

The README screenshots under `docs/assets/` are rendered headlessly from a deterministic demo fixture (`1440x860 @ 1.25x` HiDPI) via `examples/ui_snap.rs`:

```bash
cargo run --locked --features ui-snap --example ui_snap -- --readme
```

The **Update README Screenshots** workflow (`.github/workflows/update_screenshots.yml`) runs this command automatically on pushes to `main` touching UI/theme/snapshot code (or via manual `workflow_dispatch`) using Mesa Lavapipe software Vulkan and commits updated PNGs back to `main` only when rendered pixels change.

## Releases

The **Build Application** workflow (`.github/workflows/application_release.yml`) runs `cargo test --locked` and builds optimized `--release` binaries on both `ubuntu-latest` and `windows-latest`:

- **Rolling nightly preview (`nightly` prerelease):** Automatically updated in place on pushes to `main` touching application files (or via manual `workflow_dispatch`), keeping `Latest` pointed at the last stable release.
- **Tagged releases (`v3.0.0`, etc.):** Publishing a GitHub release (other than `scenario-data` or `nightly`) automatically builds and attaches `kovaaks-tracker-linux-x86_64.tar.gz` and `kovaaks-tracker-windows-x86_64.zip`.

## Scenario data

The tracker streams `scenarios.json.gz` and `scenarios_history.json.gz` from the
[Scenario data prerelease](https://github.com/Naxeron/kovaaks-tracker/releases/tag/scenario-data)
directly into SQLite (`data/cache.sqlite`) without holding the full uncompressed JSON documents in memory.

The scheduled `.github/workflows/fetch_scenarios.yml` workflow refreshes those two assets in place every 2 hours using a 3-stage sharded pipeline (`discover` -> 8 parallel `count-shard` matrix runners -> `merge` + `publish`) so full 50k+ accurate count refreshes complete in ~1 hour well inside GitHub Actions' 6-hour job limit.

For empirically verified details on KovaaK's cross-endpoint entry-count discrepancies, the Global Leaderboard points formula (`total - rank + 1`), batch snapshot lag, and `/user/scenario/total-play` quirks, see [docs/KOVAAKS_API_QUIRKS.md](KOVAAKS_API_QUIRKS.md).

To generate datasets locally while preserving prior published history:

```bash
cargo run --release --no-default-features --bin scenario-publisher -- bootstrap --repo Naxeron/kovaaks-tracker --output-dir data
cargo run --release --no-default-features --bin scenario-publisher -- fetch --min-entries 10 --output-dir data
```
