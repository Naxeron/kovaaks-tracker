//! Native Benchmarks engine: `evxl.app`-compatible `ProfileBenchmark` JSON schema,
//! bundled flagship benchmarks, KovaaK's ordered benchmark-definition parser,
//! 9 community rank calculation algorithms, Benchmark Potential scoring, live
//! local-CSV Rank History replay, and taxonomy export for `PotentialModel` & `FormulaFeatures`.
//!
//! All logic in this module is pure, headless, and free of UI or network I/O.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::path::Path;

use serde::de::{MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::db::{ScenarioRecord, ScoreRecord};
use crate::formula_expr::normal_cdf;
use crate::http::CompactTopMeta;
use crate::potential::PotentialBreakdown;
use crate::scoring::normalize_scenario_name;
use crate::stats::{LocalScenarioStats, RunHistoryRow};

pub const BENCHMARKS_DIR_NAME: &str = "benchmarks";
pub const EVXL_CATALOG_FILENAME: &str = "_evxl_catalog.json";
pub const KOVAAKS_CATALOG_FILENAME: &str = "_kovaaks_catalog.json";
pub const STEAM_PLAYLIST_URI_PREFIX: &str = "steam://run/824270/?action=jump-to-playlist;sharecode=";

// ---------------------------------------------------------------------------
// Ordered JSON map serde helpers (zero extra crate dependencies)
// ---------------------------------------------------------------------------

/// Deserialize a JSON object into `Vec<(String, V)>` preserving exact JSON key order.
///
/// Critical because KovaaK's `/benchmarks/player-progress-rank-benchmark` returns
/// `categories` and `scenarios` as JSON objects whose key order determines subcategory
/// slices under `evxl.app`'s `scenarioCount` layout.
pub fn deserialize_ordered_map<'de, D, V>(deserializer: D) -> Result<Vec<(String, V)>, D::Error>
where
    D: Deserializer<'de>,
    V: Deserialize<'de>,
{
    struct OrderedMapVisitor<V>(std::marker::PhantomData<V>);

    impl<'de, V: Deserialize<'de>> Visitor<'de> for OrderedMapVisitor<V> {
        type Value = Vec<(String, V)>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a JSON object with ordered keys")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut out = Vec::with_capacity(map.size_hint().unwrap_or(8));
            while let Some((k, v)) = map.next_entry::<String, V>()? {
                out.push((k, v));
            }
            Ok(out)
        }
    }

    deserializer.deserialize_map(OrderedMapVisitor(std::marker::PhantomData))
}

/// Serialize `Vec<(String, V)>` back as a JSON object preserving key order.
pub fn serialize_ordered_map<S, V>(items: &[(String, V)], serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
    V: Serialize,
{
    let mut map = serializer.serialize_map(Some(items.len()))?;
    for (k, v) in items {
        map.serialize_entry(k, v)?;
    }
    map.end()
}

// ---------------------------------------------------------------------------
// evxl.app ProfileBenchmark JSON schema
// ---------------------------------------------------------------------------

fn deserialize_u64_flexible<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: Deserializer<'de>,
{
    let v = serde_json::Value::deserialize(deserializer)?;
    match v {
        serde_json::Value::Number(n) => Ok(n
            .as_u64()
            .or_else(|| n.as_i64().and_then(|i| u64::try_from(i).ok()))
            .or_else(|| n.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f as u64))
            .unwrap_or(0)),
        serde_json::Value::String(s) => Ok(s.trim().parse::<u64>().unwrap_or(0)),
        _ => Ok(0),
    }
}

/// Top-level benchmark definition matching `evxl.app/benchmark-builder`'s `ProfileBenchmark` schema.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProfileBenchmark {
    #[serde(rename = "benchmarkName")]
    pub benchmark_name: String,

    #[serde(rename = "rankCalculation", default = "default_rank_calc")]
    pub rank_calculation: String,

    #[serde(default)]
    pub abbreviation: String,

    #[serde(default = "default_accent_color")]
    pub color: String,

    #[serde(rename = "spreadsheetURL", default)]
    pub spreadsheet_url: Option<String>,

    #[serde(rename = "dateAdded", alias = "dataAdded", default)]
    pub date_added: Option<String>,

    #[serde(rename = "lastUpdated", default)]
    pub last_updated: Option<String>,

    #[serde(default)]
    pub hidden: bool,

    #[serde(default)]
    pub difficulties: Vec<ProfileDifficulty>,

    /// True for bundled starter presets; false for user-imported JSON or catalog benchmarks.
    #[serde(skip)]
    pub is_bundled: bool,

    /// True when loaded from the live-synced `evxl.app` catalog cache (`_evxl_catalog.json`).
    #[serde(skip)]
    pub is_evxl_catalog: bool,
}

fn default_rank_calc() -> String {
    "generic-energy".to_string()
}

fn default_accent_color() -> String {
    "#02A2DA".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProfileDifficulty {
    #[serde(rename = "difficultyName")]
    pub difficulty_name: String,

    #[serde(rename = "kovaaksBenchmarkId", default, deserialize_with = "deserialize_u64_flexible")]
    pub kovaaks_benchmark_id: u64,

    #[serde(default)]
    pub sharecode: Option<String>,

    #[serde(
        rename = "rankColors",
        default,
        deserialize_with = "deserialize_ordered_map",
        serialize_with = "serialize_ordered_map"
    )]
    pub rank_colors: Vec<(String, String)>,

    #[serde(default)]
    pub categories: Vec<ProfileCategory>,
}

impl ProfileDifficulty {
    pub fn rank_color_for(&self, rank_name: &str) -> Option<&str> {
        let target = rank_name.trim().to_ascii_lowercase();
        self.rank_colors
            .iter()
            .find(|(k, _)| k.trim().to_ascii_lowercase() == target)
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProfileCategory {
    #[serde(rename = "categoryName")]
    pub category_name: String,

    #[serde(default = "default_cat_color")]
    pub color: String,

    #[serde(default)]
    pub subcategories: Vec<ProfileSubcategory>,
}

fn default_cat_color() -> String {
    "#404055".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProfileSubcategory {
    #[serde(rename = "subcategoryName", default)]
    pub subcategory_name: String,

    #[serde(rename = "scenarioCount", default)]
    pub scenario_count: usize,

    #[serde(default = "default_subcat_color")]
    pub color: String,
}

fn default_subcat_color() -> String {
    "#606078".to_string()
}

fn de_null_default_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

fn de_null_default_i64<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<i64>::deserialize(deserializer)?.unwrap_or(0))
}

fn de_null_default_string_vec<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<Vec<Option<String>>>::deserialize(deserializer)?;
    Ok(opt
        .unwrap_or_default()
        .into_iter()
        .flatten()
        .filter(|s| !s.trim().is_empty())
        .collect())
}

/// Summary row returned by `https://kovaaks.com/webapp-backend/benchmarks/benchmark-list`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct KovaaksCatalogBenchmark {
    #[serde(default)]
    pub id: u64,
    #[serde(default, deserialize_with = "de_null_default_string")]
    pub name: String,
    #[serde(default, deserialize_with = "de_null_default_string")]
    pub description: String,
    #[serde(default, deserialize_with = "de_null_default_string")]
    pub author: String,
    #[serde(
        rename = "playCount",
        default,
        deserialize_with = "de_null_default_i64"
    )]
    pub play_count: i64,
    #[serde(default, deserialize_with = "de_null_default_string")]
    pub algorithm: String,
    #[serde(default, deserialize_with = "de_null_default_string_vec")]
    pub scenarios: Vec<String>,
}

impl KovaaksCatalogBenchmark {
    /// Wrap any KovaaK's catalog benchmark entry as a ready-to-sync `ProfileBenchmark`.
    pub fn to_profile_benchmark(&self) -> ProfileBenchmark {
        let abbr = self
            .name
            .split_whitespace()
            .filter_map(|w| w.chars().next())
            .take(3)
            .collect::<String>()
            .to_ascii_uppercase();
        ProfileBenchmark {
            benchmark_name: self.name.trim().to_string(),
            rank_calculation: "generic-energy".to_string(),
            abbreviation: if abbr.is_empty() { "KB".to_string() } else { abbr },
            color: "#38BDF8".to_string(),
            spreadsheet_url: None,
            date_added: None,
            last_updated: None,
            hidden: false,
            difficulties: vec![ProfileDifficulty {
                difficulty_name: "Main".to_string(),
                kovaaks_benchmark_id: self.id,
                sharecode: None,
                rank_colors: Vec::new(),
                categories: Vec::new(),
            }],
            is_bundled: false,
            is_evxl_catalog: false,
        }
    }
}

/// Strip a trailing difficulty label from a flat KovaaK's catalog benchmark name
/// (e.g. `"VT S5 Novice"` -> `("VT S5", "Novice", 1)`).
fn split_catalog_difficulty(raw_name: &str) -> (String, String, u8) {
    let trimmed = raw_name.trim();
    const DIFF_LEVELS: &[(&str, &str, u8)] = &[
        ("beginner", "Beginner", 1),
        ("entry", "Entry", 1),
        ("easier", "Easier", 1),
        ("easy", "Easy", 2),
        ("novice", "Novice", 2),
        ("medium", "Medium", 3),
        ("intermediate", "Intermediate", 3),
        ("main", "Main", 3),
        ("hard", "Hard", 4),
        ("advanced", "Advanced", 4),
        ("expert", "Expert", 5),
        ("elite", "Elite", 5),
        ("master", "Master", 5),
        ("ultimate", "Ultimate", 6),
        ("grandmaster", "Grandmaster", 6),
        ("celestial", "Celestial", 7),
        ("apex", "Apex", 7),
    ];

    let words: Vec<&str> = trimmed.split_whitespace().collect();
    if words.len() >= 2 {
        // Check last word or second-to-last word (e.g. "VT Novice S5" or "Voltaic S5 Novice").
        for &pos in &[words.len() - 1, words.len() - 2] {
            let clean_word = words[pos]
                .trim_matches(|c: char| !c.is_ascii_alphanumeric())
                .to_ascii_lowercase();
            if let Some(&(_, label, order)) =
                DIFF_LEVELS.iter().find(|&&(k, _, _)| k == clean_word)
            {
                let mut rest = Vec::with_capacity(words.len() - 1);
                for (i, w) in words.iter().enumerate() {
                    if i != pos {
                        rest.push(*w);
                    }
                }
                let base = rest
                    .join(" ")
                    .trim_matches(|c: char| c == '-' || c == ':' || c == '|' || c.is_whitespace())
                    .to_string();
                if base.len() >= 2 {
                    return (base, label.to_string(), order);
                }
            }
        }
    }
    (trimmed.to_string(), "Main".to_string(), 3)
}

/// Auto-group flat KovaaK's catalog entries that share a benchmark base name into
/// multi-difficulty `ProfileBenchmark` packs ordered from easiest to hardest.
pub fn group_kovaaks_catalog_benchmarks(items: &[KovaaksCatalogBenchmark]) -> Vec<ProfileBenchmark> {
    struct GroupBucket {
        display_name: String,
        total_plays: i64,
        entries: Vec<(u8, String, u64)>,
    }
    let mut groups: HashMap<String, GroupBucket> = HashMap::new();
    for item in items {
        if item.id == 0 || item.name.trim().is_empty() {
            continue;
        }
        let (base, diff_label, order) = split_catalog_difficulty(&item.name);
        let key = base.to_ascii_lowercase();
        let bucket = groups.entry(key).or_insert_with(|| GroupBucket {
            display_name: base,
            total_plays: 0,
            entries: Vec::new(),
        });
        bucket.total_plays = bucket.total_plays.saturating_add(item.play_count.max(0));
        if !bucket.entries.iter().any(|(_, _, id)| *id == item.id) {
            bucket.entries.push((order, diff_label, item.id));
        }
    }

    let mut ranked: Vec<GroupBucket> = groups.into_values().collect();
    ranked.sort_by(|a, b| {
        b.total_plays
            .cmp(&a.total_plays)
            .then_with(|| a.display_name.cmp(&b.display_name))
    });

    ranked
        .into_iter()
        .map(|mut g| {
            g.entries
                .sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)).then_with(|| a.2.cmp(&b.2)));
            let abbr = g
                .display_name
                .split_whitespace()
                .filter_map(|w| w.chars().next())
                .take(3)
                .collect::<String>()
                .to_ascii_uppercase();
            let mut seen_diff: HashMap<String, usize> = HashMap::new();
            let difficulties = g
                .entries
                .into_iter()
                .map(|(_, diff, id)| {
                    let count = seen_diff.entry(diff.clone()).or_insert(0);
                    *count += 1;
                    let diff_name = if *count > 1 {
                        format!("{diff} #{count}")
                    } else {
                        diff
                    };
                    ProfileDifficulty {
                        difficulty_name: diff_name,
                        kovaaks_benchmark_id: id,
                        sharecode: None,
                        rank_colors: Vec::new(),
                        categories: Vec::new(),
                    }
                })
                .collect();
            ProfileBenchmark {
                benchmark_name: g.display_name,
                rank_calculation: "generic-energy".to_string(),
                abbreviation: if abbr.is_empty() { "KB".to_string() } else { abbr },
                color: "#38BDF8".to_string(),
                spreadsheet_url: None,
                date_added: None,
                last_updated: None,
                hidden: false,
                difficulties,
                is_bundled: false,
                is_evxl_catalog: false,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// KovaaK's player-progress-rank-benchmark parsed definition (cached in SQLite)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BenchmarkRankMeta {
    pub name: String,
    pub color: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BenchmarkScenarioDef {
    pub name: String,
    pub leaderboard_id: String,
    /// Unscaled score thresholds for Rank 1 .. Rank R (strictly ascending).
    pub rank_maxes: Vec<f64>,
    /// Unscaled player score returned by `player-progress-rank-benchmark` (`raw_score / 100.0`),
    /// populated only when fetched with the active user's Steam ID.
    #[serde(default)]
    pub api_score: Option<f64>,
    #[serde(default)]
    pub api_leaderboard_rank: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BenchmarkApiCategory {
    pub name: String,
    pub scenarios: Vec<BenchmarkScenarioDef>,
}

/// Ordered, unscaled benchmark definition cached per `kovaaksBenchmarkId`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BenchmarkDefinition {
    pub benchmark_id: u64,
    /// Ranked tiers ONLY (excludes index 0 `"No Rank"`).
    pub ranks: Vec<BenchmarkRankMeta>,
    pub categories: Vec<BenchmarkApiCategory>,
    pub fetched_at: i64,
    #[serde(default)]
    pub fetched_for_steam_id: Option<String>,
}

#[derive(Deserialize)]
struct RawProgressResponse {
    #[serde(default, deserialize_with = "deserialize_ordered_map")]
    categories: Vec<(String, RawProgressCategory)>,
    #[serde(default)]
    ranks: Vec<RawProgressRank>,
}

#[derive(Deserialize)]
struct RawProgressCategory {
    #[serde(default, deserialize_with = "deserialize_ordered_map")]
    scenarios: Vec<(String, RawProgressScenario)>,
}

#[derive(Deserialize)]
struct RawProgressScenario {
    #[serde(default)]
    score: Option<f64>,
    #[serde(default)]
    leaderboard_rank: Option<i64>,
    #[serde(default)]
    rank_maxes: Vec<f64>,
    #[serde(default)]
    leaderboard_id: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct RawProgressRank {
    #[serde(default)]
    name: String,
    #[serde(default)]
    color: String,
}

/// Parse live JSON bytes from `/webapp-backend/benchmarks/player-progress-rank-benchmark`
/// while preserving exact category and scenario insertion order and unscaling `score / 100.0`.
pub fn parse_benchmark_progress_bytes(
    benchmark_id: u64,
    bytes: &[u8],
    fetched_at: i64,
    steam_id_for_scores: Option<&str>,
) -> Result<BenchmarkDefinition, String> {
    let raw: RawProgressResponse =
        serde_json::from_slice(bytes).map_err(|e| format!("Invalid benchmark JSON: {e}"))?;

    // KovaaK's returns index 0 = "No Rank" (or "Unranked"); drop that sentinel so `ranks[0]`
    // aligns with `rank_maxes[0]` (Rank 1).
    let mut ranks: Vec<BenchmarkRankMeta> = Vec::new();
    for (idx, r) in raw.ranks.into_iter().enumerate() {
        let trimmed = r.name.trim().to_string();
        if idx == 0
            && (trimmed.eq_ignore_ascii_case("no rank")
                || trimmed.eq_ignore_ascii_case("unranked")
                || trimmed.is_empty())
        {
            continue;
        }
        ranks.push(BenchmarkRankMeta {
            name: if trimmed.is_empty() {
                format!("Rank {}", ranks.len() + 1)
            } else {
                trimmed
            },
            color: r.color.trim().to_string(),
        });
    }

    let keep_scores = steam_id_for_scores.is_some_and(|s| !s.trim().is_empty());
    let mut categories = Vec::with_capacity(raw.categories.len());
    for (cat_name, cat) in raw.categories {
        let mut scenarios = Vec::with_capacity(cat.scenarios.len());
        for (sc_name, sc) in cat.scenarios {
            let lid = match sc.leaderboard_id {
                Some(serde_json::Value::Number(n)) => n.to_string(),
                Some(serde_json::Value::String(s)) => s.trim().to_string(),
                _ => String::new(),
            };
            // Empirically verified on live KovaaK's API: `score` is scaled by 100 (e.g. 144302 => 1443.02),
            // whereas `rank_maxes` are already unscaled (e.g. [910, 1020, 1110, 1240]).
            let api_score = if keep_scores {
                sc.score
                    .filter(|s| s.is_finite() && *s > 0.0)
                    .map(|s| s / 100.0)
            } else {
                None
            };
            let api_leaderboard_rank = if keep_scores {
                sc.leaderboard_rank.filter(|r| *r > 0)
            } else {
                None
            };
            scenarios.push(BenchmarkScenarioDef {
                name: sc_name.trim().to_string(),
                leaderboard_id: lid,
                rank_maxes: sc.rank_maxes,
                api_score,
                api_leaderboard_rank,
            });
        }
        if !scenarios.is_empty() {
            categories.push(BenchmarkApiCategory {
                name: cat_name.trim().to_string(),
                scenarios,
            });
        }
    }

    if categories.is_empty() {
        return Err(format!(
            "Benchmark {benchmark_id} returned no categories or scenarios"
        ));
    }

    // If KovaaK's omitted `ranks`, synthesize generic rank labels matching max `rank_maxes.len()`.
    if ranks.is_empty() {
        let max_tiers = categories
            .iter()
            .flat_map(|c| c.scenarios.iter())
            .map(|s| s.rank_maxes.len())
            .max()
            .unwrap_or(0);
        for i in 1..=max_tiers {
            ranks.push(BenchmarkRankMeta {
                name: format!("Tier {i}"),
                color: "#85FA85".to_string(),
            });
        }
    }

    Ok(BenchmarkDefinition {
        benchmark_id,
        ranks,
        categories,
        fetched_at,
        fetched_for_steam_id: steam_id_for_scores
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
    })
}

// ---------------------------------------------------------------------------
// Top-100 Scenario Sensitivity & Telemetry stats (from /leaderboard/scores/global)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TopLeaderboardPlayer {
    pub rank: i64,
    pub display_name: String,
    pub score: f64,
    pub accuracy: Option<f64>,
    pub cm360: Option<f64>,
    pub fov: Option<f64>,
    pub avg_fps: Option<f64>,
    pub country: Option<String>,
    pub steam_id: Option<String>,
    pub date: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SensitivityDistribution {
    pub sample_count: usize,
    pub excluded_outliers: usize,
    pub min: f64,
    pub q1: f64,
    pub median: f64,
    pub mean: f64,
    pub q3: f64,
    pub max: f64,
    /// 12-bin histogram counts over `[min, max]`.
    pub hist_counts: Vec<u32>,
    pub median_fov: Option<f64>,
    pub median_fps: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ScenarioTopMeta {
    pub lid: String,
    pub fetched_at: i64,
    pub total_entries: i64,
    pub sens: SensitivityDistribution,
    pub top_players: Vec<TopLeaderboardPlayer>,
    /// Score anchors `[rank_1, rank_10, rank_25, rank_50, rank_100]` when >= 10 top scores exist.
    #[serde(default)]
    pub score_anchors: Option<[f64; 5]>,
}

impl SensitivityDistribution {
    /// Construct a boxplot-ready distribution from compact published `CompactTopMeta` quantiles.
    pub fn from_compact(meta: &CompactTopMeta) -> Self {
        let Some([p10, p25, p50, p75, p90]) = meta.cm else {
            return Self {
                median_fov: meta.fov,
                median_fps: meta.fps,
                ..Default::default()
            };
        };
        Self {
            sample_count: meta.n as usize,
            excluded_outliers: 0,
            min: p10,
            q1: p25,
            median: p50,
            mean: (p25 + 2.0 * p50 + p75) / 4.0,
            q3: p75,
            max: p90,
            hist_counts: Vec::new(),
            median_fov: meta.fov,
            median_fps: meta.fps,
        }
    }
}

impl ScenarioTopMeta {
    /// Convert full live top-100 telemetry into the compact form stored on `scenarios.top_meta_json`.
    pub fn to_compact(&self) -> CompactTopMeta {
        let round1 = |v: f64| (v * 10.0).round() / 10.0;
        let cm = (self.sens.sample_count > 0).then(|| {
            [
                round1(self.sens.min),
                round1(self.sens.q1),
                round1(self.sens.median),
                round1(self.sens.q3),
                round1(self.sens.max),
            ]
        });
        CompactTopMeta {
            n: self.sens.sample_count.min(u16::MAX as usize) as u16,
            cm,
            fov: self.sens.median_fov.map(round1),
            fps: self.sens.median_fps.map(|v| v.round()),
            sc: self.score_anchors,
        }
    }
}

/// Compute outlier-filtered `cm/360` quartiles, mean, median FOV/FPS, and 12-bin histogram.
pub fn compute_sensitivity_distribution(
    raw_cm360: &[f64],
    raw_fov: &[f64],
    raw_fps: &[f64],
) -> SensitivityDistribution {
    let mut valid: Vec<f64> = Vec::with_capacity(raw_cm360.len());
    let mut excluded_outliers = 0usize;
    for &v in raw_cm360 {
        if v.is_finite() && (2.0..=200.0).contains(&v) {
            valid.push(v);
        } else if v.is_finite() && v > 0.0 {
            excluded_outliers += 1;
        }
    }
    valid.sort_by(|a, b| a.total_cmp(b));

    // Apply standard Tukey 1.5*IQR outlier trimming when N >= 8 (matching evxl's boxplot).
    if valid.len() >= 8 {
        let q1_raw = quantile_sorted(&valid, 0.25);
        let q3_raw = quantile_sorted(&valid, 0.75);
        let iqr = (q3_raw - q1_raw).max(0.5);
        let lo = (q1_raw - 1.5 * iqr).max(2.0);
        let hi = (q3_raw + 1.5 * iqr).min(200.0);
        let before = valid.len();
        let trimmed: Vec<f64> = valid
            .iter()
            .copied()
            .filter(|&x| x >= lo && x <= hi)
            .collect();
        if trimmed.len() >= 4 {
            excluded_outliers += before - trimmed.len();
            valid = trimmed;
        }
    }

    let median_fov = median_positive(raw_fov, 40.0, 179.0);
    let median_fps = median_positive(raw_fps, 15.0, 2500.0);

    if valid.is_empty() {
        return SensitivityDistribution {
            excluded_outliers,
            median_fov,
            median_fps,
            ..Default::default()
        };
    }

    let n = valid.len();
    let min = valid[0];
    let max = valid[n - 1];
    let q1 = quantile_sorted(&valid, 0.25);
    let median = quantile_sorted(&valid, 0.50);
    let q3 = quantile_sorted(&valid, 0.75);
    let mean = valid.iter().sum::<f64>() / n as f64;

    const BINS: usize = 12;
    let mut hist_counts = vec![0u32; BINS];
    let span = (max - min).max(1e-6);
    for &v in &valid {
        let idx = (((v - min) / span) * BINS as f64).floor() as usize;
        hist_counts[idx.min(BINS - 1)] += 1;
    }

    SensitivityDistribution {
        sample_count: n,
        excluded_outliers,
        min,
        q1,
        median,
        mean,
        q3,
        max,
        hist_counts,
        median_fov,
        median_fps,
    }
}

fn quantile_sorted(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let idx = p.clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
    let lo = idx.floor() as usize;
    let hi = idx.ceil() as usize;
    let frac = idx - lo as f64;
    sorted[lo] * (1.0 - frac) + sorted[hi] * frac
}

fn median_positive(values: &[f64], lo: f64, hi: f64) -> Option<f64> {
    let mut clean: Vec<f64> = values
        .iter()
        .copied()
        .filter(|v| v.is_finite() && *v >= lo && *v <= hi)
        .collect();
    if clean.is_empty() {
        return None;
    }
    clean.sort_by(|a, b| a.total_cmp(b));
    Some(quantile_sorted(&clean, 0.5))
}

// ---------------------------------------------------------------------------
// Rank Calculation Methods
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RankCalcKind {
    VtEnergy,
    GenericEnergy,
    GenericEnergyUncapped,
    GenericEnergyAlt,
    CategoryMeanEnergy,
    TopHalfSubcatEnergy,
    RaS5,
    Basic,
    Complete,
    Routine,
    Tsk,
    CountThreshold(usize),
    FallbackGenericEnergy,
}

impl RankCalcKind {
    pub fn from_id(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "vt-energy" => Self::VtEnergy,
            "generic-energy" | "good-energy" | "grit-energy" | "realm-energy" | "val-energy" => {
                Self::GenericEnergy
            }
            "generic-energy-uncapped" => Self::GenericEnergyUncapped,
            "generic-energy-alt" => Self::GenericEnergyAlt,
            "33" => Self::TopHalfSubcatEnergy,
            "dm" | "dm-s3" | "mira" | "mira-apex" | "avasive" | "avasive-s2" | "ca-s1"
            | "cb-s1" | "sa-s2" | "snakbox" | "ssb2" | "iris" | "jade-palace" | "mh"
            | "mh-precise" | "mh-reactive" | "mh-tracking" | "envision-static"
            | "m0narcs-micro" | "miyu" | "rxzu" => Self::CategoryMeanEnergy,
            "ra-s5" | "ra-s4" => Self::RaS5,
            "basic" | "default" | "aoi" | "aplus-s1" | "aplus-alt" | "xyz" | "xyz2"
            | "xyz-smoothness-v2" | "selectable-top-n" => Self::Basic,
            "complete" => Self::Complete,
            "routine" => Self::Routine,
            "tsk" => Self::Tsk,
            "dojo2" => Self::CountThreshold(3),
            "dojo" => Self::CountThreshold(4),
            "dojo3" | "tpt" => Self::CountThreshold(5),
            "e1se" => Self::CountThreshold(6),
            "asb" => Self::CountThreshold(8),
            "hewchy" => Self::CountThreshold(12),
            _ => Self::FallbackGenericEnergy,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::VtEnergy => "VT Energy (Harmonic)",
            Self::GenericEnergy => "Energy (Harmonic)",
            Self::GenericEnergyUncapped => "Energy (Uncapped)",
            Self::GenericEnergyAlt => "Energy (Mean)",
            Self::CategoryMeanEnergy => "Energy (Subcat Mean)",
            Self::TopHalfSubcatEnergy => "33 (Top-Half Subcat)",
            Self::RaS5 => "rA S5 (Top-2 Harmonic)",
            Self::Basic => "Basic (Min Subcategory)",
            Self::Complete => "Complete (All Scenarios)",
            Self::Routine => "Routine (50% Scenarios)",
            Self::Tsk => "TSK (Count Threshold)",
            Self::CountThreshold(_) => "Count Threshold",
            Self::FallbackGenericEnergy => "Energy (Fallback)",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::VtEnergy => {
                "Best non-strafe scenario energy per subcategory, combined with harmonic mean (100/rank, capped at max rank + 100). Complete requires every scenario at or above overall rank."
            }
            Self::GenericEnergy => {
                "Best scenario energy per subcategory, combined with harmonic mean (100/rank, capped at max rank + 100). Complete requires every scenario at or above overall rank."
            }
            Self::GenericEnergyUncapped => {
                "Best scenario energy per subcategory combined with harmonic mean, continuing uncapped past the top threshold."
            }
            Self::GenericEnergyAlt => {
                "Linear scenario energy (0 -> 100 up to Rank 1, capped at max rank + 50), averaged across all scenarios."
            }
            Self::CategoryMeanEnergy => {
                "Best scenario energy per subcategory averaged across subcategories (100/rank)."
            }
            Self::TopHalfSubcatEnergy => {
                "Each subcategory averages its top half of scenario energies (rounded up), averaged across subcategories."
            }
            Self::RaS5 => {
                "Subcategory energy is the mean of its top 2 scenario energies; overall energy is the harmonic mean across subcategories."
            }
            Self::Basic => {
                "Each subcategory takes its best scenario rank; overall rank is the lowest subcategory rank (unranked if any subcategory is unranked)."
            }
            Self::Complete => {
                "Overall rank equals the lowest rank across every scenario in the benchmark."
            }
            Self::Routine => "Achieve a rank by hitting it on at least 50% of scenarios.",
            Self::Tsk => {
                "Difficulty-specific scenario count threshold (e.g. Beginner 4, Main 8, Static 9, Ultimate 12 / 10 max)."
            }
            Self::CountThreshold(_) => {
                "Achieve a rank by hitting it on at least the required number of scenarios."
            }
            Self::FallbackGenericEnergy => {
                "Custom evxl rank formula not natively implemented; using harmonic subcategory energy approximation."
            }
        }
    }

    pub fn uses_energy(self) -> bool {
        matches!(
            self,
            Self::VtEnergy
                | Self::GenericEnergy
                | Self::GenericEnergyUncapped
                | Self::GenericEnergyAlt
                | Self::CategoryMeanEnergy
                | Self::TopHalfSubcatEnergy
                | Self::RaS5
                | Self::FallbackGenericEnergy
        )
    }
}

/// Compute continuous scenario energy (`100.0` per rank tier).
pub fn compute_scenario_energy(score: f64, rank_maxes: &[f64], kind: RankCalcKind) -> f64 {
    if !score.is_finite() || score <= 0.0 || rank_maxes.is_empty() {
        return 0.0;
    }
    let r = rank_maxes.len();
    let t1 = rank_maxes[0];
    if !t1.is_finite() || t1 <= 0.0 {
        return 0.0;
    }

    if score < t1 {
        if kind == RankCalcKind::GenericEnergyAlt {
            return ((score / t1) * 100.0).clamp(0.0, 100.0);
        }
        // 1 fake rank below Rank 1 (extrapolated step below t1, floored at 0).
        let t0 = if r >= 2 && rank_maxes[1] > t1 {
            (2.0 * t1 - rank_maxes[1]).max(0.0)
        } else {
            0.0
        };
        let denom = (t1 - t0).max(1e-6);
        return (((score - t0) / denom) * 100.0).clamp(0.0, 100.0);
    }

    for k in 0..(r - 1) {
        let lo = rank_maxes[k];
        let hi = rank_maxes[k + 1];
        if score < hi {
            let span = (hi - lo).max(1e-6);
            return (k + 1) as f64 * 100.0 + ((score - lo) / span).clamp(0.0, 1.0) * 100.0;
        }
    }

    // At or above top threshold `rank_maxes[r - 1]`.
    let top = rank_maxes[r - 1];
    let step = if r >= 2 && top > rank_maxes[r - 2] {
        top - rank_maxes[r - 2]
    } else {
        top.max(1e-6)
    };
    let raw = r as f64 * 100.0 + ((score - top) / step).max(0.0) * 100.0;
    match kind {
        RankCalcKind::GenericEnergyUncapped => raw,
        RankCalcKind::GenericEnergyAlt => raw.min(r as f64 * 100.0 + 50.0),
        _ => raw.min((r + 1) as f64 * 100.0),
    }
}

/// 0-based count of achieved rank tiers (`0` = unranked, `1..=R` = Rank 1..R).
pub fn scenario_rank_index(score: f64, rank_maxes: &[f64]) -> usize {
    if !score.is_finite() || score <= 0.0 {
        return 0;
    }
    let mut achieved = 0usize;
    for &t in rank_maxes {
        if t.is_finite() && score + 1e-6 >= t {
            achieved += 1;
        } else {
            break;
        }
    }
    achieved
}

/// Per-tier fill fraction in `0.0..=1.0` for colored threshold columns.
pub fn scenario_tier_fills(score: f64, rank_maxes: &[f64]) -> Vec<f64> {
    let mut out = Vec::with_capacity(rank_maxes.len());
    if !score.is_finite() || score <= 0.0 {
        out.resize(rank_maxes.len(), 0.0);
        return out;
    }
    let mut prev = 0.0;
    for &t in rank_maxes {
        let span = (t - prev).max(1e-6);
        let fill = ((score - prev) / span).clamp(0.0, 1.0);
        out.push(fill);
        prev = t;
    }
    out
}

pub fn harmonic_mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut recip_sum = 0.0;
    for &v in values {
        if !v.is_finite() || v <= 1e-9 {
            return 0.0;
        }
        recip_sum += 1.0 / v;
    }
    if recip_sum <= 1e-12 {
        0.0
    } else {
        values.len() as f64 / recip_sum
    }
}

fn tsk_required_count(difficulty_name: &str, total_scenarios: usize) -> (usize, Option<usize>) {
    let d = difficulty_name.trim().to_ascii_lowercase();
    if d == "beginner" {
        (4, None)
    } else if d == "main" {
        (8, None)
    } else if d == "ultimate" {
        (12, Some(10))
    } else if d == "static" {
        (9, None)
    } else if d == "strafes" {
        (7, None)
    } else if d.contains("bouncesphere") {
        (4, Some(2))
    } else if d.contains("reactive") {
        (6, Some(4))
    } else if d == "beginner classic" {
        (5, None)
    } else if d == "main classic" {
        (7, None)
    } else if d == "extra classic" {
        (9, Some(4))
    } else {
        (total_scenarios.div_ceil(2).max(1), None)
    }
}

// ---------------------------------------------------------------------------
// Evaluated Benchmark View & Benchmark Potential
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScoreSource {
    None,
    LocalCsv,
    TrackerApi,
    BenchmarkApi,
    WhatIf,
}

impl ScoreSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "Unplayed",
            Self::LocalCsv => "Local CSV",
            Self::TrackerApi => "Leaderboard",
            Self::BenchmarkApi => "Benchmark API",
            Self::WhatIf => "What-If",
        }
    }
}

#[derive(Debug, Clone)]
pub struct BenchmarkPotentialInfo {
    pub score: i64,
    pub marginal_energy: f64,
    pub unblocks_overall_rank: bool,
    pub unblocks_complete: bool,
    pub blocks_complete: bool,
    pub next_rank_name: Option<String>,
    pub next_threshold: Option<f64>,
    pub gap_to_next: Option<f64>,
    pub hit_prob: f64,
    pub duration_secs: f64,
    pub reason_tag: String,
}

#[derive(Debug, Clone)]
pub struct EvaluatedBenchmarkScenario {
    pub index: usize,
    pub category_name: String,
    pub category_color: String,
    pub subcategory_name: String,
    pub subcategory_color: String,
    pub name: String,
    pub leaderboard_id: String,
    pub score: f64,
    pub raw_score_before_what_if: f64,
    pub source: ScoreSource,
    pub rank_maxes: Vec<f64>,
    pub rank_idx: usize,
    pub rank_name: String,
    pub rank_color: String,
    pub energy: f64,
    pub tier_fills: Vec<f64>,
    /// Percentage toward the next rank threshold (or % of top threshold if maxed).
    pub next_progress_pct: f64,
    pub friend_score: Option<f64>,
    pub friend_rank_idx: Option<usize>,
    pub friend_energy: Option<f64>,
    pub potential: BenchmarkPotentialInfo,
    pub global_potential: Option<i64>,
    pub entries: Option<i64>,
    pub local_runs: u32,
}

#[derive(Debug, Clone)]
pub struct EvaluatedSubcategory {
    pub category_name: String,
    pub category_color: String,
    pub subcategory_name: String,
    pub subcategory_color: String,
    pub scenario_indices: Vec<usize>,
    pub energy: f64,
    pub rank_idx: usize,
    pub rank_name: String,
    pub friend_energy: Option<f64>,
    pub counted_in_overall: bool,
}

#[derive(Debug, Clone)]
pub struct EvaluatedCategory {
    pub category_name: String,
    pub category_color: String,
    pub subcategory_indices: Vec<usize>,
    pub avg_energy: f64,
    pub friend_avg_energy: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct EvaluatedBenchmark {
    pub benchmark_name: String,
    pub difficulty_name: String,
    pub benchmark_id: u64,
    pub sharecode: Option<String>,
    pub spreadsheet_url: Option<String>,
    pub calc_kind: RankCalcKind,
    pub calc_raw: String,
    pub ranks: Vec<BenchmarkRankMeta>,
    pub scenarios: Vec<EvaluatedBenchmarkScenario>,
    pub subcategories: Vec<EvaluatedSubcategory>,
    pub categories: Vec<EvaluatedCategory>,
    pub overall_energy: f64,
    pub overall_rank_idx: usize,
    pub overall_rank_name: String,
    pub overall_rank_color: String,
    pub is_complete: bool,
    pub next_overall_rank_name: Option<String>,
    pub overall_progress_to_next: f64,
    pub friend_name: Option<String>,
    pub friend_overall_energy: Option<f64>,
    pub friend_overall_rank_name: Option<String>,
    pub friend_is_complete: bool,
    pub has_what_if_edits: bool,
    pub top_push_scenario_idx: Option<usize>,
}

/// Internal layout mapping flat scenarios onto categories & subcategories.
#[derive(Debug, Clone)]
struct MappedScenarioSlot<'a> {
    category_name: String,
    category_color: String,
    subcategory_name: String,
    subcategory_color: String,
    def: &'a BenchmarkScenarioDef,
}

fn map_profile_slots<'a>(
    profile_diff: &ProfileDifficulty,
    def: &'a BenchmarkDefinition,
) -> Vec<MappedScenarioSlot<'a>> {
    // Flatten KovaaK's ordered scenarios.
    let flat_api: Vec<(&str, &BenchmarkScenarioDef)> = def
        .categories
        .iter()
        .flat_map(|c| c.scenarios.iter().map(move |s| (c.name.as_str(), s)))
        .collect();

    let total_profile_slots: usize = profile_diff
        .categories
        .iter()
        .flat_map(|c| c.subcategories.iter())
        .map(|s| s.scenario_count)
        .sum();

    if total_profile_slots > 0 && total_profile_slots <= flat_api.len() {
        let mut out = Vec::with_capacity(flat_api.len());
        let mut cursor = 0usize;
        for cat in &profile_diff.categories {
            let cat_name = cat.category_name.trim().to_string();
            for sub in &cat.subcategories {
                let sub_name = if sub.subcategory_name.trim().is_empty() {
                    cat_name.clone()
                } else {
                    sub.subcategory_name.trim().to_string()
                };
                for _ in 0..sub.scenario_count {
                    if let Some(&(_, sc)) = flat_api.get(cursor) {
                        out.push(MappedScenarioSlot {
                            category_name: cat_name.clone(),
                            category_color: cat.color.clone(),
                            subcategory_name: sub_name.clone(),
                            subcategory_color: sub.color.clone(),
                            def: sc,
                        });
                        cursor += 1;
                    }
                }
            }
        }
        // Append any trailing scenarios if KovaaK's added extra ones to the benchmark.
        while cursor < flat_api.len() {
            let (api_cat, sc) = flat_api[cursor];
            out.push(MappedScenarioSlot {
                category_name: api_cat.to_string(),
                category_color: default_cat_color(),
                subcategory_name: api_cat.to_string(),
                subcategory_color: default_subcat_color(),
                def: sc,
            });
            cursor += 1;
        }
        return out;
    }

    // Fallback: use KovaaK's API categories directly (e.g. for catalog-imported benchmarks).
    const CAT_PALETTE: &[&str] = &["#CC0000", "#1155CC", "#674EA7", "#2E7D6B", "#B45309"];
    let mut out = Vec::with_capacity(flat_api.len());
    for (ci, cat) in def.categories.iter().enumerate() {
        let color = CAT_PALETTE[ci % CAT_PALETTE.len()].to_string();
        for sc in &cat.scenarios {
            out.push(MappedScenarioSlot {
                category_name: cat.name.clone(),
                category_color: color.clone(),
                subcategory_name: cat.name.clone(),
                subcategory_color: color.clone(),
                def: sc,
            });
        }
    }
    out
}

#[derive(Debug, Clone)]
struct AggregateOutcome {
    overall_energy: f64,
    overall_rank_idx: usize,
    is_complete: bool,
    sub_energies: Vec<f64>,
    sub_ranks: Vec<usize>,
    sub_counted: Vec<bool>,
}

fn aggregate_benchmark_scores(
    scores: &[f64],
    rank_maxes_per_sc: &[&[f64]],
    sub_slices: &[(String, Vec<usize>)],
    num_ranks: usize,
    kind: RankCalcKind,
    difficulty_name: &str,
) -> AggregateOutcome {
    let n = scores.len();
    let sc_energies: Vec<f64> = (0..n)
        .map(|i| compute_scenario_energy(scores[i], rank_maxes_per_sc[i], kind))
        .collect();
    let sc_ranks: Vec<usize> = (0..n)
        .map(|i| scenario_rank_index(scores[i], rank_maxes_per_sc[i]))
        .collect();

    let mut sub_energies = Vec::with_capacity(sub_slices.len());
    let mut sub_ranks = Vec::with_capacity(sub_slices.len());
    let mut sub_counted = Vec::with_capacity(sub_slices.len());
    let mut counted_energies = Vec::with_capacity(sub_slices.len());

    for (sub_name, idxs) in sub_slices {
        let is_strafe = sub_name.to_ascii_lowercase().contains("strafe");
        let counted = !(kind == RankCalcKind::VtEnergy && is_strafe);
        let sub_e = if idxs.is_empty() {
            0.0
        } else if kind == RankCalcKind::RaS5 {
            let mut vals: Vec<f64> = idxs.iter().map(|&i| sc_energies[i]).collect();
            vals.sort_by(|a, b| b.total_cmp(a));
            let take = vals.len().min(2);
            vals[..take].iter().sum::<f64>() / take as f64
        } else if kind == RankCalcKind::TopHalfSubcatEnergy {
            let mut vals: Vec<f64> = idxs.iter().map(|&i| sc_energies[i]).collect();
            vals.sort_by(|a, b| b.total_cmp(a));
            let take = vals.len().div_ceil(2).max(1);
            vals[..take].iter().sum::<f64>() / take as f64
        } else {
            idxs.iter()
                .map(|&i| sc_energies[i])
                .fold(0.0_f64, f64::max)
        };
        let sub_r = idxs.iter().map(|&i| sc_ranks[i]).max().unwrap_or(0);
        sub_energies.push(sub_e);
        sub_ranks.push(sub_r);
        sub_counted.push(counted);
        if counted {
            counted_energies.push(sub_e);
        }
    }

    // If every subcategory happened to be named "strafe", include all of them.
    if counted_energies.is_empty() {
        counted_energies.extend_from_slice(&sub_energies);
        for c in &mut sub_counted {
            *c = true;
        }
    }

    let overall_energy = match kind {
        RankCalcKind::GenericEnergyAlt => {
            if n == 0 {
                0.0
            } else {
                sc_energies.iter().sum::<f64>() / n as f64
            }
        }
        RankCalcKind::CategoryMeanEnergy | RankCalcKind::TopHalfSubcatEnergy => {
            if counted_energies.is_empty() {
                0.0
            } else {
                counted_energies.iter().sum::<f64>() / counted_energies.len() as f64
            }
        }
        _ => harmonic_mean(&counted_energies),
    };

    let overall_rank_idx = match kind {
        RankCalcKind::VtEnergy
        | RankCalcKind::GenericEnergy
        | RankCalcKind::GenericEnergyUncapped
        | RankCalcKind::GenericEnergyAlt
        | RankCalcKind::CategoryMeanEnergy
        | RankCalcKind::TopHalfSubcatEnergy
        | RankCalcKind::RaS5
        | RankCalcKind::FallbackGenericEnergy => {
            ((overall_energy / 100.0).floor().max(0.0) as usize).min(num_ranks)
        }
        RankCalcKind::Basic => sub_ranks.iter().copied().min().unwrap_or(0),
        RankCalcKind::Complete => sc_ranks.iter().copied().min().unwrap_or(0),
        RankCalcKind::Routine => {
            let req = n.div_ceil(2).max(1);
            let mut best = 0;
            for r in 1..=num_ranks {
                if sc_ranks.iter().filter(|&&sr| sr >= r).count() >= req {
                    best = r;
                }
            }
            best
        }
        RankCalcKind::CountThreshold(req_fixed) => {
            let req = req_fixed.min(n).max(1);
            let mut best = 0;
            for r in 1..=num_ranks {
                if sc_ranks.iter().filter(|&&sr| sr >= r).count() >= req {
                    best = r;
                }
            }
            best
        }
        RankCalcKind::Tsk => {
            let (base_req, max_rank_req) = tsk_required_count(difficulty_name, n);
            let mut best = 0;
            for r in 1..=num_ranks {
                let req = if r == num_ranks {
                    max_rank_req.unwrap_or(base_req)
                } else {
                    base_req
                };
                if sc_ranks.iter().filter(|&&sr| sr >= r).count() >= req {
                    best = r;
                }
            }
            best
        }
    };

    let is_complete = overall_rank_idx >= 1
        && !sc_ranks.is_empty()
        && sc_ranks.iter().all(|&sr| sr >= overall_rank_idx);

    AggregateOutcome {
        overall_energy,
        overall_rank_idx,
        is_complete,
        sub_energies,
        sub_ranks,
        sub_counted,
    }
}

fn parse_score_f64(raw: &str) -> Option<f64> {
    let cleaned = raw.trim().replace(',', "");
    let v = cleaned.parse::<f64>().ok()?;
    (v.is_finite() && v > 0.0).then_some(v)
}

/// Evaluate a benchmark difficulty against live local CSV scores, cached leaderboard scores,
/// optional friend comparison, What-If edits, and global `PotentialBreakdown` signals.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_benchmark(
    profile: &ProfileBenchmark,
    diff_idx: usize,
    def: &BenchmarkDefinition,
    scenarios_catalog: &[ScenarioRecord],
    scores_map: &HashMap<String, ScoreRecord>,
    local_stats: &HashMap<String, LocalScenarioStats>,
    global_breakdowns: &HashMap<String, PotentialBreakdown>,
    what_if_overrides: &HashMap<String, f64>,
    compare_friend: Option<&str>,
) -> Option<EvaluatedBenchmark> {
    let profile_diff = profile.difficulties.get(diff_idx)?;
    let calc_kind = RankCalcKind::from_id(&profile.rank_calculation);
    let slots = map_profile_slots(profile_diff, def);
    if slots.is_empty() {
        return None;
    }

    // Build rank metadata preferring profile's `rankColors` over KovaaK's default colors.
    let ranks: Vec<BenchmarkRankMeta> = def
        .ranks
        .iter()
        .map(|r| {
            let color = profile_diff
                .rank_color_for(&r.name)
                .map(str::to_string)
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| {
                    if r.color.is_empty() {
                        "#85FA85".to_string()
                    } else {
                        r.color.clone()
                    }
                });
            BenchmarkRankMeta {
                name: r.name.clone(),
                color,
            }
        })
        .collect();
    let num_ranks = ranks.len();

    // Normalized name -> ScenarioRecord lookup for bridging LIDs and entry counts.
    let mut norm_to_sc: HashMap<String, &ScenarioRecord> =
        HashMap::with_capacity(scenarios_catalog.len());
    let mut lid_to_sc: HashMap<&str, &ScenarioRecord> =
        HashMap::with_capacity(scenarios_catalog.len());
    for sc in scenarios_catalog {
        lid_to_sc.insert(sc.lid.as_str(), sc);
        norm_to_sc.insert(normalize_scenario_name(&sc.name), sc);
    }

    // Normalized name -> LocalScenarioStats lookup.
    let mut norm_to_local: HashMap<String, &LocalScenarioStats> =
        HashMap::with_capacity(local_stats.len());
    for (name, st) in local_stats {
        norm_to_local.insert(normalize_scenario_name(name), st);
    }

    // Group scenarios into ordered subcategories & categories.
    let mut sub_slices: Vec<(String, String, String, String, Vec<usize>)> = Vec::new();
    for (idx, slot) in slots.iter().enumerate() {
        if let Some(last) = sub_slices.last_mut()
            && last.0 == slot.category_name
            && last.2 == slot.subcategory_name
        {
            last.4.push(idx);
        } else {
            sub_slices.push((
                slot.category_name.clone(),
                slot.category_color.clone(),
                slot.subcategory_name.clone(),
                slot.subcategory_color.clone(),
                vec![idx],
            ));
        }
    }
    let agg_sub_slices: Vec<(String, Vec<usize>)> = sub_slices
        .iter()
        .map(|(_, _, sub_name, _, idxs)| (sub_name.clone(), idxs.clone()))
        .collect();

    // Resolve live scores, sources, and friend scores per slot.
    let mut effective_scores = Vec::with_capacity(slots.len());
    let mut raw_scores = Vec::with_capacity(slots.len());
    let mut sources = Vec::with_capacity(slots.len());
    let mut friend_scores_vec: Vec<Option<f64>> = Vec::with_capacity(slots.len());
    let mut resolved_lids: Vec<String> = Vec::with_capacity(slots.len());
    let mut resolved_entries: Vec<Option<i64>> = Vec::with_capacity(slots.len());
    let mut resolved_locals: Vec<Option<&LocalScenarioStats>> = Vec::with_capacity(slots.len());
    let mut has_what_if_edits = false;

    let friend_lower = compare_friend.map(|f| f.trim().to_ascii_lowercase());

    for slot in &slots {
        let norm = normalize_scenario_name(&slot.def.name);
        let cat_sc = (!slot.def.leaderboard_id.is_empty())
            .then(|| lid_to_sc.get(slot.def.leaderboard_id.as_str()).copied())
            .flatten()
            .or_else(|| norm_to_sc.get(&norm).copied());

        let effective_lid = if !slot.def.leaderboard_id.is_empty() {
            slot.def.leaderboard_id.clone()
        } else {
            cat_sc.map(|s| s.lid.clone()).unwrap_or_default()
        };

        let score_rec = if !effective_lid.is_empty() {
            scores_map.get(&effective_lid)
        } else {
            None
        };
        let tracker_score = score_rec
            .and_then(|r| r.user.as_ref())
            .and_then(|u| parse_score_f64(&u.score));
        let lstat = local_stats
            .get(&slot.def.name)
            .or_else(|| norm_to_local.get(&norm).copied());
        let local_best = lstat
            .and_then(|ls| ls.best_score)
            .filter(|v| v.is_finite() && *v > 0.0);
        let api_score = slot.def.api_score.filter(|v| v.is_finite() && *v > 0.0);

        let mut best = 0.0_f64;
        let mut src = ScoreSource::None;
        if let Some(v) = api_score
            && v > best
        {
            best = v;
            src = ScoreSource::BenchmarkApi;
        }
        if let Some(v) = tracker_score
            && v > best
        {
            best = v;
            src = ScoreSource::TrackerApi;
        }
        if let Some(v) = local_best
            && v > best
        {
            best = v;
            src = ScoreSource::LocalCsv;
        }

        raw_scores.push(best);
        if let Some(&sim_v) = what_if_overrides
            .get(&slot.def.name)
            .or_else(|| what_if_overrides.get(&effective_lid))
            && sim_v.is_finite()
            && sim_v >= 0.0
        {
            effective_scores.push(sim_v);
            sources.push(ScoreSource::WhatIf);
            has_what_if_edits = true;
        } else {
            effective_scores.push(best);
            sources.push(src);
        }

        let f_score = friend_lower.as_deref().and_then(|fl| {
            score_rec.and_then(|sr| {
                sr.friends
                    .iter()
                    .find(|fr| fr.friend.trim().to_ascii_lowercase() == fl)
                    .and_then(|fr| parse_score_f64(&fr.score))
            })
        });
        friend_scores_vec.push(f_score);
        resolved_lids.push(effective_lid);
        resolved_entries.push(cat_sc.map(|s| s.entries));
        resolved_locals.push(lstat);
    }

    let rank_maxes_refs: Vec<&[f64]> = slots
        .iter()
        .map(|s| s.def.rank_maxes.as_slice())
        .collect();

    let base_agg = aggregate_benchmark_scores(
        &effective_scores,
        &rank_maxes_refs,
        &agg_sub_slices,
        num_ranks,
        calc_kind,
        &profile_diff.difficulty_name,
    );

    let friend_agg = if compare_friend.is_some() {
        let f_vals: Vec<f64> = friend_scores_vec.iter().map(|o| o.unwrap_or(0.0)).collect();
        Some(aggregate_benchmark_scores(
            &f_vals,
            &rank_maxes_refs,
            &agg_sub_slices,
            num_ranks,
            calc_kind,
            &profile_diff.difficulty_name,
        ))
    } else {
        None
    };

    // Compute per-scenario Benchmark Potential by simulating hitting the next rank threshold
    // on each scenario and weighting marginal rank/energy impact by attainment probability
    // and existing PotentialBreakdown practice signals!
    let mut evaluated_scenarios = Vec::with_capacity(slots.len());
    let mut sim_scores = effective_scores.clone();

    for i in 0..slots.len() {
        let slot = &slots[i];
        let score = effective_scores[i];
        let rmax = slot.def.rank_maxes.as_slice();
        let r_idx = scenario_rank_index(score, rmax);
        let sc_energy = compute_scenario_energy(score, rmax, calc_kind);
        let tier_fills = scenario_tier_fills(score, rmax);

        let (rank_name, rank_color) = if r_idx > 0 && r_idx <= ranks.len() {
            (ranks[r_idx - 1].name.clone(), ranks[r_idx - 1].color.clone())
        } else {
            ("Unranked".to_string(), "#7E8194".to_string())
        };

        let next_progress_pct = if rmax.is_empty() {
            0.0
        } else if r_idx < rmax.len() {
            let prev = if r_idx == 0 { 0.0 } else { rmax[r_idx - 1] };
            let next = rmax[r_idx];
            (((score - prev) / (next - prev).max(1e-6)) * 100.0).clamp(0.0, 100.0)
        } else {
            let top = *rmax.last().unwrap_or(&1.0);
            ((score / top.max(1e-6)) * 100.0).min(200.0)
        };

        let global_bd = global_breakdowns.get(&resolved_lids[i]);
        let lstat = resolved_locals[i];

        // Target threshold for Benchmark Potential simulation.
        let (next_rank_name, next_threshold) = if r_idx < rmax.len() {
            let name = ranks
                .get(r_idx)
                .map(|r| r.name.clone())
                .unwrap_or_else(|| format!("Rank {}", r_idx + 1));
            (Some(name), Some(rmax[r_idx]))
        } else if let Some(&top) = rmax.last() {
            let step = if rmax.len() >= 2 {
                (top - rmax[rmax.len() - 2]).max(top * 0.05)
            } else {
                top * 0.08
            };
            let stretch = (score * 1.05).max(top + 0.5 * step);
            (Some("Stretch".to_string()), Some(stretch))
        } else {
            (None, None)
        };

        let pot_info = if let Some(target_t) = next_threshold {
            let orig = sim_scores[i];
            sim_scores[i] = target_t.max(orig);
            let sim_agg = aggregate_benchmark_scores(
                &sim_scores,
                &rank_maxes_refs,
                &agg_sub_slices,
                num_ranks,
                calc_kind,
                &profile_diff.difficulty_name,
            );
            sim_scores[i] = orig;

            let marginal_energy = (sim_agg.overall_energy - base_agg.overall_energy).max(0.0);
            let sim_sc_energy = compute_scenario_energy(target_t, rmax, calc_kind);
            let sc_energy_delta = (sim_sc_energy - sc_energy).max(0.0);
            let unblocks_overall_rank = sim_agg.overall_rank_idx > base_agg.overall_rank_idx;
            let unblocks_complete = !base_agg.is_complete
                && sim_agg.is_complete
                && sim_agg.overall_rank_idx >= base_agg.overall_rank_idx.max(1);
            let blocks_complete =
                base_agg.overall_rank_idx >= 1 && r_idx < base_agg.overall_rank_idx;

            // Effective value of hitting the next threshold on this scenario.
            let mut impact = marginal_energy;
            if unblocks_overall_rank {
                impact += 65.0;
            }
            if unblocks_complete {
                impact += 50.0;
            } else if blocks_complete {
                impact += 18.0;
            }
            // Small baseline for scenario-level improvement (useful on non-dominant subcat maps).
            impact += sc_energy_delta * 0.14;

            // Score gap normalized in rank-tier steps.
            let step = if r_idx > 0 && r_idx < rmax.len() {
                (rmax[r_idx] - rmax[r_idx - 1]).max(1e-6)
            } else if rmax.len() >= 2 {
                (rmax[1] - rmax[0]).max(1e-6)
            } else {
                target_t.max(1e-6)
            };
            let gap = (target_t - score).max(0.0);
            let gap_in_ranks = (gap / step).clamp(0.0, 4.0);

            // Base attainment probability from proximity (or unplayed expectation).
            let mut hit_prob = if score <= 0.0 {
                // Unplayed: use global PotentialModel expected percentile when available!
                if let Some(bd) = global_bd {
                    (0.35 + 0.50 * (bd.expected_pct / 100.0)).clamp(0.25, 0.85)
                } else {
                    0.50
                }
            } else {
                (-1.65 * gap_in_ranks).exp().clamp(0.06, 0.94)
            };

            // Blend with empirical P(next_run >= next_threshold) when local CSV run variance exists!
            if score > 0.0
                && let Some(bd) = global_bd
                && let (Some(mean), Some(std)) = (bd.recent_score_mean, bd.recent_score_std)
                && std > 1e-6
            {
                let z = (target_t - mean) / std;
                let emp = (1.0 - normal_cdf(z)).clamp(0.01, 0.99);
                hit_prob = (0.45 * hit_prob + 0.55 * emp).clamp(0.03, 0.96);
            } else if score > 0.0
                && let Some(ls) = lstat
                && ls.clean_recent_scores.len() >= 3
            {
                let n_s = ls.clean_recent_scores.len() as f64;
                let mean = ls.clean_recent_scores.iter().sum::<f64>() / n_s;
                let var = ls
                    .clean_recent_scores
                    .iter()
                    .map(|x| (x - mean).powi(2))
                    .sum::<f64>()
                    / (n_s - 1.0);
                let std = var.sqrt();
                if std > 1e-6 {
                    let z = (target_t - mean) / std;
                    let emp = (1.0 - normal_cdf(z)).clamp(0.01, 0.99);
                    hit_prob = (0.45 * hit_prob + 0.55 * emp).clamp(0.03, 0.96);
                }
            }

            // Skill-curve uplift: if global Potential says your true skill is above current rank here.
            if score > 0.0
                && let Some(bd) = global_bd
                && let Some(dl) = bd.logit_gap
                && dl > 0.1
            {
                let boost = (1.0 + 0.18 * dl.min(2.0)).min(1.36);
                hit_prob = (hit_prob * boost).clamp(0.03, 0.97);
            }

            // Reuse existing PotentialBreakdown practice & duration multipliers!
            let (practice_mult, dur_secs, dur_factor) = if let Some(bd) = global_bd {
                let raw_pm = bd.plateau_factor
                    * bd.readiness_factor
                    * bd.trend_factor
                    * bd.pb_age_factor
                    * bd.effort_factor
                    * bd.abort_factor;
                let pm = if raw_pm > 0.0 {
                    raw_pm.clamp(0.20, 2.20)
                } else {
                    1.0
                };
                let ds = bd.duration_secs.unwrap_or(60.0);
                let df = if bd.duration_factor > 0.0 {
                    bd.duration_factor
                } else {
                    1.0
                };
                (pm, ds, df)
            } else {
                let ds = lstat.and_then(|ls| ls.median_duration_secs).unwrap_or(60.0);
                let df = ((60.0 + 15.0) / (ds.max(10.0) + 15.0)).clamp(0.35, 2.2);
                (1.0, ds, df)
            };

            let raw_pot = impact * hit_prob * practice_mult * dur_factor * 10.0;
            let pot_score = if raw_pot.is_finite() && raw_pot > 0.0 {
                (raw_pot.round() as i64).clamp(1, 99_999)
            } else {
                0
            };

            let reason_tag = if unblocks_overall_rank {
                let next_overall = ranks
                    .get(base_agg.overall_rank_idx)
                    .map(|r| r.name.as_str())
                    .unwrap_or("Next Rank");
                format!("Unblocks {next_overall}!")
            } else if unblocks_complete {
                "Unblocks Complete!".to_string()
            } else if score <= 0.0 {
                if let Some(bd) = global_bd {
                    format!("Unplayed · est {:.0}%", bd.expected_pct)
                } else {
                    "Unplayed benchmark map".to_string()
                }
            } else if blocks_complete {
                format!(
                    "Complete blocker ({:.0}% to {})",
                    next_progress_pct,
                    next_rank_name.as_deref().unwrap_or("Next")
                )
            } else if marginal_energy >= 8.0 {
                format!("+{marginal_energy:.1} Energy · {:.0}% prob", hit_prob * 100.0)
            } else if next_progress_pct >= 85.0 && r_idx < rmax.len() {
                format!(
                    "Close ({:.0}% to {})",
                    next_progress_pct,
                    next_rank_name.as_deref().unwrap_or("Next")
                )
            } else if global_bd.is_some_and(|b| b.plateau_factor < 0.72) {
                "Plateaued recently".to_string()
            } else {
                format!("{:.0}% hit prob", hit_prob * 100.0)
            };

            BenchmarkPotentialInfo {
                score: pot_score,
                marginal_energy,
                unblocks_overall_rank,
                unblocks_complete,
                blocks_complete,
                next_rank_name,
                next_threshold: Some(target_t),
                gap_to_next: Some(gap),
                hit_prob,
                duration_secs: dur_secs,
                reason_tag,
            }
        } else {
            BenchmarkPotentialInfo {
                score: 0,
                marginal_energy: 0.0,
                unblocks_overall_rank: false,
                unblocks_complete: false,
                blocks_complete: false,
                next_rank_name: None,
                next_threshold: None,
                gap_to_next: None,
                hit_prob: 0.0,
                duration_secs: 60.0,
                reason_tag: "No thresholds".to_string(),
            }
        };

        let f_score = friend_scores_vec[i];
        let f_rank_idx = f_score.map(|fs| scenario_rank_index(fs, rmax));
        let f_energy = f_score.map(|fs| compute_scenario_energy(fs, rmax, calc_kind));

        evaluated_scenarios.push(EvaluatedBenchmarkScenario {
            index: i,
            category_name: slot.category_name.clone(),
            category_color: slot.category_color.clone(),
            subcategory_name: slot.subcategory_name.clone(),
            subcategory_color: slot.subcategory_color.clone(),
            name: slot.def.name.clone(),
            leaderboard_id: resolved_lids[i].clone(),
            score,
            raw_score_before_what_if: raw_scores[i],
            source: sources[i],
            rank_maxes: slot.def.rank_maxes.clone(),
            rank_idx: r_idx,
            rank_name,
            rank_color,
            energy: sc_energy,
            tier_fills,
            next_progress_pct,
            friend_score: f_score,
            friend_rank_idx: f_rank_idx,
            friend_energy: f_energy,
            potential: pot_info,
            global_potential: global_bd.map(|b| b.final_potential),
            entries: resolved_entries[i],
            local_runs: lstat.map(|ls| ls.pb_observations).unwrap_or(0),
        });
    }

    // Build EvaluatedSubcategory & EvaluatedCategory summaries.
    let mut subcategories = Vec::with_capacity(sub_slices.len());
    for (si, (cat_name, cat_color, sub_name, sub_color, idxs)) in
        sub_slices.into_iter().enumerate()
    {
        let r_idx = base_agg.sub_ranks[si];
        let r_name = if r_idx > 0 && r_idx <= ranks.len() {
            ranks[r_idx - 1].name.clone()
        } else {
            "Unranked".to_string()
        };
        subcategories.push(EvaluatedSubcategory {
            category_name: cat_name,
            category_color: cat_color,
            subcategory_name: sub_name,
            subcategory_color: sub_color,
            scenario_indices: idxs,
            energy: base_agg.sub_energies[si],
            rank_idx: r_idx,
            rank_name: r_name,
            friend_energy: friend_agg.as_ref().map(|fa| fa.sub_energies[si]),
            counted_in_overall: base_agg.sub_counted[si],
        });
    }

    let mut categories: Vec<EvaluatedCategory> = Vec::new();
    for (si, sub) in subcategories.iter().enumerate() {
        if let Some(last) = categories.last_mut()
            && last.category_name == sub.category_name
        {
            last.subcategory_indices.push(si);
        } else {
            categories.push(EvaluatedCategory {
                category_name: sub.category_name.clone(),
                category_color: sub.category_color.clone(),
                subcategory_indices: vec![si],
                avg_energy: 0.0,
                friend_avg_energy: None,
            });
        }
    }
    for cat in &mut categories {
        let cnt = cat.subcategory_indices.len().max(1) as f64;
        cat.avg_energy = cat
            .subcategory_indices
            .iter()
            .map(|&si| subcategories[si].energy)
            .sum::<f64>()
            / cnt;
        if friend_agg.is_some() {
            cat.friend_avg_energy = Some(
                cat.subcategory_indices
                    .iter()
                    .map(|&si| subcategories[si].friend_energy.unwrap_or(0.0))
                    .sum::<f64>()
                    / cnt,
            );
        }
    }

    let (overall_rank_name, overall_rank_color) =
        if base_agg.overall_rank_idx > 0 && base_agg.overall_rank_idx <= ranks.len() {
            let meta = &ranks[base_agg.overall_rank_idx - 1];
            let label = if base_agg.is_complete {
                format!("{} Complete", meta.name)
            } else {
                meta.name.clone()
            };
            (label, meta.color.clone())
        } else {
            ("Unranked".to_string(), "#7E8194".to_string())
        };

    let next_overall_rank_name = if base_agg.overall_rank_idx < ranks.len() {
        Some(ranks[base_agg.overall_rank_idx].name.clone())
    } else {
        None
    };

    let overall_progress_to_next = if base_agg.overall_rank_idx >= num_ranks && num_ranks > 0 {
        1.0
    } else if calc_kind.uses_energy() {
        let floor_e = base_agg.overall_rank_idx as f64 * 100.0;
        ((base_agg.overall_energy - floor_e) / 100.0).clamp(0.0, 1.0)
    } else {
        let next_r = base_agg.overall_rank_idx + 1;
        let met = evaluated_scenarios
            .iter()
            .filter(|s| s.rank_idx >= next_r)
            .count();
        (met as f64 / evaluated_scenarios.len().max(1) as f64).clamp(0.0, 1.0)
    };

    let (friend_overall_energy, friend_overall_rank_name, friend_is_complete) =
        if let Some(fa) = friend_agg {
            let fname = if fa.overall_rank_idx > 0 && fa.overall_rank_idx <= ranks.len() {
                let base_n = &ranks[fa.overall_rank_idx - 1].name;
                if fa.is_complete {
                    format!("{base_n} Complete")
                } else {
                    base_n.clone()
                }
            } else {
                "Unranked".to_string()
            };
            (Some(fa.overall_energy), Some(fname), fa.is_complete)
        } else {
            (None, None, false)
        };

    let top_push_scenario_idx = evaluated_scenarios
        .iter()
        .max_by(|a, b| {
            a.potential
                .score
                .cmp(&b.potential.score)
                .then_with(|| b.potential.marginal_energy.total_cmp(&a.potential.marginal_energy))
        })
        .filter(|s| s.potential.score > 0)
        .map(|s| s.index);

    Some(EvaluatedBenchmark {
        benchmark_name: profile.benchmark_name.clone(),
        difficulty_name: profile_diff.difficulty_name.clone(),
        benchmark_id: profile_diff.kovaaks_benchmark_id,
        sharecode: profile_diff.sharecode.clone(),
        spreadsheet_url: profile.spreadsheet_url.clone(),
        calc_kind,
        calc_raw: profile.rank_calculation.clone(),
        ranks,
        scenarios: evaluated_scenarios,
        subcategories,
        categories,
        overall_energy: base_agg.overall_energy,
        overall_rank_idx: base_agg.overall_rank_idx,
        overall_rank_name,
        overall_rank_color,
        is_complete: base_agg.is_complete,
        next_overall_rank_name,
        overall_progress_to_next,
        friend_name: compare_friend.map(str::to_string),
        friend_overall_energy,
        friend_overall_rank_name,
        friend_is_complete,
        has_what_if_edits,
        top_push_scenario_idx,
    })
}

// ---------------------------------------------------------------------------
// Live Local-CSV Rank History Engine
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct RankHistoryFilter {
    pub min_cm360: Option<f64>,
    pub max_cm360: Option<f64>,
    /// Inclusive `YYYY-MM-DD` lower bound.
    pub start_date: Option<String>,
    /// Inclusive `YYYY-MM-DD` upper bound.
    pub end_date: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RankHistoryPoint {
    pub played_at: String,
    pub overall_energy: f64,
    pub overall_rank_idx: usize,
    pub rank_name: String,
    pub rank_color: String,
    pub is_complete: bool,
    pub is_rank_up: bool,
    pub trigger_scenario: String,
    pub trigger_score: f64,
    pub cm360: Option<f64>,
}

#[derive(Debug, Clone, Default)]
pub struct BenchmarkRankHistory {
    pub points: Vec<RankHistoryPoint>,
    pub total_matching_runs: usize,
    pub total_pb_events: usize,
    pub total_playtime_secs: f64,
}

/// Replay local `run_history` rows chronologically against a benchmark difficulty
/// to reconstruct exact historical Energy and Rank progression without folder uploads.
pub fn compute_benchmark_rank_history(
    profile: &ProfileBenchmark,
    diff_idx: usize,
    def: &BenchmarkDefinition,
    runs: &[RunHistoryRow],
    filter: &RankHistoryFilter,
) -> BenchmarkRankHistory {
    let Some(profile_diff) = profile.difficulties.get(diff_idx) else {
        return BenchmarkRankHistory::default();
    };
    let calc_kind = RankCalcKind::from_id(&profile.rank_calculation);
    let slots = map_profile_slots(profile_diff, def);
    if slots.is_empty() {
        return BenchmarkRankHistory::default();
    }

    let ranks: Vec<BenchmarkRankMeta> = def
        .ranks
        .iter()
        .map(|r| {
            let color = profile_diff
                .rank_color_for(&r.name)
                .map(str::to_string)
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| {
                    if r.color.is_empty() {
                        "#85FA85".to_string()
                    } else {
                        r.color.clone()
                    }
                });
            BenchmarkRankMeta {
                name: r.name.clone(),
                color,
            }
        })
        .collect();

    let mut norm_to_idx: HashMap<String, usize> = HashMap::with_capacity(slots.len());
    for (idx, s) in slots.iter().enumerate() {
        norm_to_idx.insert(normalize_scenario_name(&s.def.name), idx);
    }

    let mut agg_sub_slices: Vec<(String, Vec<usize>)> = Vec::new();
    for (idx, slot) in slots.iter().enumerate() {
        if let Some(last) = agg_sub_slices.last_mut()
            && last.0 == slot.subcategory_name
        {
            last.1.push(idx);
        } else {
            agg_sub_slices.push((slot.subcategory_name.clone(), vec![idx]));
        }
    }
    let rank_maxes_refs: Vec<&[f64]> = slots
        .iter()
        .map(|s| s.def.rank_maxes.as_slice())
        .collect();

    // Filter and sort runs chronologically.
    let mut relevant: Vec<(usize, &RunHistoryRow)> = Vec::new();
    for r in runs {
        if r.is_aborted || !r.score.is_finite() || r.score <= 0.0 {
            continue;
        }
        let norm = normalize_scenario_name(&r.scenario_name);
        let Some(&sc_idx) = norm_to_idx.get(&norm) else {
            continue;
        };
        if let Some(min_cm) = filter.min_cm360
            && r.cm360.is_none_or(|c| c < min_cm)
        {
            continue;
        }
        if let Some(max_cm) = filter.max_cm360
            && r.cm360.is_none_or(|c| c > max_cm)
        {
            continue;
        }
        let day = r.played_at.get(..10).unwrap_or("");
        if let Some(ref start) = filter.start_date
            && !start.trim().is_empty()
            && day < start.trim()
        {
            continue;
        }
        if let Some(ref end) = filter.end_date
            && !end.trim().is_empty()
            && day > end.trim()
        {
            continue;
        }
        relevant.push((sc_idx, r));
    }
    relevant.sort_by(|a, b| a.1.played_at.cmp(&b.1.played_at));

    let mut running_scores = vec![0.0_f64; slots.len()];
    let mut points = Vec::new();
    let mut prev_rank_idx = 0usize;
    let mut prev_complete = false;
    let mut total_playtime_secs = 0.0_f64;
    let mut total_pb_events = 0usize;

    for &(sc_idx, run) in &relevant {
        total_playtime_secs += run.duration_secs.unwrap_or(60.0).clamp(0.0, 1800.0);
        if run.score > running_scores[sc_idx] + 1e-6 {
            running_scores[sc_idx] = run.score;
            total_pb_events += 1;

            let agg = aggregate_benchmark_scores(
                &running_scores,
                &rank_maxes_refs,
                &agg_sub_slices,
                ranks.len(),
                calc_kind,
                &profile_diff.difficulty_name,
            );

            let is_rank_up = agg.overall_rank_idx > prev_rank_idx
                || (agg.is_complete && !prev_complete && agg.overall_rank_idx >= 1);
            prev_rank_idx = agg.overall_rank_idx;
            prev_complete = agg.is_complete;

            let (rank_name, rank_color) =
                if agg.overall_rank_idx > 0 && agg.overall_rank_idx <= ranks.len() {
                    let meta = &ranks[agg.overall_rank_idx - 1];
                    let label = if agg.is_complete {
                        format!("{} Complete", meta.name)
                    } else {
                        meta.name.clone()
                    };
                    (label, meta.color.clone())
                } else {
                    ("Unranked".to_string(), "#7E8194".to_string())
                };

            points.push(RankHistoryPoint {
                played_at: run.played_at.clone(),
                overall_energy: agg.overall_energy,
                overall_rank_idx: agg.overall_rank_idx,
                rank_name,
                rank_color,
                is_complete: agg.is_complete,
                is_rank_up,
                trigger_scenario: slots[sc_idx].def.name.clone(),
                trigger_score: run.score,
                cm360: run.cm360,
            });
        }
    }

    BenchmarkRankHistory {
        points,
        total_matching_runs: relevant.len(),
        total_pb_events,
        total_playtime_secs,
    }
}

// ---------------------------------------------------------------------------
// Taxonomy & Membership Export for PotentialModel, FormulaFeatures & Inspector
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ScenarioBenchmarkMembership {
    pub benchmark_name: String,
    pub abbreviation: String,
    pub difficulty_name: String,
    pub benchmark_id: u64,
    pub category_name: String,
    pub subcategory_name: String,
    pub rank_name: String,
    pub rank_color: String,
    pub next_rank_name: Option<String>,
    pub next_progress_pct: f64,
}

#[derive(Debug, Clone, Default)]
pub struct ActiveBenchmarkScenarioSignal {
    pub in_active_benchmark: bool,
    pub progress_pct: f64,
    pub bench_potential: i64,
    pub unblocks_rank: bool,
}

/// Cross-benchmark per-scenario structural & LOO peer-skill metadata for `PotentialModel`.
#[derive(Debug, Clone, Default)]
pub struct BenchmarkScenarioMeta {
    /// Relative spread across benchmark thresholds `(top_threshold - first_threshold) / first_threshold`.
    pub threshold_spread: Option<f64>,
    /// Strict leave-one-out average energy-tier ratio (`0.0..=1.2`) across the user's *other*
    /// played scenarios in the same benchmark difficulty.
    pub peer_tier_ratio: Option<f64>,
}

/// Curated benchmark tags & active-benchmark signals injected into `PotentialModel` and Inspector.
#[derive(Debug, Clone, Default)]
pub struct BenchmarkTaxonomy {
    /// Keyed by both `lid` and normalized scenario name -> deduplicated semantic tags
    /// (e.g. `"bench_vt"`, `"bench_cat_tracking"`, `"bench_sub_reactive"`, `"bench_skill_reactive_track"`).
    pub tags_by_key: HashMap<String, Vec<String>>,
    /// Keyed by normalized scenario name -> all loaded benchmark difficulties containing it.
    pub memberships_by_norm: HashMap<String, Vec<ScenarioBenchmarkMembership>>,
    /// Keyed by `lid` and normalized name -> active benchmark signals for `potential_formula.expr`.
    pub active_signals: HashMap<String, ActiveBenchmarkScenarioSignal>,
    /// Keyed by `lid` and normalized name -> structural threshold spread & LOO peer skill anchors.
    pub scenario_meta: HashMap<String, BenchmarkScenarioMeta>,
}

impl BenchmarkTaxonomy {
    pub fn tags_for(&self, lid: &str, name: &str) -> &[String] {
        if !lid.is_empty()
            && let Some(v) = self.tags_by_key.get(lid)
        {
            return v.as_slice();
        }
        let norm = normalize_scenario_name(name);
        self.tags_by_key
            .get(&norm)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn active_signal_for(&self, lid: &str, name: &str) -> Option<&ActiveBenchmarkScenarioSignal> {
        if !lid.is_empty()
            && let Some(sig) = self.active_signals.get(lid)
        {
            return Some(sig);
        }
        let norm = normalize_scenario_name(name);
        self.active_signals.get(&norm)
    }

    pub fn scenario_meta_for(&self, lid: &str, name: &str) -> Option<&BenchmarkScenarioMeta> {
        if !lid.is_empty()
            && let Some(m) = self.scenario_meta.get(lid)
        {
            return Some(m);
        }
        let norm = normalize_scenario_name(name);
        self.scenario_meta.get(&norm)
    }

    pub fn memberships_for(&self, name: &str) -> &[ScenarioBenchmarkMembership] {
        let norm = normalize_scenario_name(name);
        self.memberships_by_norm
            .get(&norm)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn is_empty(&self) -> bool {
        self.tags_by_key.is_empty()
            && self.memberships_by_norm.is_empty()
            && self.active_signals.is_empty()
    }
}

/// Map heterogeneous community benchmark category/subcategory labels into canonical cross-pack
/// skill tags (`bench_skill_*`) so `PotentialModel` transfers skill across packs cleanly.
pub fn canonical_benchmark_skill_tags(category: &str, subcategory: &str) -> Vec<&'static str> {
    let cat = category.to_ascii_lowercase();
    let sub = subcategory.to_ascii_lowercase();
    let combined = format!("{cat} {sub}");
    let mut tags: Vec<&'static str> = Vec::with_capacity(3);

    let is_switch = combined.contains("switch") || combined.contains(" ts") || combined.ends_with("ts");
    let is_track = combined.contains("track")
        || combined.contains("smooth")
        || combined.contains("reactive")
        || combined.contains("control")
        || combined.contains("precise");
    let is_click = combined.contains("click")
        || combined.contains("static")
        || combined.contains("dynamic")
        || combined.contains("pasu")
        || combined.contains("pokeball")
        || combined.contains("linear");

    if is_switch {
        tags.push("bench_skill_switching");
        if combined.contains("speed") || combined.contains("flick") || combined.contains("wide") {
            tags.push("bench_skill_speed_ts");
        }
        if combined.contains("evasive") || combined.contains("dodge") || combined.contains("move") {
            tags.push("bench_skill_evasive_ts");
        }
        if combined.contains("stabil") || combined.contains("smooth") || combined.contains("track") {
            tags.push("bench_skill_stability_ts");
        }
    } else if is_track {
        tags.push("bench_skill_tracking");
        if combined.contains("react") || combined.contains("air") || combined.contains("fast") {
            tags.push("bench_skill_reactive_track");
        }
        if combined.contains("precis") || combined.contains("smooth") || combined.contains("center") {
            tags.push("bench_skill_precise_track");
        }
        if combined.contains("control") || combined.contains("mid") || combined.contains("sphere") {
            tags.push("bench_skill_control_track");
        }
    } else if is_click {
        tags.push("bench_skill_clicking");
        if combined.contains("static") || combined.contains("pokeball") || combined.contains("cluster") {
            tags.push("bench_skill_static");
        }
        if combined.contains("dynamic")
            || combined.contains("pasu")
            || combined.contains("linear")
            || combined.contains("bounce")
            || combined.contains("popcorn")
        {
            tags.push("bench_skill_dynamic");
        }
    }

    if combined.contains("micro") || combined.contains("tiny") || combined.contains("small") {
        tags.push("bench_skill_micro");
    }
    if combined.contains("strafe") || combined.contains("movement") || combined.contains("dodge") {
        tags.push("bench_skill_movement");
    }
    tags.sort_unstable();
    tags.dedup();
    tags
}

fn slug_tag(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_us = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_us = false;
        } else if !prev_us && !out.is_empty() {
            out.push('_');
            prev_us = true;
        }
    }
    out.trim_end_matches('_').to_string()
}

/// Build a [`BenchmarkTaxonomy`] across all cached benchmark definitions plus optional active evaluation.
pub fn build_benchmark_taxonomy(
    profiles: &[ProfileBenchmark],
    defs: &HashMap<u64, BenchmarkDefinition>,
    active_eval: Option<&EvaluatedBenchmark>,
    scores_map: &HashMap<String, ScoreRecord>,
    local_stats: &HashMap<String, LocalScenarioStats>,
) -> BenchmarkTaxonomy {
    let mut tax = BenchmarkTaxonomy::default();
    let mut norm_local: HashMap<String, f64> = HashMap::with_capacity(local_stats.len());
    for (name, st) in local_stats {
        if let Some(b) = st.best_score.filter(|v| v.is_finite() && *v > 0.0) {
            norm_local.insert(normalize_scenario_name(name), b);
        }
    }

    let mut tag_sets: HashMap<String, HashSet<String>> = HashMap::new();

    for prof in profiles {
        let bench_slug = slug_tag(&prof.abbreviation);
        let bench_name_slug = slug_tag(&prof.benchmark_name);
        for diff in &prof.difficulties {
            let Some(def) = defs.get(&diff.kovaaks_benchmark_id) else {
                continue;
            };
            let slots = map_profile_slots(diff, def);
            let diff_slug = slug_tag(&diff.difficulty_name);
            let calc_kind = RankCalcKind::from_id(&prof.rank_calculation);
            let max_tier_energy = (def.ranks.len().max(1) as f64) * 100.0;

            // Pre-resolve best score & normalized tier ratio per slot for strict LOO peer anchoring.
            let mut slot_best: Vec<f64> = Vec::with_capacity(slots.len());
            let mut slot_tier_ratio: Vec<Option<f64>> = Vec::with_capacity(slots.len());
            let mut played_ratio_sum = 0.0;
            let mut played_ratio_cnt = 0usize;
            for slot in &slots {
                let norm = normalize_scenario_name(&slot.def.name);
                let mut best = slot.def.api_score.unwrap_or(0.0);
                if !slot.def.leaderboard_id.is_empty()
                    && let Some(sr) = scores_map.get(&slot.def.leaderboard_id)
                    && let Some(u) = &sr.user
                    && let Some(v) = parse_score_f64(&u.score)
                {
                    best = best.max(v);
                }
                if let Some(&lb) = norm_local.get(&norm) {
                    best = best.max(lb);
                }
                slot_best.push(best);
                if best > 0.0 && !slot.def.rank_maxes.is_empty() {
                    let e = compute_scenario_energy(best, &slot.def.rank_maxes, calc_kind);
                    let ratio = (e / max_tier_energy).clamp(0.0, 1.25);
                    slot_tier_ratio.push(Some(ratio));
                    played_ratio_sum += ratio;
                    played_ratio_cnt += 1;
                } else {
                    slot_tier_ratio.push(None);
                }
            }

            for (slot_idx, slot) in slots.into_iter().enumerate() {
                let norm = normalize_scenario_name(&slot.def.name);
                let cat_slug = slug_tag(&slot.category_name);
                let sub_slug = slug_tag(&slot.subcategory_name);

                let mut tags = Vec::with_capacity(8);
                if !bench_slug.is_empty() {
                    tags.push(format!("bench_{bench_slug}"));
                }
                if !bench_name_slug.is_empty() && bench_name_slug != bench_slug {
                    tags.push(format!("bench_{bench_name_slug}"));
                }
                if !cat_slug.is_empty() {
                    tags.push(format!("bench_cat_{cat_slug}"));
                }
                if !sub_slug.is_empty() && sub_slug != cat_slug {
                    tags.push(format!("bench_sub_{sub_slug}"));
                }
                if !diff_slug.is_empty() {
                    tags.push(format!("bench_diff_{diff_slug}"));
                }
                for canon in canonical_benchmark_skill_tags(&slot.category_name, &slot.subcategory_name) {
                    tags.push(canon.to_string());
                }

                // Compute threshold spread & strict LOO peer tier ratio for PotentialModel.
                let threshold_spread = if slot.def.rank_maxes.len() >= 2 {
                    let first = slot.def.rank_maxes[0];
                    let last = *slot.def.rank_maxes.last().unwrap_or(&first);
                    if first.is_finite() && last.is_finite() && first > 1e-6 && last > first {
                        Some((last - first) / first)
                    } else {
                        None
                    }
                } else {
                    None
                };
                let (other_sum, other_cnt) = match slot_tier_ratio[slot_idx] {
                    Some(own) => (played_ratio_sum - own, played_ratio_cnt.saturating_sub(1)),
                    None => (played_ratio_sum, played_ratio_cnt),
                };
                let peer_tier_ratio = (other_cnt >= 3).then(|| (other_sum / other_cnt as f64).clamp(0.0, 1.25));

                for key in [slot.def.leaderboard_id.as_str(), norm.as_str()] {
                    if key.is_empty() {
                        continue;
                    }
                    let entry = tag_sets.entry(key.to_string()).or_default();
                    for t in &tags {
                        entry.insert(t.clone());
                    }
                    if threshold_spread.is_some() || peer_tier_ratio.is_some() {
                        let meta = tax.scenario_meta.entry(key.to_string()).or_default();
                        if meta.threshold_spread.is_none() {
                            meta.threshold_spread = threshold_spread;
                        }
                        if meta.peer_tier_ratio.is_none() {
                            meta.peer_tier_ratio = peer_tier_ratio;
                        }
                    }
                }

                // Compute live badge for Inspector membership display.
                let best = slot_best[slot_idx];

                let r_idx = scenario_rank_index(best, &slot.def.rank_maxes);
                let (rank_name, rank_color) = if r_idx > 0 && r_idx <= def.ranks.len() {
                    let r = &def.ranks[r_idx - 1];
                    let col = diff
                        .rank_color_for(&r.name)
                        .map(str::to_string)
                        .filter(|c| !c.is_empty())
                        .unwrap_or_else(|| r.color.clone());
                    (r.name.clone(), col)
                } else {
                    ("Unranked".to_string(), "#7E8194".to_string())
                };
                let next_rank_name = if r_idx < def.ranks.len() {
                    Some(def.ranks[r_idx].name.clone())
                } else {
                    None
                };
                let next_progress_pct = if r_idx < slot.def.rank_maxes.len() {
                    let prev = if r_idx == 0 {
                        0.0
                    } else {
                        slot.def.rank_maxes[r_idx - 1]
                    };
                    let next = slot.def.rank_maxes[r_idx];
                    (((best - prev) / (next - prev).max(1e-6)) * 100.0).clamp(0.0, 100.0)
                } else {
                    100.0
                };

                tax.memberships_by_norm
                    .entry(norm)
                    .or_default()
                    .push(ScenarioBenchmarkMembership {
                        benchmark_name: prof.benchmark_name.clone(),
                        abbreviation: prof.abbreviation.clone(),
                        difficulty_name: diff.difficulty_name.clone(),
                        benchmark_id: diff.kovaaks_benchmark_id,
                        category_name: slot.category_name,
                        subcategory_name: slot.subcategory_name,
                        rank_name,
                        rank_color,
                        next_rank_name,
                        next_progress_pct,
                    });
            }
        }
    }

    for (k, set) in tag_sets {
        let mut sorted: Vec<String> = set.into_iter().collect();
        sorted.sort();
        tax.tags_by_key.insert(k, sorted);
    }

    if let Some(eval) = active_eval {
        for sc in &eval.scenarios {
            let sig = ActiveBenchmarkScenarioSignal {
                in_active_benchmark: true,
                progress_pct: sc.next_progress_pct,
                bench_potential: sc.potential.score,
                unblocks_rank: sc.potential.unblocks_overall_rank || sc.potential.unblocks_complete,
            };
            if !sc.leaderboard_id.is_empty() {
                tax.active_signals
                    .insert(sc.leaderboard_id.clone(), sig.clone());
            }
            tax.active_signals
                .insert(normalize_scenario_name(&sc.name), sig);
        }
    }

    tax
}

// ---------------------------------------------------------------------------
// JSON Import / Disk Persistence (`data/benchmarks/*.json`) & Bundled Presets
// ---------------------------------------------------------------------------

/// Parse a user-pasted or dropped `evxl.app/benchmark-builder` JSON string
/// (accepts either a single `ProfileBenchmark` object or an array of them).
pub fn parse_profile_benchmarks_json(raw: &str) -> Result<Vec<ProfileBenchmark>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("JSON input is empty".to_string());
    }
    if trimmed.starts_with('[') {
        let list: Vec<ProfileBenchmark> = serde_json::from_str(trimmed)
            .map_err(|e| format!("Invalid benchmark JSON array: {e}"))?;
        validate_profiles(&list)?;
        Ok(list)
    } else {
        let one: ProfileBenchmark =
            serde_json::from_str(trimmed).map_err(|e| format!("Invalid ProfileBenchmark JSON: {e}"))?;
        let list = vec![one];
        validate_profiles(&list)?;
        Ok(list)
    }
}

fn validate_profiles(list: &[ProfileBenchmark]) -> Result<(), String> {
    if list.is_empty() {
        return Err("No benchmarks found in JSON".to_string());
    }
    for b in list {
        if b.benchmark_name.trim().is_empty() {
            return Err("Benchmark is missing a non-empty benchmarkName".to_string());
        }
        if b.difficulties.is_empty() {
            return Err(format!(
                "Benchmark '{}' has no difficulties",
                b.benchmark_name
            ));
        }
        for d in &b.difficulties {
            if d.kovaaks_benchmark_id == 0 {
                return Err(format!(
                    "Difficulty '{}' in '{}' has invalid kovaaksBenchmarkId 0",
                    d.difficulty_name, b.benchmark_name
                ));
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Live evxl.app SvelteKit Chunk Discovery & Extraction
// ---------------------------------------------------------------------------

/// Resolve a relative/absolute SvelteKit asset path against `base_url` (e.g. `https://evxl.app/`).
fn resolve_asset_url(raw: &str, base_url: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        return Some(trimmed.to_string());
    }
    let origin = if let Some(scheme_end) = base_url.find("://") {
        let rest = &base_url[scheme_end + 3..];
        let host_end = rest.find('/').unwrap_or(rest.len());
        &base_url[..scheme_end + 3 + host_end]
    } else {
        "https://evxl.app"
    };
    if trimmed.starts_with('/') {
        return Some(format!("{origin}{trimmed}"));
    }
    // Resolve relative `./` or `../` against the directory of `base_url`.
    let base_path = base_url.strip_prefix(origin).unwrap_or("/");
    let dir_part = match base_path.rfind('/') {
        Some(idx) => &base_path[..=idx],
        None => "/",
    };
    let mut segs: Vec<&str> = dir_part.split('/').filter(|s| !s.is_empty()).collect();
    for seg in trimmed.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                segs.pop();
            }
            other => segs.push(other),
        }
    }
    Some(format!("{origin}/{}", segs.join("/")))
}

/// Extract SvelteKit `/_app/immutable/*.js` URLs from an HTML page or JS module text.
pub fn extract_evxl_asset_urls(text: &str, base_url: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        let q = bytes[i];
        if q == b'"' || q == b'\'' {
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() && bytes[end] != q && bytes[end] != b'\n' && end - start < 240 {
                end += 1;
            }
            if end < bytes.len() && bytes[end] == q {
                let candidate = &text[start..end];
                let is_svelte_js = candidate.ends_with(".js")
                    && (candidate.contains("_app/immutable/")
                        || candidate.starts_with("./")
                        || candidate.starts_with("../chunks/")
                        || candidate.starts_with("../nodes/")
                        || candidate.starts_with("../entry/"));
                if is_svelte_js
                    && !candidate.contains(' ')
                    && let Some(resolved) = resolve_asset_url(candidate, base_url)
                    && resolved.contains("/_app/immutable/")
                    && seen.insert(resolved.clone())
                {
                    out.push(resolved);
                }
                i = end + 1;
                continue;
            }
        }
        i += 1;
    }

    out
}

/// Extract prioritized SvelteKit route node IDs (e.g. `node_ids: [0, 8]` from page HTML or
/// `"/benchmark-builder":[8]` from `entry/app.*.js`) so chunk discovery jumps straight to the
/// KovaaK's benchmark route bundle instead of blindly scanning unrelated chunks.
pub fn extract_evxl_priority_node_ids(text: &str) -> Vec<u32> {
    let mut ids = Vec::new();
    let mut push_unique = |id: u32| {
        if !ids.contains(&id) {
            ids.push(id);
        }
    };

    // 1. SvelteKit route dictionary in `entry/app.*.js`, ordered by KovaaK's relevance.
    const PRIORITY_ROUTES: &[&str] = &[
        "\"/benchmark-builder\":[",
        "\"/benchmarks/[benchmarkName]\":[",
        "\"/u/[id]/[benchmarkName]/[difficulty]\":[",
        "\"/hidden-benchmarks\":[",
    ];
    for pat in PRIORITY_ROUTES {
        if let Some(pos) = text.find(pat) {
            let rest = &text[pos + pat.len()..];
            let digits: String = rest
                .trim_start()
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if let Ok(id) = digits.parse::<u32>() {
                push_unique(id);
            }
        }
    }

    // 2. SvelteKit HTML bootstrap `node_ids: [0, 8]` (leaf page node is last, so prioritize it first).
    if let Some(pos) = text.find("node_ids:") {
        let rest = &text[pos + "node_ids:".len()..];
        if let Some(open) = rest.find('[')
            && let Some(close_rel) = rest[open + 1..].find(']')
        {
            let inside = &rest[open + 1..open + 1 + close_rel];
            let parsed: Vec<u32> = inside
                .split(',')
                .filter_map(|s| s.trim().parse::<u32>().ok())
                .collect();
            for id in parsed.into_iter().rev() {
                push_unique(id);
            }
        }
    }

    ids
}

/// Extract the numeric SvelteKit node ID from a `/nodes/<id>.<hash>.js` URL.
pub fn parse_evxl_node_id_from_url(url: &str) -> Option<u32> {
    let pos = url.find("/nodes/")?;
    let rest = &url[pos + "/nodes/".len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u32>().ok()
}

/// Extract SvelteKit `/_app/immutable/*.js` URLs from an HTTP `Link` preload header
/// (e.g. `<./_app/immutable/nodes/8.CAlm672q.js>; rel="modulepreload"; nopush`).
pub fn extract_evxl_link_header_urls(link_header: &str, base_url: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut rest = link_header;
    while let Some(lt) = rest.find('<') {
        let after_lt = &rest[lt + 1..];
        let Some(gt) = after_lt.find('>') else {
            break;
        };
        let candidate = after_lt[..gt].trim();
        if candidate.ends_with(".js")
            && candidate.contains("_app/immutable/")
            && !candidate.contains(' ')
            && let Some(resolved) = resolve_asset_url(candidate, base_url)
            && resolved.contains("/_app/immutable/")
            && seen.insert(resolved.clone())
        {
            out.push(resolved);
        }
        rest = &after_lt[gt + 1..];
    }
    out
}

/// Decode a JS string literal starting right AFTER the opening quote (`\``, `'`, or `"`)
/// until its matching unescaped closing quote.
fn decode_js_string_literal(src: &str, delim: char) -> Option<String> {
    let mut out = String::with_capacity(src.len().min(65_536));
    let mut chars = src.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == delim {
            return Some(out);
        }
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let esc = chars.next()?;
        match esc {
            '\\' => out.push('\\'),
            '\'' => out.push('\''),
            '"' => out.push('"'),
            '`' => out.push('`'),
            '$' => out.push('$'),
            '/' => out.push('/'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'b' => out.push('\u{0008}'),
            'f' => out.push('\u{000C}'),
            '0' => out.push('\0'),
            '\n' => {}
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
            }
            'x' => {
                let h1 = chars.next()?;
                let h2 = chars.next()?;
                let mut hex = String::with_capacity(2);
                hex.push(h1);
                hex.push(h2);
                if let Ok(code) = u32::from_str_radix(&hex, 16)
                    && let Some(c) = char::from_u32(code)
                {
                    out.push(c);
                }
            }
            'u' => {
                if chars.peek() == Some(&'{') {
                    chars.next();
                    let mut hex = String::new();
                    while let Some(&c) = chars.peek() {
                        chars.next();
                        if c == '}' {
                            break;
                        }
                        hex.push(c);
                    }
                    if let Ok(code) = u32::from_str_radix(&hex, 16)
                        && let Some(c) = char::from_u32(code)
                    {
                        out.push(c);
                    }
                } else {
                    let mut hex = String::with_capacity(4);
                    for _ in 0..4 {
                        hex.push(chars.next()?);
                    }
                    if let Ok(code) = u32::from_str_radix(&hex, 16)
                        && let Some(c) = char::from_u32(code)
                    {
                        out.push(c);
                    }
                }
            }
            other => out.push(other),
        }
    }
    None
}

fn filter_valid_evxl_kovaaks_profiles(raw_values: Vec<serde_json::Value>) -> Vec<ProfileBenchmark> {
    let mut out = Vec::with_capacity(raw_values.len());
    for v in raw_values {
        let Ok(mut b) = serde_json::from_value::<ProfileBenchmark>(v) else {
            continue;
        };
        if b.hidden || b.benchmark_name.trim().is_empty() {
            continue;
        }
        b.difficulties.retain(|d| d.kovaaks_benchmark_id > 0);
        if b.difficulties.is_empty() {
            continue;
        }
        b.is_bundled = false;
        b.is_evxl_catalog = true;
        out.push(b);
    }
    out
}

/// Extract KovaaK's `ProfileBenchmark` definitions from an `evxl.app` SvelteKit JS chunk
/// (typically `const o=JSON.parse(\`[...]\`);export{o as c};`).
pub fn extract_evxl_benchmarks_from_chunk(js: &str) -> Result<Vec<ProfileBenchmark>, String> {
    if !js.contains("kovaaksBenchmarkId") || !js.contains("benchmarkName") {
        return Err("Chunk does not contain KovaaK's benchmark definitions".to_string());
    }

    // Strategy 1: locate `JSON.parse(<string literal>)` (supports `, ', and ").
    let mut search_from = 0usize;
    while let Some(rel) = js[search_from..].find("JSON.parse(") {
        let after = search_from + rel + "JSON.parse(".len();
        let trimmed = js[after..].trim_start();
        let ws_skip = js[after..].len() - trimmed.len();
        if let Some(delim) = trimmed.chars().next()
            && matches!(delim, '`' | '\'' | '"')
        {
            let body_start = after + ws_skip + delim.len_utf8();
            if let Some(decoded) = decode_js_string_literal(&js[body_start..], delim)
                && decoded.trim_start().starts_with('[')
                && decoded.contains("kovaaksBenchmarkId")
                && let Ok(vals) = serde_json::from_str::<Vec<serde_json::Value>>(&decoded)
            {
                let profiles = filter_valid_evxl_kovaaks_profiles(vals);
                if !profiles.is_empty() {
                    return Ok(profiles);
                }
            }
        }
        search_from = after;
    }

    // Strategy 2: raw JSON payload (if ever served directly as `.json`).
    let trimmed = js.trim();
    if trimmed.starts_with('[')
        && let Ok(vals) = serde_json::from_str::<Vec<serde_json::Value>>(trimmed)
    {
        let profiles = filter_valid_evxl_kovaaks_profiles(vals);
        if !profiles.is_empty() {
            return Ok(profiles);
        }
    }

    Err("Could not locate valid ProfileBenchmark JSON array in evxl.app chunk".to_string())
}

/// Ordering mode for the benchmark list picker and Easy Wins explorer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BenchmarkSortMode {
    #[default]
    EasyWins,
    TotalPotential,
    DefaultOrder,
}

/// Opportunity summary for one `(benchmark, difficulty)` pair across all loaded profiles.
#[derive(Debug, Clone)]
pub struct BenchmarkDifficultyOpportunity {
    pub profile_idx: usize,
    pub difficulty_idx: usize,
    pub benchmark_id: u64,
    pub benchmark_name: String,
    pub abbreviation: String,
    pub difficulty_name: String,
    pub accent_color: String,
    pub is_synced: bool,
    pub catalog_estimated: bool,
    pub scenario_count: usize,
    pub unplayed_count: usize,
    pub total_global_potential: i64,
    pub avg_global_potential: i64,
    pub total_bench_potential: i64,
    pub easy_win_score: i64,
    pub overall_rank_name: String,
    pub overall_rank_color: String,
    pub next_overall_rank_name: Option<String>,
    pub overall_progress_to_next: f64,
    pub unblocks_overall_rank: bool,
    pub unblocks_complete: bool,
    pub best_push_scenario: Option<String>,
    pub best_push_reason: String,
    pub best_hit_prob: f64,
    pub summary_badge: String,
}

/// Per-benchmark rollup used to sort and annotate the benchmark selector dropdown.
#[derive(Debug, Clone, Default)]
pub struct BenchmarkPickerSummary {
    pub profile_idx: usize,
    pub synced_diffs: usize,
    pub total_diffs: usize,
    pub best_easy_win_diff_idx: usize,
    pub best_easy_win_score: i64,
    pub best_total_pot_diff_idx: usize,
    pub best_total_global_potential: i64,
    pub easy_win_badge: String,
    pub total_pot_badge: String,
}

/// Cross-benchmark opportunity rankings (Easy Wins & Total Global Potential).
#[derive(Debug, Clone, Default)]
pub struct BenchmarkOpportunityReport {
    pub difficulties: Vec<BenchmarkDifficultyOpportunity>,
    pub by_profile: Vec<BenchmarkPickerSummary>,
}

impl BenchmarkOpportunityReport {
    /// Return profile indices ordered by `mode` (preserving deterministic tie-breaks).
    pub fn ordered_profile_indices(&self, mode: BenchmarkSortMode) -> Vec<usize> {
        let mut idxs: Vec<usize> = (0..self.by_profile.len()).collect();
        match mode {
            BenchmarkSortMode::DefaultOrder => idxs,
            BenchmarkSortMode::EasyWins => {
                idxs.sort_by(|&a, &b| {
                    let pa = &self.by_profile[a];
                    let pb = &self.by_profile[b];
                    pb.best_easy_win_score
                        .cmp(&pa.best_easy_win_score)
                        .then_with(|| pb.best_total_global_potential.cmp(&pa.best_total_global_potential))
                        .then_with(|| a.cmp(&b))
                });
                idxs
            }
            BenchmarkSortMode::TotalPotential => {
                idxs.sort_by(|&a, &b| {
                    let pa = &self.by_profile[a];
                    let pb = &self.by_profile[b];
                    pb.best_total_global_potential
                        .cmp(&pa.best_total_global_potential)
                        .then_with(|| pb.best_easy_win_score.cmp(&pa.best_easy_win_score))
                        .then_with(|| a.cmp(&b))
                });
                idxs
            }
        }
    }

    /// Return difficulty opportunity indices sorted by `mode`.
    pub fn ordered_difficulty_indices(&self, mode: BenchmarkSortMode) -> Vec<usize> {
        let mut idxs: Vec<usize> = (0..self.difficulties.len()).collect();
        match mode {
            BenchmarkSortMode::DefaultOrder => idxs,
            BenchmarkSortMode::EasyWins => {
                idxs.sort_by(|&a, &b| {
                    let da = &self.difficulties[a];
                    let db = &self.difficulties[b];
                    db.easy_win_score
                        .cmp(&da.easy_win_score)
                        .then_with(|| db.total_global_potential.cmp(&da.total_global_potential))
                        .then_with(|| a.cmp(&b))
                });
                idxs
            }
            BenchmarkSortMode::TotalPotential => {
                idxs.sort_by(|&a, &b| {
                    let da = &self.difficulties[a];
                    let db = &self.difficulties[b];
                    db.total_global_potential
                        .cmp(&da.total_global_potential)
                        .then_with(|| db.easy_win_score.cmp(&da.easy_win_score))
                        .then_with(|| a.cmp(&b))
                });
                idxs
            }
        }
    }
}

fn fmt_compact_pts(pts: i64) -> String {
    if pts >= 100_000 {
        format!("+{:.0}k pts", pts as f64 / 1000.0)
    } else if pts >= 1_000 {
        format!("+{:.1}k pts", pts as f64 / 1000.0)
    } else if pts > 0 {
        format!("+{pts} pts")
    } else {
        "0 pts".to_string()
    }
}

/// Evaluate Easy Win & Total Global Potential rankings across every loaded benchmark difficulty.
///
/// Uses exact `evaluate_benchmark` math for all synced difficulties in `defs`, and falls back to
/// scenario-name matching from KovaaK's public `catalog` for unsynced difficulties so even a
/// 151-benchmark `evxl.app` list can be ordered by Total Potential immediately.
#[allow(clippy::too_many_arguments)]
pub fn compute_benchmark_opportunities(
    profiles: &[ProfileBenchmark],
    defs: &HashMap<u64, BenchmarkDefinition>,
    catalog: Option<&[KovaaksCatalogBenchmark]>,
    scenarios: &[ScenarioRecord],
    scores_map: &HashMap<String, ScoreRecord>,
    local_stats: &HashMap<String, LocalScenarioStats>,
    global_breakdowns: &HashMap<String, PotentialBreakdown>,
) -> BenchmarkOpportunityReport {
    let mut norm_global: HashMap<String, (i64, bool, String)> =
        HashMap::with_capacity(scenarios.len());
    for sc in scenarios {
        let pot = global_breakdowns
            .get(&sc.lid)
            .map(|b| b.final_potential.max(0))
            .unwrap_or(0);
        let unplayed = scores_map
            .get(&sc.lid)
            .and_then(|r| r.user.as_ref())
            .is_none();
        let norm = normalize_scenario_name(&sc.name);
        let entry = norm_global
            .entry(norm)
            .or_insert_with(|| (pot, unplayed, sc.name.clone()));
        if pot > entry.0 {
            *entry = (pot, unplayed, sc.name.clone());
        }
    }

    let catalog_by_id: HashMap<u64, &KovaaksCatalogBenchmark> = catalog
        .map(|list| list.iter().map(|c| (c.id, c)).collect())
        .unwrap_or_default();

    let empty_what_if: HashMap<String, f64> = HashMap::new();
    let mut difficulties = Vec::new();
    let mut by_profile = Vec::with_capacity(profiles.len());

    for (pidx, prof) in profiles.iter().enumerate() {
        let mut psum = BenchmarkPickerSummary {
            profile_idx: pidx,
            synced_diffs: 0,
            total_diffs: prof.difficulties.len(),
            best_easy_win_diff_idx: 0,
            best_easy_win_score: -1,
            best_total_pot_diff_idx: 0,
            best_total_global_potential: -1,
            easy_win_badge: String::new(),
            total_pot_badge: String::new(),
        };

        for (didx, diff) in prof.difficulties.iter().enumerate() {
            let bid = diff.kovaaks_benchmark_id;
            let opp = if let Some(def) = defs.get(&bid)
                && let Some(ev) = evaluate_benchmark(
                    prof,
                    didx,
                    def,
                    scenarios,
                    scores_map,
                    local_stats,
                    global_breakdowns,
                    &empty_what_if,
                    None,
                )
            {
                psum.synced_diffs += 1;
                let sc_count = ev.scenarios.len();
                let mut total_global_pot = 0i64;
                let mut total_bench_pot = 0i64;
                let mut unplayed_count = 0usize;
                let mut bench_pots: Vec<i64> = Vec::with_capacity(sc_count);
                let mut unblocks_overall = false;
                let mut unblocks_complete = false;

                for sc in &ev.scenarios {
                    let gpot = sc.global_potential.unwrap_or(0).max(0);
                    total_global_pot = total_global_pot.saturating_add(gpot);
                    total_bench_pot = total_bench_pot.saturating_add(sc.potential.score.max(0));
                    bench_pots.push(sc.potential.score.max(0));
                    if sc.score <= 0.0 {
                        unplayed_count += 1;
                    }
                    if sc.potential.unblocks_overall_rank {
                        unblocks_overall = true;
                    }
                    if sc.potential.unblocks_complete {
                        unblocks_complete = true;
                    }
                }
                bench_pots.sort_unstable_by(|a, b| b.cmp(a));
                let best_bp = bench_pots.first().copied().unwrap_or(0) as f64;
                let top3_cnt = bench_pots.len().min(3).max(1);
                let top3_avg =
                    bench_pots[..top3_cnt].iter().sum::<i64>() as f64 / top3_cnt as f64;

                let best_sc = ev.top_push_scenario_idx.and_then(|i| ev.scenarios.get(i));
                let best_hit = best_sc.map(|s| s.potential.hit_prob).unwrap_or(0.0);
                let best_name = best_sc.map(|s| s.name.clone());
                let best_reason = best_sc
                    .map(|s| s.potential.reason_tag.clone())
                    .unwrap_or_default();

                let unblock_bonus = if unblocks_overall {
                    420.0 * best_hit.max(0.35)
                } else if unblocks_complete {
                    280.0 * best_hit.max(0.35)
                } else {
                    0.0
                };
                let progress_bonus = if ev.next_overall_rank_name.is_some()
                    && ev.overall_progress_to_next >= 0.55
                {
                    let frac = ((ev.overall_progress_to_next - 0.50) / 0.50).clamp(0.0, 1.0);
                    120.0 * frac * frac
                } else {
                    0.0
                };
                let global_tiebreak = (total_global_pot as f64 / 200.0).min(150.0);
                let raw_easy = (0.55 * best_bp + 0.35 * top3_avg + unblock_bonus + progress_bonus)
                    * (0.60 + 0.40 * best_hit)
                    + global_tiebreak;
                let easy_win_score = if raw_easy.is_finite() && raw_easy > 0.0 {
                    raw_easy.round() as i64
                } else {
                    0
                };

                let summary_badge = if unblocks_overall {
                    let next_r = ev
                        .next_overall_rank_name
                        .as_deref()
                        .unwrap_or("Next Rank");
                    format!("Unblocks {next_r}! ({:.0}%)", best_hit * 100.0)
                } else if unblocks_complete {
                    format!("Unblocks Complete! ({:.0}%)", best_hit * 100.0)
                } else if let Some(ref next_r) = ev.next_overall_rank_name
                    && ev.overall_progress_to_next >= 0.75
                {
                    format!("{:.0}% -> {next_r}", ev.overall_progress_to_next * 100.0)
                } else if total_global_pot > 0 {
                    fmt_compact_pts(total_global_pot)
                } else if !best_reason.is_empty() {
                    best_reason.clone()
                } else {
                    ev.overall_rank_name.clone()
                };

                BenchmarkDifficultyOpportunity {
                    profile_idx: pidx,
                    difficulty_idx: didx,
                    benchmark_id: bid,
                    benchmark_name: prof.benchmark_name.clone(),
                    abbreviation: prof.abbreviation.clone(),
                    difficulty_name: diff.difficulty_name.clone(),
                    accent_color: prof.color.clone(),
                    is_synced: true,
                    catalog_estimated: false,
                    scenario_count: sc_count,
                    unplayed_count,
                    total_global_potential: total_global_pot,
                    avg_global_potential: if sc_count > 0 {
                        total_global_pot / sc_count as i64
                    } else {
                        0
                    },
                    total_bench_potential: total_bench_pot,
                    easy_win_score,
                    overall_rank_name: ev.overall_rank_name,
                    overall_rank_color: ev.overall_rank_color,
                    next_overall_rank_name: ev.next_overall_rank_name,
                    overall_progress_to_next: ev.overall_progress_to_next,
                    unblocks_overall_rank: unblocks_overall,
                    unblocks_complete,
                    best_push_scenario: best_name,
                    best_push_reason: best_reason,
                    best_hit_prob: best_hit,
                    summary_badge,
                }
            } else if let Some(cat) = catalog_by_id.get(&bid)
                && !cat.scenarios.is_empty()
            {
                let mut total_global_pot = 0i64;
                let mut unplayed_count = 0usize;
                let mut max_sc_pot = 0i64;
                let mut best_sc_name: Option<String> = None;
                for raw_name in &cat.scenarios {
                    let norm = normalize_scenario_name(raw_name);
                    if let Some(&(pot, is_unp, ref exact_name)) = norm_global.get(&norm) {
                        total_global_pot = total_global_pot.saturating_add(pot);
                        if is_unp {
                            unplayed_count += 1;
                        }
                        if pot > max_sc_pot {
                            max_sc_pot = pot;
                            best_sc_name = Some(exact_name.clone());
                        }
                    }
                }
                let sc_count = cat.scenarios.len();
                // Cap catalog-only estimates below verified synced rank-up unblockers so synced
                // imminent rank-ups win Easy Wins while huge unsynced packs still beat stalled packs
                // and dominate Total Potential ordering.
                let easy_est = ((total_global_pot as f64 / 80.0).min(190.0)
                    + (max_sc_pot as f64 / 30.0).min(90.0))
                .round() as i64;
                let badge = if total_global_pot > 0 {
                    format!("{} (est)", fmt_compact_pts(total_global_pot))
                } else {
                    "Not synced".to_string()
                };
                BenchmarkDifficultyOpportunity {
                    profile_idx: pidx,
                    difficulty_idx: didx,
                    benchmark_id: bid,
                    benchmark_name: prof.benchmark_name.clone(),
                    abbreviation: prof.abbreviation.clone(),
                    difficulty_name: diff.difficulty_name.clone(),
                    accent_color: prof.color.clone(),
                    is_synced: false,
                    catalog_estimated: true,
                    scenario_count: sc_count,
                    unplayed_count,
                    total_global_potential: total_global_pot,
                    avg_global_potential: if sc_count > 0 {
                        total_global_pot / sc_count as i64
                    } else {
                        0
                    },
                    total_bench_potential: 0,
                    easy_win_score: easy_est,
                    overall_rank_name: "Not Synced".to_string(),
                    overall_rank_color: "#7E8194".to_string(),
                    next_overall_rank_name: None,
                    overall_progress_to_next: 0.0,
                    unblocks_overall_rank: false,
                    unblocks_complete: false,
                    best_push_scenario: best_sc_name,
                    best_push_reason: if total_global_pot > 0 {
                        format!(
                            "Catalog est. · {} unplayed · {}",
                            unplayed_count,
                            fmt_compact_pts(total_global_pot)
                        )
                    } else {
                        "Click Sync for exact thresholds & rank-up score".to_string()
                    },
                    best_hit_prob: 0.0,
                    summary_badge: badge,
                }
            } else {
                BenchmarkDifficultyOpportunity {
                    profile_idx: pidx,
                    difficulty_idx: didx,
                    benchmark_id: bid,
                    benchmark_name: prof.benchmark_name.clone(),
                    abbreviation: prof.abbreviation.clone(),
                    difficulty_name: diff.difficulty_name.clone(),
                    accent_color: prof.color.clone(),
                    is_synced: false,
                    catalog_estimated: false,
                    scenario_count: 0,
                    unplayed_count: 0,
                    total_global_potential: 0,
                    avg_global_potential: 0,
                    total_bench_potential: 0,
                    easy_win_score: 0,
                    overall_rank_name: "Not Synced".to_string(),
                    overall_rank_color: "#7E8194".to_string(),
                    next_overall_rank_name: None,
                    overall_progress_to_next: 0.0,
                    unblocks_overall_rank: false,
                    unblocks_complete: false,
                    best_push_scenario: None,
                    best_push_reason: "Click Sync to evaluate thresholds".to_string(),
                    best_hit_prob: 0.0,
                    summary_badge: "Not synced".to_string(),
                }
            };

            if opp.easy_win_score > psum.best_easy_win_score {
                psum.best_easy_win_score = opp.easy_win_score;
                psum.best_easy_win_diff_idx = didx;
                psum.easy_win_badge = opp.summary_badge.clone();
            }
            if opp.total_global_potential > psum.best_total_global_potential {
                psum.best_total_global_potential = opp.total_global_potential;
                psum.best_total_pot_diff_idx = didx;
                psum.total_pot_badge = if opp.total_global_potential > 0 {
                    fmt_compact_pts(opp.total_global_potential)
                } else {
                    String::new()
                };
            }

            difficulties.push(opp);
        }

        if psum.best_easy_win_score < 0 {
            psum.best_easy_win_score = 0;
        }
        if psum.best_total_global_potential < 0 {
            psum.best_total_global_potential = 0;
        }
        by_profile.push(psum);
    }

    BenchmarkOpportunityReport {
        difficulties,
        by_profile,
    }
}

/// Save KovaaK's public 772-benchmark catalog atomically to `<data_dir>/benchmarks/_kovaaks_catalog.json`
/// so Total Potential estimates across unsynced `evxl.app` benchmarks work offline on startup.
pub fn save_kovaaks_catalog_cache(
    data_dir: &Path,
    catalog: &[KovaaksCatalogBenchmark],
) -> std::io::Result<std::path::PathBuf> {
    let dir = data_dir.join(BENCHMARKS_DIR_NAME);
    fs::create_dir_all(&dir)?;
    let dest = dir.join(KOVAAKS_CATALOG_FILENAME);
    let tmp = dir.join(format!(".{KOVAAKS_CATALOG_FILENAME}.{}.tmp", std::process::id()));
    let json = serde_json::to_string(catalog)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    fs::write(&tmp, json)?;
    #[cfg(windows)]
    if dest.exists() {
        let _ = fs::remove_file(&dest);
    }
    fs::rename(&tmp, &dest)?;
    Ok(dest)
}

/// Load cached KovaaK's public catalog from `<data_dir>/benchmarks/_kovaaks_catalog.json` if present.
pub fn load_kovaaks_catalog_cache(data_dir: &Path) -> Option<Vec<KovaaksCatalogBenchmark>> {
    let path = data_dir
        .join(BENCHMARKS_DIR_NAME)
        .join(KOVAAKS_CATALOG_FILENAME);
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str::<Vec<KovaaksCatalogBenchmark>>(&raw).ok()
}

/// Save live-fetched `evxl.app` benchmarks atomically to `<data_dir>/benchmarks/_evxl_catalog.json`.
pub fn save_evxl_catalog_profiles(
    data_dir: &Path,
    profiles: &[ProfileBenchmark],
) -> std::io::Result<std::path::PathBuf> {
    let dir = data_dir.join(BENCHMARKS_DIR_NAME);
    fs::create_dir_all(&dir)?;
    let dest = dir.join(EVXL_CATALOG_FILENAME);
    let tmp = dir.join(format!(".{EVXL_CATALOG_FILENAME}.{}.tmp", std::process::id()));
    let json = serde_json::to_string(profiles)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    fs::write(&tmp, json)?;
    #[cfg(windows)]
    if dest.exists() {
        let _ = fs::remove_file(&dest);
    }
    fs::rename(&tmp, &dest)?;
    Ok(dest)
}

/// Load bundled flagship benchmarks merged with cached live `evxl.app` catalog (`_evxl_catalog.json`)
/// and user custom JSONs stored in `<data_dir>/benchmarks/*.json`.
pub fn load_all_benchmark_profiles(data_dir: &Path) -> Vec<ProfileBenchmark> {
    let mut out = bundled_starter_benchmarks();
    let dir = data_dir.join(BENCHMARKS_DIR_NAME);
    let Ok(entries) = fs::read_dir(&dir) else {
        return out;
    };

    // 1. Merge cached live evxl.app catalog (keeping the 5 flagship starters pinned at the top,
    //    refreshed in-place if present in evxl.app, followed by all remaining evxl benchmarks).
    let evxl_path = dir.join(EVXL_CATALOG_FILENAME);
    if evxl_path.is_file()
        && let Ok(raw) = fs::read_to_string(&evxl_path)
        && let Ok(vals) = serde_json::from_str::<Vec<serde_json::Value>>(&raw)
    {
        let mut evxl_list = filter_valid_evxl_kovaaks_profiles(vals);
        evxl_list.sort_by(|a, b| {
            a.benchmark_name
                .to_ascii_lowercase()
                .cmp(&b.benchmark_name.to_ascii_lowercase())
        });
        for b in evxl_list {
            if let Some(existing) = out
                .iter_mut()
                .find(|e| e.benchmark_name.eq_ignore_ascii_case(&b.benchmark_name))
            {
                let was_bundled = existing.is_bundled;
                *existing = b;
                existing.is_bundled = was_bundled;
                existing.is_evxl_catalog = true;
            } else {
                out.push(b);
            }
        }
    }

    // 2. Merge user custom JSON files (excluding internal `_*.json` caches); user edits always win.
    let mut files: Vec<_> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| !n.starts_with('_'))
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("json"))
        })
        .collect();
    files.sort();

    for path in files {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        match parse_profile_benchmarks_json(&raw) {
            Ok(imported) => {
                for mut b in imported {
                    b.is_bundled = false;
                    b.is_evxl_catalog = false;
                    if let Some(existing) = out
                        .iter_mut()
                        .find(|e| e.benchmark_name.eq_ignore_ascii_case(&b.benchmark_name))
                    {
                        *existing = b;
                    } else {
                        out.push(b);
                    }
                }
            }
            Err(err) => {
                log::warn!("Skipping invalid benchmark JSON '{}': {err}", path.display());
            }
        }
    }

    out
}

/// Save a `ProfileBenchmark` atomically into `<data_dir>/benchmarks/<slug>.json`.
pub fn save_user_benchmark_profile(
    data_dir: &Path,
    profile: &ProfileBenchmark,
) -> std::io::Result<std::path::PathBuf> {
    let dir = data_dir.join(BENCHMARKS_DIR_NAME);
    fs::create_dir_all(&dir)?;
    let slug = slug_tag(&profile.benchmark_name);
    let fname = if slug.is_empty() {
        format!("benchmark_{}.json", std::process::id())
    } else {
        format!("{slug}.json")
    };
    let dest = dir.join(&fname);
    let tmp = dir.join(format!(".{fname}.{}.tmp", std::process::id()));
    let json = serde_json::to_string_pretty(profile)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    fs::write(&tmp, format!("{json}\n"))?;
    #[cfg(windows)]
    if dest.exists() {
        let _ = fs::remove_file(&dest);
    }
    fs::rename(&tmp, &dest)?;
    Ok(dest)
}

/// Delete a user-saved custom benchmark JSON matching `benchmark_name`.
pub fn delete_user_benchmark_profile(data_dir: &Path, benchmark_name: &str) -> bool {
    let dir = data_dir.join(BENCHMARKS_DIR_NAME);
    let slug = slug_tag(benchmark_name);
    if slug.is_empty() {
        return false;
    }
    let path = dir.join(format!("{slug}.json"));
    fs::remove_file(path).is_ok()
}

/// Five verified flagship KovaaK's community benchmarks (`evxl.app`-compatible format).
pub fn bundled_starter_benchmarks() -> Vec<ProfileBenchmark> {
    const STARTER_JSON: &str = r##"[
  {
    "benchmarkName": "Voltaic S5",
    "rankCalculation": "vt-energy",
    "abbreviation": "VT",
    "color": "#02A2DA",
    "spreadsheetURL": "https://docs.google.com/spreadsheets/d/1RjVJi9AdWLXIOkKR8z6mhmRo_SNokJPxKtLXHWk12Z4",
    "dateAdded": "2025-05-30",
    "difficulties": [
      {
        "difficultyName": "Novice",
        "kovaaksBenchmarkId": 459,
        "sharecode": "KovaaKsBouncingSilverBinding",
        "rankColors": { "Iron": "#999999", "Bronze": "#FF9900", "Silver": "#CBD9E6", "Gold": "#CAB148" },
        "categories": [
          { "categoryName": "Clicking", "color": "#CC0000", "subcategories": [ { "subcategoryName": "Dynamic", "scenarioCount": 2, "color": "#F1C232" }, { "subcategoryName": "Static", "scenarioCount": 2, "color": "#E06666" }, { "subcategoryName": "Linear", "scenarioCount": 2, "color": "#FF8A45" } ] },
          { "categoryName": "Tracking", "color": "#1155CC", "subcategories": [ { "subcategoryName": "Precise", "scenarioCount": 2, "color": "#45818E" }, { "subcategoryName": "Reactive", "scenarioCount": 2, "color": "#3C78D8" }, { "subcategoryName": "Control", "scenarioCount": 2, "color": "#42A5FF" } ] },
          { "categoryName": "Switching", "color": "#351C75", "subcategories": [ { "subcategoryName": "Speed", "scenarioCount": 2, "color": "#A64D79" }, { "subcategoryName": "Evasive", "scenarioCount": 2, "color": "#674EA7" }, { "subcategoryName": "Stability", "scenarioCount": 2, "color": "#B4A3FF" } ] }
        ]
      },
      {
        "difficultyName": "Intermediate",
        "kovaaksBenchmarkId": 458,
        "sharecode": "KovaaKsBottingShinyDoor",
        "rankColors": { "Platinum": "#2FCFC2", "Diamond": "#B9F2FF", "Jade": "#85FA85", "Master": "#EC44CA" },
        "categories": [
          { "categoryName": "Clicking", "color": "#CC0000", "subcategories": [ { "subcategoryName": "Dynamic", "scenarioCount": 2, "color": "#F1C232" }, { "subcategoryName": "Static", "scenarioCount": 2, "color": "#E06666" }, { "subcategoryName": "Linear", "scenarioCount": 2, "color": "#FF8A45" } ] },
          { "categoryName": "Tracking", "color": "#1155CC", "subcategories": [ { "subcategoryName": "Precise", "scenarioCount": 2, "color": "#45818E" }, { "subcategoryName": "Reactive", "scenarioCount": 2, "color": "#3C78D8" }, { "subcategoryName": "Control", "scenarioCount": 2, "color": "#42A5FF" } ] },
          { "categoryName": "Switching", "color": "#351C75", "subcategories": [ { "subcategoryName": "Speed", "scenarioCount": 2, "color": "#A64D79" }, { "subcategoryName": "Evasive", "scenarioCount": 2, "color": "#674EA7" }, { "subcategoryName": "Stability", "scenarioCount": 2, "color": "#B4A3FF" } ] }
        ]
      },
      {
        "difficultyName": "Advanced",
        "kovaaksBenchmarkId": 460,
        "sharecode": "KovaaKsBobbingSepiaBuff",
        "rankColors": { "Grandmaster": "#FFD700", "Nova": "#7900FF", "Astra": "#FF2262", "Celestial": "#24DDD8" },
        "categories": [
          { "categoryName": "Clicking", "color": "#CC0000", "subcategories": [ { "subcategoryName": "Dynamic", "scenarioCount": 2, "color": "#F1C232" }, { "subcategoryName": "Static", "scenarioCount": 2, "color": "#E06666" }, { "subcategoryName": "Linear", "scenarioCount": 2, "color": "#FF8A45" } ] },
          { "categoryName": "Tracking", "color": "#1155CC", "subcategories": [ { "subcategoryName": "Precise", "scenarioCount": 2, "color": "#45818E" }, { "subcategoryName": "Reactive", "scenarioCount": 2, "color": "#3C78D8" }, { "subcategoryName": "Control", "scenarioCount": 2, "color": "#42A5FF" } ] },
          { "categoryName": "Switching", "color": "#351C75", "subcategories": [ { "subcategoryName": "Speed", "scenarioCount": 2, "color": "#A64D79" }, { "subcategoryName": "Evasive", "scenarioCount": 2, "color": "#674EA7" }, { "subcategoryName": "Stability", "scenarioCount": 2, "color": "#B4A3FF" } ] }
        ]
      },
      {
        "difficultyName": "Elite (Unofficial)",
        "kovaaksBenchmarkId": 475,
        "sharecode": "KovaaKsMainingIndigoPatrol",
        "rankColors": { "Nova": "#7900FF", "Astra": "#FF2262", "Celestial": "#24DDD8", "Stellaris": "#979DDA", "Lunara": "#54418E", "Solara": "#FCFFA0" },
        "categories": [
          { "categoryName": "Clicking", "color": "#CC0000", "subcategories": [ { "subcategoryName": "Dynamic", "scenarioCount": 2, "color": "#F1C232" }, { "subcategoryName": "Static", "scenarioCount": 2, "color": "#E06666" }, { "subcategoryName": "Linear", "scenarioCount": 2, "color": "#FF8A45" } ] },
          { "categoryName": "Tracking", "color": "#1155CC", "subcategories": [ { "subcategoryName": "Precise", "scenarioCount": 2, "color": "#45818E" }, { "subcategoryName": "Reactive", "scenarioCount": 2, "color": "#3C78D8" }, { "subcategoryName": "Control", "scenarioCount": 2, "color": "#42A5FF" } ] },
          { "categoryName": "Switching", "color": "#351C75", "subcategories": [ { "subcategoryName": "Speed", "scenarioCount": 2, "color": "#A64D79" }, { "subcategoryName": "Evasive", "scenarioCount": 2, "color": "#674EA7" }, { "subcategoryName": "Stability", "scenarioCount": 2, "color": "#B4A3FF" } ] }
        ]
      }
    ]
  },
  {
    "benchmarkName": "Viscose Benchmarks S2",
    "rankCalculation": "basic",
    "abbreviation": "V",
    "color": "#EBBEFF",
    "spreadsheetURL": "https://docs.google.com/spreadsheets/d/1WeuEk444WOkTpvOGMYiertxwlI9gRQSapYiwxjFbT08/edit?usp=sharing",
    "dateAdded": "2026-04-27",
    "difficulties": [
      {
        "difficultyName": "Easier",
        "kovaaksBenchmarkId": 2335,
        "sharecode": "KovaaKsScreamingPulledEgg",
        "rankColors": { "Lemming": "#C5C3F2", "Hare": "#B2CBEA", "Ermine": "#BAF6FC", "Puffin": "#7BCAF0", "Penguin": "#6B94DF", "Fox": "#5558AA", "Mammoth": "#6E3F98", "Orca": "#C080E4", "Seal": "#F5BDE8" },
        "categories": [
          { "categoryName": "Control Tracking", "color": "#151547", "subcategories": [ { "subcategoryName": "Arm", "scenarioCount": 3, "color": "#404074" }, { "subcategoryName": "Wrist", "scenarioCount": 3, "color": "#404074" }, { "subcategoryName": "Fingertip", "scenarioCount": 3, "color": "#404074" }, { "subcategoryName": "Blending", "scenarioCount": 3, "color": "#404074" } ] },
          { "categoryName": "Reactive Tracking", "color": "#151547", "subcategories": [ { "subcategoryName": "Control", "scenarioCount": 2, "color": "#404074" }, { "subcategoryName": "Speed", "scenarioCount": 2, "color": "#404074" }, { "subcategoryName": "Reading", "scenarioCount": 2, "color": "#404074" } ] },
          { "categoryName": "Flick Tech", "color": "#151547", "subcategories": [ { "subcategoryName": "Speed", "scenarioCount": 3, "color": "#404074" }, { "subcategoryName": "Stability", "scenarioCount": 3, "color": "#404074" }, { "subcategoryName": "Micro", "scenarioCount": 3, "color": "#404074" }, { "subcategoryName": "Post-Flick", "scenarioCount": 3, "color": "#404074" } ] },
          { "categoryName": "Click Timing", "color": "#151547", "subcategories": [ { "subcategoryName": "Reading", "scenarioCount": 3, "color": "#404074" }, { "subcategoryName": "Precision", "scenarioCount": 3, "color": "#404074" }, { "subcategoryName": "Stability", "scenarioCount": 3, "color": "#404074" } ] }
        ]
      },
      {
        "difficultyName": "Medium",
        "kovaaksBenchmarkId": 2336,
        "sharecode": "KovaaKsPeakingNarrowImpact",
        "rankColors": { "Cinnabar": "#A71112", "Vermillion": "#F85939", "Saffron": "#F1C338", "Celadon": "#9CFF91", "Viridian": "#368B5C", "Cerulean": "#02A4D3", "Lavender": "#C2C2FF", "Indigo": "#5C3896", "Fuchsia": "#C74375" },
        "categories": [
          { "categoryName": "Control Tracking", "color": "#434343", "subcategories": [ { "subcategoryName": "Arm", "scenarioCount": 3, "color": "#666666" }, { "subcategoryName": "Wrist", "scenarioCount": 3, "color": "#666666" }, { "subcategoryName": "Fingertip", "scenarioCount": 3, "color": "#666666" }, { "subcategoryName": "Blending", "scenarioCount": 3, "color": "#666666" } ] },
          { "categoryName": "Reactive Tracking", "color": "#434343", "subcategories": [ { "subcategoryName": "Control", "scenarioCount": 2, "color": "#666666" }, { "subcategoryName": "Speed", "scenarioCount": 2, "color": "#666666" }, { "subcategoryName": "Reading", "scenarioCount": 2, "color": "#666666" } ] },
          { "categoryName": "Flick Tech", "color": "#434343", "subcategories": [ { "subcategoryName": "Speed", "scenarioCount": 3, "color": "#666666" }, { "subcategoryName": "Stability", "scenarioCount": 3, "color": "#666666" }, { "subcategoryName": "Micro", "scenarioCount": 3, "color": "#666666" }, { "subcategoryName": "Post-Flick", "scenarioCount": 3, "color": "#666666" } ] },
          { "categoryName": "Click Timing", "color": "#434343", "subcategories": [ { "subcategoryName": "Reading", "scenarioCount": 3, "color": "#666666" }, { "subcategoryName": "Precision", "scenarioCount": 3, "color": "#666666" }, { "subcategoryName": "Stability", "scenarioCount": 3, "color": "#666666" } ] }
        ]
      },
      {
        "difficultyName": "Hard",
        "kovaaksBenchmarkId": 2337,
        "sharecode": "KovaaKsPlunderingOlivegreenClutch",
        "rankColors": { "Wool": "#F1ECEB", "Rayon": "#F1E1EB", "Linen": "#EED3CE", "Velvet": "#ECA1B0", "Chiffon": "#8FC7E7", "Tricot": "#76B0E0", "Satin": "#5CA9C6", "Silk": "#2E6F8A" },
        "categories": [
          { "categoryName": "Control Tracking", "color": "#9ED3FF", "subcategories": [ { "subcategoryName": "Arm", "scenarioCount": 3, "color": "#9EB3BD" }, { "subcategoryName": "Wrist", "scenarioCount": 3, "color": "#9EB3BD" }, { "subcategoryName": "Fingertip", "scenarioCount": 3, "color": "#9EB3BD" }, { "subcategoryName": "Blending", "scenarioCount": 3, "color": "#9EB3BD" } ] },
          { "categoryName": "Reactive Tracking", "color": "#9ED3FF", "subcategories": [ { "subcategoryName": "Control", "scenarioCount": 2, "color": "#9EB3BD" }, { "subcategoryName": "Speed", "scenarioCount": 2, "color": "#9EB3BD" }, { "subcategoryName": "Reading", "scenarioCount": 2, "color": "#9EB3BD" } ] },
          { "categoryName": "Flick Tech", "color": "#9ED3FF", "subcategories": [ { "subcategoryName": "Speed", "scenarioCount": 3, "color": "#9EB3BD" }, { "subcategoryName": "Stability", "scenarioCount": 3, "color": "#9EB3BD" }, { "subcategoryName": "Micro", "scenarioCount": 3, "color": "#9EB3BD" }, { "subcategoryName": "Post-Flick", "scenarioCount": 3, "color": "#9EB3BD" } ] },
          { "categoryName": "Click Timing", "color": "#9ED3FF", "subcategories": [ { "subcategoryName": "Reading", "scenarioCount": 3, "color": "#9EB3BD" }, { "subcategoryName": "Precision", "scenarioCount": 3, "color": "#9EB3BD" }, { "subcategoryName": "Stability", "scenarioCount": 3, "color": "#9EB3BD" } ] }
        ]
      },
      {
        "difficultyName": "Expert",
        "kovaaksBenchmarkId": 2338,
        "sharecode": "KovaaKsRaidingPeriwinkleWindow",
        "rankColors": { "Interloper": "#F8C9F8", "Attuned": "#EF92EF", "Heroic": "#E967E9", "Mythic": "#CC91F0", "Ascension": "#B966EA", "Eclipse": "#62148F" },
        "categories": [
          { "categoryName": "Control Tracking", "color": "#DC5FBA", "subcategories": [ { "subcategoryName": "Arm", "scenarioCount": 3, "color": "#EDADDC" }, { "subcategoryName": "Wrist", "scenarioCount": 3, "color": "#EDADDC" }, { "subcategoryName": "Fingertip", "scenarioCount": 3, "color": "#EDADDC" }, { "subcategoryName": "Blending", "scenarioCount": 3, "color": "#EDADDC" } ] },
          { "categoryName": "Reactive Tracking", "color": "#DC5FBA", "subcategories": [ { "subcategoryName": "Control", "scenarioCount": 2, "color": "#EDADDC" }, { "subcategoryName": "Speed", "scenarioCount": 2, "color": "#EDADDC" }, { "subcategoryName": "Reading", "scenarioCount": 2, "color": "#EDADDC" } ] },
          { "categoryName": "Flick Tech", "color": "#DC5FBA", "subcategories": [ { "subcategoryName": "Speed", "scenarioCount": 3, "color": "#EDADDC" }, { "subcategoryName": "Stability", "scenarioCount": 3, "color": "#EDADDC" }, { "subcategoryName": "Micro", "scenarioCount": 3, "color": "#EDADDC" }, { "subcategoryName": "Post-Flick", "scenarioCount": 3, "color": "#EDADDC" } ] },
          { "categoryName": "Click Timing", "color": "#DC5FBA", "subcategories": [ { "subcategoryName": "Reading", "scenarioCount": 3, "color": "#EDADDC" }, { "subcategoryName": "Precision", "scenarioCount": 3, "color": "#EDADDC" }, { "subcategoryName": "Stability", "scenarioCount": 3, "color": "#EDADDC" } ] }
        ]
      }
    ]
  },
  {
    "benchmarkName": "Revosect S5",
    "rankCalculation": "ra-s5",
    "abbreviation": "rA",
    "color": "#EF4444",
    "spreadsheetURL": "https://docs.google.com/spreadsheets/d/1aHN2bdUehBtmx5COqsMT1q8SN_JImQYUfsSN73uQyEE/edit?usp=sharing",
    "dateAdded": "2025-10-10",
    "difficulties": [
      {
        "difficultyName": "Entry",
        "kovaaksBenchmarkId": 823,
        "sharecode": "KovaaKsAfkingSalmonNuns",
        "rankColors": { "Bronze": "#E69138", "Silver": "#999999", "Gold": "#FFE599", "Platinum": "#6FA8DC" },
        "categories": [
          { "categoryName": "Clicking", "color": "#272727", "subcategories": [ { "subcategoryName": "Static", "scenarioCount": 4, "color": "#FFF1AA" }, { "subcategoryName": "Dynamic", "scenarioCount": 4, "color": "#FFF1AA" } ] },
          { "categoryName": "Tracking", "color": "#272727", "subcategories": [ { "subcategoryName": "Precise", "scenarioCount": 4, "color": "#FFB2FD" }, { "subcategoryName": "Reactive", "scenarioCount": 4, "color": "#FFB2FD" } ] },
          { "categoryName": "Switching", "color": "#272727", "subcategories": [ { "subcategoryName": "Speed", "scenarioCount": 4, "color": "#756AB6" }, { "subcategoryName": "Evasive", "scenarioCount": 4, "color": "#AC87C5" } ] }
        ]
      },
      {
        "difficultyName": "Intermediate",
        "kovaaksBenchmarkId": 822,
        "sharecode": "KovaaKsAdventuringRoyalpurpleWindow",
        "rankColors": { "Ace": "#E06666", "Legend": "#B6D7A8", "Sentinel": "#76A5AF", "Valour": "#A64D79", "Mythic": "#FFD700" },
        "categories": [
          { "categoryName": "Clicking", "color": "#272727", "subcategories": [ { "subcategoryName": "Static", "scenarioCount": 4, "color": "#FFF1AA" }, { "subcategoryName": "Dynamic", "scenarioCount": 4, "color": "#FFF1AA" } ] },
          { "categoryName": "Tracking", "color": "#272727", "subcategories": [ { "subcategoryName": "Precise", "scenarioCount": 4, "color": "#FFB2FD" }, { "subcategoryName": "Reactive", "scenarioCount": 4, "color": "#FFB2FD" } ] },
          { "categoryName": "Switching", "color": "#272727", "subcategories": [ { "subcategoryName": "Speed", "scenarioCount": 4, "color": "#756AB6" }, { "subcategoryName": "Evasive", "scenarioCount": 4, "color": "#AC87C5" } ] }
        ]
      },
      {
        "difficultyName": "Advanced",
        "kovaaksBenchmarkId": 821,
        "sharecode": "KovaaKsAdsingRoyalpurpleChat",
        "rankColors": { "Immortal": "#A43EFF", "Ascended": "#D03F5A", "Ethereal": "#FFE599", "Divine": "#6FA8DC", "Eternal": "#FF0000" },
        "categories": [
          { "categoryName": "Clicking", "color": "#272727", "subcategories": [ { "subcategoryName": "Static", "scenarioCount": 4, "color": "#FFF1AA" }, { "subcategoryName": "Dynamic", "scenarioCount": 4, "color": "#FFF1AA" } ] },
          { "categoryName": "Tracking", "color": "#272727", "subcategories": [ { "subcategoryName": "Precise", "scenarioCount": 4, "color": "#FFB2FD" }, { "subcategoryName": "Reactive", "scenarioCount": 4, "color": "#FFB2FD" } ] },
          { "categoryName": "Switching", "color": "#272727", "subcategories": [ { "subcategoryName": "Speed", "scenarioCount": 4, "color": "#756AB6" }, { "subcategoryName": "Evasive", "scenarioCount": 4, "color": "#AC87C5" } ] }
        ]
      }
    ]
  },
  {
    "benchmarkName": "TSK Mixed Benchmarks",
    "rankCalculation": "tsk",
    "abbreviation": "TSK",
    "color": "#90B17C",
    "spreadsheetURL": "https://docs.google.com/spreadsheets/d/1QlmPnGcQ9joO49Fx3wVmEGyYIWzEGlPgDdpfAulAu-E",
    "dateAdded": "2025-05-30",
    "difficulties": [
      {
        "difficultyName": "Beginner",
        "kovaaksBenchmarkId": 667,
        "sharecode": "KovaaKsPoppingVermilionPrism",
        "rankColors": { "Level 1": "#CCCCCC", "Level 2": "#EAD1DC", "Level 3": "#D5A6BD", "Level 4": "#C27BA0", "Level 5": "#666666" },
        "categories": [ { "categoryName": "Smoothness", "color": "#B7B7B7", "subcategories": [ { "subcategoryName": "Beginner", "scenarioCount": 7, "color": "#FFE599" } ] } ]
      },
      {
        "difficultyName": "Main",
        "kovaaksBenchmarkId": 668,
        "sharecode": "KovaaKsCrankingCeruleanDuelist",
        "rankColors": { "Level 1": "#CCCCCC", "Level 2": "#EAD1DC", "Level 3": "#D5A6BD", "Level 4": "#C27BA0", "Level 5": "#666666", "Basic": "#93C47D", "Beginner": "#FFE599", "Intermediate": "#FCC1C1", "Pre-Advanced": "#D2BFFE", "Advanced": "#B5D1FF" },
        "categories": [ { "categoryName": "Smoothness", "color": "#D9D9D9", "subcategories": [ { "subcategoryName": "Horizontal", "scenarioCount": 4, "color": "#A64D79" }, { "subcategoryName": "Omni", "scenarioCount": 4, "color": "#E36147" }, { "subcategoryName": "VAI", "scenarioCount": 4, "color": "#F6B26B" }, { "subcategoryName": "Vertical", "scenarioCount": 4, "color": "#6FA8DC" } ] } ]
      },
      {
        "difficultyName": "Ultimate",
        "kovaaksBenchmarkId": 772,
        "sharecode": "KovaaKsChallengingGoodChoke",
        "rankColors": { "Basic": "#93C47D", "Beginner": "#FFE599", "Intermediate": "#FCC1C1", "Pre-Adv.": "#D2BFFE", "Advanced": "#B5D1FF", "BLESSED": "#E06666", "EXALTED": "#FBBC04", "UBER": "#351C75", "ARCADIA": "#274E13", "HORIZON": "#24DDD8" },
        "categories": [ { "categoryName": "Smoothness", "color": "#EA9999", "subcategories": [ { "subcategoryName": "Horizontal", "scenarioCount": 10, "color": "#A64D79" }, { "subcategoryName": "Omni", "scenarioCount": 10, "color": "#E36147" }, { "subcategoryName": "VAI", "scenarioCount": 10, "color": "#F6B26B" }, { "subcategoryName": "Vertical", "scenarioCount": 10, "color": "#6D9EEB" } ] } ]
      },
      {
        "difficultyName": "Static",
        "kovaaksBenchmarkId": 670,
        "sharecode": "KovaaKsSnipingSaltyMomentum",
        "rankColors": { "Basic": "#93C47D", "Beginner": "#FFE599", "Intermediate": "#FCC1C1", "Pre-Advanced": "#D2BFFE", "Advanced": "#B5D1FF", "BLESSED": "#E06666", "EXALTED": "#FBBC04", "UBER": "#351C75", "ARCADIA": "#274E13", "HORIZON": "#24DDD8" },
        "categories": [ { "categoryName": "Static Clicking", "color": "#B7B7B7", "subcategories": [ { "subcategoryName": "Normal", "scenarioCount": 10, "color": "#E06666" }, { "subcategoryName": "Short", "scenarioCount": 10, "color": "#FFD966" }, { "subcategoryName": "Long", "scenarioCount": 10, "color": "#6FA8DC" } ] } ]
      },
      {
        "difficultyName": "Strafes",
        "kovaaksBenchmarkId": 671,
        "sharecode": "KovaaKsGlidingIndigoBloom",
        "rankColors": { "Basic": "#93C47D", "Beginner": "#FFE599", "Intermediate": "#FCC1C1", "Pre-Advanced": "#D2BFFE", "Advanced": "#B5D1FF", "BLESSED": "#E06666", "EXALTED": "#FBBC04", "UBER": "#351C75", "ARCADIA": "#274E13", "HORIZON": "#24DDD8" },
        "categories": [ { "categoryName": "Strafes", "color": "#B7B7B7", "subcategories": [ { "subcategoryName": "Normal", "scenarioCount": 4, "color": "#EA9999" }, { "subcategoryName": "Long", "scenarioCount": 4, "color": "#A4C2F4" }, { "subcategoryName": "Short", "scenarioCount": 4, "color": "#FFE599" }, { "subcategoryName": "Gauntlet", "scenarioCount": 4, "color": "#8E7CC3" } ] } ]
      },
      {
        "difficultyName": "Reactive by slapped",
        "kovaaksBenchmarkId": 610,
        "sharecode": "KovaaKsHipfiringWetWindow",
        "rankColors": { "Basic": "#93C47D", "Beginner": "#FFE599", "Intermediate": "#FCC1C1", "Pre-Advanced": "#D2BFFE", "Advanced": "#B5D1FF", "BLESSED": "#E06666", "EXALTED": "#FBBC04", "UBER": "#351C75", "ARCADIA": "#274E13", "HORIZON": "#24DDD8" },
        "categories": [ { "categoryName": "Reactive Tracking", "color": "#E06666", "subcategories": [ { "subcategoryName": "Ground", "scenarioCount": 8, "color": "#F9CB9C" }, { "subcategoryName": "Air", "scenarioCount": 4, "color": "#A4C2F4" } ] } ]
      }
    ]
  },
  {
    "benchmarkName": "Voltaic S4",
    "rankCalculation": "vt-energy",
    "abbreviation": "VT",
    "color": "#02A2DA",
    "spreadsheetURL": "https://docs.google.com/spreadsheets/d/1qUzF2KHcfs_FgsaDFRfGsLgHhoC1Md5bzMOUbsYzSjg",
    "dateAdded": "2025-05-30",
    "difficulties": [
      {
        "difficultyName": "Novice",
        "kovaaksBenchmarkId": 237,
        "sharecode": "KovaaKsClearingPetulantScoutrifle",
        "rankColors": { "Iron": "#999999", "Bronze": "#FF9900", "Silver": "#CBD9E6", "Gold": "#CAB148" },
        "categories": [
          { "categoryName": "Clicking", "color": "#CC0000", "subcategories": [ { "subcategoryName": "Dynamic", "scenarioCount": 2, "color": "#F1C232" }, { "subcategoryName": "Static", "scenarioCount": 2, "color": "#E06666" } ] },
          { "categoryName": "Tracking", "color": "#1155CC", "subcategories": [ { "subcategoryName": "Precise", "scenarioCount": 2, "color": "#45818E" }, { "subcategoryName": "Reactive", "scenarioCount": 2, "color": "#3C78D8" } ] },
          { "categoryName": "Switching", "color": "#351C75", "subcategories": [ { "subcategoryName": "Speed", "scenarioCount": 2, "color": "#A64D79" }, { "subcategoryName": "Evasive", "scenarioCount": 2, "color": "#674EA7" } ] }
        ]
      },
      {
        "difficultyName": "Intermediate",
        "kovaaksBenchmarkId": 235,
        "sharecode": "KovaaKsCrackingPrismaticPull",
        "rankColors": { "Platinum": "#2FCFC2", "Diamond": "#B9F2FF", "Jade": "#85FA85", "Master": "#EC44CA" },
        "categories": [
          { "categoryName": "Clicking", "color": "#CC0000", "subcategories": [ { "subcategoryName": "Dynamic", "scenarioCount": 2, "color": "#F1C232" }, { "subcategoryName": "Static", "scenarioCount": 2, "color": "#E06666" }, { "subcategoryName": "Strafe", "scenarioCount": 2, "color": "#FC74FC" } ] },
          { "categoryName": "Tracking", "color": "#1155CC", "subcategories": [ { "subcategoryName": "Precise", "scenarioCount": 2, "color": "#45818E" }, { "subcategoryName": "Reactive", "scenarioCount": 2, "color": "#3C78D8" }, { "subcategoryName": "Strafe", "scenarioCount": 2, "color": "#FC74FC" } ] },
          { "categoryName": "Switching", "color": "#351C75", "subcategories": [ { "subcategoryName": "Speed", "scenarioCount": 2, "color": "#A64D79" }, { "subcategoryName": "Evasive", "scenarioCount": 2, "color": "#674EA7" } ] }
        ]
      },
      {
        "difficultyName": "Advanced",
        "kovaaksBenchmarkId": 253,
        "sharecode": "KovaaKsCrankingPulledGauntlet",
        "rankColors": { "Grandmaster": "#FFD700", "Nova": "#7900FF", "Astra": "#FF2262", "Celestial": "#24DDD8" },
        "categories": [
          { "categoryName": "Clicking", "color": "#CC0000", "subcategories": [ { "subcategoryName": "Dynamic", "scenarioCount": 2, "color": "#F1C232" }, { "subcategoryName": "Static", "scenarioCount": 2, "color": "#E06666" }, { "subcategoryName": "Strafe", "scenarioCount": 2, "color": "#FC74FC" } ] },
          { "categoryName": "Tracking", "color": "#1155CC", "subcategories": [ { "subcategoryName": "Precise", "scenarioCount": 2, "color": "#45818E" }, { "subcategoryName": "Reactive", "scenarioCount": 2, "color": "#3C78D8" }, { "subcategoryName": "Strafe", "scenarioCount": 2, "color": "#FC74FC" } ] },
          { "categoryName": "Switching", "color": "#351C75", "subcategories": [ { "subcategoryName": "Speed", "scenarioCount": 2, "color": "#A64D79" }, { "subcategoryName": "Evasive", "scenarioCount": 2, "color": "#674EA7" } ] }
        ]
      },
      {
        "difficultyName": "Elite (Unofficial)",
        "kovaaksBenchmarkId": 1977,
        "sharecode": "KovaaKsCrackingSalmonCallout",
        "rankColors": { "Grandmaster": "#FFD700", "Nova": "#7900FF", "Astra": "#FF2262", "Celestial": "#24DDD8", "Ascended": "#FFABBA", "Eclipse": "#351C75" },
        "categories": [
          { "categoryName": "Clicking", "color": "#CC0000", "subcategories": [ { "subcategoryName": "Dynamic", "scenarioCount": 2, "color": "#F1C232" }, { "subcategoryName": "Static", "scenarioCount": 2, "color": "#E06666" }, { "subcategoryName": "Strafe", "scenarioCount": 2, "color": "#FC74FC" } ] },
          { "categoryName": "Tracking", "color": "#1155CC", "subcategories": [ { "subcategoryName": "Precise", "scenarioCount": 2, "color": "#45818E" }, { "subcategoryName": "Reactive", "scenarioCount": 2, "color": "#3C78D8" }, { "subcategoryName": "Strafe", "scenarioCount": 2, "color": "#FC74FC" } ] },
          { "categoryName": "Switching", "color": "#351C75", "subcategories": [ { "subcategoryName": "Speed", "scenarioCount": 2, "color": "#A64D79" }, { "subcategoryName": "Evasive", "scenarioCount": 2, "color": "#674EA7" } ] }
        ]
      }
    ]
  }
]"##;

    let mut list: Vec<ProfileBenchmark> =
        serde_json::from_str(STARTER_JSON).expect("bundled starter benchmarks JSON must be valid");
    for b in &mut list {
        b.is_bundled = true;
    }
    list
}

/// Format all scenario scores of an evaluated benchmark as spreadsheet-pasteable lines.
pub fn format_scores_for_clipboard(eval: &EvaluatedBenchmark) -> String {
    eval.scenarios
        .iter()
        .map(|s| {
            if s.score <= 0.0 {
                "0".to_string()
            } else if (s.score - s.score.round()).abs() < 1e-4 {
                format!("{:.0}", s.score)
            } else {
                format!("{:.2}", s.score)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Build a deep-link URL to `evxl.app` for a player profile + benchmark difficulty.
pub fn evxl_benchmark_url(
    steam_id: Option<&str>,
    benchmark_name: &str,
    difficulty_name: &str,
) -> String {
    if let Some(sid) = steam_id.map(str::trim).filter(|s| !s.is_empty()) {
        format!(
            "https://evxl.app/u/{}/{}/{}",
            urlencoding::encode(sid),
            urlencoding::encode(benchmark_name),
            urlencoding::encode(difficulty_name),
        )
    } else {
        "https://evxl.app/groups/kovaaks".to_string()
    }
}

/// Build a deep-link URL to `evxl.app`'s scenario explorer.
pub fn evxl_scenarios_url() -> &'static str {
    "https://evxl.app/scenarios"
}

/// Parse a `#RRGGBB` hex string into `(r, g, b)`.
pub fn parse_hex_rgb(hex: &str) -> Option<(u8, u8, u8)> {
    let s = hex.trim().strip_prefix('#').unwrap_or(hex.trim());
    if s.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&s[0..2], 16).ok()?;
    let g = u8::from_str_radix(&s[2..4], 16).ok()?;
    let b = u8::from_str_radix(&s[4..6], 16).ok()?;
    Some((r, g, b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{FriendScore, UserScore};
    use tempfile::TempDir;

    fn sample_vt_s5_advanced_def() -> BenchmarkDefinition {
        let raw = r##"{
            "benchmark_progress": 120000,
            "overall_rank": 2,
            "ranks": [
                { "name": "No Rank", "color": "#000000" },
                { "name": "Grandmaster", "color": "#FFD700" },
                { "name": "Nova", "color": "#7900FF" },
                { "name": "Astra", "color": "#FF2262" },
                { "name": "Celestial", "color": "#24DDD8" }
            ],
            "categories": {
                "Clicking": {
                    "scenarios": {
                        "VT Pasu Advanced S5": { "score": 105000, "leaderboard_rank": 120, "rank_maxes": [910, 1020, 1110, 1240], "leaderboard_id": 98023 },
                        "VT Popcorn Advanced S5": { "score": 98000, "leaderboard_rank": 220, "rank_maxes": [900, 1000, 1100, 1200], "leaderboard_id": 98024 },
                        "VT ww5t Advanced S5": { "score": 115000, "leaderboard_rank": 90, "rank_maxes": [1000, 1100, 1200, 1300], "leaderboard_id": 98025 },
                        "VT 1w3ts Advanced S5": { "score": 102000, "leaderboard_rank": 180, "rank_maxes": [950, 1050, 1150, 1250], "leaderboard_id": 98026 },
                        "VT Floating Heads Advanced S5": { "score": 110000, "leaderboard_rank": 110, "rank_maxes": [950, 1050, 1150, 1250], "leaderboard_id": 98027 },
                        "VT Frogtagon Advanced S5": { "score": 99000, "leaderboard_rank": 260, "rank_maxes": [950, 1050, 1150, 1250], "leaderboard_id": 98028 }
                    }
                },
                "Tracking": {
                    "scenarios": {
                        "VT Smoothbot Advanced S5": { "score": 320000, "leaderboard_rank": 140, "rank_maxes": [2800, 3100, 3400, 3700], "leaderboard_id": 98029 },
                        "VT Controlsphere Advanced S5": { "score": 300000, "leaderboard_rank": 200, "rank_maxes": [2800, 3100, 3400, 3700], "leaderboard_id": 98030 },
                        "VT Ground Advanced S5": { "score": 295000, "leaderboard_rank": 250, "rank_maxes": [2800, 3100, 3400, 3700], "leaderboard_id": 98031 },
                        "VT Air Advanced S5": { "score": 309000, "leaderboard_rank": 150, "rank_maxes": [2800, 3100, 3400, 3700], "leaderboard_id": 98032 },
                        "VT Snake Track Advanced S5": { "score": 315000, "leaderboard_rank": 130, "rank_maxes": [2800, 3100, 3400, 3700], "leaderboard_id": 98033 },
                        "VT Aether Advanced S5": { "score": 285000, "leaderboard_rank": 310, "rank_maxes": [2800, 3100, 3400, 3700], "leaderboard_id": 98034 }
                    }
                },
                "Switching": {
                    "scenarios": {
                        "VT patTS Advanced S5": { "score": 112000, "leaderboard_rank": 115, "rank_maxes": [1000, 1100, 1200, 1300], "leaderboard_id": 98035 },
                        "VT dotTS Advanced S5": { "score": 103000, "leaderboard_rank": 210, "rank_maxes": [1000, 1100, 1200, 1300], "leaderboard_id": 98036 },
                        "VT EddieTS Advanced S5": { "score": 111000, "leaderboard_rank": 120, "rank_maxes": [1000, 1100, 1200, 1300], "leaderboard_id": 98037 },
                        "VT DriftTS Advanced S5": { "score": 104000, "leaderboard_rank": 195, "rank_maxes": [1000, 1100, 1200, 1300], "leaderboard_id": 98038 },
                        "VT FloatTS Advanced S5": { "score": 114000, "leaderboard_rank": 105, "rank_maxes": [1000, 1100, 1200, 1300], "leaderboard_id": 98039 },
                        "VT ControlTS Advanced S5": { "score": 101000, "leaderboard_rank": 240, "rank_maxes": [1000, 1100, 1200, 1300], "leaderboard_id": 98040 }
                    }
                }
            }
        }"##;
        parse_benchmark_progress_bytes(460, raw.as_bytes(), 1_796_000_000, Some("76561198000000001"))
            .unwrap()
    }

    #[test]
    fn bundled_starters_parse_and_preserve_order() {
        let starters = bundled_starter_benchmarks();
        assert_eq!(starters.len(), 5);
        assert_eq!(starters[0].benchmark_name, "Voltaic S5");
        assert_eq!(starters[0].difficulties[2].kovaaks_benchmark_id, 460);
        // Verify rankColors key order is preserved (Grandmaster first, not alphabetized Astra first!)
        let keys: Vec<&str> = starters[0].difficulties[2]
            .rank_colors
            .iter()
            .map(|(k, _)| k.as_str())
            .collect();
        assert_eq!(keys, vec!["Grandmaster", "Nova", "Astra", "Celestial"]);
    }

    #[test]
    fn progress_parser_preserves_scenario_order_and_unscales_scores() {
        let def = sample_vt_s5_advanced_def();
        assert_eq!(def.ranks.len(), 4);
        assert_eq!(def.ranks[0].name, "Grandmaster");
        assert_eq!(def.categories[0].name, "Clicking");
        // Must remain in exact wire order (Pasu before Popcorn before ww5t, NOT alphabetized!)
        assert_eq!(def.categories[0].scenarios[0].name, "VT Pasu Advanced S5");
        assert_eq!(def.categories[0].scenarios[1].name, "VT Popcorn Advanced S5");
        assert_eq!(def.categories[0].scenarios[2].name, "VT ww5t Advanced S5");
        // Score 105000 must unscale to 1050.0.
        assert!((def.categories[0].scenarios[0].api_score.unwrap() - 1050.0).abs() < 1e-6);
    }

    #[test]
    fn energy_and_rank_calculations_match_community_rules() {
        let t = [910.0, 1020.0, 1110.0, 1240.0];
        assert_eq!(scenario_rank_index(909.9, &t), 0);
        assert_eq!(scenario_rank_index(910.0, &t), 1);
        assert_eq!(scenario_rank_index(1110.0, &t), 3);
        assert_eq!(scenario_rank_index(1300.0, &t), 4);

        // At exact thresholds -> 100, 200, 300, 400.
        assert!((compute_scenario_energy(910.0, &t, RankCalcKind::VtEnergy) - 100.0).abs() < 1e-6);
        assert!((compute_scenario_energy(1020.0, &t, RankCalcKind::VtEnergy) - 200.0).abs() < 1e-6);
        // Capped at (max_rank + 1) * 100 = 500 for vt-energy, uncapped for generic-energy-uncapped.
        assert!(
            (compute_scenario_energy(2000.0, &t, RankCalcKind::VtEnergy) - 500.0).abs() < 1e-6
        );
        assert!(
            compute_scenario_energy(2000.0, &t, RankCalcKind::GenericEnergyUncapped) > 600.0
        );
        // generic-energy-alt caps at max_rank*100 + 50 = 450.
        assert!(
            (compute_scenario_energy(2000.0, &t, RankCalcKind::GenericEnergyAlt) - 450.0).abs()
                < 1e-6
        );
    }

    #[test]
    fn evaluate_vt_s5_identifies_air_as_high_priority_nova_unblocker() {
        let starters = bundled_starter_benchmarks();
        let vt_s5 = &starters[0];
        let def = sample_vt_s5_advanced_def();

        let mut scores = HashMap::new();
        scores.insert(
            "98032".to_string(),
            ScoreRecord {
                user: Some(UserScore {
                    rank: 150,
                    score: "3090".to_string(),
                    date: "2026-12-01".to_string(),
                }),
                friends: vec![FriendScore {
                    friend: "RiddBTW".to_string(),
                    rank: 80,
                    score: "3250".to_string(),
                    date: "2026-12-01".to_string(),
                }],
            },
        );

        let eval = evaluate_benchmark(
            vt_s5,
            2, // Advanced
            &def,
            &[],
            &scores,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            Some("RiddBTW"),
        )
        .unwrap();

        assert_eq!(eval.scenarios.len(), 18);
        assert_eq!(eval.subcategories.len(), 9);
        assert_eq!(eval.overall_rank_idx, 2); // Nova (energy ~212)
        assert!(!eval.is_complete);
        // VT Air Advanced S5 is at 3090 vs 3100 Nova (97% progress!) — must have high Benchmark Potential!
        let air = eval
            .scenarios
            .iter()
            .find(|s| s.name == "VT Air Advanced S5")
            .unwrap();
        assert!(air.next_progress_pct > 95.0);
        assert!(air.potential.score > 100);
        assert_eq!(air.friend_score, Some(3250.0));
        assert_eq!(air.friend_rank_idx, Some(2));
    }

    #[test]
    fn what_if_override_updates_overall_rank_and_complete_live() {
        let starters = bundled_starter_benchmarks();
        let vt_s5 = &starters[0];
        let def = sample_vt_s5_advanced_def();

        // Simulate raising EVERY scenario to Nova threshold -> must become Nova Complete!
        let mut overrides = HashMap::new();
        for cat in &def.categories {
            for sc in &cat.scenarios {
                overrides.insert(sc.name.clone(), sc.rank_maxes[1]);
            }
        }
        let eval = evaluate_benchmark(
            vt_s5,
            2,
            &def,
            &[],
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &overrides,
            None,
        )
        .unwrap();

        assert!(eval.has_what_if_edits);
        assert_eq!(eval.overall_rank_idx, 2);
        assert!(eval.is_complete);
        assert_eq!(eval.overall_rank_name, "Nova Complete");
    }

    #[test]
    fn rank_history_replays_local_runs_and_respects_cm360_filter() {
        let starters = bundled_starter_benchmarks();
        let vt_s5 = &starters[0];
        let def = sample_vt_s5_advanced_def();

        // Create runs for one scenario in each of the 9 subcategories so harmonic mean rises past GM (100).
        let picked = [
            ("VT Pasu Advanced S5", 950.0, 42.0),
            ("VT ww5t Advanced S5", 1050.0, 42.0),
            ("VT Floating Heads Advanced S5", 1000.0, 42.0),
            ("VT Smoothbot Advanced S5", 2900.0, 42.0),
            ("VT Air Advanced S5", 2900.0, 42.0),
            ("VT Snake Track Advanced S5", 2900.0, 42.0),
            ("VT patTS Advanced S5", 1050.0, 42.0),
            ("VT EddieTS Advanced S5", 1050.0, 42.0),
            ("VT FloatTS Advanced S5", 1050.0, 42.0),
        ];
        let runs: Vec<RunHistoryRow> = picked
            .iter()
            .enumerate()
            .map(|(i, &(name, score, cm))| RunHistoryRow {
                filename: format!("{name} - Challenge - 2026.12.01-12.00.{i:02} Stats.csv"),
                scenario_name: name.to_string(),
                played_at: format!("2026-12-01T12:00:{i:02}"),
                score,
                duration_secs: Some(60.0),
                time_remaining_secs: Some(0.0),
                kills: Some(50),
                shots: Some(100),
                hits: Some(80),
                accuracy: Some(0.8),
                pause_count: Some(0),
                pause_duration_secs: Some(0.0),
                is_pb: true,
                is_aborted: false,
                horiz_sens: None,
                sens_scale: None,
                fov: None,
                cm360: Some(cm),
            })
            .collect();

        let hist = compute_benchmark_rank_history(vt_s5, 2, &def, &runs, &RankHistoryFilter::default());
        assert_eq!(hist.points.len(), 9);
        assert_eq!(hist.points.last().unwrap().overall_rank_idx, 1); // Grandmaster reached on 9th subcat!
        assert!(hist.points.last().unwrap().is_rank_up);

        // Filtering outside 42 cm/360 excludes those runs.
        let filtered = compute_benchmark_rank_history(
            vt_s5,
            2,
            &def,
            &runs,
            &RankHistoryFilter {
                min_cm360: Some(50.0),
                ..Default::default()
            },
        );
        assert!(filtered.points.is_empty());
    }

    #[test]
    fn sensitivity_distribution_trims_outliers_and_computes_quartiles() {
        let samples = [20.0, 25.0, 28.0, 30.0, 32.0, 35.0, 38.0, 40.0, 42.0, 195.0];
        let dist = compute_sensitivity_distribution(&samples, &[103.0, 103.0, 110.0], &[360.0, 500.0]);
        assert_eq!(dist.sample_count, 9);
        assert_eq!(dist.excluded_outliers, 1);
        assert!((dist.median - 32.0).abs() < 1e-6);
        assert!((dist.median_fov.unwrap() - 103.0).abs() < 1e-6);
        assert!((dist.median_fps.unwrap() - 430.0).abs() < 1e-6);
        assert_eq!(dist.hist_counts.len(), 12);
    }

    #[test]
    fn save_and_reload_custom_profile_json_in_temp_dir() {
        let dir = TempDir::new().unwrap();
        let custom = ProfileBenchmark {
            benchmark_name: "My Custom Aim Bench".to_string(),
            rank_calculation: "generic-energy".to_string(),
            abbreviation: "MCA".to_string(),
            color: "#FF8800".to_string(),
            spreadsheet_url: None,
            date_added: Some("2026-12-08".to_string()),
            last_updated: None,
            hidden: false,
            difficulties: vec![ProfileDifficulty {
                difficulty_name: "Main".to_string(),
                kovaaks_benchmark_id: 9999,
                sharecode: Some("KovaaKsTestSharecode".to_string()),
                rank_colors: vec![
                    ("Bronze".to_string(), "#CD7F32".to_string()),
                    ("Gold".to_string(), "#FFD700".to_string()),
                ],
                categories: vec![ProfileCategory {
                    category_name: "Clicking".to_string(),
                    color: "#CC0000".to_string(),
                    subcategories: vec![ProfileSubcategory {
                        subcategory_name: "Static".to_string(),
                        scenario_count: 2,
                        color: "#E06666".to_string(),
                    }],
                }],
            }],
            is_bundled: false,
            is_evxl_catalog: false,
        };

        let saved = save_user_benchmark_profile(dir.path(), &custom).unwrap();
        assert!(saved.is_file());
        let all = load_all_benchmark_profiles(dir.path());
        assert_eq!(all.len(), 6);
        assert!(all.iter().any(|b| b.benchmark_name == "My Custom Aim Bench"));
        assert!(delete_user_benchmark_profile(dir.path(), "My Custom Aim Bench"));
        assert_eq!(load_all_benchmark_profiles(dir.path()).len(), 5);
    }

    #[test]
    fn evxl_chunk_discovery_extraction_and_catalog_merge() {
        let html = r##"
            <script>
                Promise.all([
                    import("./_app/immutable/entry/start.awntjlBa.js"),
                    import("./_app/immutable/entry/app.mglucJu0.js")
                ]).then(([kit, app]) => {
                    kit.start(app, element, { node_ids: [0, 8], data: [null,null] });
                });
            </script>
        "##;
        let urls = extract_evxl_asset_urls(html, "https://evxl.app/benchmark-builder");
        assert!(urls.contains(&"https://evxl.app/_app/immutable/entry/app.mglucJu0.js".to_string()));
        assert!(urls.contains(&"https://evxl.app/_app/immutable/entry/start.awntjlBa.js".to_string()));
        assert_eq!(extract_evxl_priority_node_ids(html), vec![8, 0]);

        let app_js = r#"const nodes=[()=>import("../nodes/0.By11SrVM.js"),()=>import("../nodes/8.CAlm672q.js"),()=>import("../nodes/9.4dpRo1yQ.js")];const dict={"/benchmark-builder":[8],"/benchmarks/[benchmarkName]":[9]};"#;
        let app_urls =
            extract_evxl_asset_urls(app_js, "https://evxl.app/_app/immutable/entry/app.mglucJu0.js");
        assert!(app_urls.contains(&"https://evxl.app/_app/immutable/nodes/8.CAlm672q.js".to_string()));
        assert_eq!(extract_evxl_priority_node_ids(app_js), vec![8, 9]);
        assert_eq!(
            parse_evxl_node_id_from_url("https://evxl.app/_app/immutable/nodes/8.CAlm672q.js"),
            Some(8)
        );
        let link_urls = extract_evxl_link_header_urls(
            r#"<./_app/immutable/assets/8.css>; rel="preload", <./_app/immutable/nodes/8.CAlm672q.js>; rel="modulepreload"; nopush, <./_app/immutable/chunks/COVyg3py.js>; rel="modulepreload""#,
            "https://evxl.app/benchmark-builder",
        );
        assert_eq!(
            link_urls,
            vec![
                "https://evxl.app/_app/immutable/nodes/8.CAlm672q.js".to_string(),
                "https://evxl.app/_app/immutable/chunks/COVyg3py.js".to_string(),
            ]
        );

        let node_js = r#"import{c as o}from"../chunks/COVyg3py.js";"#;
        let child_urls =
            extract_evxl_asset_urls(node_js, "https://evxl.app/_app/immutable/nodes/8.CAlm672q.js");
        assert_eq!(
            child_urls,
            vec!["https://evxl.app/_app/immutable/chunks/COVyg3py.js".to_string()]
        );

        let chunk = r##"const o=JSON.parse(`[{"benchmarkName":"Aimerz+ S1","rankCalculation":"aplus-s1","abbreviation":"A+","color":"#FF2266","difficulties":[{"difficultyName":"Main","kovaaksBenchmarkId":701,"rankColors":{"Bronze":"#CD7F32"},"categories":[]}]},{"benchmarkName":"Hidden Old","rankCalculation":"basic","hidden":true,"difficulties":[{"difficultyName":"Main","kovaaksBenchmarkId":702}]},{"benchmarkName":"Aimbeast Only","rankCalculation":"aimbeast","difficulties":[{"difficultyName":"Main","routineID":55}]}]`);export{o as c};"##;
        let parsed = extract_evxl_benchmarks_from_chunk(chunk).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].benchmark_name, "Aimerz+ S1");
        assert!(parsed[0].is_evxl_catalog);
        assert_eq!(parsed[0].difficulties[0].kovaaks_benchmark_id, 701);

        let dir = TempDir::new().unwrap();
        save_evxl_catalog_profiles(dir.path(), &parsed).unwrap();
        let all = load_all_benchmark_profiles(dir.path());
        assert_eq!(all.len(), 6);
        assert!(all.iter().any(|p| p.benchmark_name == "Aimerz+ S1" && p.is_evxl_catalog));
    }

    #[test]
    fn expanded_rank_calculators_and_kovaaks_catalog_grouping() {
        assert_eq!(RankCalcKind::from_id("dojo"), RankCalcKind::CountThreshold(4));
        assert_eq!(RankCalcKind::from_id("33"), RankCalcKind::TopHalfSubcatEnergy);
        assert_eq!(RankCalcKind::from_id("mira"), RankCalcKind::CategoryMeanEnergy);

        let items = vec![
            KovaaksCatalogBenchmark {
                id: 102,
                name: "CoolBench Advanced".to_string(),
                description: String::new(),
                author: "Tester".to_string(),
                play_count: 500,
                algorithm: String::new(),
                scenarios: Vec::new(),
            },
            KovaaksCatalogBenchmark {
                id: 101,
                name: "CoolBench Novice".to_string(),
                description: String::new(),
                author: "Tester".to_string(),
                play_count: 900,
                algorithm: String::new(),
                scenarios: Vec::new(),
            },
            KovaaksCatalogBenchmark {
                id: 103,
                name: "CoolBench Intermediate".to_string(),
                description: String::new(),
                author: "Tester".to_string(),
                play_count: 700,
                algorithm: String::new(),
                scenarios: Vec::new(),
            },
        ];
        let grouped = group_kovaaks_catalog_benchmarks(&items);
        assert_eq!(grouped.len(), 1);
        assert_eq!(grouped[0].benchmark_name, "CoolBench");
        let diff_names: Vec<&str> = grouped[0]
            .difficulties
            .iter()
            .map(|d| d.difficulty_name.as_str())
            .collect();
        assert_eq!(diff_names, vec!["Novice", "Intermediate", "Advanced"]);
    }

    #[test]
    fn benchmark_opportunities_rank_easy_wins_total_potential_and_catalog_cache() {
        let dir = TempDir::new().unwrap();

        let mk_prof = |name: &str, abbr: &str, bid: u64| ProfileBenchmark {
            benchmark_name: name.to_string(),
            rank_calculation: "basic".to_string(),
            abbreviation: abbr.to_string(),
            color: "#02A2DA".to_string(),
            spreadsheet_url: None,
            date_added: None,
            last_updated: None,
            hidden: false,
            difficulties: vec![ProfileDifficulty {
                difficulty_name: "Main".to_string(),
                kovaaks_benchmark_id: bid,
                sharecode: None,
                rank_colors: vec![
                    ("Bronze".to_string(), "#CD7F32".to_string()),
                    ("Silver".to_string(), "#CBD9E6".to_string()),
                ],
                categories: vec![ProfileCategory {
                    category_name: "Clicking".to_string(),
                    color: "#CC0000".to_string(),
                    subcategories: vec![
                        ProfileSubcategory {
                            subcategory_name: "SubA".to_string(),
                            scenario_count: 1,
                            color: "#E06666".to_string(),
                        },
                        ProfileSubcategory {
                            subcategory_name: "SubB".to_string(),
                            scenario_count: 1,
                            color: "#F1C232".to_string(),
                        },
                    ],
                }],
            }],
            is_bundled: false,
            is_evxl_catalog: false,
        };

        let profiles = vec![
            mk_prof("Stalled Pack", "ST", 1001),
            mk_prof("Almost RankUp Pack", "AR", 1002),
            mk_prof("Unsynced Giant Pot", "UG", 1003),
        ];

        let ranks = vec![
            BenchmarkRankMeta {
                name: "Bronze".to_string(),
                color: "#CD7F32".to_string(),
            },
            BenchmarkRankMeta {
                name: "Silver".to_string(),
                color: "#CBD9E6".to_string(),
            },
        ];

        let mut defs = HashMap::new();
        // Pack 1001: already maxed out (above Silver on both maps -> 0 easy win pressure).
        defs.insert(
            1001,
            BenchmarkDefinition {
                benchmark_id: 1001,
                ranks: ranks.clone(),
                categories: vec![BenchmarkApiCategory {
                    name: "Clicking".to_string(),
                    scenarios: vec![
                        BenchmarkScenarioDef {
                            name: "Stall Map 1".to_string(),
                            leaderboard_id: "501".to_string(),
                            rank_maxes: vec![100.0, 200.0],
                            api_score: Some(250.0),
                            api_leaderboard_rank: Some(10),
                        },
                        BenchmarkScenarioDef {
                            name: "Stall Map 2".to_string(),
                            leaderboard_id: "502".to_string(),
                            rank_maxes: vec![100.0, 200.0],
                            api_score: Some(240.0),
                            api_leaderboard_rank: Some(12),
                        },
                    ],
                }],
                fetched_at: 1,
                fetched_for_steam_id: None,
            },
        );
        // Pack 1002: one map at Silver, second map at 196/200 (tiny gap -> unblocks Silver overall!).
        defs.insert(
            1002,
            BenchmarkDefinition {
                benchmark_id: 1002,
                ranks,
                categories: vec![BenchmarkApiCategory {
                    name: "Clicking".to_string(),
                    scenarios: vec![
                        BenchmarkScenarioDef {
                            name: "Easy Map A".to_string(),
                            leaderboard_id: "503".to_string(),
                            rank_maxes: vec![100.0, 200.0],
                            api_score: Some(210.0),
                            api_leaderboard_rank: Some(50),
                        },
                        BenchmarkScenarioDef {
                            name: "Easy Map B".to_string(),
                            leaderboard_id: "504".to_string(),
                            rank_maxes: vec![100.0, 200.0],
                            api_score: Some(196.0),
                            api_leaderboard_rank: Some(120),
                        },
                    ],
                }],
                fetched_at: 1,
                fetched_for_steam_id: None,
            },
        );

        let catalog = vec![KovaaksCatalogBenchmark {
            id: 1003,
            name: "Unsynced Giant Pot".to_string(),
            description: String::new(),
            author: "Tester".to_string(),
            play_count: 10_000,
            algorithm: "basic".to_string(),
            scenarios: vec!["Giant Map 1".to_string(), "Giant Map 2".to_string()],
        }];

        // Verify disk cache roundtrip & that internal `_kovaaks_catalog.json` is ignored by profile loader.
        save_kovaaks_catalog_cache(dir.path(), &catalog).unwrap();
        let reloaded = load_kovaaks_catalog_cache(dir.path()).unwrap();
        assert_eq!(reloaded.len(), 1);
        assert_eq!(reloaded[0].id, 1003);
        assert_eq!(load_all_benchmark_profiles(dir.path()).len(), 5);

        let mk_sc = |lid: &str, name: &str| ScenarioRecord {
            lid: lid.to_string(),
            name: name.to_string(),
            entries: 50_000,
            aim_type: Some("Clicking".to_string()),
            popularity_trend: 0.0,
            new_entries_24h: 0,
            plays: 0,
            top_meta: None,
        };
        let scenarios = vec![
            mk_sc("501", "Stall Map 1"),
            mk_sc("502", "Stall Map 2"),
            mk_sc("503", "Easy Map A"),
            mk_sc("504", "Easy Map B"),
            mk_sc("505", "Giant Map 1"),
            mk_sc("506", "Giant Map 2"),
        ];
        let mut breakdowns = HashMap::new();
        let mk_bd = |pot: i64| PotentialBreakdown {
            final_potential: pot,
            plateau_factor: 1.0,
            readiness_factor: 1.0,
            trend_factor: 1.0,
            pb_age_factor: 1.0,
            effort_factor: 1.0,
            abort_factor: 1.0,
            duration_factor: 1.0,
            ..Default::default()
        };
        breakdowns.insert("501".to_string(), mk_bd(100));
        breakdowns.insert("502".to_string(), mk_bd(100));
        breakdowns.insert("503".to_string(), mk_bd(600));
        breakdowns.insert("504".to_string(), mk_bd(1_200));
        breakdowns.insert("505".to_string(), mk_bd(12_000));
        breakdowns.insert("506".to_string(), mk_bd(9_500));

        let report = compute_benchmark_opportunities(
            &profiles,
            &defs,
            Some(&reloaded),
            &scenarios,
            &HashMap::new(),
            &HashMap::new(),
            &breakdowns,
        );
        assert_eq!(report.difficulties.len(), 3);
        assert_eq!(report.by_profile.len(), 3);

        // Easy Wins puts the synced imminent rank-up unblocker (profile 1, id 1002) at #1.
        let easy_order = report.ordered_difficulty_indices(BenchmarkSortMode::EasyWins);
        assert_eq!(report.difficulties[easy_order[0]].benchmark_id, 1002);
        assert!(report.difficulties[easy_order[0]].unblocks_overall_rank);

        // Total Potential puts the unsynced catalog-estimated pack (id 1003, +21,500 pts) at #1.
        let pot_order = report.ordered_difficulty_indices(BenchmarkSortMode::TotalPotential);
        assert_eq!(report.difficulties[pot_order[0]].benchmark_id, 1003);
        assert!(report.difficulties[pot_order[0]].catalog_estimated);
        assert_eq!(report.difficulties[pot_order[0]].total_global_potential, 21_500);
        assert_eq!(report.difficulties[pot_order[0]].unplayed_count, 2);

        let prof_easy = report.ordered_profile_indices(BenchmarkSortMode::EasyWins);
        assert_eq!(prof_easy[0], 1);
        let prof_pot = report.ordered_profile_indices(BenchmarkSortMode::TotalPotential);
        assert_eq!(prof_pot[0], 2);
    }
}
