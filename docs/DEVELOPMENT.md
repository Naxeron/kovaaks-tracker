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
Cargo.toml                Rust desktop application manifest
src/
  main.rs                 Binary entry point and native window launch
  lib.rs                  Library root
  api.rs                  KovaaKs HTTP API, streaming gzip-JSON decoders, zombie checks
  config.rs               data/config.json loading, legacy migration, atomic saves
  constants.rs            Shared constants, URLs, column metadata, estimation curves
  credentials.rs          Native OS keyring integration (KovaaKsTracker)
  db.rs                   Bundled SQLite WAL cache (data/cache.sqlite)
  logging.rs              File + ring-buffer logger and RSS/peak memory diagnostics
  paths.rs                Runtime data/ resolution and platform Steam stats defaults
  rate_limit.rs           Shared 429 cooldown and request pacing across workers
  scoring.rs              Potential priority, rank percentiles, popularity trends, sorting
  stats.rs                Incremental KovaaK's CSV stats parser
  table.rs                Headless table view model, filtering, sorting, global stats
  worker.rs               Background refresh, native OS file watcher, auto-sync, rank lookup
  ui/                     egui dark theme, virtualized table, modals, log drawer
tests/
  core_tests.rs           Rust unit & integration tests (isolated temp dirs)
  test_*.py               Python tests for the CI scenario-dataset publisher scripts
scripts/                  GitHub Actions dataset publisher (fetch_scenarios.py, publish_scenarios.py)
kovaaks/                  Minimal Python API/rate-limit helpers imported by scripts/fetch_scenarios.py
.github/workflows/        CI tests, Linux/Windows release binary builds, scenario publishing
data/                     Local settings, logs, SQLite cache (not committed)
target/                   Cargo build output (not committed)
```

## Testing

Run the Rust test suite (all tests use `tempfile::TempDir` and never touch `data/` or the OS keychain):

```bash
cargo test
```

Run the Python test suite for the GitHub Actions scenario dataset publisher scripts:

```bash
python -m pip install -r requirements/dev.txt
python -m pytest -q
```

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
python scripts/publish_scenarios.py bootstrap --repo Naxeron/kovaaks-tracker --output-dir data
python scripts/fetch_scenarios.py --min-entries 10 --output-dir data
```
