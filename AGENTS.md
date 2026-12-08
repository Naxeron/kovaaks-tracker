# AI Assistant Guidelines for KovaaKs Tracker

Assist developing KovaaKs Tracker (pure native Rust `egui` + `rusqlite` desktop application and headless `scenario-publisher` CLI for the GitHub Actions scenario-data publisher). Follow these guidelines.

## 1. Testing is Mandatory
Implement or update automated tests for features, business logic, and bug fixes.
* **Rust Desktop App**: Put unit tests in `src/` (`#[cfg(test)]`) and integration tests in `tests/core_tests.rs`. Run `cargo test` before completion. Keep tests completely headless (never open native OS windows).
* **Headless UI Visual Inspection**: For UI/layout fixes, render PNGs headlessly via `cargo run --locked --features ui-snap --example ui_snap -- --all` (or `--view <tracker|inspector|analytics|twin-friends|twin-global|settings|login|columns|logs>`, `--size WxH`, `--ppp`, `--debug-boxes`, `--dump-tree`, `--click`, `--hover`, `--data-dir data` read-only) and inspect the PNGs directly. Run `cargo test --locked --features ui-snap --test ui_snap_tests` when touching UI harness/rendering code.
* **Headless Scenario Publisher**: Put publisher tests in `src/publisher.rs` / `src/http.rs` and `tests/publisher_tests.rs`. Keep `src/http.rs`, `src/rate_limit.rs`, `src/publisher.rs`, and `src/bin/scenario_publisher.rs` free of `app`-only GUI/SQLite dependencies, and verify `cargo test --no-default-features` before completion.
* **Test Isolation**: Tests must NEVER read or write production files under `data/` or access the developer's real OS credential store. Always isolate temporary paths using `tempfile::TempDir`.

## 2. UI, Concurrency & Memory Safety
* **Keep the GUI thread responsive**: Run all network requests, SQLite bulk writes, OS keyring lookups, and CSV parsing on background worker threads communicating via `mpsc` channels (`src/worker.rs`) and `ctx.request_repaint()`.
* **Bounded memory**: Stream gzip-JSON datasets (`scenarios.json.gz`, `scenarios_history.json.gz`) directly into SQLite (`src/api.rs`) rather than loading full uncompressed JSON documents into RAM. Keep SQLite WAL connections lean and release unused heap pages (`release_unused_memory`) at background-work boundaries.
* **Clean cancellation & shutdown**: Check `AtomicBool` cancel/shutdown flags throughout network retries, streaming readers, and worker loops so Stop and window close exit promptly.
* **Atomic config saves**: Write `data/config.json` via process-unique temp files + rename, and never persist a plaintext `"password"` key to disk.

## 3. API Data Quirks & Accuracy
* **Entry Counts**: Do NOT rely on the `counts.entries` field from the `/scenario/popular` KovaaKs API endpoint, as it is broken (typically `1.35x–2.02x` inflated, never resets on leaderboard wipes, and occasionally under-counted). To get the actual unique player count for a scenario (which matches in-game `Entries`, the website leaderboard footer, and the Global Leaderboard points denominator), query `/leaderboard/scores/global` (`get_accurate_entry_count`). Do not optimize away these fetches.
* **Pagination Warning**: Because `/scenario/popular` sorts by those broken counts, evaluate any pagination early-exit conditions (e.g. `max_on_page < min_entries`) using the **original `/scenario/popular` numbers** *before* overwriting them with accurate counts.
* **Full Reference**: See `docs/KOVAAKS_API_QUIRKS.md` for all empirically verified KovaaK's API quirks, the proven Global Leaderboard points formula (`total - rank + 1` on a ~daily batch snapshot), tie-ranking rules, leaderboard wipes, and `/user/scenario/total-play` caveats.
