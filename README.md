# ⌖ KovaaKs Scenario Tracker

A native desktop tracker for KovaaKs written in Rust (`egui` + `SQLite`). Built for rank farming, sniping friends, and optimizing your practice with a tiny memory footprint alongside the game.

![KovaaKs Scenario Tracker — Tracker & Scenario Inspector](docs/assets/screenshot_tracker.png)

| Climb Analytics & Calibration | Aiming DNA & Aimer Twin | Benchmarks |
| :---: | :---: | :---: |
| ![Climb Analytics](docs/assets/screenshot_analytics.png) | ![Aimer Twin](docs/assets/screenshot_twin.png) | ![Benchmarks](docs/assets/screenshot_benchmarks.png) |

## Features

- **Rank Tracking** — Live updates via KovaaKs API with accurate stats (unlike the official website).
- **Friend Sniping** — Compare scores side-by-side.
- **Potential Score** — Experimental practice priority based on attainable global-point opportunities, including unplayed scenarios.
- **Autoplay** — Automatically launches the next scenario after you finish a run via native OS file watching (`inotify` / `ReadDirectoryChangesW`).
- **Native Performance** — Single compiled binary (`eframe`/`egui` + bundled `SQLite`), virtualized table rendering, streaming dataset sync, and low resident RAM.

## Trying the Potential formula

Sort **Potential** highest first to find point opportunities. Played and
unplayed scenarios use a self-calibrating logit-population skill curve
(`entries` vs your percentile) blended with aim-type/sub-tag residuals and
leave-one-out friend anchors when available. Above-baseline scores retain a
10% stretch target, while exact-score tie walls and dense nearby friend gaps
boost high-leverage scenarios.

Local `* Stats.csv` runs are parsed for wall-clock challenge duration
(`Challenge Start` minus pauses), accuracy, and aborted/restarted runs are
filtered out before computing PB readiness, OLS trend, plateau decay, and
points-per-minute scaling. Click any row to open its **Potential Inspector**
breakdown (including local run & 7-day popularity sparklines), switch to the
**Analytics** tab for the interactive Opportunity Map and Predicted-vs-Actual
Calibration chart, or edit `data/potential_profile.json` while the app is
running to live-reload weights and rankings. The **Potential Points** header
total remains the maximum available points; it is separate from this practice
priority.

## Download and run

Download the prebuilt archive for your platform from the
[Releases page](https://github.com/Naxeron/kovaaks-tracker/releases):

- **Windows:** `kovaaks-tracker-windows-x86_64.zip` → extract and run `kovaaks-tracker.exe`
- **Linux:** `kovaaks-tracker-linux-x86_64.tar.gz` → extract and run `./kovaaks-tracker`

No Python installation or browser runtime is required. See the
[installation guide](docs/INSTALL.md) for Linux runtime details, credential storage,
and upgrading an existing installation. The app stores settings (`config.json`),
logs (`kovaaks.log`), and its SQLite cache (`cache.sqlite`) together in `data/`.

## Controls

- **▶ Play**: Click the play icon or double-click a row to launch in KovaaKs.
- **▶ Autoplay**: Enable to auto-advance through your list when a local score CSV appears.
- **Refresh / ■ Stop**: Sync latest scenarios, popularity history, and scores (cancellable).
- **Right-click a column header**: Hide/show columns.
- **Right-click a row**: Play, copy the scenario name, or hide/unhide the scenario.

## Building from source

```bash
cargo build --release
./target/release/kovaaks-tracker
```

See [development and releases](docs/DEVELOPMENT.md) for build dependencies,
running the desktop and headless publisher test suites, and maintaining
the shared scenario dataset release.

## Credits

- **evxl.app** - For making an actually functional website using the mess that is the KovaaKs API: [https://evxl.app/](https://evxl.app/)

---
*Open an issue if you hit bugs or have ideas. I might be slow to respond, depends on how I feel, my Antigravity quota and if I'm actively playing.*

[![Ask DeepWiki](https://deepwiki.com/badge.svg)](https://deepwiki.com/Naxeron/kovaaks-tracker)
