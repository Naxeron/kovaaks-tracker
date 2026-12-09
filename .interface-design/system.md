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
  - **Brand / Primary CTA (`PRIMARY_RED #f2425d`):** Maximum **one** primary action per view (`Refresh`, modal `Save` / `Login & Fetch`, `Scan Global Leaderboards`), plus the active top-tab bottom bar. Checked checkboxes (`CHECKBOX_ACTIVE_BG #4c5470`) and view controls stay neutral slate.
  - **Play & Gain Semantics (`AUTOPLAY_GREEN #2ecc71`):** Reserved strictly for `Play` launch actions (including circular row play hover state), active `Autoplay` state/banner, positive `+pts` / rank-up gains, and valid-path checkmarks.
  - **Navigation & Segmented Controls:** Always neutral elevated slate (`NEUTRAL_ACCENT` / white active text), never per-tab rainbow hues or lone colored toggle chips (e.g. `Linear | Tail`, `7d | 30d | 90d | All`).
  - **Domain Data Only:** Benchmark rank tiers (Voltaic Gold/Purple/Pink/Cyan) and chart series earn color because they encode domain data, and dark/saturated community tier labels pass through WCAG 2.1 `wcag_readable_on_dark` (≥ 4.5:1 on `#242530`).

## Depth, Radius & Spacing
- **Depth Strategy:** Subtle 1px borders + quiet lightness surface steps; shadows reserved for floating modals and popovers (`window_shadow` / `popup_shadow`).
- **Corner Radius:** `3px` inner segments/badges · `4px` buttons, chips, cards, inputs · `5px` segmented tracks & nav tabs · `8px` modals.
- **Spacing Scale:** `4px` micro · `6px` toolbar item gap · `8–10px` card padding & section gap · `14px` outer viewport margin.
- **Icons:** Always crisp vector icons drawn via `theme::draw_vector_icon`, `theme::inspect_icon_button`, `theme::play_icon_button` (circular ring + optically centered play triangle with green hover), `theme::compact_secondary_icon_button` (e.g. Benchmarks `Playlist`), `theme::disclosure_chevron_button` (stroked chevrons `›`/`⌄` strictly separate from Play triangles), `theme::paint_status_icon`, and `theme::paint_edit_pencil` — never raw Unicode symbols like `▶`, `▾`, `⌖`, `✓`, or `✗`.

## Chrome & Progressive Disclosure Budgets
- **Header (`render_header`):** Brand + 4 top tabs (`Tracker`, `Analytics`, `Aimer Twin`, `Benchmarks`) + unified context-aware `Autoplay` + chevron options popover (always available down to `800×600` via concise compact active labels) + `Refresh` + Settings gear. Never duplicate `Autoplay` or `Refresh` inside sub-views.
- **Tracker Defaults:** Start with the 9-column zero-scroll curated column set (`DEFAULT_VISIBLE_COLUMNS` in `src/constants.rs`), short formatted dates (`Dec 7, 2026`, full ISO on hover), filtered `Point Ceiling` matching listed rows (`0` on `0 rows`), hairline vertical KPI dividers on both wide and narrow layouts, mutually exclusive `All | Played | Unplayed` segmented control beside additive filter chips (`Losing`, `Zombies (N)`, `Hidden (N)`), single-row `Session` + `Climb Mode` bar down to `610px`, an actionable centered empty state (`Reset Filters` / `Refresh Scenarios`) whenever `0 rows` match, and a clickable `Bench Boost +N%` indicator whenever benchmark weighting is non-zero.
- **Footer Status Bar:** Holds neutral-slate `[▶ Log]` (`L`) and `[? Help]` (`?`) toggles, truncated status message, and a quiet clickable last-run chip (`theme::status_chip_button`) with semantic dot and relative age that jumps straight to that scenario in Tracker.
- **Modals (`Settings`, `Login`, `Help`):** Keep `Settings` organized into 3 scroll-free horizontal tabs (`Account & Data`, `Autoplay`, `Benchmarks & Display`) with a locked body height (`404px`) that fits comfortably inside `800×600` without clipping `Cancel`/`Save` and gracefully clamps + scrolls on even shorter viewports. Unify `Queue Scope` + `Rotation Mode` + `Dry Runs` copy across Settings and the header Autoplay popover, validate all numeric inputs inline with automatic tab focus on invalid fields (never silently revert), and guard destructive actions like `Forget saved password` with a 2-step inline confirmation (`Keep` / `Confirm Forget`). Match saved-password hints, `KovaaK's` spelling, and status colors across `Login` and `Settings`.
- **Benchmarks Chrome:** Row 1 holds pack + difficulty segmented control + quiet `Sync` + `Packs` dropdown (`Sync All`, `evxl.app`, `Import/Catalog`) + vector-icon `Playlist` button. Full Hero Card renders on `Sheet` only (with stacked friend delta and 2-row wrap below `1090px`), while `Push Queue`, `Rank History`, and `Radar & Balance` use a slim 1-line pack summary strip to maximize chart/list space. Cross-pack `Easy Wins` hides all single-pack controls and highlights the active pack with neutral `ROW_SELECT_BG`/`ROW_SELECT_BORDER` + muted `Active` badge. Sheet places the What-If hint above the table, auto-focuses and selects all text on inline Score edit (`Enter` to apply, `Esc` to cancel), renders partial tier progress via a 4px bottom strip (never bisecting digits), and visually groups 2-scenario subcategory pairs with Energy continuation rails. Radar & Subcategory Bottlenecks scale cleanly past max-tier Master Energy (with tier-ceiling tick) and omit zero-energy friend ticks; Rank History uses a stateful `7d | 30d | 90d | All` segmented control, human-formatted `Nov 12` / `Dec 8` axis dates and `Dec 8 · 18:10` log timestamps, and `"Configure Stats Folder"` / `"Play Best Push"` recovery CTAs in the empty state.
- **Scenario Inspector & Analytics:** Keep `Model Details` collapsed by default, format Inspector tags in title case, give the `7-DAY POPULARITY` sparkline a dedicated left Y-range gutter so min/max labels never collide with the line, keep `Predicted vs. Actual Climb`'s 3-dot legend above the fold, and use a neutral `Linear | Tail` segmented control + `compact_play_button` on `Opportunity Map`.
- **Aimer Twin:** Auto-collapse `Your Aiming DNA` into a 1-line strongest/weakest summary when >8 core subtags exist so `Closest Shared Ranks` stays above the fold, render Global Search `[F]` friend tags and `Friend` identity pills in neutral slate (reserving green for Play/Gain/positive DNA), label right-hand comparison overlays with shared-scenario scope (`Relative DNA (N shared)` + `− weaker · + stronger`), always render `styled_checkbox` left-of-label even inside RTL headers, and provide an inline clear (`×`) button on `Find friend...`.

## Naming & Copy Glossary (Zero Collisions)
- **`Point Ceiling`** (Tracker header): Maximum remaining global leaderboard points across listed scenarios.
- **`Climb Score`** (Tracker table & Inspector; config key `"Potential"`): Expected global points/min practice priority.
- **`Push` / `Push Queue`** (Benchmarks Sheet & sub-tab): Marginal benchmark Energy & rank-up priority per minute.
- **`Pack Gain`** (Benchmarks Easy Wins): Summed `Climb Score` across a benchmark pack.
- **Plain Language Rule:** Keep statistical/code identifiers (`normal_cdf`, `RMSE`, `Resid r`, `DNA cos`, `dL`, `z-score`, `TP`) out of primary labels — translate to plain aim-training language (`Spread`, `Style`, `Corr`, `Tail Scale`, `PB Hit Chance`, `% realized`) and place technical formulas inside tooltips or `Model Details`.
