//! Lean SQLite local cache (`data/cache.sqlite`) replacing the 105 MiB gzip-JSON blob.
//!
//! Uses WAL mode and precomputed popularity metrics so UI startup and filtering only load
//! rows passing `min_entries` while keeping all 51k scenarios and 168h histories on disk.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{NaiveDateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::constants::{LOCAL_STATS_CACHE_VERSION, MAX_HISTORY_POINTS};
use crate::scoring::{TimelineMetricsPlan, parse_iso_dt};
use crate::stats::{LocalStatRecord, RunHistoryRow};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UserScore {
    pub rank: i64,
    pub score: String,
    pub date: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FriendScore {
    pub friend: String,
    pub rank: i64,
    pub score: String,
    pub date: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ScenarioRecord {
    pub lid: String,
    pub name: String,
    pub entries: i64,
    pub aim_type: Option<String>,
    pub popularity_trend: f64,
    pub new_entries_24h: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ScoreRecord {
    pub user: Option<UserScore>,
    pub friends: Vec<FriendScore>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScoreCheck {
    pub checked_at: i64,
    pub checked_entries: i64,
    pub has_scores: bool,
}

/// `(lid, entries_at_check, user, friends, checked_at_unix)`
pub type ScoreCheckBatchItem = (String, i64, Option<UserScore>, Vec<FriendScore>, i64);

/// Optional pre-play snapshot attached when logging `score_events` (e.g. from local CSV auto-sync).
#[derive(Debug, Clone, Default)]
pub struct ScoreEventContext {
    pub potential_before: Option<i64>,
    pub expected_pct_before: Option<f64>,
    pub recent_runs_count: u32,
    pub recent_duration_secs: Option<f64>,
}

/// Logged before/after rank & score transition for ground-truth Potential calibration.
#[derive(Debug, Clone, PartialEq)]
pub struct ScoreEventRecord {
    pub recorded_at: i64,
    pub lid: String,
    pub scenario_name: String,
    pub trigger: String,
    pub entries_before: Option<i64>,
    pub entries_after: i64,
    pub rank_before: Option<i64>,
    pub rank_after: i64,
    pub score_before: Option<String>,
    pub score_after: String,
    pub climb_points_delta: i64,
    pub net_points_delta: i64,
    pub potential_before: Option<i64>,
    pub expected_pct_before: Option<f64>,
    pub recent_runs_count: u32,
    pub recent_duration_secs: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedNextRank {
    pub username: String,
    pub points: f64,
    pub user_official_points: Option<f64>,
    pub timestamp: f64,
}

#[derive(Debug, Clone)]
pub struct CacheDb {
    path: PathBuf,
}

impl CacheDb {
    pub fn open_at(path: impl Into<PathBuf>) -> rusqlite::Result<Self> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let db = Self { path };
        db.init_schema()?;
        Ok(db)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn connect(&self) -> rusqlite::Result<Connection> {
        let conn = Connection::open(&self.path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "cache_size", -4096i64)?; // ~4 MiB page cache cap
        Ok(conn)
    }

    fn init_schema(&self) -> rusqlite::Result<()> {
        let conn = self.connect()?;
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS scenarios (
                lid TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                entries INTEGER NOT NULL,
                aim_type TEXT,
                popularity_trend REAL NOT NULL DEFAULT 0.0,
                new_entries_24h INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_scenarios_entries ON scenarios(entries DESC);

            CREATE TABLE IF NOT EXISTS scores (
                lid TEXT PRIMARY KEY,
                user_rank INTEGER,
                user_score TEXT,
                user_date TEXT,
                friends_json TEXT
            );

            CREATE TABLE IF NOT EXISTS score_checks (
                lid TEXT PRIMARY KEY,
                checked_at INTEGER NOT NULL,
                checked_entries INTEGER NOT NULL,
                has_scores INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS user_played_lids (
                lid TEXT PRIMARY KEY,
                last_score TEXT NOT NULL,
                verified_score TEXT
            );

            CREATE TABLE IF NOT EXISTS history_timelines (
                tid INTEGER PRIMARY KEY AUTOINCREMENT,
                timestamps_json TEXT NOT NULL UNIQUE
            );

            CREATE TABLE IF NOT EXISTS history_series (
                lid TEXT PRIMARY KEY,
                tid INTEGER NOT NULL,
                counts_u32 BLOB NOT NULL
            );

            CREATE TABLE IF NOT EXISTS zombies (
                norm_name TEXT PRIMARY KEY
            );

            CREATE TABLE IF NOT EXISTS local_stats (
                scenario_name TEXT PRIMARY KEY,
                count INTEGER NOT NULL,
                last_played TEXT NOT NULL,
                recent_scores_json TEXT NOT NULL,
                trend REAL NOT NULL,
                runs_since_recent_pb INTEGER NOT NULL,
                best_score REAL,
                best_score_file TEXT,
                runs_since_pb INTEGER NOT NULL,
                pb_observations INTEGER NOT NULL,
                recent_sample_count INTEGER NOT NULL,
                recent_durations_json TEXT NOT NULL DEFAULT '[]',
                recent_median_score REAL,
                aborted_count INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS known_stat_files (
                filename TEXT PRIMARY KEY
            );

            CREATE TABLE IF NOT EXISTS run_history (
                filename TEXT PRIMARY KEY,
                scenario_name TEXT NOT NULL,
                played_at TEXT NOT NULL,
                score REAL NOT NULL,
                duration_secs REAL,
                time_remaining_secs REAL,
                kills INTEGER,
                shots INTEGER,
                hits INTEGER,
                accuracy REAL,
                pause_count INTEGER,
                pause_duration_secs REAL,
                is_pb INTEGER NOT NULL DEFAULT 0,
                is_aborted INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_run_history_scenario_time
                ON run_history(scenario_name, played_at DESC);
            CREATE INDEX IF NOT EXISTS idx_run_history_played_at
                ON run_history(played_at DESC);

            CREATE TABLE IF NOT EXISTS score_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                recorded_at INTEGER NOT NULL,
                lid TEXT NOT NULL,
                scenario_name TEXT NOT NULL,
                trigger TEXT NOT NULL,
                entries_before INTEGER,
                entries_after INTEGER NOT NULL,
                rank_before INTEGER,
                rank_after INTEGER NOT NULL,
                score_before TEXT,
                score_after TEXT NOT NULL,
                climb_points_delta INTEGER NOT NULL,
                net_points_delta INTEGER NOT NULL,
                potential_before INTEGER,
                expected_pct_before REAL,
                recent_runs_count INTEGER NOT NULL DEFAULT 0,
                recent_duration_secs REAL
            );
            CREATE INDEX IF NOT EXISTS idx_score_events_time
                ON score_events(recorded_at DESC);
            CREATE INDEX IF NOT EXISTS idx_score_events_lid
                ON score_events(lid, recorded_at DESC);

            CREATE TABLE IF NOT EXISTS meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            "#,
        )?;
        Self::ensure_local_stats_columns(&conn)?;
        Self::ensure_user_played_columns(&conn)?;
        Ok(())
    }

    fn ensure_user_played_columns(conn: &Connection) -> rusqlite::Result<()> {
        let mut existing = HashSet::new();
        {
            let mut stmt = conn.prepare("PRAGMA table_info(user_played_lids)")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
            for r in rows {
                existing.insert(r?);
            }
        }
        if !existing.contains("verified_score") {
            conn.execute(
                "ALTER TABLE user_played_lids ADD COLUMN verified_score TEXT",
                [],
            )?;
        }
        Ok(())
    }

    fn ensure_local_stats_columns(conn: &Connection) -> rusqlite::Result<()> {
        let mut existing = HashSet::new();
        {
            let mut stmt = conn.prepare("PRAGMA table_info(local_stats)")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
            for r in rows {
                existing.insert(r?);
            }
        }
        if !existing.contains("recent_durations_json") {
            conn.execute(
                "ALTER TABLE local_stats ADD COLUMN recent_durations_json TEXT NOT NULL DEFAULT '[]'",
                [],
            )?;
        }
        if !existing.contains("recent_median_score") {
            conn.execute(
                "ALTER TABLE local_stats ADD COLUMN recent_median_score REAL",
                [],
            )?;
        }
        if !existing.contains("aborted_count") {
            conn.execute(
                "ALTER TABLE local_stats ADD COLUMN aborted_count INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        Ok(())
    }

    pub fn get_meta(&self, key: &str) -> rusqlite::Result<Option<String>> {
        let conn = self.connect()?;
        conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .optional()
    }

    pub fn set_meta(&self, key: &str, value: &str) -> rusqlite::Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn scenario_count(&self) -> rusqlite::Result<usize> {
        let conn = self.connect()?;
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM scenarios", [], |r| r.get(0))?;
        Ok(count.max(0) as usize)
    }

    /// Official global points across ALL cached played scenarios (including hidden & low-entry).
    pub fn compute_global_points(&self) -> rusqlite::Result<i64> {
        let conn = self.connect()?;
        Self::compute_global_points_on_conn(&conn)
    }

    pub fn compute_global_points_on_conn(conn: &Connection) -> rusqlite::Result<i64> {
        let sum: i64 = conn.query_row(
            "SELECT COALESCE(SUM(s.entries - sc.user_rank + 1), 0)
             FROM scenarios s
             JOIN scores sc ON s.lid = sc.lid
             WHERE sc.user_rank IS NOT NULL
               AND s.entries >= 1
               AND sc.user_rank >= 1
               AND sc.user_rank <= s.entries",
            [],
            |r| r.get(0),
        )?;
        Ok(sum)
    }

    /// Replace the full scenario catalog while preserving existing computed popularity metrics
    /// until the subsequent history update recomputes them.
    pub fn replace_scenarios(&self, items: &[(String, String, i64, Option<String>)]) -> rusqlite::Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        tx.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS _new_scenarios (
                lid TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                entries INTEGER NOT NULL,
                aim_type TEXT
            );
            DELETE FROM _new_scenarios;",
        )?;
        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO _new_scenarios(lid, name, entries, aim_type)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            for (lid, name, entries, aim_type) in items {
                stmt.execute(params![lid, name, entries, aim_type])?;
            }
        }
        tx.execute_batch(
            "CREATE TEMP TABLE _merged_scenarios AS
             SELECT n.lid, n.name, n.entries, n.aim_type,
                    COALESCE(o.popularity_trend, 0.0) AS popularity_trend,
                    COALESCE(o.new_entries_24h, 0) AS new_entries_24h
             FROM _new_scenarios n
             LEFT JOIN scenarios o ON o.lid = n.lid;
             DELETE FROM scenarios;
             INSERT INTO scenarios(lid, name, entries, aim_type, popularity_trend, new_entries_24h)
             SELECT lid, name, entries, aim_type, popularity_trend, new_entries_24h FROM _merged_scenarios;
             DROP TABLE _merged_scenarios;
             DELETE FROM _new_scenarios;",
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Load scenarios passing `min_entries` along with their scores (only matching LIDs).
    pub fn load_filtered_scenarios_and_scores(
        &self,
        min_entries: u32,
    ) -> rusqlite::Result<(Vec<ScenarioRecord>, HashMap<String, ScoreRecord>)> {
        let conn = self.connect()?;
        let mut scenarios = Vec::new();
        {
            let mut stmt = conn.prepare(
                "SELECT lid, name, entries, aim_type, popularity_trend, new_entries_24h
                 FROM scenarios
                 WHERE entries >= ?1
                 ORDER BY entries DESC, lid ASC",
            )?;
            let rows = stmt.query_map([min_entries as i64], |row| {
                Ok(ScenarioRecord {
                    lid: row.get(0)?,
                    name: row.get(1)?,
                    entries: row.get(2)?,
                    aim_type: row.get(3)?,
                    popularity_trend: row.get(4)?,
                    new_entries_24h: row.get(5)?,
                })
            })?;
            for r in rows {
                scenarios.push(r?);
            }
        }

        let mut scores = HashMap::new();
        {
            let mut stmt = conn.prepare(
                "SELECT sc.lid, sc.user_rank, sc.user_score, sc.user_date, sc.friends_json
                 FROM scores sc
                 JOIN scenarios s ON s.lid = sc.lid
                 WHERE s.entries >= ?1",
            )?;
            let rows = stmt.query_map([min_entries as i64], |row| {
                let lid: String = row.get(0)?;
                let user_rank: Option<i64> = row.get(1)?;
                let user_score: Option<String> = row.get(2)?;
                let user_date: Option<String> = row.get(3)?;
                let friends_json: Option<String> = row.get(4)?;
                Ok((lid, user_rank, user_score, user_date, friends_json))
            })?;
            for r in rows {
                let (lid, user_rank, user_score, user_date, friends_json) = r?;
                let user = match (user_rank, user_score) {
                    (Some(rank), Some(score)) => Some(UserScore {
                        rank,
                        score,
                        date: user_date.unwrap_or_default(),
                    }),
                    _ => None,
                };
                let friends: Vec<FriendScore> = friends_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or_default();
                if user.is_some() || !friends.is_empty() {
                    scores.insert(lid, ScoreRecord { user, friends });
                }
            }
        }

        Ok((scenarios, scores))
    }

    /// Load leaderboard IDs passing `min_entries` for score fetching.
    pub fn load_filtered_lids(&self, min_entries: u32) -> rusqlite::Result<Vec<(String, String)>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT lid, name FROM scenarios WHERE entries >= ?1 ORDER BY entries DESC, lid ASC",
        )?;
        let rows = stmt.query_map([min_entries as i64], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect()
    }

    /// Find `lid` by exact scenario name.
    pub fn find_lid_by_name(&self, name: &str) -> rusqlite::Result<Option<String>> {
        let conn = self.connect()?;
        conn.query_row("SELECT lid FROM scenarios WHERE name = ?1 LIMIT 1", [name], |r| {
            r.get(0)
        })
        .optional()
    }

    /// Find `(lid, entries)` by exact scenario name.
    pub fn find_lid_and_entries_by_name(
        &self,
        name: &str,
    ) -> rusqlite::Result<Option<(String, i64)>> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT lid, entries FROM scenarios WHERE name = ?1 LIMIT 1",
            [name],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
    }

    /// Ensure cached score-check timestamps belong to `username`; clear them on account switch.
    pub fn reset_score_checks_if_account_changed(&self, username: &str) -> rusqlite::Result<bool> {
        let norm = username.trim().to_ascii_lowercase();
        if norm.is_empty() {
            return Ok(false);
        }
        let mut conn = self.connect()?;
        let prev: Option<String> = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'score_checks_username'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if prev.as_deref() == Some(norm.as_str()) {
            return Ok(false);
        }
        let tx = conn.transaction()?;
        let switched = prev.is_some();
        if switched {
            tx.execute("DELETE FROM scores", [])?;
            tx.execute("DELETE FROM score_checks", [])?;
            tx.execute("DELETE FROM score_events", [])?;
            tx.execute("DELETE FROM user_played_lids", [])?;
            tx.execute("DELETE FROM meta WHERE key = 'user_played_total'", [])?;
        }
        tx.execute(
            "INSERT INTO meta(key, value) VALUES ('score_checks_username', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [&norm],
        )?;
        tx.commit()?;
        Ok(switched)
    }

    /// Load per-scenario check metadata (`lid -> ScoreCheck`).
    pub fn load_score_checks(&self) -> rusqlite::Result<HashMap<String, ScoreCheck>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT lid, checked_at, checked_entries, has_scores FROM score_checks",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                ScoreCheck {
                    checked_at: r.get(1)?,
                    checked_entries: r.get(2)?,
                    has_scores: r.get::<_, i64>(3)? != 0,
                },
            ))
        })?;
        let mut out = HashMap::new();
        for r in rows {
            let (lid, check) = r?;
            out.insert(lid, check);
        }
        Ok(out)
    }

    /// Clear all `score_checks` rows and verified `total-play` flags (e.g. for a clean resweep).
    pub fn clear_score_checks(&self) -> rusqlite::Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM score_checks", [])?;
        tx.execute("UPDATE user_played_lids SET verified_score = NULL", [])?;
        tx.commit()?;
        Ok(())
    }

    /// Load cached `/user/scenario/total-play` discovery results (`(total, lid -> last_score)`).
    pub fn load_user_played_lids(&self) -> rusqlite::Result<(Option<usize>, HashMap<String, String>)> {
        let conn = self.connect()?;
        let total: Option<usize> = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'user_played_total'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .and_then(|s| s.parse::<usize>().ok());
        let mut stmt = conn.prepare("SELECT lid, last_score FROM user_played_lids")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = HashMap::new();
        for r in rows {
            let (lid, score) = r?;
            out.insert(lid, score);
        }
        Ok((total, out))
    }

    /// Load `/user/scenario/total-play` rows not yet verified against a live `/leaderboard/scores/friends` check.
    ///
    /// Rows whose `verified_score` already matches `last_score` (including wiped leaderboards where
    /// `/friends` confirmed no active user score) are excluded so they neither loop in Tier 0 nor
    /// stay permanently flagged as unsynced in Potential scoring.
    pub fn load_unverified_user_played_lids(&self) -> rusqlite::Result<HashMap<String, String>> {
        let conn = self.connect()?;
        let mut stmt =
            conn.prepare("SELECT lid, last_score, verified_score FROM user_played_lids")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        let mut out = HashMap::new();
        for r in rows {
            let (lid, last_score, verified_score) = r?;
            let is_verified = verified_score
                .as_deref()
                .is_some_and(|v| scores_str_equivalent(v, &last_score));
            if !is_verified {
                out.insert(lid, last_score);
            }
        }
        Ok(out)
    }

    /// Atomically replace cached `/user/scenario/total-play` discovery results while preserving
    /// `verified_score` for unchanged scores (preventing wiped leaderboards from re-triggering Tier 0).
    pub fn replace_user_played_lids(
        &self,
        total: Option<usize>,
        items: &[(String, String)],
    ) -> rusqlite::Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        let mut prev_verified: HashMap<String, String> = HashMap::new();
        {
            let mut stmt = tx.prepare(
                "SELECT lid, verified_score FROM user_played_lids WHERE verified_score IS NOT NULL",
            )?;
            let rows =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for r in rows {
                let (lid, v) = r?;
                prev_verified.insert(lid, v);
            }
        }
        tx.execute("DELETE FROM user_played_lids", [])?;
        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO user_played_lids(lid, last_score, verified_score)
                 VALUES (?1, ?2, ?3)",
            )?;
            for (lid, score) in items {
                let verified = prev_verified
                    .get(lid)
                    .filter(|prev| scores_str_equivalent(prev, score))
                    .map(|_| score.as_str());
                stmt.execute(params![lid, score, verified])?;
            }
        }
        if let Some(t) = total {
            tx.execute(
                "INSERT INTO meta(key, value) VALUES ('user_played_total', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [t.to_string()],
            )?;
        } else {
            tx.execute("DELETE FROM meta WHERE key = 'user_played_total'", [])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Upsert scores AND record check timestamps/entries in one transaction on an existing connection.
    pub fn upsert_scores_and_checks_on_conn(
        conn: &mut Connection,
        batch: &[ScoreCheckBatchItem],
    ) -> rusqlite::Result<()> {
        let _ = Self::upsert_scores_and_checks_on_conn_logged(conn, batch, "refresh", None)?;
        Ok(())
    }

    /// Upsert scores, record check timestamps/entries, and passively append any meaningful
    /// before/after rank or score delta into `score_events` for ground-truth Potential calibration.
    /// Returns all newly recorded `ScoreEventRecord` entries.
    pub fn upsert_scores_and_checks_on_conn_logged(
        conn: &mut Connection,
        batch: &[ScoreCheckBatchItem],
        trigger: &str,
        contexts: Option<&HashMap<String, ScoreEventContext>>,
    ) -> rusqlite::Result<Vec<ScoreEventRecord>> {
        if batch.is_empty() {
            return Ok(Vec::new());
        }
        let is_local_run = trigger == "local_run";
        let mut recorded_events = Vec::new();
        let tx = conn.transaction()?;
        {
            let mut select_prev = tx.prepare(
                "SELECT sc.user_rank, sc.user_score, chk.checked_entries, chk.has_scores, s.name
                 FROM scenarios s
                 LEFT JOIN scores sc ON sc.lid = s.lid
                 LEFT JOIN score_checks chk ON chk.lid = s.lid
                 WHERE s.lid = ?1",
            )?;
            let mut insert_event = tx.prepare(
                "INSERT INTO score_events(
                    recorded_at, lid, scenario_name, trigger,
                    entries_before, entries_after, rank_before, rank_after,
                    score_before, score_after, climb_points_delta, net_points_delta,
                    potential_before, expected_pct_before, recent_runs_count, recent_duration_secs
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            )?;
            let mut upsert = tx.prepare(
                "INSERT INTO scores(lid, user_rank, user_score, user_date, friends_json)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(lid) DO UPDATE SET
                    user_rank = excluded.user_rank,
                    user_score = excluded.user_score,
                    user_date = excluded.user_date,
                    friends_json = excluded.friends_json",
            )?;
            let mut delete = tx.prepare("DELETE FROM scores WHERE lid = ?1")?;
            let mut check_upsert = tx.prepare(
                "INSERT INTO score_checks(lid, checked_at, checked_entries, has_scores)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(lid) DO UPDATE SET
                    checked_at = excluded.checked_at,
                    checked_entries = excluded.checked_entries,
                    has_scores = excluded.has_scores",
            )?;
            let mut mark_tp_verified = tx.prepare(
                "UPDATE user_played_lids SET verified_score = last_score WHERE lid = ?1",
            )?;
            for (lid, entries, user, friends, checked_at) in batch {
                if let Some(u) = user.as_ref()
                    && *entries >= 1
                    && u.rank >= 1
                    && u.rank <= *entries
                {
                    struct PrevScoreRow {
                        rank: Option<i64>,
                        score: Option<String>,
                        checked_entries: Option<i64>,
                        has_scores: Option<i64>,
                        name: String,
                    }
                    let prev: Option<PrevScoreRow> = select_prev
                        .query_row([lid], |r| {
                            Ok(PrevScoreRow {
                                rank: r.get(0)?,
                                score: r.get(1)?,
                                checked_entries: r.get(2)?,
                                has_scores: r.get(3)?,
                                name: r.get(4)?,
                            })
                        })
                        .optional()?;
                    let (old_rank, old_score, old_entries, old_has_scores, scenario_name) =
                        match prev {
                            Some(p) => (
                                p.rank,
                                p.score,
                                p.checked_entries,
                                p.has_scores.map(|v| v != 0),
                                p.name,
                            ),
                            None => (None, None, None, None, String::new()),
                        };
                    let rank_or_score_changed = old_rank.is_some()
                        && (old_rank != Some(u.rank)
                            || old_score
                                .as_deref()
                                .is_none_or(|os| !scores_str_equivalent(os, &u.score)));
                    let newly_played_after_empty =
                        old_rank.is_none() && old_has_scores == Some(false);

                    if is_local_run || rank_or_score_changed || newly_played_after_empty {
                        let climb_points_delta = match old_rank {
                            Some(prev_r) => prev_r - u.rank,
                            None => (*entries - u.rank + 1).max(0),
                        };
                        let new_pts = (*entries - u.rank + 1).max(0);
                        let old_pts = match old_rank {
                            Some(prev_r) => (old_entries.unwrap_or(*entries) - prev_r + 1).max(0),
                            None => 0,
                        };
                        let net_points_delta = new_pts - old_pts;
                        let ctx = contexts.and_then(|m| m.get(lid));
                        let recent_runs_count = ctx.map(|c| c.recent_runs_count).unwrap_or(0);
                        let recent_duration_secs = ctx.and_then(|c| c.recent_duration_secs);
                        let potential_before = ctx.and_then(|c| c.potential_before);
                        let expected_pct_before = ctx.and_then(|c| c.expected_pct_before);
                        insert_event.execute(params![
                            checked_at,
                            lid,
                            scenario_name,
                            trigger,
                            old_entries,
                            entries,
                            old_rank,
                            u.rank,
                            old_score,
                            u.score,
                            climb_points_delta,
                            net_points_delta,
                            potential_before,
                            expected_pct_before,
                            recent_runs_count as i64,
                            recent_duration_secs,
                        ])?;
                        if is_local_run {
                            recorded_events.push(ScoreEventRecord {
                                recorded_at: *checked_at,
                                lid: lid.clone(),
                                scenario_name,
                                trigger: trigger.to_string(),
                                entries_before: old_entries,
                                entries_after: *entries,
                                rank_before: old_rank,
                                rank_after: u.rank,
                                score_before: old_score,
                                score_after: u.score.clone(),
                                climb_points_delta,
                                net_points_delta,
                                potential_before,
                                expected_pct_before,
                                recent_runs_count,
                                recent_duration_secs,
                            });
                        }
                    }
                }

                let has_scores = user.is_some() || !friends.is_empty();
                if !has_scores {
                    delete.execute([lid])?;
                } else {
                    let friends_json = if friends.is_empty() {
                        None
                    } else {
                        serde_json::to_string(friends).ok()
                    };
                    upsert.execute(params![
                        lid,
                        user.as_ref().map(|u| u.rank),
                        user.as_ref().map(|u| u.score.as_str()),
                        user.as_ref().map(|u| u.date.as_str()),
                        friends_json,
                    ])?;
                }
                check_upsert.execute(params![
                    lid,
                    checked_at,
                    entries,
                    i64::from(has_scores),
                ])?;
                mark_tp_verified.execute([lid])?;
            }
        }
        tx.commit()?;
        Ok(recorded_events)
    }

    /// Upsert scores AND record check timestamps/entries in a single SQLite transaction.
    pub fn upsert_scores_and_checks_batch(
        &self,
        batch: &[ScoreCheckBatchItem],
    ) -> rusqlite::Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let mut conn = self.connect()?;
        Self::upsert_scores_and_checks_on_conn(&mut conn, batch)
    }

    /// Upsert scores, checks, and logged `score_events` with explicit trigger and optional pre-play context.
    /// Returns any newly recorded `local_run` events for immediate UI feedback.
    pub fn upsert_scores_and_checks_batch_logged(
        &self,
        batch: &[ScoreCheckBatchItem],
        trigger: &str,
        contexts: Option<&HashMap<String, ScoreEventContext>>,
    ) -> rusqlite::Result<Vec<ScoreEventRecord>> {
        if batch.is_empty() {
            return Ok(Vec::new());
        }
        let mut conn = self.connect()?;
        Self::upsert_scores_and_checks_on_conn_logged(&mut conn, batch, trigger, contexts)
    }

    /// Load the most recent `score_events` rows (newest first).
    pub fn load_recent_score_events(&self, limit: usize) -> rusqlite::Result<Vec<ScoreEventRecord>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT recorded_at, lid, scenario_name, trigger,
                    entries_before, entries_after, rank_before, rank_after,
                    score_before, score_after, climb_points_delta, net_points_delta,
                    potential_before, expected_pct_before, recent_runs_count, recent_duration_secs
             FROM score_events
             ORDER BY id DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit as i64], map_score_event_row)?;
        rows.collect()
    }

    /// Load recent `local_run` score events (newest first) for Calibration & Live Gains Feed.
    pub fn load_local_run_score_events(
        &self,
        limit: usize,
    ) -> rusqlite::Result<Vec<ScoreEventRecord>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT recorded_at, lid, scenario_name, trigger,
                    entries_before, entries_after, rank_before, rank_after,
                    score_before, score_after, climb_points_delta, net_points_delta,
                    potential_before, expected_pct_before, recent_runs_count, recent_duration_secs
             FROM score_events
             WHERE trigger = 'local_run'
             ORDER BY id DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit as i64], map_score_event_row)?;
        rows.collect()
    }

    /// Summarize total clean runs and non-overlapping active duration from `run_history` since `since_iso`.
    pub fn summarize_session_run_time(&self, since_iso: &str) -> rusqlite::Result<(u32, f64)> {
        let conn = self.connect()?;
        let (cnt, dur_sum): (i64, Option<f64>) = conn.query_row(
            "SELECT COUNT(*), SUM(COALESCE(duration_secs, 60.0))
             FROM run_history
             WHERE played_at >= ?1 AND is_aborted = 0",
            [since_iso],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((cnt.max(0) as u32, dur_sum.unwrap_or(0.0).max(0.0)))
    }

    /// Load chronological 7-day popularity `(timestamp_iso, entries)` points for a single scenario `lid`.
    pub fn load_scenario_history(&self, lid: &str) -> rusqlite::Result<Vec<(String, u32)>> {
        let conn = self.connect()?;
        let row: Option<(String, Vec<u8>)> = conn
            .query_row(
                "SELECT ht.timestamps_json, hs.counts_u32
                 FROM history_series hs
                 JOIN history_timelines ht ON ht.tid = hs.tid
                 WHERE hs.lid = ?1",
                [lid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((ts_json, blob)) = row else {
            return Ok(Vec::new());
        };
        let timestamps: Vec<String> = serde_json::from_str(&ts_json).unwrap_or_default();
        let counts = unpack_u32_counts(&blob);
        let mut pairs: Vec<(String, u32)> = timestamps.into_iter().zip(counts).collect();
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(pairs)
    }

    /// Load recent `run_history` rows for a scenario (newest first).
    pub fn load_run_history_for_scenario(
        &self,
        scenario_name: &str,
        limit: usize,
    ) -> rusqlite::Result<Vec<RunHistoryRow>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT filename, scenario_name, played_at, score,
                    duration_secs, time_remaining_secs, kills, shots, hits, accuracy,
                    pause_count, pause_duration_secs, is_pb, is_aborted
             FROM run_history
             WHERE scenario_name = ?1
             ORDER BY played_at DESC, filename DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![scenario_name, limit as i64], |r| {
            Ok(RunHistoryRow {
                filename: r.get(0)?,
                scenario_name: r.get(1)?,
                played_at: r.get(2)?,
                score: r.get(3)?,
                duration_secs: r.get(4)?,
                time_remaining_secs: r.get(5)?,
                kills: r.get::<_, Option<i64>>(6)?.map(|v| v.max(0) as u32),
                shots: r.get::<_, Option<i64>>(7)?.map(|v| v.max(0) as u32),
                hits: r.get::<_, Option<i64>>(8)?.map(|v| v.max(0) as u32),
                accuracy: r.get(9)?,
                pause_count: r.get::<_, Option<i64>>(10)?.map(|v| v.max(0) as u32),
                pause_duration_secs: r.get(11)?,
                is_pb: r.get::<_, i64>(12)? != 0,
                is_aborted: r.get::<_, i64>(13)? != 0,
            })
        })?;
        rows.collect()
    }

    /// Sum clean run count & duration for a scenario since `since_iso` (`%Y-%m-%dT%H:%M:%S`).
    pub fn summarize_recent_burst(
        &self,
        scenario_name: &str,
        since_iso: &str,
    ) -> rusqlite::Result<(u32, Option<f64>)> {
        let conn = self.connect()?;
        let (cnt, dur_sum): (i64, Option<f64>) = conn.query_row(
            "SELECT COUNT(*), SUM(duration_secs)
             FROM run_history
             WHERE scenario_name = ?1 AND played_at >= ?2 AND is_aborted = 0",
            params![scenario_name, since_iso],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((cnt.max(0) as u32, dur_sum.filter(|&d| d > 0.0)))
    }

    /// Upsert a batch of score updates (omitting empty entries to keep DB lean).
    pub fn upsert_scores_batch(&self, batch: &[(String, Option<UserScore>, Vec<FriendScore>)]) -> rusqlite::Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        {
            let mut upsert = tx.prepare(
                "INSERT INTO scores(lid, user_rank, user_score, user_date, friends_json)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(lid) DO UPDATE SET
                    user_rank = excluded.user_rank,
                    user_score = excluded.user_score,
                    user_date = excluded.user_date,
                    friends_json = excluded.friends_json",
            )?;
            let mut delete = tx.prepare("DELETE FROM scores WHERE lid = ?1")?;
            for (lid, user, friends) in batch {
                if user.is_none() && friends.is_empty() {
                    delete.execute([lid])?;
                } else {
                    let friends_json = if friends.is_empty() {
                        None
                    } else {
                        serde_json::to_string(friends).ok()
                    };
                    upsert.execute(params![
                        lid,
                        user.as_ref().map(|u| u.rank),
                        user.as_ref().map(|u| u.score.as_str()),
                        user.as_ref().map(|u| u.date.as_str()),
                        friends_json,
                    ])?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Load all normalized zombie scenario names.
    pub fn load_zombies(&self) -> rusqlite::Result<HashSet<String>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare("SELECT norm_name FROM zombies")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = HashSet::new();
        for r in rows {
            out.insert(r?);
        }
        Ok(out)
    }

    pub fn add_zombie(&self, norm_name: &str) -> rusqlite::Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "INSERT OR IGNORE INTO zombies(norm_name) VALUES (?1)",
            [norm_name],
        )?;
        Ok(())
    }

    pub fn load_next_rank(&self) -> rusqlite::Result<Option<CachedNextRank>> {
        let Some(raw) = self.get_meta("next_rank")? else {
            return Ok(None);
        };
        Ok(serde_json::from_str(&raw).ok())
    }

    pub fn save_next_rank(&self, value: &CachedNextRank) -> rusqlite::Result<()> {
        if let Ok(raw) = serde_json::to_string(value) {
            self.set_meta("next_rank", &raw)?;
        }
        Ok(())
    }

    /// Load cached local stats & known filenames (rebuilding once if cache version is older).
    pub fn load_local_stats_cache(
        &self,
    ) -> rusqlite::Result<(HashMap<String, LocalStatRecord>, HashSet<String>)> {
        let version_ok = self
            .get_meta("local_stats_version")?
            .and_then(|s| s.parse::<i64>().ok())
            == Some(LOCAL_STATS_CACHE_VERSION);
        if !version_ok {
            self.clear_local_stats_cache()?;
            return Ok((HashMap::new(), HashSet::new()));
        }

        let conn = self.connect()?;
        let mut records = HashMap::new();
        {
            let mut stmt = conn.prepare(
                "SELECT scenario_name, count, last_played, recent_scores_json, trend,
                        runs_since_recent_pb, best_score, best_score_file,
                        runs_since_pb, pb_observations, recent_sample_count,
                        recent_durations_json, recent_median_score, aborted_count
                 FROM local_stats",
            )?;
            let rows = stmt.query_map([], |r| {
                let recent_json: String = r.get(3)?;
                let recent_scores: Vec<(String, f64)> =
                    serde_json::from_str(&recent_json).unwrap_or_default();
                let durations_json: String = r.get(11)?;
                let recent_durations: Vec<f64> =
                    serde_json::from_str(&durations_json).unwrap_or_default();
                Ok(LocalStatRecord {
                    scenario_name: r.get(0)?,
                    count: r.get::<_, i64>(1)?.max(0) as u32,
                    last_played: r.get(2)?,
                    recent_scores,
                    trend: r.get(4)?,
                    runs_since_recent_pb: r.get::<_, i64>(5)?.max(0) as u32,
                    best_score: r.get(6)?,
                    best_score_file: r.get(7)?,
                    runs_since_pb: r.get::<_, i64>(8)?.max(0) as u32,
                    pb_observations: r.get::<_, i64>(9)?.max(0) as u32,
                    recent_sample_count: r.get::<_, i64>(10)?.max(0) as u32,
                    recent_durations,
                    recent_median_score: r.get(12)?,
                    aborted_count: r.get::<_, i64>(13)?.max(0) as u32,
                })
            })?;
            for r in rows {
                let rec = r?;
                records.insert(rec.scenario_name.clone(), rec);
            }
        }

        let mut known_files = HashSet::new();
        {
            let mut stmt = conn.prepare("SELECT filename FROM known_stat_files")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for r in rows {
                known_files.insert(r?);
            }
        }

        Ok((records, known_files))
    }

    pub fn clear_local_stats_cache(&self) -> rusqlite::Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM local_stats", [])?;
        tx.execute("DELETE FROM known_stat_files", [])?;
        tx.execute("DELETE FROM run_history", [])?;
        tx.execute(
            "INSERT INTO meta(key, value) VALUES ('local_stats_version', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [LOCAL_STATS_CACHE_VERSION.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn save_local_stats_delta(
        &self,
        records: &[LocalStatRecord],
        new_files: &[String],
    ) -> rusqlite::Result<()> {
        self.save_local_stats_delta_with_runs(records, new_files, &[])
    }

    pub fn save_local_stats_delta_with_runs(
        &self,
        records: &[LocalStatRecord],
        new_files: &[String],
        new_runs: &[RunHistoryRow],
    ) -> rusqlite::Result<()> {
        if records.is_empty() && new_files.is_empty() && new_runs.is_empty() {
            return Ok(());
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO local_stats(
                    scenario_name, count, last_played, recent_scores_json, trend,
                    runs_since_recent_pb, best_score, best_score_file,
                    runs_since_pb, pb_observations, recent_sample_count,
                    recent_durations_json, recent_median_score, aborted_count
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                 ON CONFLICT(scenario_name) DO UPDATE SET
                    count = excluded.count,
                    last_played = excluded.last_played,
                    recent_scores_json = excluded.recent_scores_json,
                    trend = excluded.trend,
                    runs_since_recent_pb = excluded.runs_since_recent_pb,
                    best_score = excluded.best_score,
                    best_score_file = excluded.best_score_file,
                    runs_since_pb = excluded.runs_since_pb,
                    pb_observations = excluded.pb_observations,
                    recent_sample_count = excluded.recent_sample_count,
                    recent_durations_json = excluded.recent_durations_json,
                    recent_median_score = excluded.recent_median_score,
                    aborted_count = excluded.aborted_count",
            )?;
            for rec in records {
                let recent_json =
                    serde_json::to_string(&rec.recent_scores).unwrap_or_else(|_| "[]".to_string());
                let durations_json = serde_json::to_string(&rec.recent_durations)
                    .unwrap_or_else(|_| "[]".to_string());
                stmt.execute(params![
                    rec.scenario_name,
                    rec.count as i64,
                    rec.last_played,
                    recent_json,
                    rec.trend,
                    rec.runs_since_recent_pb as i64,
                    rec.best_score,
                    rec.best_score_file,
                    rec.runs_since_pb as i64,
                    rec.pb_observations as i64,
                    rec.recent_sample_count as i64,
                    durations_json,
                    rec.recent_median_score,
                    rec.aborted_count as i64,
                ])?;
            }
        }
        {
            let mut stmt =
                tx.prepare("INSERT OR IGNORE INTO known_stat_files(filename) VALUES (?1)")?;
            for fname in new_files {
                stmt.execute([fname])?;
            }
        }
        if !new_runs.is_empty() {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO run_history(
                    filename, scenario_name, played_at, score,
                    duration_secs, time_remaining_secs, kills, shots, hits, accuracy,
                    pause_count, pause_duration_secs, is_pb, is_aborted
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            )?;
            for run in new_runs {
                stmt.execute(params![
                    run.filename,
                    run.scenario_name,
                    run.played_at,
                    run.score,
                    run.duration_secs,
                    run.time_remaining_secs,
                    run.kills.map(i64::from),
                    run.shots.map(i64::from),
                    run.hits.map(i64::from),
                    run.accuracy,
                    run.pause_count.map(i64::from),
                    run.pause_duration_secs,
                    i64::from(run.is_pb),
                    i64::from(run.is_aborted),
                ])?;
            }
        }
        tx.execute(
            "INSERT INTO meta(key, value) VALUES ('local_stats_version', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [LOCAL_STATS_CACHE_VERSION.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Merge imported history rows (`lid -> packed Option<u32>` sentinel `u32::MAX` = None)
    /// into `history_series`, prune to the newest 168 valid samples, and update precomputed
    /// `popularity_trend` / `new_entries_24h` on `scenarios`.
    pub fn merge_history_rows(
        &self,
        incoming_timestamps: &[String],
        staged_rows: &[(String, Vec<Option<u32>>)],
        now_utc: Option<NaiveDateTime>,
    ) -> rusqlite::Result<usize> {
        let mut conn = self.connect()?;
        let now = now_utc.unwrap_or_else(|| Utc::now().naive_utc());
        let cutoff = now + chrono::Duration::hours(1);

        // Deduplicate incoming timestamps preserving first occurrence (matches Python setdefault).
        let mut valid_in_indices: Vec<usize> = Vec::with_capacity(incoming_timestamps.len());
        let mut seen_in: HashSet<&str> = HashSet::new();
        for (idx, ts) in incoming_timestamps.iter().enumerate() {
            if seen_in.insert(ts.as_str())
                && parse_iso_dt(ts).is_some_and(|dt| dt <= cutoff)
            {
                valid_in_indices.push(idx);
            }
        }

        // Load existing timelines.
        let mut timelines: HashMap<i64, Vec<String>> = HashMap::new();
        let mut timeline_to_tid: HashMap<Vec<String>, i64> = HashMap::new();
        {
            let mut stmt =
                conn.prepare("SELECT tid, timestamps_json FROM history_timelines")?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
            for r in rows {
                let (tid, json_str) = r?;
                if let Ok(ts) = serde_json::from_str::<Vec<String>>(&json_str) {
                    timeline_to_tid.insert(ts.clone(), tid);
                    timelines.insert(tid, ts);
                }
            }
        }

        let tx = conn.transaction()?;
        let mut merged_points = 0usize;

        for (lid, incoming_counts) in staged_rows {
            let existing: Option<(i64, Vec<u8>)> = tx
                .query_row(
                    "SELECT tid, counts_u32 FROM history_series WHERE lid = ?1",
                    [lid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;

            // Fast path when scenario has no existing history and all incoming samples are non-None.
            if existing.is_none()
                && !valid_in_indices.is_empty()
                && valid_in_indices
                    .iter()
                    .all(|&i| incoming_counts.get(i).copied().flatten().is_some())
            {
                let mut pairs: Vec<(String, u32)> = valid_in_indices
                    .iter()
                    .map(|&i| {
                        (
                            incoming_timestamps[i].clone(),
                            incoming_counts[i].unwrap_or(0),
                        )
                    })
                    .collect();
                prune_pairs_in_place(&mut pairs, cutoff, MAX_HISTORY_POINTS);
                merged_points += pairs.len();
                let ts_vec: Vec<String> = pairs.iter().map(|(t, _)| t.clone()).collect();
                let blob = pack_u32_counts(pairs.iter().map(|(_, c)| *c));
                let tid = get_or_create_tid(&tx, &mut timelines, &mut timeline_to_tid, ts_vec)?;
                tx.execute(
                    "INSERT OR REPLACE INTO history_series(lid, tid, counts_u32) VALUES (?1, ?2, ?3)",
                    params![lid, tid, blob],
                )?;
                continue;
            }

            // General merge path preserving existing timestamps and first non-null incoming sample.
            let mut map: Vec<(String, u32)> = Vec::new();
            let mut seen_keys: HashSet<String> = HashSet::new();
            if let Some((old_tid, ref old_blob)) = existing
                && let Some(old_ts) = timelines.get(&old_tid)
            {
                let old_counts = unpack_u32_counts(old_blob);
                for (ts, cnt) in old_ts.iter().zip(old_counts) {
                    if seen_keys.insert(ts.clone()) {
                        map.push((ts.clone(), cnt));
                    }
                }
            }

            let mut added = 0usize;
            for (idx, ts) in incoming_timestamps.iter().enumerate() {
                if let Some(Some(cnt)) = incoming_counts.get(idx).copied()
                    && !seen_keys.contains(ts)
                {
                    seen_keys.insert(ts.clone());
                    map.push((ts.clone(), cnt));
                    added += 1;
                }
            }

            if added == 0 && existing.is_some() {
                continue;
            }

            prune_pairs_in_place(&mut map, cutoff, MAX_HISTORY_POINTS);
            merged_points += added;
            if map.is_empty() {
                continue;
            }
            let ts_vec: Vec<String> = map.iter().map(|(t, _)| t.clone()).collect();
            let blob = pack_u32_counts(map.iter().map(|(_, c)| *c));
            let tid = get_or_create_tid(&tx, &mut timelines, &mut timeline_to_tid, ts_vec)?;
            tx.execute(
                "INSERT OR REPLACE INTO history_series(lid, tid, counts_u32) VALUES (?1, ?2, ?3)",
                params![lid, tid, blob],
            )?;
        }

        // Garbage-collect unreferenced timelines.
        tx.execute(
            "DELETE FROM history_timelines WHERE tid NOT IN (SELECT DISTINCT tid FROM history_series)",
            [],
        )?;
        tx.commit()?;

        self.recompute_popularity_metrics()?;
        Ok(merged_points)
    }

    /// Record the current hourly entry counts for scenarios passing `min_entries`,
    /// pruning to 168 points and updating precomputed popularity metrics.
    pub fn record_history_points(
        &self,
        scenarios: &[(String, i64)],
        now_utc: Option<NaiveDateTime>,
    ) -> rusqlite::Result<()> {
        if scenarios.is_empty() {
            return Ok(());
        }
        let mut conn = self.connect()?;
        let now = now_utc.unwrap_or_else(|| Utc::now().naive_utc());
        let cutoff = now + chrono::Duration::hours(1);
        let now_str = now.format("%Y-%m-%dT%H:%M:%S").to_string();

        let mut timelines: HashMap<i64, Vec<String>> = HashMap::new();
        let mut timeline_to_tid: HashMap<Vec<String>, i64> = HashMap::new();
        {
            let mut stmt =
                conn.prepare("SELECT tid, timestamps_json FROM history_timelines")?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
            for r in rows {
                let (tid, json_str) = r?;
                if let Ok(ts) = serde_json::from_str::<Vec<String>>(&json_str) {
                    timeline_to_tid.insert(ts.clone(), tid);
                    timelines.insert(tid, ts);
                }
            }
        }

        let tx = conn.transaction()?;
        let mut any_changed = false;

        {
            let mut lookup_stmt =
                tx.prepare("SELECT tid, counts_u32 FROM history_series WHERE lid = ?1")?;
            let mut upsert_stmt = tx.prepare(
                "INSERT OR REPLACE INTO history_series(lid, tid, counts_u32) VALUES (?1, ?2, ?3)",
            )?;

            for (lid, entries_i64) in scenarios {
                let entries = (*entries_i64).clamp(0, u32::MAX as i64) as u32;
                let existing: Option<(i64, Vec<u8>)> = lookup_stmt
                    .query_row([lid], |r| Ok((r.get(0)?, r.get(1)?)))
                    .optional()?;

                let mut pairs: Vec<(String, u32)> = Vec::new();
                if let Some((old_tid, ref old_blob)) = existing
                    && let Some(old_ts) = timelines.get(&old_tid)
                {
                    let old_counts = unpack_u32_counts(old_blob);
                    for (ts, cnt) in old_ts.iter().zip(old_counts) {
                        pairs.push((ts.clone(), cnt));
                    }
                }

                let before_len = pairs.len();
                prune_pairs_in_place(&mut pairs, cutoff, MAX_HISTORY_POINTS);
                let pruned = pairs.len() != before_len;

                let mut updated_within_hour = false;
                if let Some((latest_idx, _)) =
                    pairs.iter().enumerate().max_by(|a, b| a.1.0.cmp(&b.1.0))
                    && let Some(latest_dt) = parse_iso_dt(&pairs[latest_idx].0)
                    && (now - latest_dt).num_seconds() < 3600
                {
                    if pairs[latest_idx].1 == entries && !pruned {
                        continue;
                    }
                    pairs[latest_idx].1 = entries;
                    updated_within_hour = true;
                }

                if !updated_within_hour {
                    pairs.push((now_str.clone(), entries));
                    prune_pairs_in_place(&mut pairs, cutoff, MAX_HISTORY_POINTS);
                }

                any_changed = true;
                let ts_vec: Vec<String> = pairs.iter().map(|(t, _)| t.clone()).collect();
                let blob = pack_u32_counts(pairs.iter().map(|(_, c)| *c));
                let tid = get_or_create_tid(&tx, &mut timelines, &mut timeline_to_tid, ts_vec)?;
                upsert_stmt.execute(params![lid, tid, blob])?;
            }
        }

        if any_changed {
            tx.execute(
                "DELETE FROM history_timelines WHERE tid NOT IN (SELECT DISTINCT tid FROM history_series)",
                [],
            )?;
            tx.commit()?;
            self.recompute_popularity_metrics()?;
        } else {
            tx.commit()?;
        }
        Ok(())
    }

    /// Recompute `(popularity_trend, new_entries_24h)` across `scenarios` using shared timeline plans.
    pub fn recompute_popularity_metrics(&self) -> rusqlite::Result<()> {
        let mut conn = self.connect()?;

        // Compute one TimelineMetricsPlan per shared axis.
        let mut plans: HashMap<i64, Option<TimelineMetricsPlan>> = HashMap::new();
        {
            let mut stmt = conn.prepare("SELECT tid, timestamps_json FROM history_timelines")?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
            for r in rows {
                let (tid, json_str) = r?;
                let plan = serde_json::from_str::<Vec<String>>(&json_str)
                    .ok()
                    .and_then(|ts| TimelineMetricsPlan::from_timestamps(&ts));
                plans.insert(tid, plan);
            }
        }

        // Stream series rows and compute updates without holding blobs in memory.
        let mut updates: Vec<(String, f64, i64)> = Vec::new();
        {
            let mut stmt = conn.prepare("SELECT lid, tid, counts_u32 FROM history_series")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                ))
            })?;
            for r in rows {
                let (lid, tid, blob) = r?;
                if let Some(Some(plan)) = plans.get(&tid) {
                    let counts = unpack_u32_counts(&blob);
                    let (trend, new_24h) = plan.evaluate(&counts);
                    updates.push((lid, trend, new_24h));
                }
            }
        }

        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "UPDATE scenarios SET popularity_trend = ?2, new_entries_24h = ?3 WHERE lid = ?1",
            )?;
            for (lid, trend, new_24h) in updates {
                stmt.execute(params![lid, trend, new_24h])?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}

fn get_or_create_tid(
    tx: &rusqlite::Transaction<'_>,
    timelines: &mut HashMap<i64, Vec<String>>,
    timeline_to_tid: &mut HashMap<Vec<String>, i64>,
    ts: Vec<String>,
) -> rusqlite::Result<i64> {
    if let Some(&tid) = timeline_to_tid.get(&ts) {
        return Ok(tid);
    }
    let json_str = serde_json::to_string(&ts).unwrap_or_else(|_| "[]".to_string());
    tx.execute(
        "INSERT OR IGNORE INTO history_timelines(timestamps_json) VALUES (?1)",
        [&json_str],
    )?;
    let tid: i64 = tx.query_row(
        "SELECT tid FROM history_timelines WHERE timestamps_json = ?1",
        [&json_str],
        |r| r.get(0),
    )?;
    timelines.insert(tid, ts.clone());
    timeline_to_tid.insert(ts, tid);
    Ok(tid)
}

pub fn pack_u32_counts(counts: impl IntoIterator<Item = u32>) -> Vec<u8> {
    let iter = counts.into_iter();
    let (lower, _) = iter.size_hint();
    let mut out = Vec::with_capacity(lower * 4);
    for c in iter {
        out.extend_from_slice(&c.to_le_bytes());
    }
    out
}

pub fn unpack_u32_counts(blob: &[u8]) -> Vec<u32> {
    blob.as_chunks::<4>()
        .0
        .iter()
        .map(|&chunk| u32::from_le_bytes(chunk))
        .collect()
}

fn prune_pairs_in_place(pairs: &mut Vec<(String, u32)>, cutoff: NaiveDateTime, limit: usize) {
    let mut valid: Vec<(NaiveDateTime, usize)> = pairs
        .iter()
        .enumerate()
        .filter_map(|(i, (ts, _))| {
            let dt = parse_iso_dt(ts)?;
            (dt <= cutoff).then_some((dt, i))
        })
        .collect();

    if valid.len() > limit {
        valid.sort_by_key(|(dt, _)| *dt);
        valid.drain(0..valid.len() - limit);
    }
    let keep: HashSet<usize> = valid.into_iter().map(|(_, i)| i).collect();
    let mut idx = 0usize;
    pairs.retain(|_| {
        let ok = keep.contains(&idx);
        idx += 1;
        ok
    });
}

fn map_score_event_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ScoreEventRecord> {
    Ok(ScoreEventRecord {
        recorded_at: r.get(0)?,
        lid: r.get(1)?,
        scenario_name: r.get(2)?,
        trigger: r.get(3)?,
        entries_before: r.get(4)?,
        entries_after: r.get(5)?,
        rank_before: r.get(6)?,
        rank_after: r.get(7)?,
        score_before: r.get(8)?,
        score_after: r.get(9)?,
        climb_points_delta: r.get(10)?,
        net_points_delta: r.get(11)?,
        potential_before: r.get(12)?,
        expected_pct_before: r.get(13)?,
        recent_runs_count: r.get::<_, i64>(14)?.max(0) as u32,
        recent_duration_secs: r.get(15)?,
    })
}

fn scores_str_equivalent(a: &str, b: &str) -> bool {
    let at = a.trim();
    let bt = b.trim();
    if at == bt {
        return true;
    }
    let clean = |s: &str| {
        s.replace(',', "")
            .trim()
            .trim_end_matches('%')
            .parse::<f64>()
            .ok()
    };
    if let (Some(fa), Some(fb)) = (clean(at), clean(bt))
        && fa.is_finite()
        && fb.is_finite()
    {
        return (fa - fb).abs() <= 1e-6;
    }
    false
}
