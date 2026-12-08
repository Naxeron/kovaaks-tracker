//! Aimer Twin analysis engine: user Aiming DNA profiling, offline friend-twin / nemesis
//! matching, and global leaderboard neighborhood anchor selection & verification scoring.
//!
//! All functions in this module are pure, headless, and free of UI or network I/O.

use std::collections::{HashMap, HashSet};

use crate::db::{ScenarioRecord, ScoreRecord};
use crate::potential::{extract_subtags, sigmoid};
use crate::scoring::clean_aim_type;
use crate::stats::LocalScenarioStats;

/// Core aiming-skill subtags used to construct Aiming DNA profile vectors.
pub const CORE_SUBTAGS: &[&str] = &[
    "static_1w",
    "pasu",
    "popcorn",
    "pokeball",
    "tile_frenzy",
    "reflex",
    "bounce",
    "smooth",
    "reactive",
    "dodge",
    "lg_shaft",
    "pgti",
    "ts_switch",
];

/// Style/modifier subtags displayed alongside core disciplines on the user DNA card.
pub const MODIFIER_SUBTAGS: &[&str] = &[
    "extra_small",
    "fast_hard",
    "easy_slow",
    "180_360",
    "vt_bench",
];

pub fn subtag_label(tag: &str) -> &'static str {
    match tag {
        "static_1w" => "Static (1w/ww)",
        "pasu" => "Pasu / Dynamic",
        "popcorn" => "Popcorn",
        "pokeball" => "Pokeball",
        "tile_frenzy" => "Tile Frenzy",
        "reflex" => "Reflex / Micro",
        "bounce" => "Bounce / Arc",
        "smooth" => "Smooth / Center",
        "reactive" => "Reactive / Air",
        "dodge" => "Dodge / Move",
        "lg_shaft" => "LG / Midrange",
        "pgti" => "Vertical / PGTI",
        "ts_switch" => "Target Switch",
        "extra_small" => "Tiny / Precision",
        "fast_hard" => "Fast / Hard",
        "easy_slow" => "Easy / Slow",
        "180_360" => "Wide 180/360",
        "vt_bench" => "Benchmarks",
        _ => "Other",
    }
}

pub fn is_core_subtag(tag: &str) -> bool {
    CORE_SUBTAGS.contains(&tag)
}

/// Fitted population-adjusted skill curve: `logit(pct) = intercept + slope * log10(entries)`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PopCurve {
    pub intercept: f64,
    pub slope: f64,
    pub mean_log_e: f64,
    pub sample_count: usize,
}

impl PopCurve {
    pub fn predict(&self, entries: i64) -> f64 {
        self.intercept + self.slope * (entries.max(1) as f64).log10()
    }
}

/// Hazen plotting-position probability `(entries - rank + 0.5) / entries` mapped to logit space.
///
/// Uses a `1e-7` clamp so rank `#1` on 1M+ entry leaderboards keeps exact resolution
/// without overflowing to infinity.
pub fn rank_to_logit(rank: f64, entries: i64) -> Option<f64> {
    if entries < 1 || !rank.is_finite() || rank < 0.5 || rank > entries as f64 + 0.5 {
        return None;
    }
    let p = ((entries as f64 - rank + 0.5) / entries as f64).clamp(1e-7, 1.0 - 1e-7);
    Some((p / (1.0 - p)).ln())
}

/// Inverse of [`rank_to_logit`], returning a valid 1-based rank in `1..=entries`.
pub fn logit_to_rank(z: f64, entries: i64) -> i64 {
    let e = entries.max(1);
    let p = sigmoid(z);
    let r = (e as f64 * (1.0 - p) + 0.5).round() as i64;
    r.clamp(1, e)
}

/// Fit `logit(pct) = a + b * log10(entries)` with mild ridge regularization on the slope.
pub fn fit_pop_curve(points: &[(i64, f64)]) -> PopCurve {
    let n = points.len();
    if n == 0 {
        return PopCurve {
            intercept: 0.0,
            slope: 0.0,
            mean_log_e: 3.0,
            sample_count: 0,
        };
    }
    let mut sum_x = 0.0;
    let mut sum_y = 0.0;
    for &(e, y) in points {
        sum_x += (e.max(1) as f64).log10();
        sum_y += y;
    }
    let mx = sum_x / n as f64;
    let my = sum_y / n as f64;
    if n == 1 {
        return PopCurve {
            intercept: my,
            slope: 0.0,
            mean_log_e: mx,
            sample_count: 1,
        };
    }
    let mut sxx = 0.0;
    let mut sxy = 0.0;
    for &(e, y) in points {
        let dx = (e.max(1) as f64).log10() - mx;
        sxx += dx * dx;
        sxy += dx * (y - my);
    }
    let slope = (sxy / (sxx + 2.0)).clamp(-0.5, 3.0);
    let intercept = my - slope * mx;
    PopCurve {
        intercept,
        slope,
        mean_log_e: mx,
        sample_count: n,
    }
}

pub fn pearson_corr(xs: &[f64], ys: &[f64]) -> Option<f64> {
    let n = xs.len().min(ys.len());
    if n < 3 {
        return None;
    }
    let mx = xs[..n].iter().sum::<f64>() / n as f64;
    let my = ys[..n].iter().sum::<f64>() / n as f64;
    let mut vx = 0.0;
    let mut vy = 0.0;
    let mut cov = 0.0;
    for i in 0..n {
        let dx = xs[i] - mx;
        let dy = ys[i] - my;
        vx += dx * dx;
        vy += dy * dy;
        cov += dx * dy;
    }
    if vx <= 1e-12 || vy <= 1e-12 {
        return None;
    }
    Some((cov / (vx * vy).sqrt()).clamp(-1.0, 1.0))
}

/// Centered weighted cosine similarity across shared keys of two subtag residual maps.
pub fn weighted_cosine_similarity(
    a: &HashMap<&'static str, f64>,
    b: &HashMap<&'static str, f64>,
    weights: &HashMap<&'static str, f64>,
) -> (Option<f64>, usize) {
    let mut keys: Vec<&'static str> = a
        .keys()
        .copied()
        .filter(|k| b.contains_key(k))
        .collect();
    keys.sort_unstable();
    let count = keys.len();
    if count < 3 {
        return (None, count);
    }
    let mut wsum = 0.0;
    let mut wa_sum = 0.0;
    let mut wb_sum = 0.0;
    for &k in &keys {
        let w = weights.get(&k).copied().unwrap_or(1.0);
        wsum += w;
        wa_sum += w * a[&k];
        wb_sum += w * b[&k];
    }
    if wsum <= 1e-12 {
        return (None, count);
    }
    let ma = wa_sum / wsum;
    let mb = wb_sum / wsum;
    let mut na = 0.0;
    let mut nb = 0.0;
    let mut dot = 0.0;
    for &k in &keys {
        let w = weights.get(&k).copied().unwrap_or(1.0);
        let da = a[&k] - ma;
        let db = b[&k] - mb;
        na += w * da * da;
        nb += w * db * db;
        dot += w * da * db;
    }
    if na <= 1e-12 || nb <= 1e-12 {
        return (None, count);
    }
    (Some((dot / (na.sqrt() * nb.sqrt())).clamp(-1.0, 1.0)), count)
}

#[derive(Debug, Clone, PartialEq)]
pub struct SubtagResidual {
    pub tag: &'static str,
    pub label: &'static str,
    pub is_core: bool,
    pub count: usize,
    pub residual: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UserAimDna {
    pub played_count: usize,
    pub curve: PopCurve,
    pub top_pct_at_1k: f64,
    pub top_pct_at_10k: f64,
    pub top_pct_at_100k: f64,
    /// Sorted strongest-to-weakest across core + modifier subtags with enough samples.
    pub subtags: Vec<SubtagResidual>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SubtagComparison {
    pub tag: &'static str,
    pub label: &'static str,
    pub shared_count: usize,
    pub user_resid: f64,
    pub other_resid: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HeadToHeadRow {
    pub lid: String,
    pub scenario_name: String,
    pub entries: i64,
    pub user_rank: i64,
    pub other_rank: i64,
    pub user_score: String,
    pub other_score: String,
    pub logit_gap: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FriendTwinRow {
    pub friend: String,
    pub overlap: usize,
    pub aim_types_covered: usize,
    pub subtags_covered: usize,
    /// Positive = user is higher ranked than friend on average.
    pub mean_logit_diff: f64,
    pub std_logit_diff: f64,
    pub rmse_logit: f64,
    pub resid_corr: f64,
    pub dna_cos: Option<f64>,
    pub exact_score: f64,
    pub dna_score: f64,
    pub nemesis_score: f64,
    pub subtag_comparison: Vec<SubtagComparison>,
    pub closest_scenarios: Vec<HeadToHeadRow>,
    pub divergent_scenarios: Vec<HeadToHeadRow>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FriendTwinReport {
    pub user_dna: UserAimDna,
    pub total_friends: usize,
    pub qualified_friends: usize,
    pub exact_twins: Vec<FriendTwinRow>,
    pub dna_twins: Vec<FriendTwinRow>,
    pub nemeses: Vec<FriendTwinRow>,
}

struct CachedMeta {
    aim_type: &'static str,
    subtags: Vec<&'static str>,
}

fn compute_subtag_map(
    resids: &[(&str, f64)],
    meta_by_lid: &HashMap<&str, CachedMeta>,
    allowed: &[&'static str],
    prior_strength: f64,
    min_count: usize,
) -> (HashMap<&'static str, f64>, HashMap<&'static str, usize>) {
    let mut sums: HashMap<&'static str, f64> = HashMap::new();
    let mut cnts: HashMap<&'static str, usize> = HashMap::new();
    for &(lid, r) in resids {
        if let Some(m) = meta_by_lid.get(lid) {
            for &tag in &m.subtags {
                if allowed.contains(&tag) {
                    *sums.entry(tag).or_insert(0.0) += r;
                    *cnts.entry(tag).or_insert(0) += 1;
                }
            }
        }
    }
    let mut profile = HashMap::new();
    let mut counts = HashMap::new();
    for &tag in allowed {
        let c = cnts.get(&tag).copied().unwrap_or(0);
        if c >= min_count {
            profile.insert(tag, sums[&tag] / (c as f64 + prior_strength));
            counts.insert(tag, c);
        }
    }
    (profile, counts)
}

/// Build the user's Aiming DNA + offline Friend Twins / Aim-DNA Twins / Evil Twins (Nemeses)
/// directly from in-memory scenarios and scores.
pub fn compute_friend_twins(
    scenarios: &[ScenarioRecord],
    scores: &HashMap<String, ScoreRecord>,
    min_overlap: usize,
    min_categories: usize,
) -> FriendTwinReport {
    let mut meta_by_lid: HashMap<&str, CachedMeta> = HashMap::with_capacity(scenarios.len());
    let mut sc_by_lid: HashMap<&str, &ScenarioRecord> = HashMap::with_capacity(scenarios.len());
    let mut user_logits: HashMap<&str, f64> = HashMap::new();
    let mut curve_pts: Vec<(i64, f64)> = Vec::new();

    for sc in scenarios {
        if sc.entries < 1 || sc.lid.is_empty() {
            continue;
        }
        sc_by_lid.insert(sc.lid.as_str(), sc);
        if let Some(rec) = scores.get(&sc.lid)
            && let Some(user) = &rec.user
            && user.rank >= 1
            && user.rank <= sc.entries
            && let Some(z) = rank_to_logit(user.rank as f64, sc.entries)
        {
            meta_by_lid.insert(
                sc.lid.as_str(),
                CachedMeta {
                    aim_type: clean_aim_type(sc.aim_type.as_deref(), &sc.name),
                    subtags: extract_subtags(&sc.name, sc.aim_type.as_deref()),
                },
            );
            user_logits.insert(sc.lid.as_str(), z);
            curve_pts.push((sc.entries, z));
        }
    }

    let user_curve = fit_pop_curve(&curve_pts);
    let user_resids: Vec<(&str, f64)> = user_logits
        .iter()
        .map(|(&lid, &z)| (lid, z - user_curve.predict(sc_by_lid[lid].entries)))
        .collect();

    let mut all_tags: Vec<&'static str> = Vec::with_capacity(CORE_SUBTAGS.len() + MODIFIER_SUBTAGS.len());
    all_tags.extend_from_slice(CORE_SUBTAGS);
    all_tags.extend_from_slice(MODIFIER_SUBTAGS);

    let (all_prof, all_cnts) = compute_subtag_map(&user_resids, &meta_by_lid, &all_tags, 10.0, 3);
    let mut dna_subtags: Vec<SubtagResidual> = all_prof
        .into_iter()
        .map(|(tag, residual)| SubtagResidual {
            tag,
            label: subtag_label(tag),
            is_core: is_core_subtag(tag),
            count: all_cnts[&tag],
            residual,
        })
        .collect();
    dna_subtags.sort_by(|a, b| b.residual.total_cmp(&a.residual));

    let user_dna = UserAimDna {
        played_count: user_logits.len(),
        curve: user_curve,
        top_pct_at_1k: (1.0 - sigmoid(user_curve.predict(1_000))) * 100.0,
        top_pct_at_10k: (1.0 - sigmoid(user_curve.predict(10_000))) * 100.0,
        top_pct_at_100k: (1.0 - sigmoid(user_curve.predict(100_000))) * 100.0,
        subtags: dna_subtags,
    };

    // Group shared observations per friend.
    struct SharedObs<'a> {
        lid: &'a str,
        entries: i64,
        user_rank: i64,
        friend_rank: i64,
        user_score: &'a str,
        friend_score: &'a str,
        u_logit: f64,
        f_logit: f64,
    }
    let mut by_friend: HashMap<&str, Vec<SharedObs<'_>>> = HashMap::new();
    for (&lid, &u_logit) in &user_logits {
        let sc = sc_by_lid[lid];
        let Some(rec) = scores.get(lid) else {
            continue;
        };
        let Some(user) = &rec.user else {
            continue;
        };
        for f in &rec.friends {
            if f.friend.trim().is_empty() || f.rank < 1 || f.rank > sc.entries {
                continue;
            }
            if let Some(f_logit) = rank_to_logit(f.rank as f64, sc.entries) {
                by_friend.entry(f.friend.as_str()).or_default().push(SharedObs {
                    lid,
                    entries: sc.entries,
                    user_rank: user.rank,
                    friend_rank: f.rank,
                    user_score: user.score.as_str(),
                    friend_score: f.score.as_str(),
                    u_logit,
                    f_logit,
                });
            }
        }
    }

    let total_friends = by_friend.len();
    let mut rows: Vec<FriendTwinRow> = Vec::new();

    for (fname, shared) in by_friend {
        if shared.len() < min_overlap {
            continue;
        }
        let mut aim_types: HashSet<&'static str> = HashSet::new();
        for o in &shared {
            if let Some(m) = meta_by_lid.get(o.lid)
                && m.aim_type != "Other / Unknown"
            {
                aim_types.insert(m.aim_type);
            }
        }
        if aim_types.len() < min_categories {
            continue;
        }

        // Fit both population curves on the exact same shared scenario set.
        let u_pts: Vec<(i64, f64)> = shared.iter().map(|o| (o.entries, o.u_logit)).collect();
        let f_pts: Vec<(i64, f64)> = shared.iter().map(|o| (o.entries, o.f_logit)).collect();
        let uc = fit_pop_curve(&u_pts);
        let fc = fit_pop_curve(&f_pts);

        let n = shared.len();
        let mut sum_diff = 0.0;
        let mut sum_sq = 0.0;
        let mut u_res_vec = Vec::with_capacity(n);
        let mut f_res_vec = Vec::with_capacity(n);
        let mut u_res_pairs = Vec::with_capacity(n);
        let mut f_res_pairs = Vec::with_capacity(n);

        for o in &shared {
            let d = o.u_logit - o.f_logit;
            sum_diff += d;
            sum_sq += d * d;
            let ur = o.u_logit - uc.predict(o.entries);
            let fr = o.f_logit - fc.predict(o.entries);
            u_res_vec.push(ur);
            f_res_vec.push(fr);
            u_res_pairs.push((o.lid, ur));
            f_res_pairs.push((o.lid, fr));
        }

        let mean_diff = sum_diff / n as f64;
        let var_diff = shared
            .iter()
            .map(|o| {
                let d = (o.u_logit - o.f_logit) - mean_diff;
                d * d
            })
            .sum::<f64>()
            / (n.saturating_sub(1).max(1) as f64);
        let std_diff = var_diff.sqrt();
        let rmse = (sum_sq / n as f64).sqrt();

        let Some(r_corr) = pearson_corr(&u_res_vec, &f_res_vec) else {
            continue;
        };

        let (u_sub, sub_cnts) =
            compute_subtag_map(&u_res_pairs, &meta_by_lid, CORE_SUBTAGS, 6.0, 2);
        let (f_sub, _) = compute_subtag_map(&f_res_pairs, &meta_by_lid, CORE_SUBTAGS, 6.0, 2);
        let sub_weights: HashMap<&'static str, f64> = sub_cnts
            .iter()
            .map(|(&t, &c)| (t, (c as f64).sqrt()))
            .collect();
        let (dna_cos, subtags_covered) = weighted_cosine_similarity(&u_sub, &f_sub, &sub_weights);

        let overlap_rel = n as f64 / (n as f64 + 40.0);
        let subtag_rel = if dna_cos.is_some() {
            subtags_covered as f64 / (subtags_covered as f64 + 3.0)
        } else {
            0.0
        };

        let closeness = (-0.75 * rmse).exp();
        let shape_signal = 0.5 * r_corr + 0.5 * dna_cos.unwrap_or(r_corr);
        let exact_score =
            100.0 * closeness * (0.5 + 0.5 * shape_signal.max(0.0)) * (0.5 + 0.5 * overlap_rel);

        let blended_dna = match dna_cos {
            Some(c) => 0.45 * r_corr + 0.55 * c * subtag_rel,
            None => r_corr,
        };
        let dna_score = 100.0 * blended_dna * overlap_rel.sqrt();

        let skill_parity = (-0.9 * mean_diff.abs()).exp();
        let mut gap_sq_sum = 0.0;
        let mut gap_cnt = 0usize;
        let mut subtag_comparison: Vec<SubtagComparison> = Vec::new();
        for &tag in CORE_SUBTAGS {
            if let (Some(&ur), Some(&fr)) = (u_sub.get(&tag), f_sub.get(&tag)) {
                let d = ur - fr;
                gap_sq_sum += d * d;
                gap_cnt += 1;
                subtag_comparison.push(SubtagComparison {
                    tag,
                    label: subtag_label(tag),
                    shared_count: sub_cnts[&tag],
                    user_resid: ur,
                    other_resid: fr,
                });
            }
        }
        subtag_comparison.sort_by(|a, b| b.user_resid.total_cmp(&a.user_resid));

        let subtag_gap_rms = if gap_cnt > 0 {
            (gap_sq_sum / gap_cnt as f64).sqrt()
        } else {
            0.0
        };
        let dna_signal = dna_cos.unwrap_or(r_corr);
        let neg_part = (-dna_signal).max(0.0);
        let nemesis_score = if neg_part > 0.0 {
            100.0
                * skill_parity
                * neg_part
                * (0.6 + 0.4 * (subtag_gap_rms / 0.8).min(1.0))
                * overlap_rel
        } else {
            0.0
        };

        // Pick top 10 closest scenarios (with >= 1k entries preferred when available) & top 10 most divergent.
        let mut h2h: Vec<HeadToHeadRow> = shared
            .iter()
            .map(|o| HeadToHeadRow {
                lid: o.lid.to_string(),
                scenario_name: sc_by_lid[o.lid].name.clone(),
                entries: o.entries,
                user_rank: o.user_rank,
                other_rank: o.friend_rank,
                user_score: o.user_score.to_string(),
                other_score: o.friend_score.to_string(),
                logit_gap: o.u_logit - o.f_logit,
            })
            .collect();

        h2h.sort_by(|a, b| {
            a.logit_gap
                .abs()
                .total_cmp(&b.logit_gap.abs())
                .then_with(|| b.entries.cmp(&a.entries))
        });
        let closest_scenarios: Vec<HeadToHeadRow> = h2h.iter().take(10).cloned().collect();

        h2h.sort_by(|a, b| {
            b.logit_gap
                .abs()
                .total_cmp(&a.logit_gap.abs())
                .then_with(|| b.entries.cmp(&a.entries))
        });
        let divergent_scenarios: Vec<HeadToHeadRow> = h2h.into_iter().take(10).collect();

        rows.push(FriendTwinRow {
            friend: fname.to_string(),
            overlap: n,
            aim_types_covered: aim_types.len(),
            subtags_covered,
            mean_logit_diff: mean_diff,
            std_logit_diff: std_diff,
            rmse_logit: rmse,
            resid_corr: r_corr,
            dna_cos,
            exact_score,
            dna_score,
            nemesis_score,
            subtag_comparison,
            closest_scenarios,
            divergent_scenarios,
        });
    }

    let qualified_friends = rows.len();

    let mut exact_twins = rows.clone();
    exact_twins.sort_by(|a, b| b.exact_score.total_cmp(&a.exact_score));

    let mut dna_twins = rows.clone();
    dna_twins.sort_by(|a, b| b.dna_score.total_cmp(&a.dna_score));

    let mut nemeses: Vec<FriendTwinRow> = rows
        .into_iter()
        .filter(|r| r.nemesis_score > 0.0)
        .collect();
    nemeses.sort_by(|a, b| b.nemesis_score.total_cmp(&a.nemesis_score));

    FriendTwinReport {
        user_dna,
        total_friends,
        qualified_friends,
        exact_twins,
        dna_twins,
        nemeses,
    }
}

/// Global twin hunt target mode (controls logit shift applied to anchor ranks).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GlobalHuntMode {
    #[default]
    Exact,
    Mentor,
    Padawan,
}

impl GlobalHuntMode {
    pub fn logit_shift(self) -> f64 {
        match self {
            Self::Exact => 0.0,
            Self::Mentor => 1.2,
            Self::Padawan => -1.2,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Exact => "Exact Twin",
            Self::Mentor => "Pro Mentor (+1.2)",
            Self::Padawan => "Padawan (-1.2)",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AnchorScenario {
    pub lid: String,
    pub name: String,
    pub primary_subtag: &'static str,
    pub entries: i64,
    pub user_rank: i64,
    pub user_logit: f64,
    pub user_resid: f64,
    pub target_rank: i64,
    pub target_logit: f64,
    pub pages: Vec<usize>,
}

fn subtag_prefers_aim_type(tag: &str, aim_type: &str) -> bool {
    match tag {
        "static_1w" | "pasu" | "popcorn" | "pokeball" | "tile_frenzy" | "reflex" => {
            aim_type == "Clicking"
        }
        "smooth" | "reactive" | "lg_shaft" | "pgti" => aim_type == "Tracking",
        "ts_switch" => aim_type == "Target Switching",
        _ => true,
    }
}

/// Select diverse, high-overlap anchor scenarios across all 13 core aiming subtags
/// faithfully representing the user's true subtag strengths.
pub fn select_anchor_scenarios(
    scenarios: &[ScenarioRecord],
    scores: &HashMap<String, ScoreRecord>,
    local_stats: &HashMap<String, LocalScenarioStats>,
    per_subtag: usize,
    pages_per_anchor: usize,
    logit_shift: f64,
) -> Vec<AnchorScenario> {
    let mut sc_by_lid: HashMap<&str, &ScenarioRecord> = HashMap::with_capacity(scenarios.len());
    let mut meta_by_lid: HashMap<&str, CachedMeta> = HashMap::new();
    let mut user_logits: HashMap<&str, f64> = HashMap::new();
    let mut curve_pts: Vec<(i64, f64)> = Vec::new();

    for sc in scenarios {
        if sc.entries < 1 || sc.lid.is_empty() {
            continue;
        }
        sc_by_lid.insert(sc.lid.as_str(), sc);
        if let Some(rec) = scores.get(&sc.lid)
            && let Some(user) = &rec.user
            && user.rank >= 1
            && user.rank <= sc.entries
            && let Some(z) = rank_to_logit(user.rank as f64, sc.entries)
        {
            meta_by_lid.insert(
                sc.lid.as_str(),
                CachedMeta {
                    aim_type: clean_aim_type(sc.aim_type.as_deref(), &sc.name),
                    subtags: extract_subtags(&sc.name, sc.aim_type.as_deref()),
                },
            );
            user_logits.insert(sc.lid.as_str(), z);
            curve_pts.push((sc.entries, z));
        }
    }

    let user_curve = fit_pop_curve(&curve_pts);
    let user_resids: HashMap<&str, f64> = user_logits
        .iter()
        .map(|(&lid, &z)| (lid, z - user_curve.predict(sc_by_lid[lid].entries)))
        .collect();
    let resid_pairs: Vec<(&str, f64)> = user_resids.iter().map(|(&k, &v)| (k, v)).collect();
    let (user_subtags, _) =
        compute_subtag_map(&resid_pairs, &meta_by_lid, CORE_SUBTAGS, 10.0, 3);

    let mut chosen: HashSet<&str> = HashSet::new();
    let mut anchors: Vec<AnchorScenario> = Vec::new();

    for &tag in CORE_SUBTAGS {
        let tag_target_resid = user_subtags.get(&tag).copied().unwrap_or(0.0);
        let mut scored: Vec<(f64, &str)> = Vec::new();

        for (&lid, &u_logit) in &user_logits {
            if chosen.contains(lid) {
                continue;
            }
            let sc = sc_by_lid[lid];
            let meta = &meta_by_lid[lid];
            if !meta.subtags.contains(&tag) {
                continue;
            }
            if sc.entries < 2_000 || sc.entries > 300_000 {
                continue;
            }

            let t_logit = u_logit + logit_shift;
            let p_t = sigmoid(t_logit);
            let band_ranks = (0.24 * sc.entries as f64 * p_t * (1.0 - p_t)).max(10.0);
            let coverage = ((pages_per_anchor.max(1) * 100) as f64 / band_ranks).min(1.0);

            let log_e = (sc.entries as f64).log10();
            let pop_score = (-0.5 * ((log_e - 4.35) / 0.65).powi(2)).exp();

            let resid_err = (user_resids[lid] - tag_target_resid).abs();
            let faithfulness = (-0.8 * resid_err).exp();

            let bench_bonus = if meta.subtags.contains(&"vt_bench") {
                1.45
            } else {
                1.0
            };
            let aim_match_bonus = if subtag_prefers_aim_type(tag, meta.aim_type) {
                1.25
            } else {
                0.75
            };
            let plays_per_entry = sc.plays as f64 / sc.entries.max(1) as f64;
            let grind_bonus = 1.0 + 0.15 * (1.0 + plays_per_entry).log10().min(2.0);
            let local_bonus = if local_stats.get(&sc.name).is_some_and(|s| s.count >= 3) {
                1.15
            } else {
                1.0
            };
            let core_cnt = meta
                .subtags
                .iter()
                .filter(|t| is_core_subtag(t))
                .count();
            let purity_bonus = 1.0 / (1.0 + 0.18 * core_cnt.saturating_sub(1) as f64);

            let total_score = pop_score
                * (0.35 + 0.65 * coverage)
                * faithfulness
                * bench_bonus
                * aim_match_bonus
                * grind_bonus
                * local_bonus
                * purity_bonus;
            scored.push((total_score, lid));
        }

        scored.sort_by(|a, b| b.0.total_cmp(&a.0));
        for &(_, lid) in scored.iter().take(per_subtag) {
            let sc = sc_by_lid[lid];
            let u_rank = scores[lid].user.as_ref().map(|u| u.rank).unwrap_or(1);
            let u_logit = user_logits[lid];
            let t_logit = u_logit + logit_shift;
            let t_rank = logit_to_rank(t_logit, sc.entries);
            let max_page = ((sc.entries - 1).max(0) / 100) as usize;
            let center_page = (((t_rank - 1).max(0) / 100) as usize).min(max_page);

            let pages = if pages_per_anchor <= 1 {
                vec![center_page]
            } else if pages_per_anchor == 2 {
                let pos_in_page = ((t_rank - 1).max(0) % 100) as usize;
                let neighbor = if pos_in_page < 50 {
                    center_page.saturating_sub(1)
                } else {
                    (center_page + 1).min(max_page)
                };
                let mut v = vec![center_page];
                if neighbor != center_page {
                    v.push(neighbor);
                    v.sort_unstable();
                }
                v
            } else {
                let half = pages_per_anchor / 2;
                let mut lo = center_page.saturating_sub(half);
                let hi = (lo + pages_per_anchor - 1).min(max_page);
                lo = hi.saturating_sub(pages_per_anchor - 1);
                (lo..=hi).collect()
            };

            anchors.push(AnchorScenario {
                lid: lid.to_string(),
                name: sc.name.clone(),
                primary_subtag: tag,
                entries: sc.entries,
                user_rank: u_rank,
                user_logit: u_logit,
                user_resid: user_resids[lid],
                target_rank: t_rank,
                target_logit: t_logit,
                pages,
            });
            chosen.insert(lid);
        }
    }

    anchors
}

/// Raw player row parsed from `/webapp-backend/leaderboard/scores/global`.
#[derive(Debug, Clone, PartialEq)]
pub struct GlobalLeaderboardRow {
    pub webapp_username: String,
    pub display_name: String,
    pub rank: i64,
    pub score: String,
}

/// Tie-adjusted leaderboard observation where identical integer scores receive midpoint rank.
#[derive(Debug, Clone, PartialEq)]
pub struct TieAdjustedRow {
    pub webapp_username: String,
    pub display_name: String,
    pub exact_rank: i64,
    pub mid_rank: f64,
    pub score: String,
}

pub fn tie_adjusted_ranks(rows: &[GlobalLeaderboardRow]) -> Vec<TieAdjustedRow> {
    let mut bounds: HashMap<&str, (i64, i64)> = HashMap::new();
    for r in rows {
        if !r.score.is_empty() && r.rank >= 1 {
            bounds
                .entry(r.score.as_str())
                .and_modify(|(lo, hi)| {
                    *lo = (*lo).min(r.rank);
                    *hi = (*hi).max(r.rank);
                })
                .or_insert((r.rank, r.rank));
        }
    }
    rows.iter()
        .filter(|r| !r.display_name.is_empty() && r.rank >= 1)
        .map(|r| {
            let mid_rank = if let Some(&(lo, hi)) = bounds.get(r.score.as_str()) {
                (lo + hi) as f64 * 0.5
            } else {
                r.rank as f64
            };
            TieAdjustedRow {
                webapp_username: r.webapp_username.clone(),
                display_name: r.display_name.clone(),
                exact_rank: r.rank,
                mid_rank,
                score: r.score.clone(),
            }
        })
        .collect()
}

/// One live-verified shared scenario observation between user and a global candidate.
#[derive(Debug, Clone, PartialEq)]
pub struct VerifiedPairInput {
    pub lid: String,
    pub scenario_name: String,
    pub aim_type: Option<String>,
    pub entries: i64,
    pub user_rank: i64,
    pub other_rank: i64,
    pub other_mid_rank: f64,
    pub user_score: String,
    pub other_score: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GlobalTwinRow {
    pub webapp_username: String,
    pub display_name: String,
    pub is_friend: bool,
    pub stage1_hits: usize,
    pub stage1_subtags: usize,
    pub total_played_reported: usize,
    pub tp_shared: usize,
    pub tp_dna_cos: Option<f64>,
    pub live_shared: usize,
    pub live_subtags_covered: usize,
    pub live_mean_diff: Option<f64>,
    pub live_rmse: Option<f64>,
    pub live_resid_corr: Option<f64>,
    pub live_dna_cos: Option<f64>,
    pub live_exact_score: f64,
    pub live_dna_score: f64,
    pub subtag_comparison: Vec<SubtagComparison>,
    pub sample_live_pairs: Vec<HeadToHeadRow>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GlobalTwinReport {
    pub mode: GlobalHuntMode,
    pub anchors_scanned: usize,
    pub unique_players_seen: usize,
    pub candidates_screened: usize,
    pub live_verified_count: usize,
    pub results: Vec<GlobalTwinRow>,
}

/// Pure scorer turning live-verified shared pairs for a global candidate into a [`GlobalTwinRow`].
#[allow(clippy::too_many_arguments)]
pub fn evaluate_verified_global_candidate(
    webapp_username: String,
    display_name: String,
    is_friend: bool,
    stage1_hits: usize,
    stage1_subtags: usize,
    total_played_reported: usize,
    tp_shared: usize,
    tp_dna_cos: Option<f64>,
    live_pairs: &[VerifiedPairInput],
    logit_shift: f64,
) -> GlobalTwinRow {
    let mut eval_items: Vec<(&VerifiedPairInput, f64, f64)> = Vec::with_capacity(live_pairs.len());
    let mut meta_by_lid: HashMap<&str, CachedMeta> = HashMap::with_capacity(live_pairs.len());

    for p in live_pairs {
        if let (Some(ul), Some(cl)) = (
            rank_to_logit(p.user_rank as f64, p.entries),
            rank_to_logit(p.other_mid_rank, p.entries),
        ) {
            meta_by_lid.insert(
                p.lid.as_str(),
                CachedMeta {
                    aim_type: clean_aim_type(p.aim_type.as_deref(), &p.scenario_name),
                    subtags: extract_subtags(&p.scenario_name, p.aim_type.as_deref()),
                },
            );
            eval_items.push((p, ul, cl));
        }
    }

    let n_live = eval_items.len();
    let (live_mean_diff, live_rmse, live_resid_corr, live_dna_cos, subtag_comparison) =
        if n_live >= 4 {
            let u_pts: Vec<(i64, f64)> = eval_items.iter().map(|(p, ul, _)| (p.entries, *ul)).collect();
            let c_pts: Vec<(i64, f64)> = eval_items.iter().map(|(p, _, cl)| (p.entries, *cl)).collect();
            let uc = fit_pop_curve(&u_pts);
            let cc = fit_pop_curve(&c_pts);

            let mean_diff = eval_items
                .iter()
                .map(|(_, ul, cl)| ul - cl)
                .sum::<f64>()
                / n_live as f64;
            let rmse = (eval_items
                .iter()
                .map(|(_, ul, cl)| {
                    let d = (ul + logit_shift) - cl;
                    d * d
                })
                .sum::<f64>()
                / n_live as f64)
                .sqrt();

            let mut u_res_vec = Vec::with_capacity(n_live);
            let mut c_res_vec = Vec::with_capacity(n_live);
            let mut u_res_pairs = Vec::with_capacity(n_live);
            let mut c_res_pairs = Vec::with_capacity(n_live);
            for &(p, ul, cl) in &eval_items {
                let ur = ul - uc.predict(p.entries);
                let cr = cl - cc.predict(p.entries);
                u_res_vec.push(ur);
                c_res_vec.push(cr);
                u_res_pairs.push((p.lid.as_str(), ur));
                c_res_pairs.push((p.lid.as_str(), cr));
            }
            let r_corr = pearson_corr(&u_res_vec, &c_res_vec);
            let (u_sub, scnts) =
                compute_subtag_map(&u_res_pairs, &meta_by_lid, CORE_SUBTAGS, 4.0, 1);
            let (c_sub, _) = compute_subtag_map(&c_res_pairs, &meta_by_lid, CORE_SUBTAGS, 4.0, 1);
            let ws: HashMap<&'static str, f64> = scnts
                .iter()
                .map(|(&t, &c)| (t, (c as f64).sqrt()))
                .collect();
            let (cos, _) = weighted_cosine_similarity(&u_sub, &c_sub, &ws);

            let mut comp: Vec<SubtagComparison> = Vec::new();
            for &tag in CORE_SUBTAGS {
                if let (Some(&ur), Some(&cr)) = (u_sub.get(&tag), c_sub.get(&tag)) {
                    comp.push(SubtagComparison {
                        tag,
                        label: subtag_label(tag),
                        shared_count: scnts[&tag],
                        user_resid: ur,
                        other_resid: cr,
                    });
                }
            }
            comp.sort_by(|a, b| b.user_resid.total_cmp(&a.user_resid));
            (Some(mean_diff), Some(rmse), r_corr, cos, comp)
        } else {
            (None, None, None, None, Vec::new())
        };

    let live_subtags_covered = subtag_comparison.len();
    let rel = n_live as f64 / (n_live as f64 + 15.0);
    let closeness = (-0.75 * live_rmse.unwrap_or(3.0)).exp();
    let rc = live_resid_corr.unwrap_or(0.0);
    // Blend live subtag cosine with broader total-play subtag cosine when available
    // so 1-2 scenario live subtag buckets stay stabilized.
    let eff_dna_cos = match (live_dna_cos, tp_dna_cos) {
        (Some(lc), Some(tc)) => 0.65 * lc + 0.35 * tc,
        (Some(lc), None) => lc,
        (None, Some(tc)) => tc,
        (None, None) => rc,
    };
    let shape_corr = 0.5 * rc + 0.5 * eff_dna_cos;
    let live_exact_score =
        100.0 * closeness * (0.5 + 0.5 * shape_corr.max(0.0)) * (0.4 + 0.6 * rel);
    let live_dna_score = 100.0 * shape_corr * rel.sqrt();

    let mut sample_live_pairs: Vec<HeadToHeadRow> = eval_items
        .iter()
        .map(|&(p, ul, cl)| HeadToHeadRow {
            lid: p.lid.clone(),
            scenario_name: p.scenario_name.clone(),
            entries: p.entries,
            user_rank: p.user_rank,
            other_rank: p.other_rank,
            user_score: p.user_score.clone(),
            other_score: p.other_score.clone(),
            logit_gap: (ul + logit_shift) - cl,
        })
        .collect();
    sample_live_pairs.sort_by(|a, b| {
        a.logit_gap
            .abs()
            .total_cmp(&b.logit_gap.abs())
            .then_with(|| b.entries.cmp(&a.entries))
    });
    sample_live_pairs.truncate(16);

    GlobalTwinRow {
        webapp_username,
        display_name,
        is_friend,
        stage1_hits,
        stage1_subtags,
        total_played_reported,
        tp_shared,
        tp_dna_cos,
        live_shared: n_live,
        live_subtags_covered,
        live_mean_diff,
        live_rmse,
        live_resid_corr,
        live_dna_cos,
        live_exact_score,
        live_dna_score,
        subtag_comparison,
        sample_live_pairs,
    }
}

/// Lightweight shared-scenario input for broad `total-play` subtag cosine screening.
#[derive(Debug, Clone)]
pub struct BroadPairInput {
    pub lid: String,
    pub scenario_name: String,
    pub aim_type: Option<String>,
    pub entries: i64,
    pub user_logit: f64,
    pub cand_logit: f64,
}

/// Compute broad `total-play` subtag cosine similarity over shared scenarios (for Stage 2 screening).
pub fn compute_broad_subtag_cosine(
    pairs: &[BroadPairInput],
) -> (Option<f64>, Option<f64>, Option<f64>, Option<f64>) {
    let n = pairs.len();
    if n < 6 {
        return (None, None, None, None);
    }
    let u_pts: Vec<(i64, f64)> = pairs.iter().map(|p| (p.entries, p.user_logit)).collect();
    let c_pts: Vec<(i64, f64)> = pairs.iter().map(|p| (p.entries, p.cand_logit)).collect();
    let uc = fit_pop_curve(&u_pts);
    let cc = fit_pop_curve(&c_pts);

    let mean_diff = pairs
        .iter()
        .map(|p| p.user_logit - p.cand_logit)
        .sum::<f64>()
        / n as f64;
    let rmse = (pairs
        .iter()
        .map(|p| {
            let d = p.user_logit - p.cand_logit;
            d * d
        })
        .sum::<f64>()
        / n as f64)
        .sqrt();

    let mut meta_by_lid: HashMap<&str, CachedMeta> = HashMap::with_capacity(n);
    let mut u_res_vec = Vec::with_capacity(n);
    let mut c_res_vec = Vec::with_capacity(n);
    let mut u_res_pairs = Vec::with_capacity(n);
    let mut c_res_pairs = Vec::with_capacity(n);

    for p in pairs {
        meta_by_lid.insert(
            p.lid.as_str(),
            CachedMeta {
                aim_type: clean_aim_type(p.aim_type.as_deref(), &p.scenario_name),
                subtags: extract_subtags(&p.scenario_name, p.aim_type.as_deref()),
            },
        );
        let ur = p.user_logit - uc.predict(p.entries);
        let cr = p.cand_logit - cc.predict(p.entries);
        u_res_vec.push(ur);
        c_res_vec.push(cr);
        u_res_pairs.push((p.lid.as_str(), ur));
        c_res_pairs.push((p.lid.as_str(), cr));
    }

    let r_corr = pearson_corr(&u_res_vec, &c_res_vec);
    let (u_sub, scnts) = compute_subtag_map(&u_res_pairs, &meta_by_lid, CORE_SUBTAGS, 6.0, 2);
    let (c_sub, _) = compute_subtag_map(&c_res_pairs, &meta_by_lid, CORE_SUBTAGS, 6.0, 2);
    let ws: HashMap<&'static str, f64> = scnts
        .iter()
        .map(|(&t, &c)| (t, (c as f64).sqrt()))
        .collect();
    let (cos, _) = weighted_cosine_similarity(&u_sub, &c_sub, &ws);
    (Some(mean_diff), Some(rmse), r_corr, cos)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{FriendScore, UserScore};

    fn make_synthetic_dataset() -> (Vec<ScenarioRecord>, HashMap<String, ScoreRecord>) {
        // 48 scenarios across 4 distinct disciplines (12 each):
        //  - Static Clicking (1wall 6targets ...)   -> User WEAK (-0.9)
        //  - Reactive Tracking (Ground Plaza ...)   -> User STRONG (+0.9)
        //  - Smooth Tracking (Smoothbot ...)        -> User MILD WEAK (-0.3)
        //  - Target Switching (voxTS ...)           -> User MILD STRONG (+0.3)
        let templates: &[(&str, &str, f64)] = &[
            ("VT 1w6ts Static", "Clicking", -0.9),
            ("Ground Plaza Reactive", "Tracking", 0.9),
            ("Smoothbot Smooth", "Tracking", -0.3),
            ("voxTS Switch", "Target Switching", 0.3),
        ];

        let mut scenarios = Vec::new();
        let mut scores = HashMap::new();
        let mut id = 1usize;

        for &(prefix, aim, u_bias) in templates {
            for k in 0..12 {
                let lid = format!("s{id}");
                id += 1;
                let entries = 5_000 + (k as i64) * 3_500;
                let log_e = (entries as f64).log10();
                let base_u = -2.5 + 1.2 * log_e;
                // Deterministic mild per-scenario noise so Pearson r is well-defined.
                let jitter = ((k as f64) - 5.5) * 0.03;

                let u_logit = base_u + u_bias + jitter;
                let u_rank = logit_to_rank(u_logit, entries);

                // ExactClone: virtually identical level & same subtag strengths
                let clone_logit = base_u + u_bias + jitter * 0.8 + 0.05;
                // MiniMe (Style Twin): -1.8 logits lower overall, exact same subtag shape!
                let mini_logit = (base_u - 1.8) + u_bias + jitter * 0.9;
                // EvilTwin (Nemesis): exact same overall level, INVERTED subtag strengths!
                let evil_logit = base_u - u_bias - jitter * 0.5;

                scenarios.push(ScenarioRecord {
                    lid: lid.clone(),
                    name: format!("{prefix} v{k}"),
                    entries,
                    aim_type: Some(aim.to_string()),
                    plays: entries * 10,
                    ..Default::default()
                });
                scores.insert(
                    lid,
                    ScoreRecord {
                        user: Some(UserScore {
                            rank: u_rank,
                            score: "100".to_string(),
                            date: "2026-12-01".to_string(),
                        }),
                        friends: vec![
                            FriendScore {
                                friend: "ExactClone".to_string(),
                                rank: logit_to_rank(clone_logit, entries),
                                score: "99".to_string(),
                                date: "2026-12-01".to_string(),
                            },
                            FriendScore {
                                friend: "MiniMe".to_string(),
                                rank: logit_to_rank(mini_logit, entries),
                                score: "75".to_string(),
                                date: "2026-12-01".to_string(),
                            },
                            FriendScore {
                                friend: "EvilTwin".to_string(),
                                rank: logit_to_rank(evil_logit, entries),
                                score: "100".to_string(),
                                date: "2026-12-01".to_string(),
                            },
                        ],
                    },
                );
            }
        }
        (scenarios, scores)
    }

    #[test]
    fn rank_logit_roundtrip_and_bounds() {
        assert!(rank_to_logit(0.0, 1000).is_none());
        assert!(rank_to_logit(1001.0, 1000).is_none());
        assert!(rank_to_logit(1.0, 0).is_none());
        for &entries in &[100_i64, 10_000, 1_000_000] {
            for &rank in &[1_i64, entries / 10, entries / 2, entries] {
                let z = rank_to_logit(rank as f64, entries).unwrap();
                let back = logit_to_rank(z, entries);
                assert!((back - rank).abs() <= 2, "entries={entries} rank={rank} back={back}");
            }
        }
    }

    #[test]
    fn friend_twins_identifies_exact_clone_style_twin_and_nemesis() {
        let (scenarios, scores) = make_synthetic_dataset();
        let report = compute_friend_twins(&scenarios, &scores, 20, 3);

        assert_eq!(report.total_friends, 3);
        assert_eq!(report.qualified_friends, 3);
        assert_eq!(report.user_dna.played_count, 48);

        // User DNA core disciplines should clearly show reactive strongest and static weakest.
        let core_dna: Vec<_> = report
            .user_dna
            .subtags
            .iter()
            .filter(|s| s.is_core)
            .collect();
        assert_eq!(core_dna[0].tag, "reactive");
        assert_eq!(core_dna.last().unwrap().tag, "static_1w");

        // ExactClone must win Exact Twin with tiny RMSE and strong positive DNA cos.
        assert_eq!(report.exact_twins[0].friend, "ExactClone");
        assert!(report.exact_twins[0].rmse_logit < 0.2);
        assert!(report.exact_twins[0].dna_cos.unwrap() > 0.95);

        // MiniMe should have very high DNA cos despite being ~1.8 logits lower overall.
        let mini = report
            .dna_twins
            .iter()
            .find(|r| r.friend == "MiniMe")
            .unwrap();
        assert!(mini.mean_logit_diff > 1.5);
        assert!(mini.dna_cos.unwrap() > 0.95);

        // EvilTwin must be the sole Nemesis (positive-DNA friends must have nemesis_score == 0).
        assert_eq!(report.nemeses.len(), 1);
        assert_eq!(report.nemeses[0].friend, "EvilTwin");
        assert!(report.nemeses[0].dna_cos.unwrap() < -0.95);
        assert!(report.nemeses[0].nemesis_score > 40.0);
    }

    #[test]
    fn anchor_selection_covers_subtags_and_shifts_ranks_for_mentor_mode() {
        let (scenarios, scores) = make_synthetic_dataset();
        let empty_local = HashMap::new();
        let exact_anchors =
            select_anchor_scenarios(&scenarios, &scores, &empty_local, 2, 2, 0.0);
        let mentor_anchors = select_anchor_scenarios(
            &scenarios,
            &scores,
            &empty_local,
            2,
            2,
            GlobalHuntMode::Mentor.logit_shift(),
        );
        // 4 populated subtags * 2 per subtag = 8 anchors.
        assert_eq!(exact_anchors.len(), 8);
        assert_eq!(mentor_anchors.len(), 8);
        for a in &exact_anchors {
            assert_eq!(a.target_rank, a.user_rank);
            assert!(!a.pages.is_empty());
            assert!(a.pages.len() <= 2);
        }
        for a in &mentor_anchors {
            assert!(
                a.target_rank < a.user_rank,
                "mentor shift should target better (smaller) rank: {} vs {}",
                a.target_rank,
                a.user_rank
            );
        }
    }

    #[test]
    fn tie_adjusted_ranks_uses_midpoint_for_identical_scores() {
        let rows = vec![
            GlobalLeaderboardRow {
                webapp_username: "a".into(),
                display_name: "a".into(),
                rank: 100,
                score: "500".into(),
            },
            GlobalLeaderboardRow {
                webapp_username: "b".into(),
                display_name: "b".into(),
                rank: 101,
                score: "500".into(),
            },
            GlobalLeaderboardRow {
                webapp_username: "c".into(),
                display_name: "c".into(),
                rank: 102,
                score: "500".into(),
            },
            GlobalLeaderboardRow {
                webapp_username: "d".into(),
                display_name: "d".into(),
                rank: 103,
                score: "499".into(),
            },
        ];
        let adj = tie_adjusted_ranks(&rows);
        assert_eq!(adj[0].mid_rank, 101.0);
        assert_eq!(adj[1].mid_rank, 101.0);
        assert_eq!(adj[2].mid_rank, 101.0);
        assert_eq!(adj[3].mid_rank, 103.0);
    }

    #[test]
    fn verified_global_candidate_scoring_rewards_close_matching_ranks() {
        let close_pairs = vec![
            VerifiedPairInput {
                lid: "1".into(),
                scenario_name: "VT 1w6ts Static".into(),
                aim_type: Some("Clicking".into()),
                entries: 15_000,
                user_rank: 1_200,
                other_rank: 1_190,
                other_mid_rank: 1_190.0,
                user_score: "110".into(),
                other_score: "110".into(),
            },
            VerifiedPairInput {
                lid: "2".into(),
                scenario_name: "Ground Plaza Reactive".into(),
                aim_type: Some("Tracking".into()),
                entries: 25_000,
                user_rank: 600,
                other_rank: 615,
                other_mid_rank: 615.0,
                user_score: "800".into(),
                other_score: "799".into(),
            },
            VerifiedPairInput {
                lid: "3".into(),
                scenario_name: "Smoothbot Smooth".into(),
                aim_type: Some("Tracking".into()),
                entries: 12_000,
                user_rank: 900,
                other_rank: 880,
                other_mid_rank: 880.0,
                user_score: "3000".into(),
                other_score: "3010".into(),
            },
            VerifiedPairInput {
                lid: "4".into(),
                scenario_name: "voxTS Switch".into(),
                aim_type: Some("Target Switching".into()),
                entries: 18_000,
                user_rank: 800,
                other_rank: 810,
                other_mid_rank: 810.0,
                user_score: "120".into(),
                other_score: "119".into(),
            },
        ];
        let far_pairs: Vec<VerifiedPairInput> = close_pairs
            .iter()
            .map(|p| VerifiedPairInput {
                other_rank: (p.entries / 2).max(1),
                other_mid_rank: (p.entries / 2).max(1) as f64,
                ..p.clone()
            })
            .collect();

        let close = evaluate_verified_global_candidate(
            "close_twin".into(),
            "close_twin".into(),
            false,
            4,
            4,
            1_000,
            200,
            Some(0.7),
            &close_pairs,
            0.0,
        );
        let far = evaluate_verified_global_candidate(
            "far_player".into(),
            "far_player".into(),
            false,
            2,
            2,
            1_000,
            200,
            Some(-0.2),
            &far_pairs,
            0.0,
        );
        assert!(close.live_exact_score > far.live_exact_score * 3.0);
        assert!(close.live_rmse.unwrap() < 0.05);
        assert_eq!(close.sample_live_pairs.len(), 4);
    }
}
