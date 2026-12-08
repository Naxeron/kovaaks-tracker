//! Fast, zero-dependency, sandboxed mathematical formula DSL for live-reloaded
//! `data/potential_formula.expr` overrides.
//!
//! Supported syntax:
//! - Line comments: `// ...` or `# ...`
//! - Local bindings: `let x = expr;`
//! - Operators: `+`, `-`, `*`, `/`, `%`, `^`, `<`, `<=`, `>`, `>=`, `==`, `!=`, `&&`, `||`, `!`, unary `-`
//! - Conditionals: `if cond { a } else if cond2 { b } else { c }`
//! - Builtin math: `sigmoid`, `logit`, `exp`, `ln`, `ln1p`, `log10`, `sqrt`, `abs`, `floor`,
//!   `ceil`, `round`, `erf`, `normal_cdf`, `is_finite`, `min`, `max`, `pow`, `nan_or`, `clamp`
//! - Tag predicate: `has_tag("static_1w")`
//!
//! All built-in feature names and `let` bindings resolve to dense array slots at compile time so
//! evaluating tens of thousands of scenarios runs in ~1–2 ms with zero HashMap lookups and zero
//! risk of panics, infinite loops, or ABI crashes.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;

pub const POTENTIAL_FORMULA_FILENAME: &str = "potential_formula.expr";

/// Maximum AST evaluations permitted per scenario to guarantee bounded runtime.
const MAX_EVAL_STEPS: usize = 512;

/// Ordered list of built-in feature variable names exposed to `potential_formula.expr`.
pub const BUILTIN_VAR_NAMES: &[&str] = &[
    "entries",
    "log_entries",
    "rank",
    "is_unplayed",
    "current_pct",
    "headroom",
    "plays",
    "plays_per_entry",
    "pop_curve_pct",
    "aim_subtag_pct",
    "has_friend_anchor",
    "friend_anchor_pct",
    "friend_anchor_count",
    "friend_dispersion",
    "expected_pct",
    "target_rank",
    "raw_gap",
    "base_gain_pts",
    "logit_gap",
    "capture_factor",
    "tie_wall_ranks",
    "tie_wall_bonus",
    "has_leverage",
    "leverage_pts_per_1pct",
    "leverage_factor",
    "has_duration",
    "duration_secs",
    "duration_factor",
    "popularity_trend",
    "new_entries_24h",
    "popularity_factor",
    "clean_runs",
    "runs_since_pb",
    "plateau_factor",
    "has_readiness",
    "readiness_ratio",
    "readiness_factor",
    "trend_factor",
    "has_pb_age",
    "pb_age_days",
    "pb_age_factor",
    "has_score_stats",
    "recent_score_mean",
    "recent_score_std",
    "score_cv",
    "pb_zscore",
    "empirical_pb_prob",
    "abort_rate",
    "abort_factor",
    "default_potential",
    "pred_logit_std",
    "effort_factor",
    "duration_overhead_secs",
    "in_active_benchmark",
    "bench_progress_pct",
    "bench_potential",
    "bench_unblocks_rank",
    "has_top_meta",
    "user_cm360",
    "top100_cm360_p50",
    "top100_cm360_iqr",
    "cm360_mismatch_z",
    "top100_score_spread",
    "score_to_top100_ratio",
    "bench_peer_tier",
];

pub const NUM_BUILTIN_VARS: usize = 65;

/// Dense per-scenario feature vector passed to a compiled formula script.
#[derive(Debug, Clone)]
pub struct FormulaFeatures {
    pub vars: [f64; NUM_BUILTIN_VARS],
    pub tags: Vec<String>,
}

impl Default for FormulaFeatures {
    fn default() -> Self {
        Self {
            vars: [0.0; NUM_BUILTIN_VARS],
            tags: Vec::new(),
        }
    }
}

impl FormulaFeatures {
    /// Populate a slot by its exact index in `BUILTIN_VAR_NAMES`.
    #[inline]
    pub fn set(&mut self, idx: usize, val: f64) {
        self.vars[idx] = if val.is_finite() { val } else { 0.0 };
    }

    pub fn probe_cases() -> Vec<Self> {
        let mut unplayed_mid = Self::default();
        unplayed_mid.set(var_idx::ENTRIES, 15_000.0);
        unplayed_mid.set(var_idx::LOG_ENTRIES, 15_000.0_f64.log10());
        unplayed_mid.set(var_idx::RANK, 15_000.0);
        unplayed_mid.set(var_idx::IS_UNPLAYED, 1.0);
        unplayed_mid.set(var_idx::HEADROOM, 14_999.0);
        unplayed_mid.set(var_idx::POP_CURVE_PCT, 92.0);
        unplayed_mid.set(var_idx::AIM_SUBTAG_PCT, 93.0);
        unplayed_mid.set(var_idx::EXPECTED_PCT, 93.0);
        unplayed_mid.set(var_idx::TARGET_RANK, 1050.0);
        unplayed_mid.set(var_idx::RAW_GAP, 13_950.0);
        unplayed_mid.set(var_idx::BASE_GAIN_PTS, 13_950.0);
        unplayed_mid.set(var_idx::CAPTURE_FACTOR, 0.75);
        unplayed_mid.set(var_idx::DURATION_SECS, 60.0);
        unplayed_mid.set(var_idx::DURATION_FACTOR, 1.0);
        unplayed_mid.set(var_idx::LEVERAGE_FACTOR, 1.0);
        unplayed_mid.set(var_idx::POPULARITY_FACTOR, 1.0);
        unplayed_mid.set(var_idx::PLATEAU_FACTOR, 1.0);
        unplayed_mid.set(var_idx::READINESS_FACTOR, 1.0);
        unplayed_mid.set(var_idx::TREND_FACTOR, 1.0);
        unplayed_mid.set(var_idx::PB_AGE_FACTOR, 1.0);
        unplayed_mid.set(var_idx::ABORT_FACTOR, 1.0);
        unplayed_mid.set(var_idx::DEFAULT_POTENTIAL, 10_462.5);
        unplayed_mid.set(var_idx::PRED_LOGIT_STD, 1.05);
        unplayed_mid.set(var_idx::EFFORT_FACTOR, 1.0);
        unplayed_mid.set(var_idx::DURATION_OVERHEAD_SECS, 15.0);
        unplayed_mid.tags = vec!["static_1w".to_string()];

        let mut played_under = Self::default();
        played_under.set(var_idx::ENTRIES, 50_000.0);
        played_under.set(var_idx::LOG_ENTRIES, 50_000.0_f64.log10());
        played_under.set(var_idx::RANK, 8_000.0);
        played_under.set(var_idx::CURRENT_PCT, 84.0);
        played_under.set(var_idx::HEADROOM, 7_999.0);
        played_under.set(var_idx::POP_CURVE_PCT, 96.0);
        played_under.set(var_idx::AIM_SUBTAG_PCT, 95.5);
        played_under.set(var_idx::HAS_FRIEND_ANCHOR, 1.0);
        played_under.set(var_idx::FRIEND_ANCHOR_PCT, 96.5);
        played_under.set(var_idx::FRIEND_ANCHOR_COUNT, 4.0);
        played_under.set(var_idx::FRIEND_DISPERSION, 0.35);
        played_under.set(var_idx::EXPECTED_PCT, 96.2);
        played_under.set(var_idx::TARGET_RANK, 1_900.0);
        played_under.set(var_idx::RAW_GAP, 6_100.0);
        played_under.set(var_idx::BASE_GAIN_PTS, 6_100.0);
        played_under.set(var_idx::LOGIT_GAP, 1.57);
        played_under.set(var_idx::CAPTURE_FACTOR, 0.43);
        played_under.set(var_idx::TIE_WALL_RANKS, 120.0);
        played_under.set(var_idx::HAS_LEVERAGE, 1.0);
        played_under.set(var_idx::LEVERAGE_PTS_PER_1PCT, 1_800.0);
        played_under.set(var_idx::LEVERAGE_FACTOR, 1.06);
        played_under.set(var_idx::HAS_DURATION, 1.0);
        played_under.set(var_idx::DURATION_SECS, 30.0);
        played_under.set(var_idx::DURATION_FACTOR, 2.0);
        played_under.set(var_idx::POPULARITY_TREND, 1.3);
        played_under.set(var_idx::NEW_ENTRIES_24H, 250.0);
        played_under.set(var_idx::POPULARITY_FACTOR, 1.04);
        played_under.set(var_idx::CLEAN_RUNS, 6.0);
        played_under.set(var_idx::RUNS_SINCE_PB, 2.0);
        played_under.set(var_idx::PLATEAU_FACTOR, 1.0);
        played_under.set(var_idx::HAS_READINESS, 1.0);
        played_under.set(var_idx::READINESS_RATIO, 0.96);
        played_under.set(var_idx::READINESS_FACTOR, 1.09);
        played_under.set(var_idx::TREND_FACTOR, 1.02);
        played_under.set(var_idx::HAS_PB_AGE, 1.0);
        played_under.set(var_idx::PB_AGE_DAYS, 180.0);
        played_under.set(var_idx::PB_AGE_FACTOR, 1.11);
        played_under.set(var_idx::HAS_SCORE_STATS, 1.0);
        played_under.set(var_idx::RECENT_SCORE_MEAN, 960.0);
        played_under.set(var_idx::RECENT_SCORE_STD, 25.0);
        played_under.set(var_idx::SCORE_CV, 25.0 / 960.0);
        played_under.set(var_idx::PB_ZSCORE, 1.2);
        played_under.set(var_idx::EMPIRICAL_PB_PROB, 0.115);
        played_under.set(var_idx::ABORT_RATE, 0.1);
        played_under.set(var_idx::ABORT_FACTOR, 0.985);
        played_under.set(var_idx::DEFAULT_POTENTIAL, 6_500.0);
        played_under.set(var_idx::PRED_LOGIT_STD, 0.95);
        played_under.set(var_idx::EFFORT_FACTOR, 0.97);
        played_under.set(var_idx::DURATION_OVERHEAD_SECS, 15.0);
        played_under.tags = vec!["ts_switch".to_string(), "reactive".to_string()];

        let mut rank_one = Self::default();
        rank_one.set(var_idx::ENTRIES, 5_000.0);
        rank_one.set(var_idx::LOG_ENTRIES, 5_000.0_f64.log10());
        rank_one.set(var_idx::RANK, 1.0);
        rank_one.set(var_idx::CURRENT_PCT, 99.98);
        rank_one.set(var_idx::EXPECTED_PCT, 100.0);
        rank_one.set(var_idx::TARGET_RANK, 1.0);
        rank_one.set(var_idx::DURATION_SECS, 60.0);
        rank_one.set(var_idx::DURATION_FACTOR, 1.0);

        vec![unplayed_mid, played_under, rank_one]
    }
}

pub mod var_idx {
    pub const ENTRIES: usize = 0;
    pub const LOG_ENTRIES: usize = 1;
    pub const RANK: usize = 2;
    pub const IS_UNPLAYED: usize = 3;
    pub const CURRENT_PCT: usize = 4;
    pub const HEADROOM: usize = 5;
    pub const PLAYS: usize = 6;
    pub const PLAYS_PER_ENTRY: usize = 7;
    pub const POP_CURVE_PCT: usize = 8;
    pub const AIM_SUBTAG_PCT: usize = 9;
    pub const HAS_FRIEND_ANCHOR: usize = 10;
    pub const FRIEND_ANCHOR_PCT: usize = 11;
    pub const FRIEND_ANCHOR_COUNT: usize = 12;
    pub const FRIEND_DISPERSION: usize = 13;
    pub const EXPECTED_PCT: usize = 14;
    pub const TARGET_RANK: usize = 15;
    pub const RAW_GAP: usize = 16;
    pub const BASE_GAIN_PTS: usize = 17;
    pub const LOGIT_GAP: usize = 18;
    pub const CAPTURE_FACTOR: usize = 19;
    pub const TIE_WALL_RANKS: usize = 20;
    pub const TIE_WALL_BONUS: usize = 21;
    pub const HAS_LEVERAGE: usize = 22;
    pub const LEVERAGE_PTS_PER_1PCT: usize = 23;
    pub const LEVERAGE_FACTOR: usize = 24;
    pub const HAS_DURATION: usize = 25;
    pub const DURATION_SECS: usize = 26;
    pub const DURATION_FACTOR: usize = 27;
    pub const POPULARITY_TREND: usize = 28;
    pub const NEW_ENTRIES_24H: usize = 29;
    pub const POPULARITY_FACTOR: usize = 30;
    pub const CLEAN_RUNS: usize = 31;
    pub const RUNS_SINCE_PB: usize = 32;
    pub const PLATEAU_FACTOR: usize = 33;
    pub const HAS_READINESS: usize = 34;
    pub const READINESS_RATIO: usize = 35;
    pub const READINESS_FACTOR: usize = 36;
    pub const TREND_FACTOR: usize = 37;
    pub const HAS_PB_AGE: usize = 38;
    pub const PB_AGE_DAYS: usize = 39;
    pub const PB_AGE_FACTOR: usize = 40;
    pub const HAS_SCORE_STATS: usize = 41;
    pub const RECENT_SCORE_MEAN: usize = 42;
    pub const RECENT_SCORE_STD: usize = 43;
    pub const SCORE_CV: usize = 44;
    pub const PB_ZSCORE: usize = 45;
    pub const EMPIRICAL_PB_PROB: usize = 46;
    pub const ABORT_RATE: usize = 47;
    pub const ABORT_FACTOR: usize = 48;
    pub const DEFAULT_POTENTIAL: usize = 49;
    pub const PRED_LOGIT_STD: usize = 50;
    pub const EFFORT_FACTOR: usize = 51;
    pub const DURATION_OVERHEAD_SECS: usize = 52;
    pub const IN_ACTIVE_BENCHMARK: usize = 53;
    pub const BENCH_PROGRESS_PCT: usize = 54;
    pub const BENCH_POTENTIAL: usize = 55;
    pub const BENCH_UNBLOCKS_RANK: usize = 56;
    pub const HAS_TOP_META: usize = 57;
    pub const USER_CM360: usize = 58;
    pub const TOP100_CM360_P50: usize = 59;
    pub const TOP100_CM360_IQR: usize = 60;
    pub const CM360_MISMATCH_Z: usize = 61;
    pub const TOP100_SCORE_SPREAD: usize = 62;
    pub const SCORE_TO_TOP100_RATIO: usize = 63;
    pub const BENCH_PEER_TIER: usize = 64;
}

/// Compiled, validated formula script ready for O(1) evaluation per scenario.
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledFormula {
    source: String,
    bindings: Vec<(usize, Expr)>,
    result: Expr,
    num_locals: usize,
}

struct ParsedProgram {
    bindings: Vec<(usize, Expr)>,
    result: Expr,
    num_locals: usize,
}

impl CompiledFormula {
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Compile and validate a formula script against synthetic probe scenarios.
    /// Returns `Ok(None)` when the script is empty or comments-only (meaning: use built-in engine).
    pub fn compile_optional(source: &str) -> Result<Option<Self>, String> {
        let tokens = tokenize(source)?;
        if tokens.is_empty() {
            return Ok(None);
        }
        let compiled = Self::compile_tokens(source, &tokens)?;
        compiled.validate_probes()?;
        Ok(Some(compiled))
    }

    /// Compile and validate a non-empty formula script.
    pub fn compile(source: &str) -> Result<Self, String> {
        match Self::compile_optional(source)? {
            Some(c) => Ok(c),
            None => Err("Formula script is empty".to_string()),
        }
    }

    fn compile_tokens(source: &str, tokens: &[Token]) -> Result<Self, String> {
        let mut parser = Parser::new(tokens);
        let prog = parser.parse_program()?;
        Ok(Self {
            source: source.to_string(),
            bindings: prog.bindings,
            result: prog.result,
            num_locals: prog.num_locals,
        })
    }

    fn validate_probes(&self) -> Result<(), String> {
        for (idx, probe) in FormulaFeatures::probe_cases().iter().enumerate() {
            let val = self.eval(probe)?;
            if !val.is_finite() {
                return Err(format!(
                    "Formula produced non-finite value ({val}) on validation probe #{idx}"
                ));
            }
            if val.abs() > 1e12 {
                return Err(format!(
                    "Formula produced implausibly large value ({val}) on validation probe #{idx}"
                ));
            }
        }
        Ok(())
    }

    /// Evaluate the compiled formula for a single scenario.
    pub fn eval(&self, features: &FormulaFeatures) -> Result<f64, String> {
        let mut locals = [0.0f64; 32];
        let mut heap_locals: Vec<f64> = if self.num_locals > locals.len() {
            vec![0.0; self.num_locals]
        } else {
            Vec::new()
        };
        let local_slice: &mut [f64] = if self.num_locals > locals.len() {
            &mut heap_locals
        } else {
            &mut locals[..self.num_locals]
        };

        let mut steps = 0usize;
        for (slot, expr) in &self.bindings {
            let v = eval_expr(expr, features, local_slice, &mut steps)?;
            local_slice[*slot] = v;
        }
        let out = eval_expr(&self.result, features, local_slice, &mut steps)?;
        if !out.is_finite() {
            return Err(format!("Formula evaluated to non-finite value: {out}"));
        }
        Ok(out)
    }
}

/// Load and compile `data_dir/potential_formula.expr` if it exists and is non-empty.
/// Missing or comment-only files return `Ok(None)`.
pub fn load_formula_file(path: &Path) -> Result<Option<CompiledFormula>, String> {
    match fs::read_to_string(path) {
        Ok(raw) => CompiledFormula::compile_optional(&raw)
            .map_err(|e| format!("Invalid {}: {e}", path.display())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("Could not read {}: {err}", path.display())),
    }
}

/// Fast standard normal CDF `Phi(z) = 0.5 * (1 + erf(z / sqrt(2)))` using Abramowitz & Stegun 7.1.26
/// (max error `< 1.5e-7`).
#[inline]
pub fn approx_erf(x: f64) -> f64 {
    if !x.is_finite() {
        return if x.is_sign_positive() { 1.0 } else { -1.0 };
    }
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    let ax = x.abs();
    let t = 1.0 / (1.0 + 0.3275911 * ax);
    let poly = ((((1.061405429 * t - 1.453152027) * t + 1.421413741) * t - 0.284496736) * t
        + 0.254829592)
        * t;
    sign * (1.0 - poly * (-ax * ax).exp())
}

#[inline]
pub fn normal_cdf(z: f64) -> f64 {
    0.5 * (1.0 + approx_erf(z * std::f64::consts::FRAC_1_SQRT_2))
}

#[inline]
fn dsl_sigmoid(z: f64) -> f64 {
    if z >= 0.0 {
        1.0 / (1.0 + (-z).exp())
    } else {
        let e = z.exp();
        e / (1.0 + e)
    }
}

#[inline]
fn dsl_logit(p: f64) -> f64 {
    let clamped = p.clamp(1e-4, 1.0 - 1e-4);
    (clamped / (1.0 - clamped)).ln()
}

// ---------------------------------------------------------------------------
// Lexer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum TokKind {
    Number(f64),
    Ident(String),
    Str(String),
    Let,
    If,
    Else,
    True,
    False,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Caret,
    Bang,
    Eq,
    EqEq,
    BangEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    AndAnd,
    OrOr,
    LParen,
    RParen,
    LBrace,
    RBrace,
    Comma,
    Semi,
}

#[derive(Debug, Clone)]
struct Token {
    kind: TokKind,
    line: usize,
    col: usize,
}

fn tokenize(src: &str) -> Result<Vec<Token>, String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut col = 1usize;
    let mut out = Vec::new();

    while i < len {
        let b = bytes[i];
        if b == b' ' || b == b'\t' || b == b'\r' {
            i += 1;
            col += 1;
            continue;
        }
        if b == b'\n' {
            i += 1;
            line += 1;
            col = 1;
            continue;
        }
        if b == b'#' || (b == b'/' && i + 1 < len && bytes[i + 1] == b'/') {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        let start_col = col;
        // Number literal
        if b.is_ascii_digit() || (b == b'.' && i + 1 < len && bytes[i + 1].is_ascii_digit()) {
            let start = i;
            let mut seen_dot = false;
            while i < len && (bytes[i].is_ascii_digit() || (!seen_dot && bytes[i] == b'.')) {
                if bytes[i] == b'.' {
                    seen_dot = true;
                }
                i += 1;
                col += 1;
            }
            if i < len && (bytes[i] == b'e' || bytes[i] == b'E') {
                i += 1;
                col += 1;
                if i < len && (bytes[i] == b'+' || bytes[i] == b'-') {
                    i += 1;
                    col += 1;
                }
                let exp_start = i;
                while i < len && bytes[i].is_ascii_digit() {
                    i += 1;
                    col += 1;
                }
                if i == exp_start {
                    return Err(format!("Malformed exponent at {line}:{start_col}"));
                }
            }
            let raw = &src[start..i];
            let val: f64 = raw
                .parse()
                .map_err(|_| format!("Invalid number '{raw}' at {line}:{start_col}"))?;
            out.push(Token {
                kind: TokKind::Number(val),
                line,
                col: start_col,
            });
            continue;
        }

        // String literal (for has_tag("..."))
        if b == b'"' || b == b'\'' {
            let quote = b;
            i += 1;
            col += 1;
            let mut s = String::new();
            let mut closed = false;
            while i < len {
                let c = bytes[i];
                if c == quote {
                    i += 1;
                    col += 1;
                    closed = true;
                    break;
                }
                if c == b'\n' {
                    return Err(format!("Unterminated string at {line}:{start_col}"));
                }
                if c == b'\\' && i + 1 < len {
                    i += 1;
                    col += 1;
                    s.push(bytes[i] as char);
                } else {
                    s.push(c as char);
                }
                i += 1;
                col += 1;
            }
            if !closed {
                return Err(format!("Unterminated string at {line}:{start_col}"));
            }
            out.push(Token {
                kind: TokKind::Str(s),
                line,
                col: start_col,
            });
            continue;
        }

        // Identifier or keyword
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
                col += 1;
            }
            let word = &src[start..i];
            let kind = match word {
                "let" => TokKind::Let,
                "if" => TokKind::If,
                "else" => TokKind::Else,
                "true" => TokKind::True,
                "false" => TokKind::False,
                _ => TokKind::Ident(word.to_string()),
            };
            out.push(Token {
                kind,
                line,
                col: start_col,
            });
            continue;
        }

        // Two-character operators
        if i + 1 < len {
            let two = &bytes[i..i + 2];
            let matched = match two {
                b"==" => Some(TokKind::EqEq),
                b"!=" => Some(TokKind::BangEq),
                b"<=" => Some(TokKind::LtEq),
                b">=" => Some(TokKind::GtEq),
                b"&&" => Some(TokKind::AndAnd),
                b"||" => Some(TokKind::OrOr),
                _ => None,
            };
            if let Some(kind) = matched {
                out.push(Token {
                    kind,
                    line,
                    col: start_col,
                });
                i += 2;
                col += 2;
                continue;
            }
        }

        // Single-character operators
        let kind = match b {
            b'+' => TokKind::Plus,
            b'-' => TokKind::Minus,
            b'*' => TokKind::Star,
            b'/' => TokKind::Slash,
            b'%' => TokKind::Percent,
            b'^' => TokKind::Caret,
            b'!' => TokKind::Bang,
            b'=' => TokKind::Eq,
            b'<' => TokKind::Lt,
            b'>' => TokKind::Gt,
            b'(' => TokKind::LParen,
            b')' => TokKind::RParen,
            b'{' => TokKind::LBrace,
            b'}' => TokKind::RBrace,
            b',' => TokKind::Comma,
            b';' => TokKind::Semi,
            other => {
                return Err(format!(
                    "Unexpected character '{}' at {line}:{start_col}",
                    other as char
                ));
            }
        };
        out.push(Token {
            kind,
            line,
            col: start_col,
        });
        i += 1;
        col += 1;
    }

    Ok(out)
}

// ---------------------------------------------------------------------------
// AST & Parser
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
    Lt,
    LtEq,
    Gt,
    GtEq,
    Eq,
    Neq,
    And,
    Or,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnaryOp {
    Neg,
    Not,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Builtin1 {
    Sigmoid,
    Logit,
    Exp,
    Ln,
    Ln1p,
    Log10,
    Sqrt,
    Abs,
    Floor,
    Ceil,
    Round,
    Erf,
    NormalCdf,
    IsFinite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Builtin2 {
    Min,
    Max,
    Pow,
    NanOr,
}

#[derive(Debug, Clone, PartialEq)]
enum Expr {
    Num(f64),
    BuiltinVar(usize),
    LocalVar(usize),
    HasTag(String),
    Unary(UnaryOp, Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    Call1(Builtin1, Box<Expr>),
    Call2(Builtin2, Box<Expr>, Box<Expr>),
    Clamp(Box<Expr>, Box<Expr>, Box<Expr>),
    If {
        cond: Box<Expr>,
        then_branch: Box<Expr>,
        else_branch: Box<Expr>,
    },
}

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
    builtin_map: HashMap<&'static str, usize>,
    locals: HashMap<String, usize>,
    num_locals: usize,
}

impl<'a> Parser<'a> {
    fn new(tokens: &'a [Token]) -> Self {
        let mut builtin_map = HashMap::with_capacity(BUILTIN_VAR_NAMES.len());
        for (idx, &name) in BUILTIN_VAR_NAMES.iter().enumerate() {
            builtin_map.insert(name, idx);
        }
        Self {
            tokens,
            pos: 0,
            builtin_map,
            locals: HashMap::new(),
            num_locals: 0,
        }
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn peek_kind(&self) -> Option<&TokKind> {
        self.peek().map(|t| &t.kind)
    }

    fn bump(&mut self) -> Option<&Token> {
        let tok = self.tokens.get(self.pos);
        if tok.is_some() {
            self.pos += 1;
        }
        tok
    }

    fn expect(&mut self, expected: &TokKind, desc: &str) -> Result<(), String> {
        match self.bump() {
            Some(t) if &t.kind == expected => Ok(()),
            Some(t) => Err(format!("Expected {desc} at {}:{}", t.line, t.col)),
            None => Err(format!("Expected {desc}, found end of script")),
        }
    }

    fn parse_program(&mut self) -> Result<ParsedProgram, String> {
        let mut bindings = Vec::new();
        while matches!(self.peek_kind(), Some(TokKind::Let)) {
            self.bump();
            let (name, line, col) = match self.bump() {
                Some(Token {
                    kind: TokKind::Ident(s),
                    line,
                    col,
                }) => (s.clone(), *line, *col),
                Some(t) => {
                    return Err(format!(
                        "Expected variable name after 'let' at {}:{}",
                        t.line, t.col
                    ));
                }
                None => return Err("Expected variable name after 'let'".to_string()),
            };
            if self.builtin_map.contains_key(name.as_str()) {
                return Err(format!(
                    "Cannot shadow built-in variable '{name}' at {line}:{col}"
                ));
            }
            self.expect(&TokKind::Eq, "'='")?;
            let expr = self.parse_expr()?;
            self.expect(&TokKind::Semi, "';'")?;
            let slot = *self.locals.entry(name).or_insert_with(|| {
                let s = self.num_locals;
                self.num_locals += 1;
                s
            });
            bindings.push((slot, expr));
        }

        if self.peek().is_none() {
            return Err("Formula script must end with a return expression".to_string());
        }
        let result = self.parse_expr()?;
        if matches!(self.peek_kind(), Some(TokKind::Semi)) {
            self.bump();
        }
        if let Some(extra) = self.peek() {
            return Err(format!(
                "Unexpected token after return expression at {}:{}",
                extra.line, extra.col
            ));
        }
        Ok(ParsedProgram {
            bindings,
            result,
            num_locals: self.num_locals,
        })
    }

    fn parse_expr(&mut self) -> Result<Expr, String> {
        if matches!(self.peek_kind(), Some(TokKind::If)) {
            return self.parse_if();
        }
        self.parse_or()
    }

    fn parse_if(&mut self) -> Result<Expr, String> {
        self.expect(&TokKind::If, "'if'")?;
        let cond = self.parse_expr()?;
        self.expect(&TokKind::LBrace, "'{'")?;
        let then_branch = self.parse_expr()?;
        self.expect(&TokKind::RBrace, "'}'")?;
        self.expect(&TokKind::Else, "'else'")?;
        let else_branch = if matches!(self.peek_kind(), Some(TokKind::If)) {
            self.parse_if()?
        } else {
            self.expect(&TokKind::LBrace, "'{'")?;
            let e = self.parse_expr()?;
            self.expect(&TokKind::RBrace, "'}'")?;
            e
        };
        Ok(Expr::If {
            cond: Box::new(cond),
            then_branch: Box::new(then_branch),
            else_branch: Box::new(else_branch),
        })
    }

    fn parse_or(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_and()?;
        while matches!(self.peek_kind(), Some(TokKind::OrOr)) {
            self.bump();
            let rhs = self.parse_and()?;
            lhs = Expr::Binary(BinOp::Or, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_and(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_cmp()?;
        while matches!(self.peek_kind(), Some(TokKind::AndAnd)) {
            self.bump();
            let rhs = self.parse_cmp()?;
            lhs = Expr::Binary(BinOp::And, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_cmp(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_add()?;
        loop {
            let op = match self.peek_kind() {
                Some(TokKind::Lt) => BinOp::Lt,
                Some(TokKind::LtEq) => BinOp::LtEq,
                Some(TokKind::Gt) => BinOp::Gt,
                Some(TokKind::GtEq) => BinOp::GtEq,
                Some(TokKind::EqEq) => BinOp::Eq,
                Some(TokKind::BangEq) => BinOp::Neq,
                _ => break,
            };
            self.bump();
            let rhs = self.parse_add()?;
            lhs = Expr::Binary(op, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_add(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_mul()?;
        loop {
            let op = match self.peek_kind() {
                Some(TokKind::Plus) => BinOp::Add,
                Some(TokKind::Minus) => BinOp::Sub,
                _ => break,
            };
            self.bump();
            let rhs = self.parse_mul()?;
            lhs = Expr::Binary(op, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_mul(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_pow()?;
        loop {
            let op = match self.peek_kind() {
                Some(TokKind::Star) => BinOp::Mul,
                Some(TokKind::Slash) => BinOp::Div,
                Some(TokKind::Percent) => BinOp::Mod,
                _ => break,
            };
            self.bump();
            let rhs = self.parse_pow()?;
            lhs = Expr::Binary(op, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_pow(&mut self) -> Result<Expr, String> {
        let lhs = self.parse_unary()?;
        if matches!(self.peek_kind(), Some(TokKind::Caret)) {
            self.bump();
            let rhs = self.parse_pow()?;
            return Ok(Expr::Binary(BinOp::Pow, Box::new(lhs), Box::new(rhs)));
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> Result<Expr, String> {
        match self.peek_kind() {
            Some(TokKind::Minus) => {
                self.bump();
                Ok(Expr::Unary(UnaryOp::Neg, Box::new(self.parse_unary()?)))
            }
            Some(TokKind::Plus) => {
                self.bump();
                self.parse_unary()
            }
            Some(TokKind::Bang) => {
                self.bump();
                Ok(Expr::Unary(UnaryOp::Not, Box::new(self.parse_unary()?)))
            }
            _ => self.parse_primary(),
        }
    }

    fn parse_primary(&mut self) -> Result<Expr, String> {
        let Some(tok) = self.bump().cloned() else {
            return Err("Unexpected end of expression".to_string());
        };
        match tok.kind {
            TokKind::Number(n) => Ok(Expr::Num(n)),
            TokKind::True => Ok(Expr::Num(1.0)),
            TokKind::False => Ok(Expr::Num(0.0)),
            TokKind::LParen => {
                let e = self.parse_expr()?;
                self.expect(&TokKind::RParen, "')'")?;
                Ok(e)
            }
            TokKind::If => {
                self.pos -= 1;
                self.parse_if()
            }
            TokKind::Ident(name) => {
                if matches!(self.peek_kind(), Some(TokKind::LParen)) {
                    self.parse_call(&name, tok.line, tok.col)
                } else if let Some(&slot) = self.locals.get(&name) {
                    Ok(Expr::LocalVar(slot))
                } else if let Some(&slot) = self.builtin_map.get(name.as_str()) {
                    Ok(Expr::BuiltinVar(slot))
                } else {
                    Err(format!(
                        "Unknown variable '{name}' at {}:{}",
                        tok.line, tok.col
                    ))
                }
            }
            _ => Err(format!(
                "Unexpected token at {}:{}",
                tok.line, tok.col
            )),
        }
    }

    fn parse_call(&mut self, name: &str, line: usize, col: usize) -> Result<Expr, String> {
        self.expect(&TokKind::LParen, "'('")?;
        if name == "has_tag" {
            let tag = match self.bump() {
                Some(Token {
                    kind: TokKind::Str(s),
                    ..
                }) => s.to_ascii_lowercase(),
                Some(t) => {
                    return Err(format!(
                        "has_tag(...) expects a string literal at {}:{}",
                        t.line, t.col
                    ));
                }
                None => return Err("has_tag(...) expects a string literal".to_string()),
            };
            self.expect(&TokKind::RParen, "')'")?;
            return Ok(Expr::HasTag(tag));
        }

        let mut args = Vec::new();
        if !matches!(self.peek_kind(), Some(TokKind::RParen)) {
            loop {
                args.push(self.parse_expr()?);
                if matches!(self.peek_kind(), Some(TokKind::Comma)) {
                    self.bump();
                } else {
                    break;
                }
            }
        }
        self.expect(&TokKind::RParen, "')'")?;

        let check_arity = |want: usize| -> Result<(), String> {
            if args.len() != want {
                Err(format!(
                    "Function '{name}' expects {want} argument(s), got {} at {line}:{col}",
                    args.len()
                ))
            } else {
                Ok(())
            }
        };

        match name {
            "sigmoid" => {
                check_arity(1)?;
                Ok(Expr::Call1(Builtin1::Sigmoid, Box::new(args.remove(0))))
            }
            "logit" => {
                check_arity(1)?;
                Ok(Expr::Call1(Builtin1::Logit, Box::new(args.remove(0))))
            }
            "exp" => {
                check_arity(1)?;
                Ok(Expr::Call1(Builtin1::Exp, Box::new(args.remove(0))))
            }
            "ln" => {
                check_arity(1)?;
                Ok(Expr::Call1(Builtin1::Ln, Box::new(args.remove(0))))
            }
            "ln1p" => {
                check_arity(1)?;
                Ok(Expr::Call1(Builtin1::Ln1p, Box::new(args.remove(0))))
            }
            "log10" => {
                check_arity(1)?;
                Ok(Expr::Call1(Builtin1::Log10, Box::new(args.remove(0))))
            }
            "sqrt" => {
                check_arity(1)?;
                Ok(Expr::Call1(Builtin1::Sqrt, Box::new(args.remove(0))))
            }
            "abs" => {
                check_arity(1)?;
                Ok(Expr::Call1(Builtin1::Abs, Box::new(args.remove(0))))
            }
            "floor" => {
                check_arity(1)?;
                Ok(Expr::Call1(Builtin1::Floor, Box::new(args.remove(0))))
            }
            "ceil" => {
                check_arity(1)?;
                Ok(Expr::Call1(Builtin1::Ceil, Box::new(args.remove(0))))
            }
            "round" => {
                check_arity(1)?;
                Ok(Expr::Call1(Builtin1::Round, Box::new(args.remove(0))))
            }
            "erf" => {
                check_arity(1)?;
                Ok(Expr::Call1(Builtin1::Erf, Box::new(args.remove(0))))
            }
            "normal_cdf" => {
                check_arity(1)?;
                Ok(Expr::Call1(Builtin1::NormalCdf, Box::new(args.remove(0))))
            }
            "is_finite" => {
                check_arity(1)?;
                Ok(Expr::Call1(Builtin1::IsFinite, Box::new(args.remove(0))))
            }
            "min" => {
                check_arity(2)?;
                let b = args.remove(1);
                let a = args.remove(0);
                Ok(Expr::Call2(Builtin2::Min, Box::new(a), Box::new(b)))
            }
            "max" => {
                check_arity(2)?;
                let b = args.remove(1);
                let a = args.remove(0);
                Ok(Expr::Call2(Builtin2::Max, Box::new(a), Box::new(b)))
            }
            "pow" => {
                check_arity(2)?;
                let b = args.remove(1);
                let a = args.remove(0);
                Ok(Expr::Call2(Builtin2::Pow, Box::new(a), Box::new(b)))
            }
            "nan_or" => {
                check_arity(2)?;
                let b = args.remove(1);
                let a = args.remove(0);
                Ok(Expr::Call2(Builtin2::NanOr, Box::new(a), Box::new(b)))
            }
            "clamp" => {
                check_arity(3)?;
                let hi = args.remove(2);
                let lo = args.remove(1);
                let x = args.remove(0);
                Ok(Expr::Clamp(Box::new(x), Box::new(lo), Box::new(hi)))
            }
            _ => Err(format!("Unknown function '{name}' at {line}:{col}")),
        }
    }
}

// ---------------------------------------------------------------------------
// Evaluator
// ---------------------------------------------------------------------------

fn eval_expr(
    expr: &Expr,
    features: &FormulaFeatures,
    locals: &[f64],
    steps: &mut usize,
) -> Result<f64, String> {
    *steps += 1;
    if *steps > MAX_EVAL_STEPS {
        return Err("Formula exceeded maximum evaluation step budget".to_string());
    }
    match expr {
        Expr::Num(n) => Ok(*n),
        Expr::BuiltinVar(idx) => Ok(features.vars[*idx]),
        Expr::LocalVar(slot) => Ok(locals[*slot]),
        Expr::HasTag(tag) => Ok(if features.tags.iter().any(|t| t == tag) {
            1.0
        } else {
            0.0
        }),
        Expr::Unary(UnaryOp::Neg, e) => Ok(-eval_expr(e, features, locals, steps)?),
        Expr::Unary(UnaryOp::Not, e) => {
            let v = eval_expr(e, features, locals, steps)?;
            Ok(if v == 0.0 { 1.0 } else { 0.0 })
        }
        Expr::Binary(BinOp::And, a, b) => {
            let av = eval_expr(a, features, locals, steps)?;
            if av == 0.0 {
                Ok(0.0)
            } else {
                let bv = eval_expr(b, features, locals, steps)?;
                Ok(if bv != 0.0 { 1.0 } else { 0.0 })
            }
        }
        Expr::Binary(BinOp::Or, a, b) => {
            let av = eval_expr(a, features, locals, steps)?;
            if av != 0.0 {
                Ok(1.0)
            } else {
                let bv = eval_expr(b, features, locals, steps)?;
                Ok(if bv != 0.0 { 1.0 } else { 0.0 })
            }
        }
        Expr::Binary(op, a, b) => {
            let av = eval_expr(a, features, locals, steps)?;
            let bv = eval_expr(b, features, locals, steps)?;
            Ok(match op {
                BinOp::Add => av + bv,
                BinOp::Sub => av - bv,
                BinOp::Mul => av * bv,
                BinOp::Div => {
                    if bv.abs() < 1e-12 {
                        0.0
                    } else {
                        av / bv
                    }
                }
                BinOp::Mod => {
                    if bv.abs() < 1e-12 {
                        0.0
                    } else {
                        av % bv
                    }
                }
                BinOp::Pow => av.powf(bv),
                BinOp::Lt => f64::from(u8::from(av < bv)),
                BinOp::LtEq => f64::from(u8::from(av <= bv)),
                BinOp::Gt => f64::from(u8::from(av > bv)),
                BinOp::GtEq => f64::from(u8::from(av >= bv)),
                BinOp::Eq => f64::from(u8::from((av - bv).abs() <= 1e-9)),
                BinOp::Neq => f64::from(u8::from((av - bv).abs() > 1e-9)),
                BinOp::And | BinOp::Or => unreachable!(),
            })
        }
        Expr::Call1(func, a) => {
            let x = eval_expr(a, features, locals, steps)?;
            Ok(match func {
                Builtin1::Sigmoid => dsl_sigmoid(x),
                Builtin1::Logit => dsl_logit(x),
                Builtin1::Exp => x.clamp(-80.0, 80.0).exp(),
                Builtin1::Ln => x.max(1e-12).ln(),
                Builtin1::Ln1p => x.max(-1.0 + 1e-12).ln_1p(),
                Builtin1::Log10 => x.max(1e-12).log10(),
                Builtin1::Sqrt => x.max(0.0).sqrt(),
                Builtin1::Abs => x.abs(),
                Builtin1::Floor => x.floor(),
                Builtin1::Ceil => x.ceil(),
                Builtin1::Round => x.round_ties_even(),
                Builtin1::Erf => approx_erf(x),
                Builtin1::NormalCdf => normal_cdf(x),
                Builtin1::IsFinite => f64::from(u8::from(x.is_finite())),
            })
        }
        Expr::Call2(func, a, b) => {
            let av = eval_expr(a, features, locals, steps)?;
            let bv = eval_expr(b, features, locals, steps)?;
            Ok(match func {
                Builtin2::Min => av.min(bv),
                Builtin2::Max => av.max(bv),
                Builtin2::Pow => av.powf(bv),
                Builtin2::NanOr => {
                    if av.is_finite() {
                        av
                    } else {
                        bv
                    }
                }
            })
        }
        Expr::Clamp(x, lo, hi) => {
            let xv = eval_expr(x, features, locals, steps)?;
            let lv = eval_expr(lo, features, locals, steps)?;
            let hv = eval_expr(hi, features, locals, steps)?;
            Ok(if lv <= hv {
                xv.clamp(lv, hv)
            } else {
                xv.clamp(hv, lv)
            })
        }
        Expr::If {
            cond,
            then_branch,
            else_branch,
        } => {
            let cv = eval_expr(cond, features, locals, steps)?;
            if cv != 0.0 {
                eval_expr(then_branch, features, locals, steps)
            } else {
                eval_expr(else_branch, features, locals, steps)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_var_count_matches_names() {
        assert_eq!(BUILTIN_VAR_NAMES.len(), NUM_BUILTIN_VARS);
        assert_eq!(BUILTIN_VAR_NAMES[var_idx::DEFAULT_POTENTIAL], "default_potential");
        assert_eq!(BUILTIN_VAR_NAMES[var_idx::PB_AGE_DAYS], "pb_age_days");
        assert_eq!(BUILTIN_VAR_NAMES[var_idx::EMPIRICAL_PB_PROB], "empirical_pb_prob");
    }

    #[test]
    fn empty_or_comments_only_script_returns_none() {
        assert!(CompiledFormula::compile_optional("").unwrap().is_none());
        assert!(
            CompiledFormula::compile_optional("// comment\n# another\n  \n")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn compiles_and_evaluates_full_dsl_features() {
        let src = r#"
            // Custom live formula tweak
            let age_boost = if has_pb_age && pb_age_days > 90 { 1.15 } else { 1.0 };
            let tag_mult = if has_tag("ts_switch") { 1.10 } else if has_tag("static_1w") { 0.95 } else { 1.0 };
            let cap = if is_unplayed {
                0.80
            } else {
                max(capture_factor, empirical_pb_prob)
            };
            clamp(raw_gap * cap * age_boost * tag_mult * duration_factor, 0, headroom * 2.5)
        "#;
        let compiled = CompiledFormula::compile(src).expect("should compile");
        let probes = FormulaFeatures::probe_cases();
        // Probe 0: unplayed static_1w: 13950 * 0.80 * 1.0 * 0.95 * 1.0 = 10602.0
        let v0 = compiled.eval(&probes[0]).unwrap();
        assert!((v0 - 10_602.0).abs() < 1e-6, "got {v0}");
        // Probe 1: played ts_switch with pb_age_days=180 (>90), capture=0.43, dur_factor=2.0
        // 6100 * 0.43 * 1.15 * 1.10 * 2.0 = 6636.19
        let v1 = compiled.eval(&probes[1]).unwrap();
        assert!((v1 - 6_636.19).abs() < 1e-3, "got {v1}");
        // Probe 2: rank 1 -> headroom 0 -> 0
        let v2 = compiled.eval(&probes[2]).unwrap();
        assert_eq!(v2, 0.0);
    }

    #[test]
    fn rejects_unknown_variable_and_shadowing_and_syntax_errors() {
        assert!(CompiledFormula::compile("unknown_var * 2").is_err());
        assert!(CompiledFormula::compile("let entries = 5; entries").is_err());
        assert!(CompiledFormula::compile("default_potential + ").is_err());
        assert!(CompiledFormula::compile("has_tag(123)").is_err());
    }

    #[test]
    fn normal_cdf_is_accurate() {
        assert!((normal_cdf(0.0) - 0.5).abs() < 1e-6);
        assert!((normal_cdf(1.96) - 0.975002).abs() < 1e-4);
        assert!((normal_cdf(-1.96) - 0.024998).abs() < 1e-4);
    }
}
