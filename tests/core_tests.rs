//! Headless unit and integration tests for KovaaK's Scenario Tracker (Rust core).
//!
//! Every filesystem test uses isolated `tempfile::TempDir` directories and never touches
//! production files under `data/`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::NaiveDateTime;
use flate2::Compression;
use flate2::write::GzEncoder;
use serde_json::json;
use tempfile::TempDir;

use kovaaks_tracker::api::{
    ApiError, is_scenario_downloaded, parse_leaderboard_entries, stream_history_reader_to_db,
    stream_scenarios_reader_to_db,
};
use kovaaks_tracker::config::{AppConfig, load_config, save_config};
use kovaaks_tracker::constants::LAUNCH_MARKER;
use kovaaks_tracker::db::{CacheDb, CachedNextRank, FriendScore, ScenarioRecord, ScoreRecord, UserScore};
use kovaaks_tracker::logging::trim_log_file;
use kovaaks_tracker::paths::{existing_data_path, migrate_legacy_file};
use kovaaks_tracker::rate_limit::{RequestPacer, parse_retry_after};
use kovaaks_tracker::scoring::{
    NaturalSortKey, PotentialStatsInput, calculate_global_points, calculate_potential_score,
    calculate_rank_percentile, clean_aim_type, competition_multiplier, estimate_fetch_count,
    estimate_matching_count, format_with_commas, normalize_scenario_name, parse_iso_dt,
    parse_popularity_metrics,
};
use kovaaks_tracker::stats::{parse_local_stats_incremental, parse_stats_filename, run_order};
use kovaaks_tracker::table::{
    FilterState, build_table_rows, compute_auto_hidden_columns, compute_filtered_point_totals,
    compute_next_rank_breakdown, filter_and_sort_indices,
};

// ---------------------------------------------------------------------------
// Scoring, percentiles, potential & sorting
// ---------------------------------------------------------------------------

#[test]
fn test_clean_aim_type_classification() {
    assert_eq!(clean_aim_type(Some("Tracking"), "Anything"), "Tracking");
    assert_eq!(clean_aim_type(Some("Static Clicking"), "Foo"), "Clicking");
    assert_eq!(clean_aim_type(Some("TS"), "Foo"), "Target Switching");
    assert_eq!(clean_aim_type(None, "Close Long Strafes"), "Tracking");
    assert_eq!(clean_aim_type(None, "1wall6targets TE"), "Clicking");
    assert_eq!(clean_aim_type(None, "kinTS NR"), "Target Switching");
    assert_eq!(clean_aim_type(Some("Other"), "Random"), "Other");
    assert_eq!(clean_aim_type(None, "Random"), "Other / Unknown");
}

#[test]
fn test_rank_percentile_and_global_points() {
    assert_eq!(calculate_rank_percentile(0, 100), None);
    assert_eq!(calculate_rank_percentile(101, 100), None);
    assert_eq!(calculate_rank_percentile(1, 0), None);
    let pct = calculate_rank_percentile(10, 100).unwrap();
    assert!((pct - 90.0).abs() < 1e-9);

    let pts = calculate_global_points([
        ("1", 1000, Some(100)), // 900
        ("1", 1000, Some(100)), // duplicate ignored
        ("2", 500, Some(501)),  // invalid rank ignored
        ("3", 500, None),       // unplayed ignored
        ("4", 200, Some(1)),    // 199
    ]);
    assert_eq!(pts, 1099);
}

#[test]
fn test_potential_score_invariants() {
    // Rank 1 has zero headroom.
    assert_eq!(calculate_potential_score(Some(1), 10_000, None, Some(99.0)), 0);
    // Invalid ranks return 0.
    assert_eq!(calculate_potential_score(Some(0), 10_000, None, Some(50.0)), 0);
    assert_eq!(calculate_potential_score(Some(10_001), 10_000, None, Some(50.0)), 0);

    // Unplayed scenario at 80% expected percentile on 10,000 entries -> target rank 2000 -> 8000 pts.
    let unplayed = calculate_potential_score(None, 10_000, None, Some(80.0));
    assert_eq!(unplayed, 8000);

    // Already above target retains 10% remaining headroom stretch.
    let above_target = calculate_potential_score(Some(100), 10_000, None, Some(80.0));
    assert_eq!(above_target, 10);

    // Near-top ranks (2..10) keep minimum 1 so stretch opportunities stay visible.
    assert_eq!(calculate_potential_score(Some(2), 10_000, None, Some(50.0)), 1);

    // Plateau penalty reduces priority beyond 20 runs without PB, up to 25%.
    let fresh = calculate_potential_score(Some(2000), 10_000, None, Some(90.0));
    let plateaued = calculate_potential_score(
        Some(2000),
        10_000,
        Some(PotentialStatsInput {
            pb_observations: 100,
            runs_since_pb: 80,
            recent_sample_count: 10,
            trend: 1.0,
        }),
        Some(90.0),
    );
    assert!(plateaued < fresh);
    assert!(plateaued >= (fresh as f64 * 0.74) as i64);

    // Active learning trend requires >= 5 samples; <= 4 stays neutral.
    let sparse = calculate_potential_score(
        Some(2000),
        10_000,
        Some(PotentialStatsInput {
            pb_observations: 4,
            runs_since_pb: 0,
            recent_sample_count: 4,
            trend: 1.5,
        }),
        Some(90.0),
    );
    assert_eq!(sparse, fresh);

    let improving = calculate_potential_score(
        Some(2000),
        10_000,
        Some(PotentialStatsInput {
            pb_observations: 10,
            runs_since_pb: 0,
            recent_sample_count: 10,
            trend: 1.5, // clamped to 1.1 -> +10%
        }),
        Some(90.0),
    );
    assert_eq!(improving, (fresh as f64 * 1.1).round() as i64);
}

#[test]
fn test_popularity_metrics_and_iso_parsing() {
    assert!(parse_iso_dt("2026-10-01T12:00:00Z").is_some());
    assert!(parse_iso_dt("2026-10-01").is_some());
    assert!(parse_iso_dt("not-a-date").is_none());

    // Span < 30 minutes returns (0.0, 0).
    let short_ts = vec![
        "2026-10-01T12:00:00".to_string(),
        "2026-10-01T12:15:00".to_string(),
    ];
    assert_eq!(parse_popularity_metrics(&short_ts, &[100, 200]), (0.0, 0));

    // Exact 48-hour span with +200/day and +150 in last 24h.
    let ts = vec![
        "2026-10-01T00:00:00".to_string(),
        "2026-10-02T00:00:00".to_string(),
        "2026-10-03T00:00:00".to_string(),
    ];
    let (trend, new_24h) = parse_popularity_metrics(&ts, &[1000, 1250, 1400]);
    assert!((trend - 200.0).abs() < 1e-6);
    assert_eq!(new_24h, 150);
    assert!(competition_multiplier(trend) > 1.0);
}

#[test]
fn test_natural_sort_key_empty_always_last() {
    let vals = ["", "100", "20", "+5.5%", "95.2%", "Beta", "alpha"];
    let mut asc: Vec<&str> = vals.to_vec();
    asc.sort_by(|a, b| NaturalSortKey::parse(a).cmp_directional(&NaturalSortKey::parse(b), true));
    assert_eq!(asc, vec!["+5.5%", "20", "95.2%", "100", "alpha", "Beta", ""]);

    let mut desc: Vec<&str> = vals.to_vec();
    desc.sort_by(|a, b| NaturalSortKey::parse(a).cmp_directional(&NaturalSortKey::parse(b), false));
    assert_eq!(desc, vec!["Beta", "alpha", "100", "95.2%", "20", "+5.5%", ""]);
}

#[test]
fn test_estimation_and_formatting() {
    assert_eq!(format_with_commas(0), "0");
    assert_eq!(format_with_commas(1_234_567), "1,234,567");
    assert_eq!(format_with_commas(-42_000), "-42,000");
    assert_eq!(normalize_scenario_name("1wall 6targets small!"), "1wall6targetssmall");
    assert!(estimate_fetch_count(1000) > 0.0);
    assert!(estimate_matching_count(1000) > 0.0);
}

// ---------------------------------------------------------------------------
// Config, paths & log trimming
// ---------------------------------------------------------------------------

#[test]
fn test_config_flexible_loading_and_password_stripping() {
    let dir = TempDir::new().unwrap();
    let data_dir = dir.path().join("data");
    fs::create_dir_all(&data_dir).unwrap();

    // Simulate legacy config with string min_entries, plaintext password, and extra unknown key.
    let cfg_path = data_dir.join("config.json");
    fs::write(
        &cfg_path,
        r#"{
            "username": "naxeron",
            "password": "secret-legacy-password",
            "min_entries": "250",
            "refresh_interval": "4",
            "custom_flag": true
        }"#,
    )
    .unwrap();

    let loaded = load_config(&data_dir);
    assert_eq!(loaded.config.username, "naxeron");
    assert_eq!(loaded.config.min_entries, 250);
    assert_eq!(loaded.config.refresh_interval, 4);
    assert_eq!(
        loaded.legacy_password.as_deref(),
        Some("secret-legacy-password")
    );
    assert_eq!(loaded.config.extra.get("custom_flag"), Some(&json!(true)));

    // Saving must never write back the password key.
    save_config(&loaded.path, &loaded.config).unwrap();
    let saved_raw = fs::read_to_string(&cfg_path).unwrap();
    assert!(!saved_raw.contains("secret-legacy-password"));
    assert!(!saved_raw.contains("\"password\""));
    assert!(saved_raw.contains("\"custom_flag\": true"));

    // Round-trip default config
    let cfg = AppConfig {
        username: "tester".to_string(),
        hidden_scenarios: vec!["10".to_string()],
        ..Default::default()
    };
    save_config(&cfg_path, &cfg).unwrap();
    let reloaded = load_config(&data_dir);
    assert_eq!(reloaded.config.username, "tester");
    assert!(reloaded.config.hidden_set().contains("10"));
}

#[test]
fn test_legacy_path_migration_and_log_trimming() {
    let dir = TempDir::new().unwrap();
    let root_cfg = dir.path().join("config.json");
    let data_cfg = dir.path().join("data").join("config.json");
    fs::write(&root_cfg, r#"{"username":"migrated"}"#).unwrap();

    assert_eq!(existing_data_path(&data_cfg), root_cfg);
    migrate_legacy_file(&root_cfg, &data_cfg).unwrap();
    assert!(!root_cfg.exists());
    assert!(data_cfg.exists());

    // Cargo target/{debug,release} executables resolve to `<repo>/data`.
    let fake_repo = dir.path().join("repo");
    let fake_release = fake_repo.join("target").join("release");
    fs::create_dir_all(&fake_release).unwrap();
    fs::write(fake_repo.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
    assert_eq!(
        kovaaks_tracker::paths::cargo_workspace_data_dir(&fake_release),
        Some(fake_repo.join("data"))
    );

    // Log trimming keeps only last 2 launch sessions.
    let log_path = dir.path().join("kovaaks.log");
    let content = format!(
        "2026-01-01 {LAUNCH_MARKER}\nsession1\n2026-01-02 {LAUNCH_MARKER}\nsession2\n2026-01-03 {LAUNCH_MARKER}\nsession3\n"
    );
    fs::write(&log_path, content).unwrap();
    trim_log_file(&log_path, 2);
    let trimmed = fs::read_to_string(&log_path).unwrap();
    assert!(!trimmed.contains("session1"));
    assert!(trimmed.contains("session2"));
    assert!(trimmed.contains("session3"));
}

// ---------------------------------------------------------------------------
// Rate limiter
// ---------------------------------------------------------------------------

#[test]
fn test_retry_after_and_pacer_cancellation() {
    assert_eq!(parse_retry_after(Some("15"), None), Some(15.0));
    assert_eq!(parse_retry_after(Some("2.5"), None), Some(2.5));
    assert_eq!(parse_retry_after(Some("-3"), None), None);
    assert_eq!(parse_retry_after(Some("bogus"), None), None);
    // HTTP-date in RFC 2822 format.
    let future = parse_retry_after(
        Some("Thu, 01 Jan 2026 00:01:00 GMT"),
        Some(1_767_225_600.0), // 2026-01-01T00:00:00Z
    );
    assert_eq!(future, Some(60.0));

    let pacer = RequestPacer::new(0.25, 15.0, 4.0);
    assert!(pacer.wait(Some(&|| false)));
    assert!(!pacer.wait(Some(&|| true)));
}

// ---------------------------------------------------------------------------
// Local CSV stats parsing
// ---------------------------------------------------------------------------

#[test]
fn test_incremental_local_stats_pb_recount_and_incomplete_retry() {
    let dir = TempDir::new().unwrap();
    let stats_dir = dir.path();

    assert!(parse_stats_filename("1w6ts - Challenge - 2026.10.01-12.00.00 Stats.csv").is_some());
    assert!(
        run_order("1w6ts - Challenge - 2026.10.01-12.00.00 Stats.csv")
            < run_order("1w6ts - Challenge - 2026.10.01-12.05.00 Stats.csv")
    );

    // Run 1 (score 100) and Run 2 (incomplete/empty CSV that must be skipped & retried).
    let f1 = "Pasu - Challenge - 2026.10.01-12.00.00 Stats.csv";
    let f2 = "Pasu - Challenge - 2026.10.01-12.10.00 Stats.csv";
    fs::write(stats_dir.join(f1), "Kills:,10\nScore:,100.0\n").unwrap();
    fs::write(stats_dir.join(f2), "Kills:,12\n").unwrap(); // no Score line yet

    let mut cached = HashMap::new();
    let mut known = HashSet::new();
    let now = NaiveDateTime::parse_from_str("2026-10-01T15:00:00", "%Y-%m-%dT%H:%M:%S").unwrap();

    let u1 = parse_local_stats_incremental(stats_dir, &mut cached, &mut known, Some(now));
    assert_eq!(u1.stats["Pasu"].count, 1);
    assert_eq!(u1.stats["Pasu"].runs_today, 1);
    assert_eq!(u1.stats["Pasu"].best_score, Some(100.0));
    assert!(known.contains(f1));
    assert!(!known.contains(f2)); // left pending!

    // Finish writing f2 (score 90) and add an older higher PB file f0 (score 150) arriving late.
    fs::write(stats_dir.join(f2), "Score:,90.0\n").unwrap();
    let f0 = "Pasu - Challenge - 2026.09.25-10.00.00 Stats.csv";
    fs::write(stats_dir.join(f0), "Score:,150.0\n").unwrap();

    let u2 = parse_local_stats_incremental(stats_dir, &mut cached, &mut known, Some(now));
    assert_eq!(u2.stats["Pasu"].count, 3);
    assert_eq!(u2.stats["Pasu"].best_score, Some(150.0));
    assert_eq!(u2.stats["Pasu"].pb_observations, 3);
    // Both f1 and f2 occurred after f0, so runs_since_pb must be recounted to 2!
    assert_eq!(u2.stats["Pasu"].runs_since_pb, 2);
    // Only f1 and f2 are within 24h of `now`.
    assert_eq!(u2.stats["Pasu"].runs_today, 2);
}

// ---------------------------------------------------------------------------
// SQLite cache & streaming dataset import
// ---------------------------------------------------------------------------

#[test]
fn test_streaming_scenarios_and_history_into_sqlite() {
    let dir = TempDir::new().unwrap();
    let db = CacheDb::open_at(dir.path().join("cache.sqlite")).unwrap();
    let cancel = AtomicBool::new(false);

    // 1. Stream raw KovaaKs scenarios JSON (including unused fields like description/authors/topScore).
    let scenarios_json = json!([
        {
            "leaderboardId": 100,
            "scenarioName": "1wall6targets TE",
            "rank": 1,
            "counts": {"entries": 50000, "plays": 999999},
            "scenario": {"aimType": "Clicking", "authors": ["AuthorA"], "description": "Long unused text"},
            "topScore": {"score": 250}
        },
        {
            "leaderboardId": 200,
            "scenarioName": "Niche Low Entry",
            "rank": 2,
            "counts": {"entries": 50, "plays": 100},
            "scenario": {"aimType": "Tracking", "authors": [""], "description": ""},
            "topScore": {"score": 10}
        }
    ]);
    let mut gz_buf = Vec::new();
    {
        let mut enc = GzEncoder::new(&mut gz_buf, Compression::default());
        enc.write_all(scenarios_json.to_string().as_bytes()).unwrap();
        enc.finish().unwrap();
    }
    let decoder = flate2::read::GzDecoder::new(&gz_buf[..]);
    let count = stream_scenarios_reader_to_db(decoder, &db, &cancel).unwrap();
    assert_eq!(count, 2);

    // 2. Stream history JSON where "history" precedes "timestamps", with nulls & duplicates.
    let history_json = json!({
        "history": {
            "100": [49000, 49500, 99999, null, 50000],
            "200": [40, 45, 999, null, 50]
        },
        "timestamps": [
            "2026-09-29T00:00:00",
            "2026-09-30T00:00:00",
            "2026-09-30T00:00:00",
            "2026-09-30T12:00:00",
            "2026-10-01T00:00:00"
        ]
    });
    let mut h_gz = Vec::new();
    {
        let mut enc = GzEncoder::new(&mut h_gz, Compression::default());
        enc.write_all(history_json.to_string().as_bytes()).unwrap();
        enc.finish().unwrap();
    }
    let merged = stream_history_reader_to_db(
        flate2::read::GzDecoder::new(&h_gz[..]),
        &db,
        &cancel,
    )
    .unwrap();
    assert_eq!(merged, 6);

    // 3. Upsert scores: lid 100 (high entries) and lid 200 (below min_entries=1000).
    // Also verify empty entry deletes any row instead of keeping `{}`.
    db.upsert_scores_batch(&[
        (
            "100".to_string(),
            Some(UserScore {
                rank: 500,
                score: "180.5".to_string(),
                date: "2026-10-01".to_string(),
            }),
            vec![FriendScore {
                friend: "Ace".to_string(),
                rank: 200,
                score: "195".to_string(),
                date: "2026-10-01".to_string(),
            }],
        ),
        (
            "200".to_string(),
            Some(UserScore {
                rank: 5,
                score: "99".to_string(),
                date: "2026-10-01".to_string(),
            }),
            vec![],
        ),
        ("300".to_string(), None, vec![]),
    ])
    .unwrap();

    // Global points must include lid 200 even though min_entries=1000 hides it from the table!
    assert_eq!(db.compute_global_points().unwrap(), (50000 - 500) + (50 - 5));

    let (filtered, scores) = db.load_filtered_scenarios_and_scores(1000).unwrap();
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].lid, "100");
    assert_eq!(filtered[0].new_entries_24h, 500);
    assert!((filtered[0].popularity_trend - 500.0).abs() < 1e-6);
    assert!(scores.contains_key("100"));
    assert!(!scores.contains_key("200"));
    assert!(!scores.contains_key("300"));
}

#[test]
fn test_streaming_history_rejects_mismatched_lengths_and_cancellation() {
    let dir = TempDir::new().unwrap();
    let db = CacheDb::open_at(dir.path().join("cache.sqlite")).unwrap();

    let bad = br#"{"history":{"1":[10,20]},"timestamps":["2026-10-01T00:00:00"]}"#;
    let err = stream_history_reader_to_db(&bad[..], &db, &AtomicBool::new(false)).unwrap_err();
    assert!(matches!(err, ApiError::Parse(_)));

    let cancelled = AtomicBool::new(true);
    let good = br#"[{"leaderboardId":1,"scenarioName":"X","counts":{"entries":10}}]"#;
    let err2 = stream_scenarios_reader_to_db(&good[..], &db, &cancelled).unwrap_err();
    assert!(matches!(err2, ApiError::Cancelled));
    assert!(cancelled.load(Ordering::Relaxed));
}

#[test]
fn test_parse_leaderboard_entries_and_local_sce_detection() {
    let entries = vec![
        json!({"webappUsername": "Naxeron", "rank": 42, "score": 150.5, "attributes": {"epoch": 1760000000000i64}}),
        json!({"steamAccountName": "FriendOne", "rank": 10, "score": 200, "attributes": {"epoch": 1760000000000i64}}),
    ];
    let (user, friends) = parse_leaderboard_entries(&entries, "naxeron");
    let u = user.unwrap();
    assert_eq!(u.rank, 42);
    assert_eq!(u.score, "150.5");
    assert_eq!(u.date.len(), 10);
    assert_eq!(friends.len(), 1);
    assert_eq!(friends[0].friend, "FriendOne");
    assert_eq!(friends[0].rank, 10);
    assert_eq!(friends[0].score, "200");

    // Local .sce download detection
    let dir = TempDir::new().unwrap();
    let stats_dir = dir.path().join("FPSAimTrainer").join("stats");
    let local_sce = dir
        .path()
        .join("FPSAimTrainer")
        .join("Saved")
        .join("SaveGames")
        .join("Scenarios");
    fs::create_dir_all(&stats_dir).unwrap();
    fs::create_dir_all(&local_sce).unwrap();
    fs::write(local_sce.join("1wall 6targets small.sce"), "").unwrap();

    assert!(is_scenario_downloaded("1wall6targets Small!", &stats_dir));
    assert!(!is_scenario_downloaded("Nonexistent Scenario", &stats_dir));
}

// ---------------------------------------------------------------------------
// Table model: rows, filters, auto-hidden cols & next rank breakdown
// ---------------------------------------------------------------------------

#[test]
fn test_table_build_filter_sort_and_next_rank_breakdown() {
    let scenarios = vec![
        ScenarioRecord {
            lid: "1".to_string(),
            name: "1w6ts Reload".to_string(),
            entries: 10_000,
            aim_type: Some("Clicking".to_string()),
            popularity_trend: 100.0,
            new_entries_24h: 120,
        },
        ScenarioRecord {
            lid: "2".to_string(),
            name: "Smoothbot".to_string(),
            entries: 5_000,
            aim_type: Some("Tracking".to_string()),
            popularity_trend: 0.0,
            new_entries_24h: 0,
        },
        ScenarioRecord {
            lid: "3".to_string(),
            name: "Deleted Map".to_string(),
            entries: 2_000,
            aim_type: Some("Other".to_string()),
            popularity_trend: 0.0,
            new_entries_24h: 0,
        },
    ];

    let mut scores = HashMap::new();
    scores.insert(
        "1".to_string(),
        ScoreRecord {
            user: Some(UserScore {
                rank: 1000,
                score: "120".to_string(),
                date: "2026-10-01".to_string(),
            }),
            friends: vec![FriendScore {
                friend: "Rival".to_string(),
                rank: 500,
                score: "130".to_string(),
                date: "2026-10-01".to_string(),
            }],
        },
    );

    let zombies = HashSet::from([normalize_scenario_name("Deleted Map")]);
    let hidden = HashSet::new();
    let local_stats = HashMap::new();

    let (rows, stats) = build_table_rows(
        &scenarios,
        &scores,
        &local_stats,
        &zombies,
        &hidden,
        false,
        9000,
    );
    assert_eq!(rows.len(), 3);
    assert_eq!(stats.points, 9000);

    // Default filter hides zombies.
    let filters = FilterState::default();
    let visible = filter_and_sort_indices(&rows, &filters, false, 1, false);
    assert_eq!(visible.len(), 2);
    assert_eq!(rows[visible[0]].scenario_name, "1w6ts Reload");

    // Losing filter keeps only scenario 1 (my_rank 1000 > friend_rank 500).
    let losing_filters = FilterState {
        losing: true,
        ..Default::default()
    };
    let losing = filter_and_sort_indices(&rows, &losing_filters, false, 1, false);
    assert_eq!(losing.len(), 1);
    assert_eq!(rows[losing[0]].scenario_name, "1w6ts Reload");

    // Unplayed filter keeps scenario 2; friend columns should be auto-hidden!
    let unplayed_filters = FilterState {
        unplayed: true,
        ..Default::default()
    };
    let unplayed = filter_and_sort_indices(&rows, &unplayed_filters, false, 1, false);
    assert_eq!(unplayed.len(), 1);
    let auto_hidden = compute_auto_hidden_columns(&rows, &unplayed);
    assert!(!auto_hidden[0]); // Scenario never hidden
    assert!(auto_hidden[6]); // My Rank empty -> auto-hidden
    assert!(auto_hidden[9]); // Top Friend empty -> auto-hidden

    // Filtered point totals & next rank breakdown.
    let (pts, pot) = compute_filtered_point_totals(&rows, &visible);
    assert_eq!(pts, 9000);
    assert_eq!(pot, 999 + 4999);

    let breakdown = compute_next_rank_breakdown(&stats, Some(10_500.0));
    assert_eq!(breakdown.live_gap, "+1,500");
    assert_eq!(breakdown.scenarios_left, "1");
}

// ---------------------------------------------------------------------------
// UI font glyph sanity check (prevent tofu boxes in default egui fonts)
// ---------------------------------------------------------------------------

#[test]
fn test_record_history_points_within_hour_and_db_metadata() {
    let dir = TempDir::new().unwrap();
    let db = CacheDb::open_at(dir.path().join("cache.sqlite")).unwrap();
    db.replace_scenarios(&[("1".to_string(), "Tile Frenzy".to_string(), 1000, None)])
        .unwrap();

    let t0 = NaiveDateTime::parse_from_str("2026-10-01T10:00:00", "%Y-%m-%dT%H:%M:%S").unwrap();
    let t1 = NaiveDateTime::parse_from_str("2026-10-01T10:30:00", "%Y-%m-%dT%H:%M:%S").unwrap();
    let t2 = NaiveDateTime::parse_from_str("2026-10-02T10:00:00", "%Y-%m-%dT%H:%M:%S").unwrap();

    db.record_history_points(&[("1".to_string(), 1000)], Some(t0)).unwrap();
    // Within the same hour: updates existing point rather than creating a second sample.
    db.record_history_points(&[("1".to_string(), 1050)], Some(t1)).unwrap();
    let (s_mid, _) = db.load_filtered_scenarios_and_scores(0).unwrap();
    assert_eq!(s_mid[0].new_entries_24h, 0);

    // 24 hours later: appends new point and computes +250 new entries / 24h!
    db.record_history_points(&[("1".to_string(), 1300)], Some(t2)).unwrap();
    let (s_after, _) = db.load_filtered_scenarios_and_scores(0).unwrap();
    assert_eq!(s_after[0].new_entries_24h, 250);
    assert!((s_after[0].popularity_trend - 250.0).abs() < 1e-6);

    // Zombies & next_rank metadata persistence.
    db.add_zombie("deletedmap").unwrap();
    assert!(db.load_zombies().unwrap().contains("deletedmap"));

    db.save_next_rank(&CachedNextRank {
        username: "nax".to_string(),
        points: 500_000.0,
        user_official_points: Some(495_000.0),
        timestamp: 1_760_000_000.0,
    })
    .unwrap();
    let nr = db.load_next_rank().unwrap().unwrap();
    assert_eq!(nr.username, "nax");
    assert_eq!(nr.points, 500_000.0);
}

#[cfg(target_os = "linux")]
#[test]
fn test_read_linux_memory_parses_proc_status() {
    let dir = TempDir::new().unwrap();
    let status = dir.path().join("status");
    fs::write(
        &status,
        "Name:\tkovaaks-tracker\nVmHWM:\t  40960 kB\nVmRSS:\t  32768 kB\n",
    )
    .unwrap();
    let mem = kovaaks_tracker::logging::read_linux_memory(&status);
    assert_eq!(mem.rss_bytes, Some(32 * 1024 * 1024));
    assert_eq!(mem.peak_rss_bytes, Some(40 * 1024 * 1024));
}

#[test]
fn test_egui_default_fonts_contain_all_ui_symbols() {
    let ctx = egui::Context::default();
    // Run one headless frame to initialize default fonts.
    let _ = ctx.run(egui::RawInput::default(), |_ctx| {});
    let symbols = ['▶', '▼', '▲', '■', '✓', '—', '…'];
    ctx.fonts(|fonts| {
        let font_id = egui::FontId::proportional(13.0);
        for ch in symbols {
            let galley = fonts.layout_no_wrap(ch.to_string(), font_id.clone(), egui::Color32::WHITE);
            assert!(
                !galley.rows.is_empty() && galley.size().x > 0.0,
                "Symbol {ch:?} failed to lay out in default egui fonts"
            );
        }
    });
}

#[test]
fn test_theme_solid_scrollbars_symbol_fonts_and_custom_widgets_headless() {
    use kovaaks_tracker::ui::theme;

    let ctx = egui::Context::default();
    theme::apply_theme(&ctx);

    let style = ctx.style();
    assert!(!style.spacing.scroll.floating, "scrollbars should stay visible");
    assert_ne!(
        style.visuals.widgets.inactive.bg_fill,
        style.visuals.extreme_bg_color,
        "scrollbar thumb must contrast with recessed track"
    );

    let mut checked = false;
    let mut chip_active = false;
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            theme::styled_checkbox(ui, &mut checked, "Auto Refresh");
            theme::filter_chip(ui, "Unplayed", &mut chip_active, theme::PRIMARY_RED);
            theme::modal_close_button(ui, true);
            theme::icon_button(
                ui,
                theme::ButtonIcon::Gear,
                None,
                theme::ButtonStyle::solid(theme::PRIMARY_RED),
            );
        });
    });

    // Verify Unicode scenario symbols lay out cleanly in both Proportional and Monospace.
    ctx.fonts(|fonts| {
        for family in [
            egui::FontFamily::Proportional,
            egui::FontFamily::Monospace,
            theme::bold_family(),
        ] {
            let galley = fonts.layout_no_wrap(
                "✦ Fingertip Fever".to_string(),
                egui::FontId::new(12.0, family),
                egui::Color32::WHITE,
            );
            assert!(!galley.rows.is_empty() && galley.size().x > 0.0);
        }
    });

    // Verify clamped vertical scrollbar thumb NEVER escapes track bounds even with 15,000+ rows.
    let track = egui::Rect::from_min_max(egui::pos2(900.0, 200.0), egui::pos2(907.0, 520.0));
    let content_h = 15_172.0 * 28.0;
    let viewport_h = 320.0;
    let max_off = content_h - viewport_h;
    for off in [0.0_f32, max_off * 0.5, max_off, -50.0, max_off + 500.0] {
        let thumb = theme::clamped_vthumb_rect(track, content_h, viewport_h, off, 28.0);
        assert!(thumb.top() >= track.top() - 1e-3, "thumb top escaped track for offset {off}");
        assert!(
            thumb.bottom() <= track.bottom() + 1e-3,
            "thumb bottom escaped track for offset {off}"
        );
        assert!(
            (thumb.height() - 28.0).abs() < 1e-3,
            "thumb should preserve min length 28.0"
        );
    }
    let at_top = theme::clamped_vthumb_rect(track, content_h, viewport_h, 0.0, 28.0);
    assert!((at_top.top() - track.top()).abs() < 1e-3);
    let at_bottom = theme::clamped_vthumb_rect(track, content_h, viewport_h, max_off, 28.0);
    assert!((at_bottom.bottom() - track.bottom()).abs() < 1e-3);
}

#[test]
#[ignore]
fn bench_51k_scenarios_streaming_sqlite_and_table_memory() {
    use std::time::Instant;
    let dir = TempDir::new().unwrap();
    let db = CacheDb::open_at(dir.path().join("bench.sqlite")).unwrap();
    let cancel = AtomicBool::new(false);

    // Build realistic 51,144-scenario JSON payload with unused fields (~35 MiB raw JSON).
    let mut json_buf = String::with_capacity(16 * 1024 * 1024);
    json_buf.push('[');
    for i in 0..51_144usize {
        if i > 0 {
            json_buf.push(',');
        }
        let entries = if i < 15_172 { 100 + (15_172 - i) * 5 } else { 50 };
        let aim = match i % 4 {
            0 => "Tracking",
            1 => "Clicking",
            2 => "Target Switching",
            _ => "Other",
        };
        json_buf.push_str(&format!(
            r#"{{"leaderboardId":{i},"scenarioName":"Scenario {i}","rank":{i},"counts":{{"entries":{entries},"plays":{entries}}},"scenario":{{"aimType":"{aim}","authors":["author"],"description":"Long description text that should never be stored in RAM"}},"topScore":{{"score":1234}}}}"#
        ));
    }
    json_buf.push(']');

    let mut gz_buf = Vec::new();
    {
        let mut enc = GzEncoder::new(&mut gz_buf, Compression::fast());
        enc.write_all(json_buf.as_bytes()).unwrap();
        enc.finish().unwrap();
    }
    drop(json_buf);
    kovaaks_tracker::logging::release_unused_memory();

    let t_stream = Instant::now();
    let count = stream_scenarios_reader_to_db(
        flate2::read::GzDecoder::new(&gz_buf[..]),
        &db,
        &cancel,
    )
    .unwrap();
    assert_eq!(count, 51_144);
    drop(gz_buf);
    kovaaks_tracker::logging::release_unused_memory();
    let stream_ms = t_stream.elapsed().as_millis();

    let t_query = Instant::now();
    let (scenarios, scores) = db.load_filtered_scenarios_and_scores(100).unwrap();
    let global_pts = db.compute_global_points().unwrap();
    let query_ms = t_query.elapsed().as_millis();

    let t_build = Instant::now();
    let (rows, _stats) = build_table_rows(
        &scenarios,
        &scores,
        &HashMap::new(),
        &HashSet::new(),
        &HashSet::new(),
        false,
        global_pts,
    );
    let filtered = filter_and_sort_indices(&rows, &FilterState::default(), false, 1, false);
    let build_sort_ms = t_build.elapsed().as_millis();
    assert_eq!(filtered.len(), 15_172);

    kovaaks_tracker::logging::release_unused_memory();
    let mem = kovaaks_tracker::logging::get_process_memory();
    let rss_mib = mem.rss_bytes.unwrap_or(0) as f64 / (1024.0 * 1024.0);
    let peak_mib = mem.peak_rss_bytes.unwrap_or(0) as f64 / (1024.0 * 1024.0);
    println!(
        "BENCH 51,144 scenarios / 15,172 table rows: stream_gz_to_sqlite={stream_ms}ms, sqlite_query={query_ms}ms, build+sort_15k={build_sort_ms}ms | RSS={rss_mib:.1} MiB peak={peak_mib:.1} MiB"
    );
}
