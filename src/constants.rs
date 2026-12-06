//! Shared project constants, column definitions, URLs, and estimation curves.

pub const MIN_ENTRIES: u32 = 1000;
pub const MAX_HISTORY_POINTS: usize = 168;
pub const API_FETCH_WORKERS: usize = 4;
pub const LOCAL_STATS_CACHE_VERSION: i64 = 4;

pub const KEYRING_SERVICE: &str = "KovaaKsTracker";

pub const GITHUB_DATA_TAG: &str = "scenario-data";
pub const GITHUB_DATA_BASE: &str =
    "https://github.com/Naxeron/kovaaks-tracker/releases/download/scenario-data";

pub const STEAM_LAUNCH_URI_PREFIX: &str = "steam://run/824270/?action=jump-to-scenario;name=";

pub const LAUNCH_MARKER: &str = "============================================================ LAUNCH ============================================================";

pub const SCENARIO_DISTRIBUTION_POINTS: &[(f64, f64)] = &[
    (0.0, 18000.0),
    (10.0, 17953.0),
    (50.0, 17420.0),
    (100.0, 13772.0),
    (500.0, 6639.0),
    (1000.0, 4852.0),
    (2000.0, 3458.0),
    (5000.0, 1960.0),
    (10000.0, 1162.0),
    (100000.0, 0.0),
];

pub const SCENARIO_POPULARITY_DROP_OFF_POINTS: &[(f64, f64)] = &[
    (0.0, 18000.0),
    (10.0, 17500.0),
    (50.0, 15000.0),
    (100.0, 12000.0),
    (500.0, 9000.0),
    (1000.0, 6500.0),
    (2000.0, 5000.0),
    (5000.0, 3500.0),
    (10000.0, 2000.0),
    (20000.0, 1000.0),
    (50000.0, 400.0),
    (100000.0, 0.0),
];

pub const ALL_COLUMNS: &[&str] = &[
    "Scenario",
    "Entry Count",
    "New Entries (24h)",
    "Trend Mult",
    "Local Runs",
    "Potential",
    "My Rank",
    "My Score",
    "Score Date",
    "Top Friend",
    "Friend Rank",
    "Friend Score",
    "Friend Score Date",
    "Percentile",
    "Friend Percentile",
    "Rank Diff",
    "Pctile Diff",
];

pub const DEFAULT_COLUMN_WIDTHS: &[(&str, f32)] = &[
    ("Scenario", 260.0),
    ("Entry Count", 118.0),
    ("New Entries (24h)", 135.0),
    ("Trend Mult", 96.0),
    ("Local Runs", 96.0),
    ("Potential", 98.0),
    ("My Rank", 90.0),
    ("My Score", 96.0),
    ("Score Date", 102.0),
    ("Top Friend", 135.0),
    ("Friend Rank", 102.0),
    ("Friend Score", 105.0),
    ("Friend Score Date", 130.0),
    ("Percentile", 102.0),
    ("Friend Percentile", 130.0),
    ("Rank Diff", 90.0),
    ("Pctile Diff", 96.0),
];
