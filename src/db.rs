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
use crate::stats::LocalStatRecord;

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
                last_score TEXT NOT NULL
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
                recent_sample_count INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS known_stat_files (
                filename TEXT PRIMARY KEY
            );

            CREATE TABLE IF NOT EXISTS meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            "#,
        )?;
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
            "SELECT COALESCE(SUM(s.entries - sc.user_rank), 0)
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

    /// Clear all `score_checks` rows (e.g. when forcing a clean resweep).
    pub fn clear_score_checks(&self) -> rusqlite::Result<()> {
        let conn = self.connect()?;
        conn.execute("DELETE FROM score_checks", [])?;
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

    /// Atomically replace cached `/user/scenario/total-play` discovery results.
    pub fn replace_user_played_lids(
        &self,
        total: Option<usize>,
        items: &[(String, String)],
    ) -> rusqlite::Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM user_played_lids", [])?;
        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO user_played_lids(lid, last_score) VALUES (?1, ?2)",
            )?;
            for (lid, score) in items {
                stmt.execute(params![lid, score])?;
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
        if batch.is_empty() {
            return Ok(());
        }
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
            let mut check_upsert = tx.prepare(
                "INSERT INTO score_checks(lid, checked_at, checked_entries, has_scores)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(lid) DO UPDATE SET
                    checked_at = excluded.checked_at,
                    checked_entries = excluded.checked_entries,
                    has_scores = excluded.has_scores",
            )?;
            for (lid, entries, user, friends, checked_at) in batch {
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
            }
        }
        tx.commit()?;
        Ok(())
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
                        runs_since_pb, pb_observations, recent_sample_count
                 FROM local_stats",
            )?;
            let rows = stmt.query_map([], |r| {
                let recent_json: String = r.get(3)?;
                let recent_scores: Vec<(String, f64)> =
                    serde_json::from_str(&recent_json).unwrap_or_default();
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
        if records.is_empty() && new_files.is_empty() {
            return Ok(());
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO local_stats(
                    scenario_name, count, last_played, recent_scores_json, trend,
                    runs_since_recent_pb, best_score, best_score_file,
                    runs_since_pb, pb_observations, recent_sample_count
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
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
                    recent_sample_count = excluded.recent_sample_count",
            )?;
            for rec in records {
                let recent_json =
                    serde_json::to_string(&rec.recent_scores).unwrap_or_else(|_| "[]".to_string());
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
