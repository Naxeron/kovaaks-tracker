# ⌖ KovaaKs Scenario Tracker

A native desktop tracker for KovaaKs written in Rust (`egui` + `SQLite`). Built for rank farming, sniping friends, and optimizing your practice with a tiny memory footprint alongside the game.

![KovaaKs Scenario Tracker Screenshot](docs/assets/screenshot_v2.png)

## Features

- **Rank Tracking** — Live updates via KovaaKs API with accurate stats (unlike the official website).
- **Friend Sniping** — Compare scores side-by-side.
- **Potential Score** — Experimental practice priority based on attainable global-point opportunities, including unplayed scenarios.
- **Autoplay** — Automatically launches the next scenario after you finish a run via native OS file watching (`inotify` / `ReadDirectoryChangesW`).
- **Native Performance** — Single compiled binary (`eframe`/`egui` + bundled `SQLite`), virtualized table rendering, streaming dataset sync, and low resident RAM.

## Trying the Potential formula

Sort **Potential** highest first to find point opportunities. Played scenarios
use the rank gap to your performance on other scenarios in the same aim category;
sparse categories blend toward your overall performance. Above-baseline scores
retain a small stretch target of 10% of the remaining ranks. Unplayed scenarios
use estimated points from a first submitted score. Rank 1 has zero rank upside;
positive fractional priorities round up to at least 1 so near-top opportunities
remain visible.

At least five recent runs are needed for a small trend adjustment (at most ±10%).
More than twenty observed attempts without improving the local PB gradually
reduce priority, by at most 25%. Population growth, time away, and daily run
count no longer multiply Potential.

Potential is a weighted opportunity score, not a guaranteed gain or a prediction
of points per minute. It does not yet account for scenario duration or the score
gaps between nearby players. The **Potential Points** total remains the maximum
available points; it is separate from this practice priority.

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
running both the Rust and Python dataset-publisher test suites, and maintaining
the shared scenario dataset release.

## Credits

- **evxl.app** - For making an actually functional website using the mess that is the KovaaKs API: [https://evxl.app/](https://evxl.app/)

---
*Open an issue if you hit bugs or have ideas. I might be slow to respond, depends on how I feel, my Antigravity quota and if I'm actively playing.*

[![Ask DeepWiki](https://deepwiki.com/badge.svg)](https://deepwiki.com/Naxeron/kovaaks-tracker)
