# KovaaKs Scenario Tracker — Interface Design System

## Direction & Feel
- **Mode:** Operate (dense native desktop aim-training cockpit built with Rust + `egui`).
- **Tone:** Restrained pro-tool — calm dark slate surfaces, sharp typography, and disciplined visual hierarchy so the player's next scenario, progress bars, and rank deltas carry the room rather than the UI chrome.
- **Core Rule Against Feature Sprawl:** Every new feature must earn a slot inside an existing view, menu, or collapsible disclosure rather than stacking another toolbar row or neon button.

## Color & Accent Discipline (60/30/10)
- **Surfaces (`src/ui/theme.rs`):**
  - Canvas (`BG_COLOR`): `#1e1e26`
  - Elevated panel/card (`SURFACE_COLOR`): `#242530`
  - Recessed input/inner card (`INPUT_BG`): `#16161d`
  - Hover (`SURFACE_HOVER`): `#303241`
  - Row selection (`ROW_SELECT_BG` / `ROW_SELECT_BORDER`): `#2e3242` / `#565c76` (shared across Tracker, Analytics, and Aimer Twin; never a full-row neon wash)
  - Segmented active (`SEGMENT_ACTIVE_BG` / `SEGMENT_ACTIVE_BORDER`): `#343746` / `#5a5e76`
  - Borders (`BORDER_COLOR` / `GRID_LINE`): `#3f4050` / `#323340`
- **Text Hierarchy:**
  - Primary: `#e4e4ea` · Secondary: `#a8aab6` · Muted: `#7e8194` · Zombie/Disabled: `#5a5c6e`
- **Accent Policy:**
  - **Brand / Primary CTA (`PRIMARY_RED #f2425d`):** Maximum **one** primary action per view (`Refresh`, modal `Save` / `Login & Fetch`, `Scan Global Leaderboards`), plus the active top-tab bottom bar.
  - **Play & Gain Semantics (`AUTOPLAY_GREEN #2ecc71`):** Reserved strictly for `Play` launch actions, active `Autoplay` state/banner, positive `+pts` / rank-up gains, and valid-path checkmarks.
  - **Navigation & Segmented Controls:** Always neutral elevated slate (`NEUTRAL_ACCENT` / white active text), never per-tab rainbow hues.
  - **Domain Data Only:** Benchmark rank tiers (Voltaic Gold/Purple/Pink/Cyan) and chart series earn color because they encode domain data.

## Depth, Radius & Spacing
- **Depth Strategy:** Subtle 1px borders + quiet lightness surface steps; shadows reserved for floating modals and popovers (`window_shadow` / `popup_shadow`).
- **Corner Radius:** `3px` inner segments/badges · `4px` buttons, chips, cards, inputs · `5px` segmented tracks & nav tabs · `8px` modals.
- **Spacing Scale:** `4px` micro · `6px` toolbar item gap · `8–10px` card padding & section gap · `14px` outer viewport margin.
- **Icons:** Always crisp vector icons drawn via `theme::draw_vector_icon`, `theme::inspect_icon_button`, and `theme::play_icon_button` (including dropdown chevrons `ButtonIcon::ChevronDown` and help icon `ButtonIcon::Help` — never raw Unicode symbols like `▾` or `⌖`).

## Chrome & Progressive Disclosure Budgets
- **Header (`render_header`):** Brand + 4 top tabs (`Tracker`, `Analytics`, `Aimer Twin`, `Benchmarks`) + unified context-aware `Autoplay` + chevron options popover + `Refresh` + Settings gear. Never duplicate `Autoplay` or `Refresh` inside sub-views.
- **Tracker Defaults:** Start with the 9-column zero-scroll curated column set (`DEFAULT_VISIBLE_COLUMNS` in `src/constants.rs`), short formatted dates (`Dec 7, 2026`, full ISO on hover), mutually exclusive `All | Played | Unplayed` segmented control beside additive filter chips (`Losing`, `Zombies (N)`, `Hidden (N)`), and clickable `Bench Boost +N%` indicator in the Session Assistant bar whenever benchmark weighting is non-zero.
- **Footer Status Bar:** Holds `[▶ Log]`, `[? Help]` (opens the 2-column Shortcuts & Metric Glossary modal, also toggled via `?`), truncated status message, and a quiet clickable last-run chip (`theme::status_chip_button`) with semantic dot and relative age that jumps straight to that scenario in Tracker.
- **Modals (`Settings`, `Login`, `Help`):** Keep `Settings` organized into 3 scroll-free horizontal tabs (`Account & Data`, `Autoplay`, `Benchmarks & Display`), validate all numeric inputs inline with automatic tab focus on invalid fields (never silently revert), and guard destructive actions like `Forget saved password` with a 2-step inline confirmation (`Keep` / `Confirm Forget`). Match saved-password hints and status colors across `Login` and `Settings`.
- **Benchmarks Chrome:** Row 1 holds pack + difficulty segmented control + quiet `Sync` + `Packs` dropdown (`Sync All`, `evxl.app`, `Import/Catalog`). Sub-tab row holds 5 neutral sub-tabs + `Playlist ▶` + `More` dropdown (`Sens`, `Copy`, `evxl ↗`, `Sheet ↗`). Cross-pack `Easy Wins` hides all single-pack controls and Hero card. Hero card wraps cleanly to 2 rows below `1090px`. Sheet rows use `theme::inspect_icon_button` with a subtle What-If hint; Radar & Subcategory Bottlenecks display inline friend legends when comparing; Rank History provides `7d | 30d | 90d | All` presets, inline date/`cm/360` validation, and a `"Historical rank & Energy at time of PB"` log subtitle.
- **Scenario Inspector:** Keep `Model Details` (curve points, `Calibrate`, `Open JSON`, `Reset`) collapsed by default so sparklines and Benchmark Memberships remain visible above the fold.

## Naming & Copy Glossary (Zero Collisions)
- **`Point Ceiling`** (Tracker header): Maximum remaining global leaderboard points across listed scenarios.
- **`Climb Score`** (Tracker table & Inspector; config key `"Potential"`): Expected global points/min practice priority.
- **`Push` / `Push Queue`** (Benchmarks Sheet & sub-tab): Marginal benchmark Energy & rank-up priority per minute.
- **`Pack Gain`** (Benchmarks Easy Wins): Summed `Climb Score` across a benchmark pack.
- **Plain Language Rule:** Keep statistical/code identifiers (`normal_cdf`, `RMSE`, `Resid r`, `DNA cos`, `dL`, `z-score`, `TP`) out of primary labels — translate to plain aim-training language (`Spread`, `Style`, `Corr`, `Tail Scale`, `PB Hit Chance`, `% realized`) and place technical formulas inside tooltips or `Model Details`.
