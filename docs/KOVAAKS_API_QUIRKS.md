# KovaaK's API & Entry Count Inconsistencies

Reference documentation of empirically verified inconsistencies across the KovaaK's game client, `kovaaks.com` website, and `/webapp-backend` API endpoints, along with the exact Global Leaderboard points formula and implications for KovaaKs Tracker.

*Verified empirically against live KovaaK's API responses, in-game screenshots, and the `scenario-data` dataset on **2026-12-06 UTC**.*

---

## 1. Quick Summary: Which Metric Is Ground Truth?

**`/webapp-backend/leaderboard/scores/global` (`total`)** — the same unique-player leaderboard count displayed **in-game** (`LEADERBOARDS → Entries`) and in the **website scenario detail leaderboard footer** (`Showing 1–100 of X`) — is the single ground-truth metric.

- It equals the **exact rank of the last entry** on the final leaderboard page (`page = (total - 1) // 100`), with zero entries on `page + 1`.
- It is **proven to be the exact denominator** used by KovaaK's Global Leaderboard (`/webapp-backend/leaderboard/global/scores`) to award rank points via **`total - rank + 1`** per scenario.
- By contrast, the `ENTRIES` column on the website's main Scenarios list (`/webapp-backend/scenario/popular` → `counts.entries`) is a **broken, non-authoritative counter** that is usually inflated `1.35x–2.02x`, never resets on leaderboard wipes (`60x–75x` inflated), and is occasionally *under-counted* by more than half (`0.465x`).

---

## 2. All "Count" Numbers Across the KovaaK's Ecosystem

| Surface / Endpoint | Field | What It Actually Represents | Matches Global Points Denominator? | Notes |
|---|---|---|---|---|
| **In-Game Client** (`LEADERBOARDS → Entries`) | `Entries` | Active unique players on the scenario leaderboard | **Yes (live)** | Matches website leaderboard footer and `/leaderboard/scores/global` `total`. |
| **Website Scenario Detail Footer** | `Showing 1–100 of X` | Active unique players on the scenario leaderboard | **Yes (live)** | Backed directly by `/leaderboard/scores/global` `total`. |
| **`/webapp-backend/leaderboard/scores/global`** | `total` | Active unique players on the scenario leaderboard | **Yes (live)** | Authoritative API source. Last actual entry has `rank == total`; next page is empty. |
| **Website Scenarios Table** (`/webapp-backend/scenario/popular`) | `counts.entries` | Broken historical/cumulative counter (often ~2x double-counted, never decremented on wipes, sometimes under-counted) | **No** | Do **not** use for points, percentiles, or display. Causes the website's scenario sort order to disagree with true entry counts. |
| **Website Scenario Detail Header** (eye icon) / `/scenario/popular` | `counts.plays` | Total run completions (not unique players) | **No** | Even `counts.plays` drifts slightly between website detail and `/scenario/popular` (e.g. `6,854,224` vs `6,851,434` on Sandbox Intro). |
| **KovaaKs Tracker (`Entry Count`)** | `scenarios.entries` | Snapshot of `/leaderboard/scores/global` `total` from GitHub `scenario-data` (`scenarios.json.gz`) | **Yes (at dataset build time)** | Updated every 2 hours by `.github/workflows/fetch_scenarios.yml`. Never modified during the `/leaderboard/scores/friends` score sweep. |
| **Website Global Leaderboard** (`/webapp-backend/leaderboard/global/scores`) | `points` | Daily batch sum of `(total - rank + 1)` across played scenarios | **Yes (~daily snapshot)** | Not real-time; lags live plays and entry growth by up to ~24 hours. |

### Observed Cross-Endpoint Comparison (2026-12-06 ~19:38 UTC)

| Scenario | `lid` | `/scenario/popular` `counts.entries` (Website List) | `/leaderboard/scores/global` `total` (In-Game / Footer) | Ratio (`pop / global`) | `/scenario/popular` `counts.plays` | Notes |
|---|---:|---:|---:|---:|---:|---|
| KovaaKs Sandbox Intro Scenario | `8680` | `2,113,156` | `1,232,503` | `1.715x` | `6,851,434` | Last entry rank = `1,232,503` (`score = -2420`) |
| 1wall 6targets small | `2` | `1,386,179` | `929,318` | `1.492x` | `77,693,066` | Last entry rank = `929,318` |
| Smoothness Training 60 | `2803` | `1,081,240` | `632,279` | `1.710x` | `8,408,512` | Website lists #3, but true count is #4 (below `1wall6targets TE`) |
| 1wall6targets TE | `10420` | `879,172` | `635,673` | `1.383x` | `24,595,753` | Website lists #4, true count is #3 |
| 1wall2targets_smallflicks 60s | `7` | `836,003` | `541,291` | `1.544x` | `18,944,361` | Website lists above `Tile Frenzy`, true count is below |
| Tile Frenzy | `11` | `787,250` | `579,704` | `1.358x` | `22,709,780` | True count exceeds `1wall2targets_smallflicks 60s` by +38k |
| Centering I 180 | `718` | `671,559` | `444,968` | `1.509x` | `6,709,608` | — |
| VT Quadpulse Novice | `111174` | `24,528` | `12,166` | `2.016x` | `142,176` | Part of the ~`2.0x` double-counting cluster |
| Valorant EddieClick Medium | `132361` | `11,022` | `5,468` | `2.016x` | `33,846` | ~`2.0x` cluster |
| TSK - Centering 90 Speed 2 | `120712` | `10,566` | `5,238` | `2.017x` | `170,441` | ~`2.0x` cluster |
| Amare beanTS Smooth 30s | `80925` | `9,387` | `4,676` | `2.007x` | `142,489` | ~`2.0x` cluster |
| valoClick | `65225` | `6,351` | `3,162` | `2.009x` | `189,110` | ~`2.0x` cluster |
| CS2 AWP Doorway Hold | `135810` | `2,358` | `1,169` | `2.017x` | `5,324` | ~`2.0x` cluster |
| Pasu Reload Goated 5s | `103972` | `22` | `11` | `2.000x` | `106` | ~`2.0x` cluster |
| 1wall 1target 3 min | `8495` | `22` | `22` | `1.000x` | `69` | Rare exact match |
| **longswingR** | `1230` | **`7,458`** | **`16,027`** | **`0.465x`** | `11,557` | **Under-counted** by >53% on `/scenario/popular`! |
| BlinkClick Valorant Precision Very Easy | `112668` | `5,695` | `1,160` | `4.909x` | `27,137` | Leaderboard previously wiped/reset |
| Air Angelic 4 Smaller | `3476` | `183` | `9` | `20.333x` | `2,205` | Leaderboard wiped/reset |
| cA y-axis flick | `94344` | `22,106` | `364` | `60.731x` | `216,858` | Wiped between Sep 30 (`9,742`) and Dec 6 (`364`); `popular` never reset |
| cA sixshot | `94716` | `18,661` | `250` | `74.644x` | `267,413` | Wiped between Sep 30 (`8,434`) and Dec 6 (`250`); `popular` never reset |

### Key Quirks of `/webapp-backend/scenario/popular`

1. **Systemic ~2x cluster**: Across many newer and mid-tier scenarios (from 11 entries up to 12,000+ entries), `counts.entries / global.total` sits tightly at **`2.00x–2.02x`**, indicating double-counting on the backend counter rather than a simple constant offset.
2. **Never resets on leaderboard wipes**: When a scenario's leaderboard is wiped or reset (e.g. `cA y-axis flick`, `cA sixshot`), `/leaderboard/scores/global` drops to the post-wipe count while `/scenario/popular` keeps accumulating on top of the old total (`60x–75x` inflated).
3. **Not strictly an upper bound**: Older or migrated scenarios such as `longswingR` (`1230`) can have `popular.counts.entries < global.total` (`7,458` vs `16,027`, `0.465x`).
4. **Pagination sort order uses the broken counter**: Because `/scenario/popular` sorts by `counts.entries`, pagination early-exit checks (`max_on_page < min_entries`) MUST still evaluate the original `/scenario/popular` values before overwriting them with `/leaderboard/scores/global` `total`.

---

## 3. Global Leaderboard Points Formula & Update Cadence

### Exact Proven Formula

$$\text{scenario\_points} = \text{total} - \text{rank} + 1$$

$$\text{global\_points} = \sum_{s \in \text{active played scenarios}} (\text{total}_s - \text{rank}_s + 1)$$

- **Rank `#1`** earns **`total`** points (`total - 1 + 1`).
- **Last place (`rank == total`)** earns **`1`** point (`total - total + 1`), **not `0`**.
- The minimum `points` value across all `2,312,568` accounts on `/webapp-backend/leaderboard/global/scores` is **`1`** (no `0`-point entries exist).

### Empirical Proof via Single-Scenario Accounts (`scenariosCount == "1"`)

Checking accounts that have played **exactly 1 scenario** isolates the exact formula and denominator without multi-scenario ambiguity:

| Player (`webappUsername`) | Scenario (`lid`) | `/scenario/popular` `counts.entries` | `/leaderboard/scores/global` `total` | Live `rank` | `total-play` `rank` (drifted) | `pop - rank + 1` | `gl.total - rank` | **`gl.total - rank + 1`** | **Official `global/scores` `points`** | Delta |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `Anonim` | `valoClick` (`65225`) | `6,351` | `3,162` | `3,151` | `3,107` | `3,201` | `11` | **`12`** | **`12`** | **`0`** |
| `gbab4` | `VT Quadpulse Novice` (`111174`) | `24,528` | `12,166` | `12,166` | `12,166` | `12,363` | `0` | **`1`** | **`1`** | **`0`** |
| `vematys` | `Amare beanTS Smooth 30s` (`80925`) | `9,387` | `4,676` | `4,676` | `4,566` | `4,712` | `0` | **`1`** | **`1`** | **`0`** |
| `skywalkez` | `KovaaKs Sandbox Intro Scenario` (`8680`) | `2,113,156` | `1,232,504` | `1,182,270` | `1,095,423` | `930,887` | `50,234` | **`50,235`** | **`50,223`** | `-12` (~daily lag) |

*Note on `skywalkez` (`-12`)*: Sandbox Intro grows by ~`1,107` entries/day, and `skywalkez` sits in the bottom `4.1%` (`score = 648`), so ~95.9% of new players score higher (incrementing both `total` and `rank`) and only ~`45` new players/day score lower, netting ~`+45` points/day (~`1.9` pts/hour). A `-12` point gap matches the daily global leaderboard snapshot lag below.

### Periodic (~Daily) Batch Recomputation Lag

`/webapp-backend/leaderboard/global/scores` is **not real-time**; it is recomputed in a periodic (~24-hour) batch job:

1. **Live plays do not appear immediately**: On 2026-12-06 UTC, `naxeron` gained `+6,230` points on `Flower Easier 50cm` (19:06–19:08 UTC) and `+8,255` points on a newly played `VT Air Angelic Novice S5` (19:24 UTC) — `+14,485` total live points — yet `/leaderboard/global/scores` remained unchanged at `86,975,894` points (`scenariosCount = 7286`) at `19:00 UTC`, `19:38 UTC`, and `19:45 UTC`.
2. **`rankChange` reflects ~1 day of new accounts**: Total global leaderboard players grew from `2,008,194` (2026-05-19) to `2,312,568` (2026-12-06) = `~1,514` new players/day. All last-place `1`-point accounts simultaneously showed `rankChange = +1,416` (and `skywalkez` showed `+1,419`), matching one daily recalculation interval.
3. **Full account reconciliation (`naxeron`, 2026-12-06 19:38 UTC)**:
   - Stale Sep 30, 2026 `scenarios.json.gz` (`E - R`, 7,266 valid, 8 excluded because `rank > stale_entries`): **`80,887,452`**
   - Fresh Dec 6, 2026 `19:32 UTC` `scenarios.json.gz` + live Dec 6 ranks (7,274 valid, 0 excluded):
     - `SUM(E - R)` = **`87,069,811`** (`+6,182,359` over 67.1 days ≈ `92,136` organic pts/day)
     - `SUM(E - R + 1)` = **`87,077,085`**
   - Live official `/leaderboard/global/scores`: **`86,975,894`**
   - Residual `-101,191` (`-0.116%` vs live `E - R + 1`) is explained by ~20 hours of organic entry growth across 7,274 scenarios (~`77k`) plus `+14,485` from today's two plays not yet included in the daily snapshot.

### Tie-Ranking & Query Parameter Differences Across Leaderboard Endpoints

| Behavior | `/leaderboard/scores/global` (Per-Scenario) | `/leaderboard/global/scores` (Overall Points) |
|---|---|---|
| **Tie ranks** | **Unique contiguous ranks `1..total`** even for identical scores (e.g. Sandbox Intro ranks `1, 2, 3` all have `score = 5520`; ranks `1,182,245..1,182,295` all have `score = 648`). Tie order is **not** strictly chronological by `attributes.epoch`. | **Standard competition ranking** on ties (e.g. all 1-point players share `rank = 2,312,485`). |
| **`usernameSearch` param** | **Supported** (filters results to matching accounts). | **Silently ignored** (returns unfiltered page 0 starting at Rank 1; requires binary search or pagination). |

---

## 4. `/webapp-backend/user/scenario/total-play` Quirks

This endpoint is useful only as a fast change/priority hint and **must never be treated as authoritative** for ranks, completeness, or active-leaderboard presence:

1. **Silently omits played scenarios**:
   - For `naxeron`, `total-play` returned `total = 7,199` (then `7,200`), completely **missing 111+ scenarios** that have live verified entries on `/leaderboard/scores/global` and `/leaderboard/scores/friends` — including `KovaaKs Sandbox Intro Scenario` (`8680`), `Tile Frenzy` (`11`), `Valorant One Taps` (`129`), and `Cata IC Long Strafes` (`4`).
   - Also reproduced on `Narrator` (`scenariosCount = 2` on global leaderboard, `total-play` returned `total = 1`).
2. **Retains wiped/deleted leaderboard scores permanently**:
   - After a scenario's leaderboard is wiped/reset, `/leaderboard/scores/global` and `/leaderboard/scores/friends` return `0` entries for the player, yet `total-play` continues returning the player's old pre-wipe `score` indefinitely (confirmed on `94344` `cA y-axis flick`, `94716` `cA sixshot`, `94311` `cA voxTSs smaller`, `98210` `cA 3ts precise`, `96432` `cA 7ts pressure`, and `112668` `BlinkClick Valorant Precision Very Easy`).
3. **Severe rank drift**:
   - The `rank` field returned by `total-play` is cached/stale for inactive accounts and drifts far behind live leaderboards (e.g. `skywalkez`: `1,095,423` vs live `1,182,270` = **86,847 ranks off**; `Narrator`: `336,212` vs `342,529` = **6,317 ranks off**; `vematys`: `4,566` vs `4,676`; `Anonim`: `3,107` vs `3,151`).
4. **Sync lag, ignored params, and `null` past last page**:
   - Newly played scenarios take ~15–20+ minutes to appear in `total-play` (observed on `VT Air Angelic Novice S5`: played at 19:24 UTC, absent at 19:38 UTC, present at 19:45 UTC).
   - `scenarioNameSearch`, `sort_param[]=rank`, and `sort_param[]=score` are silently ignored (responses stay sorted by `counts.plays` descending).
   - Requesting a page past the end (`page >= ceil(total / max)`) returns JSON `null` instead of an empty object/array.

---

## 5. Leaderboard Wipes & Decreasing Entry Counts

Entry counts on `/leaderboard/scores/global` are **not strictly monotonic**:
- Between **2026-09-30** and **2026-12-06**, **424 scenarios** had their `global.total` decrease — ranging from 1–4 entry purges (cheater/account removals) to full leaderboard resets (e.g. the five `cA` scenarios dropping by 5,409 to 9,378 entries each, and `VT EddieTS` variants dropping to `0`).
- Because `/scenario/popular` does not decrement and `/user/scenario/total-play` does not drop wiped scores, wiped scenarios produce permanent cross-endpoint contradictions.

---

## 6. Implications & Safeguards in KovaaKs Tracker

1. **Stale `scenario-data` vs live scores (`user_rank > entries`)**:
   - `scenarios.entries` is updated only when `scenarios.json.gz` changes on GitHub (not during the `/leaderboard/scores/friends` score sweep).
   - If `scenarios.json.gz` falls behind (as happened between Sep 30 and Dec 6, 2026 before 8-way sharding in commit `421f0bf`), freshly fetched bottom-tier ranks can exceed stale `entries`, causing `calculate_global_points`, `compute_filtered_point_totals`, and `calculate_rank_percentile` to exclude those scenarios until the dataset refreshes.
2. **Exact `+1` points formula**:
   - Local global points (`src/scoring.rs`, `src/db.rs`, `src/table.rs`) sum **`entries - rank + 1`** per played scenario (matching KovaaK's Rank `#1` = `entries` and last place = `1`), unplayed max potential adds **`entries`**, and already-played headroom remains `rank - 1`.
3. **Verified `total-play` tracking for wiped leaderboards**:
   - `user_played_lids` records `verified_score` whenever a live `/leaderboard/scores/friends` check completes, and preserves it across subsequent `total-play` refreshes while `last_score` stays equivalent. Confirmed-wiped scenarios therefore stop looping in Tier 0 (`discovered_urgent`) and stop staying frozen as `"Played (rank not synced yet)"` in `PotentialModel`, while still re-entering Tier 0 if a new PB later appears.
4. **No local history stamping on `304 Not Modified`**:
   - `spawn_fetch_all` only calls `record_history_points` when the live API fallback runs (using `Utc::now()`) or when `scenarios.json.gz` updates without a companion `scenarios_history.json.gz` update (using the dataset's HTTP `Last-Modified` header). Unchanged `304` refreshes never stamp wall-clock timestamps onto stale entry counts.
5. **Discovery cutoff edge case**:
   - `scenario-publisher` (`src/publisher.rs`) stops paginating `/scenario/popular` when `max_on_page < min_entries` (`10`). Because `/scenario/popular` can occasionally *under-count* (e.g. `longswingR` at `0.465x`), a scenario with `popular.counts.entries < 10` and `global.total >= 10` could be omitted from discovery (rare, since the vast majority of scenarios are inflated `1.35x–2.02x`).
