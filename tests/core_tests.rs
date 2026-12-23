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
    ApiError, is_scenario_downloaded, parse_friends_response_bytes, parse_leaderboard_entries,
    stream_history_reader_to_db, stream_scenarios_reader_to_db,
};
use kovaaks_tracker::config::{AppConfig, load_config, save_config};
use kovaaks_tracker::constants::LAUNCH_MARKER;
use kovaaks_tracker::db::{
    CacheDb, CachedNextRank, FriendScore, ScenarioRecord, ScoreCheck, ScoreEventContext,
    ScoreEventRecord, ScoreRecord, UserScore,
};
use kovaaks_tracker::logging::trim_log_file;
use kovaaks_tracker::paths::{existing_data_path, migrate_legacy_file};
use kovaaks_tracker::potential::{
    ClimbPreset, PotentialBreakdown, PotentialModel, PotentialProfile, extract_subtags,
    load_potential_profile, save_potential_profile,
};
use kovaaks_tracker::rate_limit::{RequestPacer, parse_rate_limit_reset, parse_retry_after};
use kovaaks_tracker::scoring::{
    NaturalSortKey, PotentialStatsInput, calculate_global_points, calculate_potential_score,
    calculate_rank_percentile, clean_aim_type, competition_multiplier, estimate_fetch_count,
    estimate_matching_count, format_with_commas, normalize_scenario_name, parse_iso_dt,
    parse_popularity_metrics,
};
use kovaaks_tracker::stats::{
    LocalScenarioStats, parse_local_stats_incremental, parse_stats_filename,
    read_run_metrics_from_csv, run_order,
};
use kovaaks_tracker::table::{
    FilterState, GrindCalibration, NextRankPaceContext, QueueGrindCandidate, build_table_rows,
    build_table_rows_with_profile, calibrate_grind_from_events, compute_auto_hidden_columns,
    compute_filtered_point_totals, compute_next_rank_breakdown,
    compute_next_rank_breakdown_with_context, filter_and_sort_indices, format_duration_compact,
    simulate_queue_grind_time,
};
use kovaaks_tracker::worker::{
    EMPTY_UNCHANGED_TTL_SECS, FetchMode, PLAYED_UNCHANGED_TTL_SECS, UiNotifier, WorkerEvent,
    decide_local_history_record_time, fetch_tier_label, filter_startup_pending_stats_files,
    parse_http_last_modified, plan_score_fetch_queue, scores_equivalent, spawn_profile_watcher,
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
        ("1", 1000, Some(100)), // 1000 - 100 + 1 = 901
        ("1", 1000, Some(100)), // duplicate ignored
        ("2", 500, Some(501)),  // invalid rank ignored
        ("3", 500, None),       // unplayed ignored
        ("4", 200, Some(1)),    // 200 - 1 + 1 = 200
        ("5", 12166, Some(12166)), // last place = 1 point
    ]);
    assert_eq!(pts, 901 + 200 + 1);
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

    // Multi-week gap before the latest snapshot normalizes `new_24h` to a per-day rate
    // rather than reporting 30 days of accumulated growth as "+24h".
    let gap_ts = vec![
        "2026-09-01T00:00:00".to_string(),
        "2026-10-01T00:00:00".to_string(),
        "2026-10-01T12:00:00".to_string(),
    ];
    let (_gap_trend, gap_24h) = parse_popularity_metrics(&gap_ts, &[1000, 4000, 4050]);
    assert!(
        (95..=110).contains(&gap_24h),
        "expected ~100/day across 30.5d gap, got {gap_24h}"
    );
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
    assert_eq!(
        db.compute_global_points().unwrap(),
        (50000 - 500 + 1) + (50 - 5 + 1)
    );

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
            plays: 0,
            top_meta: None,
        },
        ScenarioRecord {
            lid: "2".to_string(),
            name: "Smoothbot".to_string(),
            entries: 5_000,
            aim_type: Some("Tracking".to_string()),
            popularity_trend: 0.0,
            new_entries_24h: 0,
            plays: 0,
            top_meta: None,
        },
        ScenarioRecord {
            lid: "3".to_string(),
            name: "Deleted Map".to_string(),
            entries: 2_000,
            aim_type: Some("Other".to_string()),
            popularity_trend: 0.0,
            new_entries_24h: 0,
            plays: 0,
            top_meta: None,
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
    assert_eq!(pts, 9001);
    assert_eq!(pot, 999 + 5000);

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
    let symbols = ['▶', '▼', '▲', '■', '✓', '—', '…', '·', '×'];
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

// ---------------------------------------------------------------------------
// Fast typed friends parser, incremental score checks, fetch planner & pacer
// ---------------------------------------------------------------------------

#[test]
fn test_parse_friends_response_bytes_matches_v2_value_parser() {
    let payload = json!({
        "page": 0,
        "max": 50,
        "total": 3,
        "data": [
            {
                "webappUsername": "Naxeron",
                "steamAccountName": "#SlutWatch",
                "rank": 42,
                "score": 150.5,
                "attributes": {
                    "epoch": 1760000000000i64,
                    "avgFps": 900.1,
                    "modelOverrides": {"cuboid": {"skin": "None"}}
                }
            },
            {
                "webappUsername": null,
                "steamAccountName": "SteamOnlyFriend",
                "rank": 10,
                "score": 200.0,
                "attributes": {"epoch": 1760000000000i64}
            },
            {
                "webappUsername": "",
                "steamAccountName": "NoAttrsFriend",
                "rank": "77",
                "score": "842.5",
                "attributes": null
            }
        ]
    });
    let raw_bytes = serde_json::to_vec(&payload).unwrap();
    let expected = parse_leaderboard_entries(payload["data"].as_array().unwrap(), "naxeron");
    let fast = parse_friends_response_bytes(&raw_bytes, "naxeron").unwrap();
    assert_eq!(fast, expected);

    // Null or missing `data` must yield empty scores without parse errors.
    assert_eq!(
        parse_friends_response_bytes(br#"{"data":null}"#, "naxeron").unwrap(),
        (None, vec![])
    );
    assert_eq!(
        parse_friends_response_bytes(br#"{}"#, "naxeron").unwrap(),
        (None, vec![])
    );
}

#[test]
fn test_score_checks_user_played_and_account_switch_reset() {
    let dir = TempDir::new().unwrap();
    let db = CacheDb::open_at(dir.path().join("cache.sqlite")).unwrap();
    db.replace_scenarios(&[
        ("10".to_string(), "Scenario A".to_string(), 1000, None),
        ("20".to_string(), "Scenario B".to_string(), 500, None),
    ])
    .unwrap();

    // First account setup records username without wiping pre-existing cache.
    assert!(!db.reset_score_checks_if_account_changed("Alice").unwrap());
    assert!(!db.reset_score_checks_if_account_changed("alice").unwrap());

    let mut conn = db.connect().unwrap();
    CacheDb::upsert_scores_and_checks_on_conn(
        &mut conn,
        &[
            (
                "10".to_string(),
                1000,
                Some(UserScore {
                    rank: 100,
                    score: "250".to_string(),
                    date: "2026-10-01".to_string(),
                }),
                vec![],
                1_700_000_000,
            ),
            ("20".to_string(), 500, None, vec![], 1_700_000_005),
        ],
    )
    .unwrap();
    assert_eq!(CacheDb::compute_global_points_on_conn(&conn).unwrap(), 901);
    drop(conn);

    // Played scenario is in `scores` AND `score_checks`; empty scenario is deleted from `scores`
    // yet remembered in `score_checks`!
    let (_, scores) = db.load_filtered_scenarios_and_scores(0).unwrap();
    assert!(scores.contains_key("10"));
    assert!(!scores.contains_key("20"));

    let checks = db.load_score_checks().unwrap();
    assert_eq!(
        checks.get("10"),
        Some(&ScoreCheck {
            checked_at: 1_700_000_000,
            checked_entries: 1000,
            has_scores: true,
        })
    );
    assert_eq!(
        checks.get("20"),
        Some(&ScoreCheck {
            checked_at: 1_700_000_005,
            checked_entries: 500,
            has_scores: false,
        })
    );

    db.replace_user_played_lids(
        Some(2),
        &[
            ("10".to_string(), "250".to_string()),
            ("99".to_string(), "12.5".to_string()),
        ],
    )
    .unwrap();
    let (tot, played) = db.load_user_played_lids().unwrap();
    assert_eq!(tot, Some(2));
    assert_eq!(played.get("99").map(String::as_str), Some("12.5"));

    // Switching to another account clears scores, score_checks, and user_played_lids.
    assert!(db.reset_score_checks_if_account_changed("Bob").unwrap());
    assert!(db.load_score_checks().unwrap().is_empty());
    let (tot2, played2) = db.load_user_played_lids().unwrap();
    assert_eq!(tot2, None);
    assert!(played2.is_empty());
    assert_eq!(db.compute_global_points().unwrap(), 0);
}

#[test]
fn test_plan_score_fetch_queue_priorities_delta_skipping_and_modes() {
    use chrono::Local;

    assert!(scores_equivalent("100", "100.0"));
    assert!(scores_equivalent("1,234.5", "1234.50"));
    assert!(!scores_equivalent("100", "101"));
    assert!(!fetch_tier_label(0).is_empty());
    assert!(!fetch_tier_label(5).is_empty());

    let now_local = Local::now().naive_local();
    let now_unix = Local::now().timestamp();

    let make_sc = |lid: &str, name: &str, entries: i64| ScenarioRecord {
        lid: lid.to_string(),
        name: name.to_string(),
        entries,
        aim_type: None,
        popularity_trend: 0.0,
        new_entries_24h: 0,
        plays: 0,
        top_meta: None,
    };

    let scenarios = vec![
        make_sc("local_new", "Local New", 200),
        make_sc("disc_missing", "Disc Missing", 400),
        make_sc("disc_pb", "Disc PB", 300),
        make_sc("played_grew", "Played Grew", 1015),
        make_sc("played_fresh", "Played Fresh", 1000),
        make_sc("played_stale", "Played Stale", 900),
        make_sc("empty_grew", "Empty Grew", 505),
        make_sc("never_checked", "Never Checked", 800),
        make_sc("empty_fresh", "Empty Fresh", 300),
        make_sc("empty_expired", "Empty Expired", 250),
    ];

    let mut cached_scores = HashMap::new();
    for (lid, score) in [
        ("disc_pb", "140"),
        ("played_grew", "120"),
        ("played_fresh", "100"),
        ("played_stale", "200"),
    ] {
        cached_scores.insert(
            lid.to_string(),
            ScoreRecord {
                user: Some(UserScore {
                    rank: 50,
                    score: score.to_string(),
                    date: "2026-10-01".to_string(),
                }),
                friends: vec![],
            },
        );
    }

    let mut score_checks = HashMap::new();
    score_checks.insert(
        "local_new".to_string(),
        ScoreCheck {
            checked_at: now_unix - 120,
            checked_entries: 200,
            has_scores: false,
        },
    );
    score_checks.insert(
        "disc_pb".to_string(),
        ScoreCheck {
            checked_at: now_unix - 60,
            checked_entries: 300,
            has_scores: true,
        },
    );
    score_checks.insert(
        "played_grew".to_string(),
        ScoreCheck {
            checked_at: now_unix - 300,
            checked_entries: 1000, // Grew 1000 -> 1015!
            has_scores: true,
        },
    );
    score_checks.insert(
        "played_fresh".to_string(),
        ScoreCheck {
            checked_at: now_unix - 3600, // 1h ago, entries unchanged -> skip (<24h)
            checked_entries: 1000,
            has_scores: true,
        },
    );
    score_checks.insert(
        "played_stale".to_string(),
        ScoreCheck {
            checked_at: now_unix - (PLAYED_UNCHANGED_TTL_SECS + 600), // >24h -> Tier 4
            checked_entries: 900,
            has_scores: true,
        },
    );
    score_checks.insert(
        "empty_grew".to_string(),
        ScoreCheck {
            checked_at: now_unix - 60,
            checked_entries: 500, // Grew 500 -> 505!
            has_scores: false,
        },
    );
    score_checks.insert(
        "empty_fresh".to_string(),
        ScoreCheck {
            checked_at: now_unix - 3600,
            checked_entries: 300, // Unchanged (<48h) -> skip
            has_scores: false,
        },
    );
    score_checks.insert(
        "empty_expired".to_string(),
        ScoreCheck {
            checked_at: now_unix - (EMPTY_UNCHANGED_TTL_SECS + 600), // >48h -> Tier 5
            checked_entries: 250,
            has_scores: false,
        },
    );

    let mut local_stats = HashMap::new();
    local_stats.insert(
        "Local New".to_string(),
        LocalScenarioStats {
            count: 1,
            last_played: now_local, // Newer than checked_at (now_unix - 120)
            trend: 1.0,
            runs_since_recent_pb: 0,
            best_score: Some(50.0),
            runs_since_pb: 0,
            pb_observations: 1,
            recent_sample_count: 1,
            runs_today: 1,
            median_duration_secs: Some(60.0),
            recent_median_score: Some(50.0),
            clean_recent_scores: vec![50.0],
            aborted_count: 0,
            recent_cm360: None,
        },
    );

    let mut discovered = HashMap::new();
    discovered.insert("disc_missing".to_string(), "88.5".to_string());
    discovered.insert("disc_pb".to_string(), "155.0".to_string()); // PB improved over 140
    discovered.insert("played_fresh".to_string(), "100.0".to_string()); // Equivalent to "100"

    // 1. Startup & ManualRefresh both skip unchanged `played_fresh` (<24h) and `empty_fresh` (<48h).
    for mode in [FetchMode::Startup, FetchMode::AutoRefresh, FetchMode::ManualRefresh] {
        let (q, cached) = plan_score_fetch_queue(
            &scenarios,
            &cached_scores,
            &score_checks,
            &local_stats,
            &discovered,
            true,
            mode,
            now_unix,
        );
        assert_eq!(cached, 2, "unexpected cached count for {mode:?}");
        let lids: Vec<&str> = q.iter().map(|t| t.lid.as_str()).collect();
        assert_eq!(
            lids,
            vec![
                "disc_missing",  // Tier 0 (entries 400)
                "disc_pb",       // Tier 0 (entries 300)
                "local_new",     // Tier 0 (entries 200)
                "played_grew",   // Tier 1 (entries grew on played)
                "empty_grew",    // Tier 2 (entries grew on empty)
                "never_checked", // Tier 3 (unchecked)
                "played_stale",  // Tier 4 (>24h unchanged played)
                "empty_expired", // Tier 5 (>48h unchanged empty)
            ]
        );
        assert!(q.windows(2).all(|w| w[0].tier <= w[1].tier));
    }

    // 2. ForceFull skips nothing (0 cached), fetching all 10 scenarios in priority order.
    let (full_q, full_cached) = plan_score_fetch_queue(
        &scenarios,
        &cached_scores,
        &score_checks,
        &local_stats,
        &discovered,
        true,
        FetchMode::ForceFull,
        now_unix,
    );
    assert_eq!(full_cached, 0);
    assert_eq!(full_q.len(), scenarios.len());
    assert!(full_q.iter().any(|t| t.lid == "played_fresh" && t.tier == 4));
    assert!(full_q.iter().any(|t| t.lid == "empty_fresh" && t.tier == 5));

    // 3. Private friends list skips unplayed sweeps but still fetches played scenarios.
    let (private_q, private_cached) = plan_score_fetch_queue(
        &scenarios,
        &cached_scores,
        &score_checks,
        &local_stats,
        &discovered,
        false,
        FetchMode::Startup,
        now_unix,
    );
    assert_eq!(private_cached, 1);
    let private_lids: Vec<&str> = private_q.iter().map(|t| t.lid.as_str()).collect();
    assert_eq!(
        private_lids,
        vec![
            "disc_missing",
            "disc_pb",
            "local_new",
            "played_grew",
            "played_stale"
        ]
    );
}

#[test]
fn test_filter_startup_pending_stats_files_skips_old_scoreless_csvs() {
    use std::time::{Duration, SystemTime};

    let dir = TempDir::new().unwrap();
    let valid = "Valid - Challenge - 2026.10.01-12.00.00 Stats.csv";
    let empty = "Aborted - Challenge - 2026.10.01-12.05.00 Stats.csv";
    fs::write(dir.path().join(valid), "Score:,99.5\n").unwrap();
    fs::write(dir.path().join(empty), "Kills:,0\n").unwrap();

    let candidates = vec![valid.to_string(), empty.to_string()];

    // Right after write: both are kept (the scoreless one could still be mid-write).
    let now_recent = SystemTime::now();
    let kept_recent = filter_startup_pending_stats_files(dir.path(), &candidates, now_recent);
    assert_eq!(kept_recent.len(), 2);

    // 2 minutes later: permanently scoreless old file is skipped, valid score file is still kept.
    let now_later = SystemTime::now() + Duration::from_secs(120);
    let kept_later = filter_startup_pending_stats_files(dir.path(), &candidates, now_later);
    assert_eq!(kept_later, vec![valid.to_string()]);
}

#[test]
fn test_pacer_priority_and_rate_limit_reset_parsing() {
    let pacer = RequestPacer::with_bounds(0.125, 0.25, 10.0, 4.0);
    assert!(pacer.wait_with_priority(Some(&|| false), true));
    assert!(!pacer.wait_with_priority(Some(&|| true), true));
    assert_eq!(
        parse_rate_limit_reset(Some("1700000030"), Some(1_700_000_000.0)),
        Some(30.0)
    );
    assert_eq!(parse_rate_limit_reset(Some("8.5"), None), Some(8.5));
}

// ---------------------------------------------------------------------------
// Potential v2, hot-reload profile, full CSV metrics, abort filtering & telemetry
// ---------------------------------------------------------------------------

#[test]
fn test_potential_v2_population_curve_friends_tie_walls_leverage_duration_and_guard() {
    assert!(extract_subtags("StaticSwitchingVox", Some("Target Switching")).contains(&"ts_switch"));
    assert!(extract_subtags("1w6ts reload v2", Some("Clicking")).contains(&"static_1w"));
    assert!(extract_subtags("Jumbo Tile Frenzy", None).contains(&"tile_frenzy"));

    // Build a realistic 16-scenario catalog with a clear population slope (70% @ 1k -> 98% @ 100k)
    // and a correlated friend sharing 12+ scenarios.
    let mut scenarios = Vec::new();
    let mut scores = HashMap::new();
    let pop_samples: &[(i64, i64, i64)] = &[
        // (entries, user_rank, friend_rank)
        (1_000, 300, 320),
        (1_200, 340, 360),
        (1_500, 400, 430),
        (2_000, 420, 460),
        (3_000, 540, 600),
        (5_000, 600, 650),
        (8_000, 800, 900),
        (10_000, 800, 900),
        (20_000, 1_100, 1_300),
        (40_000, 1_200, 1_500),
        (60_000, 1_500, 1_800),
        (100_000, 1_600, 2_000),
    ];
    for (idx, &(entries, ur, fr)) in pop_samples.iter().enumerate() {
        let lid = format!("base_{idx}");
        scenarios.push(ScenarioRecord {
            lid: lid.clone(),
            name: format!("Base Tracking {idx}"),
            entries,
            aim_type: Some("Tracking".to_string()),
            popularity_trend: 0.0,
            new_entries_24h: 0,
            plays: 0,
            top_meta: None,
        });
        scores.insert(
            lid,
            ScoreRecord {
                user: Some(UserScore {
                    rank: ur,
                    score: "500".to_string(),
                    date: "2026-10-01".to_string(),
                }),
                friends: vec![FriendScore {
                    friend: "AnchorFriend".to_string(),
                    rank: fr,
                    score: "490".to_string(),
                    date: "2026-10-01".to_string(),
                }],
            },
        );
    }

    // Target 1: Underperformed 100k scenario (89% vs ~98% expected)
    scenarios.push(ScenarioRecord {
        lid: "big_under".to_string(),
        name: "beanTS".to_string(),
        entries: 100_000,
        aim_type: Some("Target Switching".to_string()),
        popularity_trend: 0.0,
        new_entries_24h: 0,
        plays: 0,
        top_meta: None,
    });
    scores.insert(
        "big_under".to_string(),
        ScoreRecord {
            user: Some(UserScore {
                rank: 11_000, // 89%
                score: "130".to_string(),
                date: "2026-10-01".to_string(),
            }),
            friends: vec![FriendScore {
                friend: "AnchorFriend".to_string(),
                rank: 2_200, // 97.8%
                score: "145".to_string(),
                date: "2026-10-01".to_string(),
            }],
        },
    );

    // Target 2: Exact-score tie wall (friend tied at score 5000, 400 ranks ahead)
    scenarios.push(ScenarioRecord {
        lid: "tie_wall".to_string(),
        name: "Tie Wall Map".to_string(),
        entries: 50_000,
        aim_type: Some("Tracking".to_string()),
        popularity_trend: 0.0,
        new_entries_24h: 0,
        plays: 0,
        top_meta: None,
    });
    scores.insert(
        "tie_wall".to_string(),
        ScoreRecord {
            user: Some(UserScore {
                rank: 900, // already 98.2% (above baseline)
                score: "5000".to_string(),
                date: "2026-10-01".to_string(),
            }),
            friends: vec![FriendScore {
                friend: "TieFriend".to_string(),
                rank: 500, // 400 tied ranks ahead!
                score: "5000".to_string(),
                date: "2026-10-01".to_string(),
            }],
        },
    );

    // Target 3: High local score leverage (+0.5% score -> +1,500 ranks)
    scenarios.push(ScenarioRecord {
        lid: "high_lev".to_string(),
        name: "Leverage Map".to_string(),
        entries: 50_000,
        aim_type: Some("Tracking".to_string()),
        popularity_trend: 0.0,
        new_entries_24h: 0,
        plays: 0,
        top_meta: None,
    });
    scores.insert(
        "high_lev".to_string(),
        ScoreRecord {
            user: Some(UserScore {
                rank: 4_000,
                score: "1000".to_string(),
                date: "2026-10-01".to_string(),
            }),
            friends: vec![FriendScore {
                friend: "CloseFriend".to_string(),
                rank: 2_500,
                score: "1005".to_string(), // +0.5% score -> 3,000 pts/+1%
                date: "2026-10-01".to_string(),
            }],
        },
    );

    // Target 4: Unsynced played scenario (present in user_played_lids, missing user_rank)
    scenarios.push(ScenarioRecord {
        lid: "unsynced".to_string(),
        name: "Unsynced Map".to_string(),
        entries: 10_000,
        aim_type: Some("Clicking".to_string()),
        popularity_trend: 0.0,
        new_entries_24h: 0,
        plays: 0,
        top_meta: None,
    });

    let profile = PotentialProfile::default();
    let model = PotentialModel::fit(&scenarios, &scores, profile.clone());
    assert!(model.curve.slope > 0.8, "should fit positive logit-population slope");
    assert!(model.curve.pct_at_100k > model.curve.pct_at_1k + 15.0);
    assert_eq!(model.curve.qualified_friends, 1);

    let played_lids = HashSet::from(["unsynced".to_string()]);

    // 1. Underperformed 100k scenario gets high expected_pct & huge potential (not buried at stretch floor).
    let bd_big = model.evaluate_scenario(
        &scenarios[12],
        scores.get("big_under"),
        None,
        &played_lids,
    );
    assert!(bd_big.expected_pct > 95.0, "expected >95%, got {}", bd_big.expected_pct);
    assert!(bd_big.base_gain_pts > 6_000, "got {}", bd_big.base_gain_pts);
    assert!(
        bd_big.capture_factor > 0.20 && bd_big.capture_factor < 0.85,
        "got capture_factor {}",
        bd_big.capture_factor
    );
    assert!(bd_big.final_potential > 2_000, "got {}", bd_big.final_potential);
    assert_eq!(bd_big.friend_anchor_count, 1);

    // 2. Tie wall detects 400 tied ranks and boosts above pure 10% stretch floor (~90).
    let bd_tie = model.evaluate_scenario(
        &scenarios[13],
        scores.get("tie_wall"),
        None,
        &played_lids,
    );
    assert_eq!(bd_tie.tie_wall_ranks, 400);
    assert!(bd_tie.tie_wall_bonus > 100);
    assert!(bd_tie.final_potential >= 240);

    // 3. Score leverage detects ~3,000 pts/+1% and applies >1.0 multiplier.
    let bd_lev = model.evaluate_scenario(
        &scenarios[14],
        scores.get("high_lev"),
        None,
        &played_lids,
    );
    let ppl = bd_lev.leverage_pts_per_1pct.unwrap();
    assert!((ppl - 3_000.0).abs() < 1.0);
    assert!(bd_lev.leverage_factor > 1.05);

    // 4. Unsynced played scenario is guarded to 0 potential when guard_unsynced_played=true.
    let bd_unsynced = model.evaluate_scenario(&scenarios[15], None, None, &played_lids);
    assert!(bd_unsynced.is_unsynced_played);
    assert_eq!(bd_unsynced.final_potential, 0);

    // 5. Overhead-aware duration normalization scales 30s scenarios by `(60+15)/(30+15) = 1.667x`.
    let now_dt = NaiveDateTime::parse_from_str("2026-10-01T12:00:00", "%Y-%m-%dT%H:%M:%S").unwrap();
    let short_ls = LocalScenarioStats {
        count: 6,
        last_played: now_dt,
        trend: 1.0,
        runs_since_recent_pb: 0,
        best_score: Some(130.0),
        runs_since_pb: 0,
        pb_observations: 6,
        recent_sample_count: 6,
        runs_today: 1,
        median_duration_secs: Some(30.0),
        recent_median_score: Some(128.0), // 98.5% readiness boost
        clean_recent_scores: vec![125.0, 127.0, 128.0, 128.0, 129.0, 130.0],
        aborted_count: 0,
        recent_cm360: None,
    };
    let bd_short = model.evaluate_scenario(
        &scenarios[12],
        scores.get("big_under"),
        Some(&short_ls),
        &played_lids,
    );
    assert!(
        (bd_short.duration_factor - (82.0 / 52.0)).abs() < 1e-6,
        "expected 82/52=1.577x with 22s default overhead, got {}",
        bd_short.duration_factor
    );
    assert!(bd_short.readiness_factor > 1.05);
    assert!(bd_short.final_potential > bd_big.final_potential);

    // Verify build_table_rows_with_profile populates fitted_curve & row breakdowns cleanly.
    let (rows, stats) = build_table_rows_with_profile(
        &scenarios,
        &scores,
        &HashMap::new(),
        &HashSet::new(),
        &HashSet::new(),
        false,
        500_000,
        &profile,
        &played_lids,
    );
    assert_eq!(rows.len(), scenarios.len());
    assert!(stats.fitted_curve.sample_count >= 12);
    let unsynced_row = rows.iter().find(|r| r.lid == "unsynced").unwrap();
    assert!(unsynced_row.potential_breakdown.is_unsynced_played);
    assert_eq!(unsynced_row.cells[5], "0");
}

#[test]
fn test_potential_v2_uses_true_leaderboard_pb_for_readiness_and_plateau() {
    use chrono::NaiveDateTime;
    use kovaaks_tracker::potential::PotentialModel;

    // Fit a clean baseline model across played scenarios.
    let mut scenarios = Vec::new();
    let mut scores = HashMap::new();
    let mut played_lids = HashSet::new();

    for i in 0..12 {
        let lid = format!("base_{i}");
        let entries = 1_000 + i as i64 * 10_000;
        let rank = ((entries as f64) * 0.05).round().max(1.0) as i64;
        scenarios.push(ScenarioRecord {
            lid: lid.clone(),
            name: format!("1w6ts base {i}"),
            entries,
            aim_type: Some("Clicking".to_string()),
            popularity_trend: 0.0,
            new_entries_24h: 0,
            plays: 0,
            top_meta: None,
        });
        scores.insert(
            lid.clone(),
            ScoreRecord {
                user: Some(UserScore {
                    rank,
                    score: "140".to_string(),
                    date: "2026-05-01".to_string(),
                }),
                friends: vec![],
            },
        );
        played_lids.insert(lid);
    }

    // Target scenario reproducing `1w6ts reload v2`: leaderboard PB is 120 (from an older install),
    // while local CSVs only have 6 clean runs peaking at 111 with recent median 106.
    let target_sc = ScenarioRecord {
        lid: "666".to_string(),
        name: "1w6ts reload v2".to_string(),
        entries: 78_661,
        aim_type: Some("Clicking".to_string()),
        popularity_trend: 0.0,
        new_entries_24h: 0,
        plays: 0,
        top_meta: None,
    };
    scenarios.push(target_sc.clone());
    scores.insert(
        "666".to_string(),
        ScoreRecord {
            user: Some(UserScore {
                rank: 10_217,
                score: "120".to_string(),
                date: "2026-05-11".to_string(),
            }),
            friends: vec![],
        },
    );
    played_lids.insert("666".to_string());

    let profile = PotentialProfile::default();
    assert_eq!(profile.plateau_start_runs, 3);
    assert!((profile.plateau_decay_runs - 6.0).abs() < 1e-9);
    assert!((profile.plateau_max_penalty - 0.65).abs() < 1e-9);

    let model = PotentialModel::fit(&scenarios, &scores, profile);

    // Baseline with no local stats yet.
    let bd_no_local = model.evaluate_scenario(&target_sc, scores.get("666"), None, &played_lids);
    assert_eq!(bd_no_local.true_pb_score, Some(120.0));
    assert!((bd_no_local.plateau_factor - 1.0).abs() < 1e-9);
    assert!((bd_no_local.readiness_factor - 1.0).abs() < 1e-9);

    // After 6 clean runs [103, 111, 108, 103, 105, 107] (none reaching leaderboard PB 120):
    // local `runs_since_pb` was 4 (reset by local 111), but true runs since PB must be all 6,
    // and readiness must compare median 106 against true PB 120 (88.3% -> penalty, not 95.5% boost).
    let now_dt = NaiveDateTime::parse_from_str("2026-12-07T14:46:00", "%Y-%m-%dT%H:%M:%S").unwrap();
    let stuck_ls = LocalScenarioStats {
        count: 6,
        last_played: now_dt,
        trend: 1.0,
        runs_since_recent_pb: 4,
        best_score: Some(111.0),
        runs_since_pb: 4,
        pb_observations: 6,
        recent_sample_count: 6,
        runs_today: 6,
        median_duration_secs: Some(60.0),
        recent_median_score: Some(106.0),
        clean_recent_scores: vec![103.0, 111.0, 108.0, 103.0, 105.0, 107.0],
        aborted_count: 0,
        recent_cm360: None,
    };
    let bd_stuck = model.evaluate_scenario(
        &target_sc,
        scores.get("666"),
        Some(&stuck_ls),
        &played_lids,
    );
    assert_eq!(bd_stuck.true_pb_score, Some(120.0));
    assert_eq!(
        bd_stuck.runs_since_pb, 6,
        "all 6 local attempts failed to beat leaderboard PB 120"
    );
    let ratio = bd_stuck.readiness_ratio.expect("readiness ratio");
    assert!(
        (ratio - (106.0 / 120.0)).abs() < 1e-6,
        "readiness must divide by true leaderboard PB 120, got {ratio}"
    );
    assert!(
        bd_stuck.readiness_factor < 1.0,
        "88.3% of true PB should penalize readiness, got {}",
        bd_stuck.readiness_factor
    );
    assert!(
        bd_stuck.plateau_factor < 0.80,
        "6 failed runs beyond start=3 must actively decay plateau, got {}",
        bd_stuck.plateau_factor
    );
    assert!(
        bd_stuck.final_potential < bd_no_local.final_potential,
        "plateau + low readiness must lower Potential ({} vs {})",
        bd_stuck.final_potential,
        bd_no_local.final_potential
    );

    // Once a local run finally beats the 120 leaderboard PB (e.g., 122), plateau resets immediately.
    let broke_pb_ls = LocalScenarioStats {
        best_score: Some(122.0),
        runs_since_pb: 0,
        pb_observations: 7,
        recent_sample_count: 7,
        recent_median_score: Some(115.0),
        clean_recent_scores: vec![103.0, 111.0, 108.0, 103.0, 105.0, 107.0, 122.0],
        ..stuck_ls
    };
    let bd_broke = model.evaluate_scenario(
        &target_sc,
        scores.get("666"),
        Some(&broke_pb_ls),
        &played_lids,
    );
    assert_eq!(bd_broke.true_pb_score, Some(122.0));
    assert_eq!(bd_broke.runs_since_pb, 0);
    assert!((bd_broke.plateau_factor - 1.0).abs() < 1e-9);
    assert!(bd_broke.readiness_factor > 1.0);
}

#[test]
fn test_potential_v21_capture_odds_presets_and_bayesian_calibration() {
    use kovaaks_tracker::db::ScoreEventRecord;
    use kovaaks_tracker::potential::{
        ClimbPreset, PotentialModel, calibrate_profile_from_events, played_capture_probability,
    };

    // Preset round-tripping and distinction.
    for preset in ClimbPreset::ALL {
        let p = preset.to_profile();
        assert_eq!(p.matching_preset(), Some(preset));
    }
    let custom = PotentialProfile {
        unplayed_multiplier: 1.77,
        ..PotentialProfile::default()
    };
    assert_eq!(custom.matching_preset(), None);

    // Monotonicity of played capture probability with logit gap dL.
    assert!(played_capture_probability(0.5, 1.55) < played_capture_probability(1.5, 1.55));
    assert!(played_capture_probability(1.5, 1.55) < played_capture_probability(2.8, 1.55));

    // Compare an unplayed 5k map vs a modest-dL 100k played map vs an underperformed played map.
    let mut scenarios = Vec::new();
    let mut scores = HashMap::new();
    let mut played_lids = HashSet::new();
    for i in 0..12 {
        let lid = format!("cal_{i}");
        let entries = 1_000 + i as i64 * 10_000;
        let rank = ((entries as f64) * 0.04).round().max(1.0) as i64;
        scenarios.push(ScenarioRecord {
            lid: lid.clone(),
            name: format!("1w6ts cal {i}"),
            entries,
            aim_type: Some("Clicking".to_string()),
            popularity_trend: 0.0,
            new_entries_24h: 0,
            plays: 0,
            top_meta: None,
        });
        scores.insert(
            lid.clone(),
            ScoreRecord {
                user: Some(UserScore {
                    rank,
                    score: "120".to_string(),
                    date: "2026-05-01".to_string(),
                }),
                friends: vec![],
            },
        );
        played_lids.insert(lid);
    }

    let unpl_sc = ScenarioRecord {
        lid: "u_5k".to_string(),
        name: "1w6ts fresh 5k".to_string(),
        entries: 5_000,
        aim_type: Some("Clicking".to_string()),
        popularity_trend: 0.0,
        new_entries_24h: 0,
        plays: 0,
        top_meta: None,
    };
    let grind_sc = ScenarioRecord {
        lid: "p_100k".to_string(),
        name: "1w6ts legacy 100k".to_string(),
        entries: 100_000,
        aim_type: Some("Clicking".to_string()),
        popularity_trend: 0.0,
        new_entries_24h: 0,
        plays: 0,
        top_meta: None,
    };
    let blowout_sc = ScenarioRecord {
        lid: "p_easy".to_string(),
        name: "1w6ts easy 10k".to_string(),
        entries: 10_000,
        aim_type: Some("Clicking".to_string()),
        popularity_trend: 0.0,
        new_entries_24h: 0,
        plays: 0,
        top_meta: None,
    };
    scenarios.push(unpl_sc.clone());
    scenarios.push(grind_sc.clone());
    scenarios.push(blowout_sc.clone());
    scores.insert(
        "p_100k".to_string(),
        ScoreRecord {
            user: Some(UserScore {
                rank: 9_000, // 91.0% vs ~96.5% expected -> modest dL ~ +1.0
                score: "130".to_string(),
                date: "2026-05-01".to_string(),
            }),
            friends: vec![],
        },
    );
    scores.insert(
        "p_easy".to_string(),
        ScoreRecord {
            user: Some(UserScore {
                rank: 5_000, // 50.0% vs ~95% expected -> huge dL ~ +3.0
                score: "60".to_string(),
                date: "2026-05-01".to_string(),
            }),
            friends: vec![],
        },
    );
    played_lids.insert("p_100k".to_string());
    played_lids.insert("p_easy".to_string());

    let bal_model = PotentialModel::fit(&scenarios, &scores, ClimbPreset::Balanced.to_profile());
    let vel_model = PotentialModel::fit(&scenarios, &scores, ClimbPreset::MaxVelocity.to_profile());
    let push_model = PotentialModel::fit(&scenarios, &scores, ClimbPreset::PbPush.to_profile());

    let bd_unpl = bal_model.evaluate_scenario(&unpl_sc, None, None, &played_lids);
    let bd_grind = bal_model.evaluate_scenario(&grind_sc, scores.get("p_100k"), None, &played_lids);
    let bd_blowout =
        bal_model.evaluate_scenario(&blowout_sc, scores.get("p_easy"), None, &played_lids);

    assert!((bd_unpl.capture_factor - 0.80).abs() < 1e-6);
    assert!(
        bd_blowout.capture_factor > bd_grind.capture_factor + 0.25,
        "huge logit gap ({}) must have much higher capture odds than modest gap ({})",
        bd_blowout.capture_factor,
        bd_grind.capture_factor
    );
    assert!(
        bd_unpl.final_potential > bd_grind.final_potential,
        "guaranteed 5k unplayed ({}) should outrank low-odds 100k grind ({})",
        bd_unpl.final_potential,
        bd_grind.final_potential
    );

    // MaxVelocity boosts unplayed further; PbPush restores priority to high-headroom played map.
    let vel_unpl = vel_model.evaluate_scenario(&unpl_sc, None, None, &played_lids);
    let push_grind =
        push_model.evaluate_scenario(&grind_sc, scores.get("p_100k"), None, &played_lids);
    let push_unpl = push_model.evaluate_scenario(&unpl_sc, None, None, &played_lids);
    assert!(vel_unpl.final_potential > bd_unpl.final_potential);
    assert!(push_grind.final_potential > bd_grind.final_potential);
    assert!(push_grind.final_potential > push_unpl.final_potential);

    // Bayesian calibration rejects < 10 events cleanly.
    let sparse_err = calibrate_profile_from_events(&PotentialProfile::default(), &[]).unwrap_err();
    assert!(sparse_err.contains("at least 10"));

    // Build 18 synthetic local_run events mirroring real session dynamics:
    // 6 unplayed at ~70% realization, 4 high-dL played hits, 8 modest-dL played stalls.
    let mut events = Vec::new();
    for i in 0..6 {
        events.push(ScoreEventRecord {
            recorded_at: 1_700_000_000 + i * 60,
            lid: format!("u{i}"),
            scenario_name: format!("Unpl {i}"),
            trigger: "local_run".to_string(),
            entries_before: Some(6_000),
            entries_after: 6_000,
            rank_before: None,
            rank_after: 1_800,
            score_before: None,
            score_after: "100".to_string(),
            climb_points_delta: 4_200,
            net_points_delta: 4_200,
            potential_before: Some(5_400),
            expected_pct_before: Some(90.0),
            recent_runs_count: 1,
            recent_duration_secs: Some(60.0),
            ..Default::default()
        });
    }
    for i in 0..4 {
        events.push(ScoreEventRecord {
            recorded_at: 1_700_001_000 + i * 60,
            lid: format!("hi{i}"),
            scenario_name: format!("Easy {i}"),
            trigger: "local_run".to_string(),
            entries_before: Some(10_000),
            entries_after: 10_000,
            rank_before: Some(4_000), // 60% vs 95% -> dL = +2.54
            rank_after: 1_800,
            score_before: Some("80".to_string()),
            score_after: "100".to_string(),
            climb_points_delta: 2_200,
            net_points_delta: 2_200,
            potential_before: Some(3_500),
            expected_pct_before: Some(95.0),
            recent_runs_count: 1,
            recent_duration_secs: Some(60.0),
            ..Default::default()
        });
    }
    for i in 0..8 {
        events.push(ScoreEventRecord {
            recorded_at: 1_700_002_000 + i * 60,
            lid: format!("lo{i}"),
            scenario_name: format!("Grind {i}"),
            trigger: "local_run".to_string(),
            entries_before: Some(80_000),
            entries_after: 80_000,
            rank_before: Some(10_000), // 87.5% vs 95.5% -> dL = +1.11
            rank_after: 10_000,
            score_before: Some("120".to_string()),
            score_after: "120".to_string(),
            climb_points_delta: 0,
            net_points_delta: 0,
            potential_before: Some(6_400),
            expected_pct_before: Some(95.5),
            recent_runs_count: (i + 1) as u32,
            recent_duration_secs: Some(60.0),
            ..Default::default()
        });
    }

    let cal = calibrate_profile_from_events(&PotentialProfile::default(), &events).unwrap();
    assert_eq!(cal.total_runs, 18);
    assert_eq!(cal.unplayed_runs, 6);
    assert_eq!(cal.played_runs, 12);
    assert!(
        cal.new_mae < cal.old_mae * 0.5,
        "calibration should sharply lower MAE ({} -> {})",
        cal.old_mae,
        cal.new_mae
    );
    assert!(cal.profile.capture_logit_center > 1.55);
    assert!(
        cal.profile.unplayed_capture_rate >= 0.65 && cal.profile.unplayed_capture_rate <= 0.85
    );
}

#[test]
fn test_smart_autoplay_decisions_config_and_rolling_session_metrics() {
    use std::collections::VecDeque;

    use kovaaks_tracker::config::{AppConfig, AutoplayMode, load_config, save_config};
    use kovaaks_tracker::db::ScoreEventRecord;
    use kovaaks_tracker::ui::analytics::{SESSION_INACTIVITY_GAP_SECS, compute_calibration_metrics};
    use kovaaks_tracker::ui::{SmartAutoplayDecision, decide_smart_autoplay_step};
    use kovaaks_tracker::worker::AnalyticsSnapshot;

    // 1. Config persistence & clamping for AutoplayMode and autoplay_max_dry_runs.
    let dir = TempDir::new().unwrap();
    let cfg_path = dir.path().join("config.json");
    let mut cfg = AppConfig::default();
    assert_eq!(cfg.autoplay_mode, AutoplayMode::SmartRotate);
    assert_eq!(cfg.autoplay_max_dry_runs, 3);
    cfg.autoplay_mode = AutoplayMode::EveryRun;
    cfg.autoplay_max_dry_runs = 5;
    save_config(&cfg_path, &cfg).unwrap();
    let reloaded = load_config(dir.path());
    assert_eq!(reloaded.config.autoplay_mode, AutoplayMode::EveryRun);
    assert_eq!(reloaded.config.autoplay_max_dry_runs, 5);

    // Out-of-range dry runs clamp safely to 1..=10.
    fs::write(&cfg_path, r#"{"autoplay_max_dry_runs": 99}"#).unwrap();
    assert_eq!(load_config(dir.path()).config.autoplay_max_dry_runs, 10);
    fs::write(&cfg_path, r#"{"autoplay_max_dry_runs": 0}"#).unwrap();
    assert_eq!(load_config(dir.path()).config.autoplay_max_dry_runs, 1);

    // 2. Smart Autoplay Stay vs Rotate + anti-ping-pong logic.
    let candidates = vec![
        ("TopMap".to_string(), 4_000, false),
        ("ZombieMap".to_string(), 9_000, true),
        ("SecondMap".to_string(), 3_500, false),
        ("ThirdMap".to_string(), 2_800, false),
    ];
    let mut recent = VecDeque::new();

    // PB hit with strong remaining potential (>= 75% of next candidate): stay for follow-up.
    let dec_stay_pb = decide_smart_autoplay_step(
        "TopMap",
        1_800,
        1,
        0,
        3,
        3_200, // >= 0.75 * 3,500
        &candidates,
        &recent,
    );
    assert!(matches!(dec_stay_pb, SmartAutoplayDecision::Stay { .. }));

    // PB hit that captured most of the juice -> rotate to SecondMap (skipping ZombieMap).
    let dec_rot_pb = decide_smart_autoplay_step(
        "TopMap",
        5_000,
        1,
        0,
        3,
        600,
        &candidates,
        &recent,
    );
    assert!(matches!(
        dec_rot_pb,
        SmartAutoplayDecision::RotateTo { ref next_scenario, .. } if next_scenario == "SecondMap"
    ));

    // Dry run 1/3 with solid potential -> stay for retry.
    let dec_stay_dry = decide_smart_autoplay_step(
        "TopMap",
        0,
        1,
        1,
        3,
        3_000,
        &candidates,
        &recent,
    );
    assert!(matches!(dec_stay_dry, SmartAutoplayDecision::Stay { .. }));

    // Dry run 3/3 hitting max_dry_runs -> rotate, respecting recently_rotated anti-ping-pong.
    recent.push_back("SecondMap".to_string());
    let dec_rot_dry = decide_smart_autoplay_step(
        "TopMap",
        0,
        3,
        3,
        3,
        3_000,
        &candidates,
        &recent,
    );
    assert!(matches!(
        dec_rot_dry,
        SmartAutoplayDecision::RotateTo { ref next_scenario, .. } if next_scenario == "ThirdMap"
    ));

    // Early rotation when potential decayed below 55% of top candidate even on dry run 1/3.
    recent.clear();
    let dec_rot_decay = decide_smart_autoplay_step(
        "TopMap",
        0,
        1,
        1,
        3,
        1_200, // < 0.55 * 3,500
        &candidates,
        &recent,
    );
    assert!(matches!(
        dec_rot_decay,
        SmartAutoplayDecision::RotateTo { ref next_scenario, .. } if next_scenario == "SecondMap"
    ));

    // 3. Rolling active-session metrics split sessions cleanly across the 45-min inactivity gap.
    let now = 1_700_010_000i64;
    let mk_ev = |ts: i64, climb: i64| ScoreEventRecord {
        recorded_at: ts,
        lid: "1".to_string(),
        scenario_name: "Map".to_string(),
        trigger: "local_run".to_string(),
        entries_before: Some(5_000),
        entries_after: 5_000,
        rank_before: Some(1_000),
        rank_after: 1_000 - climb.max(0),
        score_before: Some("100".to_string()),
        score_after: "105".to_string(),
        climb_points_delta: climb,
        net_points_delta: climb,
        potential_before: Some(1_500),
        expected_pct_before: Some(90.0),
        recent_runs_count: 1,
        recent_duration_secs: Some(60.0),
        ..Default::default()
    };
    let snap = AnalyticsSnapshot {
        // Newest-first: 2 recent runs (10m & 15m ago) + 1 older run (2h ago, outside 45m gap).
        local_run_events: vec![
            mk_ev(now - 600, 1_500),
            mk_ev(now - 900, 0),
            mk_ev(now - SESSION_INACTIVITY_GAP_SECS - 3_600, 4_000),
        ],
        session_runs_24h: 3,
        session_duration_secs_24h: 180.0,
    };
    let m = compute_calibration_metrics(&snap, now);
    assert_eq!(m.climb_24h, 5_500);
    assert_eq!(m.active_session_runs, 2);
    assert_eq!(m.active_session_hits, 1);
    assert_eq!(m.active_session_climb, 1_500);
    assert!(m.active_session_pts_per_hour.is_some());

    // After >45m of inactivity, active session resets to 0 while 24h climb remains intact.
    let m_idle = compute_calibration_metrics(&snap, now + SESSION_INACTIVITY_GAP_SECS + 1_000);
    assert_eq!(m_idle.active_session_runs, 0);
    assert_eq!(m_idle.climb_24h, 5_500);
}

#[test]
fn test_potential_profile_atomic_persistence_and_sanitization() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("potential_profile.json");

    // Missing file auto-creates default JSON.
    let def = load_potential_profile(&path).unwrap();
    assert_eq!(def, PotentialProfile::default());
    assert!(path.exists());

    // Custom values round-trip cleanly and sanitize out-of-range fields.
    let custom = PotentialProfile {
        name: "My Custom Climb".to_string(),
        friend_anchor_weight: 1.5,
        tie_wall_weight: 99.0, // clamped to 2.0
        plateau_start_runs: 0, // clamped to 1
        duration_normalize: false,
        ..Default::default()
    };
    save_potential_profile(&path, &custom).unwrap();
    let loaded = load_potential_profile(&path).unwrap();
    assert_eq!(loaded.name, "My Custom Climb");
    assert!((loaded.friend_anchor_weight - 1.5).abs() < 1e-9);
    assert!((loaded.tie_wall_weight - 2.0).abs() < 1e-9);
    assert_eq!(loaded.plateau_start_runs, 1);
    assert!(!loaded.duration_normalize);

    // Invalid JSON returns Err so live watcher preserves previous valid profile.
    fs::write(&path, "{ invalid json").unwrap();
    assert!(load_potential_profile(&path).is_err());
}

#[test]
fn test_csv_full_metrics_abort_filtering_run_history_and_schema_migration() {
    let dir = TempDir::new().unwrap();
    let stats_dir = dir.path().join("stats");
    fs::create_dir_all(&stats_dir).unwrap();

    let clean1 = "beanTS - Challenge - 2026.10.01-12.00.00 Stats.csv";
    let abort_early = "beanTS - Challenge - 2026.10.01-12.01.10 Stats.csv";
    let abort_rapid = "beanTS - Challenge - 2026.10.01-12.01.20 Stats.csv";
    let clean2 = "beanTS - Challenge - 2026.10.01-12.03.00 Stats.csv";

    fs::write(
        stats_dir.join(clean1),
        "Weapon,Shots,Hits,Damage Done,Damage Possible,Efficiency,Cheated,OverShots\n\
         SemiAuto,100,80,8000.0,10000.0,0.80,0,0\n\n\
         Kills:,40\nFight Time:,60.0\nTime Remaining:,0.0\nPause Count:,0\nPause Duration:,0.0\nScore:,120.0\n",
    )
    .unwrap();
    // Instant restart at 2.2s with 57.8s remaining.
    fs::write(
        stats_dir.join(abort_early),
        "Kills:,1\nFight Time:,2.2\nTime Remaining:,57.8\nScore:,12.0\n",
    )
    .unwrap();
    // Rapid low-score restart 10s later without Time Remaining.
    fs::write(
        stats_dir.join(abort_rapid),
        "Kills:,2\nFight Time:,8.0\nTime Remaining:,52.0\nScore:,18.0\n",
    )
    .unwrap();
    // Second clean completed run improving PB.
    fs::write(
        stats_dir.join(clean2),
        "Weapon,Shots,Hits,Damage Done,Damage Possible,Efficiency,Cheated,OverShots\n\
         SemiAuto,100,88,8800.0,10000.0,0.88,0,0\n\n\
         Kills:,44\nFight Time:,60.0\nTime Remaining:,0.0\nPause Count:,1\nPause Duration:,2.5\nScore:,132.0\n",
    )
    .unwrap();

    let parsed = read_run_metrics_from_csv(&stats_dir.join(clean2)).unwrap();
    assert!((parsed.score - 132.0).abs() < 1e-9);
    assert_eq!(parsed.duration_secs, Some(60.0));
    assert_eq!(parsed.kills, Some(44));
    assert_eq!(parsed.shots, Some(100));
    assert_eq!(parsed.hits, Some(88));
    assert!((parsed.accuracy.unwrap() - 0.88).abs() < 1e-6);
    assert_eq!(parsed.pause_count, Some(1));

    let mut cached = HashMap::new();
    let mut known = HashSet::new();
    let now = NaiveDateTime::parse_from_str("2026-10-01T12:15:00", "%Y-%m-%dT%H:%M:%S").unwrap();
    let upd = parse_local_stats_incremental(&stats_dir, &mut cached, &mut known, Some(now));

    let st = &upd.stats["beanTS"];
    assert_eq!(st.count, 2, "aborted restarts must not inflate clean run count");
    assert_eq!(st.aborted_count, 2);
    assert_eq!(st.best_score, Some(132.0));
    assert_eq!(st.median_duration_secs, Some(60.0));
    assert_eq!(st.clean_recent_scores, vec![120.0, 132.0]);
    assert_eq!(st.recent_median_score, Some(126.0));
    assert_eq!(upd.new_run_rows.len(), 4);
    assert_eq!(
        upd.new_run_rows.iter().filter(|r| r.is_aborted).count(),
        2
    );

    // Persist into SQLite & verify run_history + summarize_recent_burst.
    let db_path = dir.path().join("cache.sqlite");
    let db = CacheDb::open_at(&db_path).unwrap();
    db.save_local_stats_delta_with_runs(
        &upd.updated_records,
        &upd.newly_parsed_files,
        &upd.new_run_rows,
    )
    .unwrap();

    let hist = db.load_run_history_for_scenario("beanTS", 10).unwrap();
    assert_eq!(hist.len(), 4);
    let (burst_runs, burst_dur) = db
        .summarize_recent_burst("beanTS", "2026-10-01T11:50:00")
        .unwrap();
    assert_eq!(burst_runs, 2);
    assert_eq!(burst_dur, Some(120.0));

    // Reload local stats cache from SQLite to confirm new columns round-trip cleanly.
    let (reloaded_records, _) = db.load_local_stats_cache().unwrap();
    assert_eq!(reloaded_records["beanTS"].aborted_count, 2);
    assert_eq!(reloaded_records["beanTS"].recent_durations, vec![60.0, 60.0]);

    // Verify idempotent migration from a legacy v3 `local_stats` schema lacking new columns.
    let legacy_path = dir.path().join("legacy.sqlite");
    {
        let conn = rusqlite::Connection::open(&legacy_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE local_stats (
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
            );",
        )
        .unwrap();
    }
    let migrated_db = CacheDb::open_at(&legacy_path).unwrap();
    let (recs, _) = migrated_db.load_local_stats_cache().unwrap();
    assert!(recs.is_empty());
}

#[test]
fn test_score_events_logging_for_local_runs_and_refresh_deltas() {
    let dir = TempDir::new().unwrap();
    let db = CacheDb::open_at(dir.path().join("cache.sqlite")).unwrap();
    db.replace_scenarios(&[
        ("10".to_string(), "beanTS".to_string(), 100_000, Some("Target Switching".to_string())),
        ("20".to_string(), "New Map".to_string(), 5_000, Some("Clicking".to_string())),
    ])
    .unwrap();
    db.reset_score_checks_if_account_changed("Alice").unwrap();

    // 1. Initial refresh backfill of an existing score must NOT spam score_events.
    db.upsert_scores_and_checks_batch(&[(
        "10".to_string(),
        100_000,
        Some(UserScore {
            rank: 10_000,
            score: "130".to_string(),
            date: "2026-10-01".to_string(),
        }),
        vec![],
        1_700_000_000,
    )])
    .unwrap();
    assert!(db.load_recent_score_events(10).unwrap().is_empty());

    // Mark "20" as previously checked empty (unplayed).
    db.upsert_scores_and_checks_batch(&[("20".to_string(), 5_000, None, vec![], 1_700_000_010)])
        .unwrap();
    assert!(db.load_recent_score_events(10).unwrap().is_empty());

    // 2. Local run improves rank 10,000 -> 6,500 while entries grew 100,000 -> 100,200.
    let mut ctx = HashMap::new();
    ctx.insert(
        "10".to_string(),
        ScoreEventContext {
            potential_before: Some(8_100),
            expected_pct_before: Some(98.0),
            recent_runs_count: 2,
            recent_duration_secs: Some(120.0),
            ..Default::default()
        },
    );
    db.upsert_scores_and_checks_batch_logged(
        &[(
            "10".to_string(),
            100_200,
            Some(UserScore {
                rank: 6_500,
                score: "142".to_string(),
                date: "2026-10-02".to_string(),
            }),
            vec![],
            1_700_000_500,
        )],
        "local_run",
        Some(&ctx),
    )
    .unwrap();

    // 3. Previously empty-checked scenario gets its first score on a refresh.
    db.upsert_scores_and_checks_batch(&[(
        "20".to_string(),
        5_000,
        Some(UserScore {
            rank: 500,
            score: "95".to_string(),
            date: "2026-10-02".to_string(),
        }),
        vec![],
        1_700_000_600,
    )])
    .unwrap();

    let events = db.load_recent_score_events(10).unwrap();
    assert_eq!(events.len(), 2);

    // Newest first: first score on "New Map" (5,000 - 500 + 1 = 4,501)
    assert_eq!(events[0].lid, "20");
    assert_eq!(events[0].trigger, "refresh");
    assert_eq!(events[0].rank_before, None);
    assert_eq!(events[0].rank_after, 500);
    assert_eq!(events[0].climb_points_delta, 4_501);

    // Second newest: local_run on "beanTS" separates climb (+3,500) from net (+3,700 incl. 200 entry drift)
    assert_eq!(events[1].lid, "10");
    assert_eq!(events[1].trigger, "local_run");
    assert_eq!(events[1].rank_before, Some(10_000));
    assert_eq!(events[1].rank_after, 6_500);
    assert_eq!(events[1].climb_points_delta, 3_500);
    assert_eq!(events[1].net_points_delta, 3_700);
    assert_eq!(events[1].potential_before, Some(8_100));
    assert_eq!(events[1].expected_pct_before, Some(98.0));
    assert_eq!(events[1].recent_runs_count, 2);
    assert_eq!(events[1].recent_duration_secs, Some(120.0));

    // Switching accounts clears score_events too.
    assert!(db.reset_score_checks_if_account_changed("Bob").unwrap());
    assert!(db.load_recent_score_events(10).unwrap().is_empty());
}

#[test]
fn test_profile_watcher_live_reloads_on_edit() {
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    let dir = TempDir::new().unwrap();
    let profile_path = dir.path().join("potential_profile.json");
    let initial = load_potential_profile(&profile_path).unwrap();

    let (tx, rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let notifier = UiNotifier::new(tx, Arc::new(|| {}));
    spawn_profile_watcher(
        profile_path.clone(),
        initial.clone(),
        Arc::clone(&stop),
        notifier,
    );

    // Give watcher a moment to arm, then save a modified profile atomically.
    std::thread::sleep(Duration::from_millis(120));
    let updated = PotentialProfile {
        name: "Live Tweaked".to_string(),
        friend_anchor_weight: 1.4,
        ..initial
    };
    save_potential_profile(&profile_path, &updated).unwrap();

    let mut received = None;
    for _ in 0..20 {
        match rx.recv_timeout(Duration::from_millis(150)) {
            Ok(WorkerEvent::PotentialProfileReloaded { profile, .. }) => {
                received = Some(profile);
                break;
            }
            Ok(_) => {}
            Err(_) => {}
        }
    }
    stop.store(true, Ordering::Relaxed);
    let reloaded = received.expect("expected PotentialProfileReloaded event after editing JSON");
    assert_eq!(reloaded.name, "Live Tweaked");
    assert!((reloaded.friend_anchor_weight - 1.4).abs() < 1e-9);
}

#[test]
fn test_column_menu_groups_cover_all_columns_without_duplicates() {
    use kovaaks_tracker::constants::ALL_COLUMNS;
    use kovaaks_tracker::ui::COLUMN_MENU_GROUPS;
    use std::collections::HashSet;

    let mut seen = HashSet::new();
    for &(title, indices) in COLUMN_MENU_GROUPS {
        assert!(!title.is_empty());
        assert!(!indices.is_empty());
        for &idx in indices {
            assert!(
                idx < ALL_COLUMNS.len(),
                "column index {idx} out of range for group {title}"
            );
            assert!(
                seen.insert(idx),
                "duplicate column index {idx} ({}) in COLUMN_MENU_GROUPS",
                ALL_COLUMNS[idx]
            );
        }
    }
    assert_eq!(
        seen.len(),
        ALL_COLUMNS.len(),
        "COLUMN_MENU_GROUPS must include every column in ALL_COLUMNS"
    );
}

#[test]
fn test_column_picker_headless_rendering_and_interactions() {
    use kovaaks_tracker::constants::ALL_COLUMNS;
    use kovaaks_tracker::ui::{ColumnMenuAction, render_column_picker_contents, theme};

    let ctx = egui::Context::default();
    theme::apply_theme(&ctx);

    let vis = Some(vec![
        "Scenario".to_string(),
        "Entry Count".to_string(),
        "Potential".to_string(),
        "Percentile".to_string(),
    ]);
    let mut auto_hidden = vec![false; ALL_COLUMNS.len()];
    auto_hidden[10] = true; // Friend Rank auto-hidden

    let run_picker = |ctx: &egui::Context,
                      vis_cfg: &Option<Vec<String>>,
                      auto_hid: &[bool],
                      events: Vec<egui::Event>|
     -> (Option<ColumnMenuAction>, egui::Rect) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 800.0),
            )),
            events,
            ..Default::default()
        };
        let mut action = None;
        let mut rect = egui::Rect::NOTHING;
        let _ = ctx.run(input, |ctx| {
            let area = egui::Area::new(egui::Id::new("test_col_picker"))
                .fixed_pos(egui::pos2(100.0, 100.0))
                .show(ctx, |ui| {
                    action = render_column_picker_contents(ui, vis_cfg, auto_hid, 520.0);
                });
            rect = area.response.rect;
        });
        (action, rect)
    };

    // Run two warmup frames so ScrollArea settles its exact content height.
    let (act, _) = run_picker(&ctx, &vis, &auto_hidden, vec![]);
    assert_eq!(act, None);
    let (act, menu_rect) = run_picker(&ctx, &vis, &auto_hidden, vec![]);
    assert_eq!(act, None);
    assert!(
        (menu_rect.width() - 228.0).abs() < 2.0,
        "expected crisp 228px menu width without stray scrollbar growth, got {menu_rect:?}"
    );
    assert!(
        menu_rect.height() > 420.0 && menu_rect.height() < 560.0,
        "unexpected menu height: {menu_rect:?}"
    );

    // Helper: hover -> press -> release across frames (matching egui hit-testing).
    let click_picker = |vis_cfg: &Option<Vec<String>>, pos: egui::Pos2| {
        let _ = run_picker(&ctx, vis_cfg, &auto_hidden, vec![egui::Event::PointerMoved(pos)]);
        let _ = run_picker(
            &ctx,
            vis_cfg,
            &auto_hidden,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        run_picker(
            &ctx,
            vis_cfg,
            &auto_hidden,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        )
        .0
    };

    // Header quick actions: right-aligned "None" and "All" at top of menu.
    let none_pos = egui::pos2(menu_rect.right() - 18.0, menu_rect.top() + 11.0);
    assert_eq!(
        click_picker(&vis, none_pos),
        Some(ColumnMenuAction::HideOptional)
    );

    let all_pos = egui::pos2(menu_rect.right() - 52.0, menu_rect.top() + 11.0);
    assert_eq!(
        click_picker(&vis, all_pos),
        Some(ColumnMenuAction::ShowAll)
    );

    // When all columns are already visible (`None` in config), clicking "All" is a no-op.
    assert_eq!(click_picker(&None, all_pos), None);

    // When only Scenario is visible, clicking "None" is a no-op.
    let minimal = Some(vec!["Scenario".to_string()]);
    assert_eq!(click_picker(&minimal, none_pos), None);

    // Quick preset row right below header: "Climb" and "Friends" presets.
    let climb_pos = egui::pos2(menu_rect.left() + 72.0, menu_rect.top() + 34.0);
    assert_eq!(click_picker(&vis, climb_pos), Some(ColumnMenuAction::PresetClimb));

    let friends_pos = egui::pos2(menu_rect.left() + 122.0, menu_rect.top() + 34.0);
    assert_eq!(
        click_picker(&vis, friends_pos),
        Some(ColumnMenuAction::PresetFriends)
    );

    // Clicking the pinned "Scenario" row is a no-op, while clicking "Entry Count" right below it toggles.
    let scenario_pos = egui::pos2(menu_rect.center().x, menu_rect.top() + 80.0);
    assert_eq!(click_picker(&vis, scenario_pos), None);

    let entry_count_pos = egui::pos2(menu_rect.center().x, menu_rect.top() + 104.0);
    assert_eq!(
        click_picker(&vis, entry_count_pos),
        Some(ColumnMenuAction::Toggle("Entry Count".to_string()))
    );
}

#[test]
fn test_wiped_total_play_scenarios_verified_and_not_looping_tier0() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("legacy_tp.sqlite");

    // Seed a legacy DB whose `user_played_lids` table predates `verified_score`.
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE user_played_lids (
                lid TEXT PRIMARY KEY,
                last_score TEXT NOT NULL
            );
            INSERT INTO user_played_lids(lid, last_score) VALUES ('94344', '113');",
        )
        .unwrap();
    }

    let db = CacheDb::open_at(&db_path).unwrap();
    db.replace_scenarios(&[
        ("94344".to_string(), "cA y-axis flick".to_string(), 364, Some("Clicking".to_string())),
        ("100".to_string(), "Unsynced New Map".to_string(), 5_000, Some("Clicking".to_string())),
    ])
    .unwrap();

    // Before live /friends verification, legacy row is unverified -> enters Tier 0 and Potential guard.
    let unverified_before = db.load_unverified_user_played_lids().unwrap();
    assert_eq!(unverified_before.get("94344").map(String::as_str), Some("113"));

    let (scenarios, scores_before) = db.load_filtered_scenarios_and_scores(0).unwrap();
    let checks_before = db.load_score_checks().unwrap();
    let (q_before, _) = plan_score_fetch_queue(
        &scenarios,
        &scores_before,
        &checks_before,
        &HashMap::new(),
        &unverified_before,
        true,
        FetchMode::Startup,
        1_700_000_000,
    );
    let wiped_before = q_before.iter().find(|t| t.lid == "94344").unwrap();
    assert_eq!(wiped_before.tier, 0);

    let model = PotentialModel::fit(&scenarios, &scores_before, PotentialProfile::default());
    let guard_before: HashSet<String> = unverified_before.keys().cloned().collect();
    let bd_before = model.evaluate_scenario(&scenarios[1], None, None, &guard_before);
    assert!(bd_before.is_unsynced_played);

    // Live /friends check confirms user is absent (leaderboard wiped), while a friend is present.
    db.upsert_scores_and_checks_batch(&[(
        "94344".to_string(),
        364,
        None,
        vec![FriendScore {
            friend: "Rival".to_string(),
            rank: 50,
            score: "120".to_string(),
            date: "2026-10-01".to_string(),
        }],
        1_700_000_010,
    )])
    .unwrap();

    // Now 94344 is verified for score "113": excluded from unverified set, skipped on Startup, and
    // no longer falsely frozen as "Played (rank not synced yet)".
    let unverified_after = db.load_unverified_user_played_lids().unwrap();
    assert!(!unverified_after.contains_key("94344"));

    let (_, scores_after) = db.load_filtered_scenarios_and_scores(0).unwrap();
    let checks_after = db.load_score_checks().unwrap();
    let (q_after, skipped_after) = plan_score_fetch_queue(
        &scenarios,
        &scores_after,
        &checks_after,
        &HashMap::new(),
        &unverified_after,
        true,
        FetchMode::Startup,
        1_700_000_100,
    );
    assert_eq!(skipped_after, 1);
    assert!(!q_after.iter().any(|t| t.lid == "94344"));

    let guard_after: HashSet<String> = unverified_after.keys().cloned().collect();
    let bd_after = model.evaluate_scenario(
        &scenarios[1],
        scores_after.get("94344"),
        None,
        &guard_after,
    );
    assert!(!bd_after.is_unsynced_played);
    assert!(bd_after.final_potential > 0);

    // Subsequent total-play re-discovery with equivalent score ("113.0") preserves verified state,
    // while a newly discovered scenario ("100") enters unverified.
    db.replace_user_played_lids(
        Some(2),
        &[
            ("94344".to_string(), "113.0".to_string()),
            ("100".to_string(), "99".to_string()),
        ],
    )
    .unwrap();
    let unverified_redisc = db.load_unverified_user_played_lids().unwrap();
    assert!(!unverified_redisc.contains_key("94344"));
    assert_eq!(unverified_redisc.get("100").map(String::as_str), Some("99"));

    // If the user later sets a higher score ("125") on the wiped scenario, it re-enters Tier 0.
    db.replace_user_played_lids(Some(2), &[("94344".to_string(), "125".to_string())])
        .unwrap();
    let unverified_new_pb = db.load_unverified_user_played_lids().unwrap();
    assert_eq!(unverified_new_pb.get("94344").map(String::as_str), Some("125"));

    // Re-verify and confirm `clear_score_checks` resets verified_score too.
    db.upsert_scores_and_checks_batch(&[("94344".to_string(), 364, None, vec![], 1_700_000_200)])
        .unwrap();
    assert!(db.load_unverified_user_played_lids().unwrap().is_empty());
    db.clear_score_checks().unwrap();
    assert!(db.load_unverified_user_played_lids().unwrap().contains_key("94344"));
}

#[test]
fn test_decide_local_history_record_time_prevents_304_stale_stamping() {
    let lm = "Sun, 06 Dec 2026 19:32:31 GMT";
    let expected_dt =
        NaiveDateTime::parse_from_str("2026-12-06T19:32:31", "%Y-%m-%dT%H:%M:%S").unwrap();
    assert_eq!(parse_http_last_modified(lm), Some(expected_dt));
    assert_eq!(parse_http_last_modified("not-a-date"), None);

    // 304 Not Modified on both datasets -> skip local recording (never stamp now onto stale counts).
    assert_eq!(
        decide_local_history_record_time(false, false, false, Some(lm)),
        None
    );
    // Both GitHub scenarios and history updated -> skip (history already merged exact server timestamp).
    assert_eq!(
        decide_local_history_record_time(true, true, false, Some(lm)),
        None
    );
    // Only history updated -> skip.
    assert_eq!(
        decide_local_history_record_time(false, true, false, Some(lm)),
        None
    );
    // Scenarios updated but history failed/unchanged -> record at dataset's Last-Modified timestamp.
    assert_eq!(
        decide_local_history_record_time(true, false, false, Some(lm)),
        Some(Some(expected_dt))
    );
    assert_eq!(
        decide_local_history_record_time(true, false, false, None),
        Some(None)
    );
    // Live API fallback -> record at current UTC wall clock.
    assert_eq!(
        decide_local_history_record_time(false, false, true, None),
        Some(None)
    );
}

#[test]
fn test_coalescing_notifier_caps_backlog_and_preserves_causal_order() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let repaints = Arc::new(AtomicUsize::new(0));
    let repaints_cb = Arc::clone(&repaints);
    let (notifier, rx) = UiNotifier::coalescing(Arc::new(move || {
        repaints_cb.fetch_add(1, Ordering::Relaxed);
    }));

    let make_score = |rank: i64, score: &str| ScoreRecord {
        user: Some(UserScore {
            rank,
            score: score.to_string(),
            date: "2026-12-07".to_string(),
        }),
        friends: Vec::new(),
    };

    // Simulate 30+ minutes of background fetching while UI painting is paused (Wayland occluded):
    // 600 ScoresBatchUpdated + 600 StatusText + 600 Progress events.
    for i in 0..600 {
        let lid = format!("{}", i % 150);
        let rec = if i % 15 == 0 {
            None
        } else {
            Some(make_score(1000 - i as i64, &format!("{i}")))
        };
        notifier.send(WorkerEvent::ScoresBatchUpdated {
            updates: vec![(lid, rec)],
            global_points: 10_000 + i as i64,
        });
        notifier.send(WorkerEvent::StatusText(format!("Sweeping {i}/600")));
        notifier.progress(i as f32 / 600.0, 1.0, false);
    }

    // Queue remains O(1): 1 merged ScoresBatchUpdated + 1 StatusText + 1 Progress.
    assert_eq!(rx.pending_len(), 3);
    assert_eq!(repaints.load(Ordering::Relaxed), 1800);

    let drained = rx.drain();
    assert_eq!(drained.len(), 3);
    assert_eq!(rx.pending_len(), 0);

    match &drained[0] {
        WorkerEvent::ScoresBatchUpdated {
            updates,
            global_points,
        } => {
            assert_eq!(*global_points, 10_599);
            assert_eq!(updates.len(), 150);
            let map: HashMap<_, _> = updates.iter().cloned().collect();
            // i = 585 is the last write to lid "135" (585 % 15 == 0 -> wiped/None).
            assert!(map.get("135").unwrap().is_none());
            // i = 599 is the last write to lid "149".
            let u = map.get("149").unwrap().as_ref().unwrap().user.as_ref().unwrap();
            assert_eq!(u.score, "599");
        }
        other => panic!("expected merged ScoresBatchUpdated, got {other:?}"),
    }
    assert!(matches!(&drained[1], WorkerEvent::StatusText(s) if s == "Sweeping 599/600"));
    assert!(matches!(
        &drained[2],
        WorkerEvent::Progress { current, total, indeterminate }
            if (*current - 599.0 / 600.0).abs() < 1e-6 && (*total - 1.0).abs() < 1e-6 && !indeterminate
    ));

    // Causal order: DataReloaded supersedes older ScoresBatchUpdated and older DataReloaded,
    // while a post-reload ScoresBatchUpdated stays after DataReloaded so it is not lost or reordered.
    notifier.send(WorkerEvent::ScoresBatchUpdated {
        updates: vec![("10".to_string(), Some(make_score(50, "old")))],
        global_points: 100,
    });
    notifier.send(WorkerEvent::DataReloaded {
        scenarios: Vec::new(),
        scores: HashMap::new(),
        local_stats: HashMap::new(),
        zombies: HashSet::new(),
        user_played_lids: HashSet::new(),
        global_points: 200,
    });
    notifier.send(WorkerEvent::DataReloaded {
        scenarios: Vec::new(),
        scores: HashMap::from([("10".to_string(), make_score(25, "fresh_reload"))]),
        local_stats: HashMap::new(),
        zombies: HashSet::new(),
        user_played_lids: HashSet::new(),
        global_points: 300,
    });
    notifier.send(WorkerEvent::ScoresBatchUpdated {
        updates: vec![("20".to_string(), Some(make_score(12, "post_reload")))],
        global_points: 350,
    });
    notifier.send(WorkerEvent::StatusText("Almost done".to_string()));
    notifier.send(WorkerEvent::FetchFinished {
        cancelled: false,
        session_expired: false,
        jwt_token: None,
        status_msg: "Fetch complete".to_string(),
        updated_etags: HashMap::new(),
    });
    notifier.send(WorkerEvent::LocalScoreDetected {
        scenario_name: "1w6ts reload v2".to_string(),
    });

    let drained2 = rx.drain();
    assert_eq!(drained2.len(), 5);
    assert!(matches!(
        &drained2[0],
        WorkerEvent::DataReloaded { global_points: 300, scores, .. }
            if scores.get("10").and_then(|s| s.user.as_ref()).map(|u| u.score.as_str()) == Some("fresh_reload")
    ));
    assert!(matches!(
        &drained2[1],
        WorkerEvent::ScoresBatchUpdated { updates, global_points: 350 }
            if updates.len() == 1 && updates[0].0 == "20"
    ));
    assert!(matches!(&drained2[2], WorkerEvent::StatusText(s) if s == "Almost done"));
    assert!(matches!(
        &drained2[3],
        WorkerEvent::FetchFinished { status_msg, .. } if status_msg == "Fetch complete"
    ));
    assert!(matches!(
        &drained2[4],
        WorkerEvent::LocalScoreDetected { scenario_name } if scenario_name == "1w6ts reload v2"
    ));
}

#[test]
fn test_wall_clock_duration_overrides_fight_time_handles_pauses_and_midnight() {
    use kovaaks_tracker::stats::{compute_wall_clock_duration, parse_hms_seconds};

    let start = parse_hms_seconds("23:59:30.000").unwrap();
    let end_midnight =
        NaiveDateTime::parse_from_str("2026-12-07T00:00:30", "%Y-%m-%dT%H:%M:%S").unwrap();
    let dur_midnight = compute_wall_clock_duration(start, end_midnight, Some(0.0)).unwrap();
    assert!((dur_midnight - 60.0).abs() < 1e-6);

    // Paused 60s run: 72s wall elapsed - 12s pause = 60s active.
    let start_p = parse_hms_seconds("14:10:00.000").unwrap();
    let end_p =
        NaiveDateTime::parse_from_str("2026-12-07T14:11:12", "%Y-%m-%dT%H:%M:%S").unwrap();
    let dur_paused = compute_wall_clock_duration(start_p, end_p, Some(12.0)).unwrap();
    assert!((dur_paused - 60.0).abs() < 1e-6);

    // Implausible >30 min skew returns None so parser falls back cleanly.
    let end_skew =
        NaiveDateTime::parse_from_str("2026-12-07T16:10:00", "%Y-%m-%dT%H:%M:%S").unwrap();
    assert_eq!(compute_wall_clock_duration(start_p, end_skew, None), None);

    // Real CSV fixture: 60s clicking scenario whose `Fight Time` is only 18.0s.
    let dir = TempDir::new().unwrap();
    let click_file = "VT domiClick Intermediate S5 - Challenge - 2026.12.07-14.11.00 Stats.csv";
    fs::write(
        dir.path().join(click_file),
        "Kills:,55\nFight Time:,18.003\nTime Remaining:,0.0\nChallenge Start:,14:10:00.200\n\
         Pause Count:,0\nPause Duration:,0.0\nScore:,1420.0\n",
    )
    .unwrap();
    let parsed = read_run_metrics_from_csv(&dir.path().join(click_file)).unwrap();
    assert!((parsed.fight_time_secs.unwrap() - 18.003).abs() < 1e-6);
    assert!(
        (parsed.duration_secs.unwrap() - 59.8).abs() < 0.05,
        "expected ~59.8s wall-clock duration instead of 18s Fight Time, got {:?}",
        parsed.duration_secs
    );

    // Legitimate 5-second scenario (~4.8s wall-clock, 0s remaining) is kept and not aborted.
    let short_file = "Jumbo Tile Frenzy (5 Seconds) - Challenge - 2026.12.07-14.15.05 Stats.csv";
    fs::write(
        dir.path().join(short_file),
        "Kills:,12\nFight Time:,4.5\nTime Remaining:,0.0\nChallenge Start:,14:15:00.200\n\
         Pause Count:,0\nPause Duration:,0.0\nScore:,24.0\n",
    )
    .unwrap();
    let mut cached = HashMap::new();
    let mut known = HashSet::new();
    let now = NaiveDateTime::parse_from_str("2026-12-07T14:20:00", "%Y-%m-%dT%H:%M:%S").unwrap();
    let upd = parse_local_stats_incremental(dir.path(), &mut cached, &mut known, Some(now));
    let short_st = &upd.stats["Jumbo Tile Frenzy (5 Seconds)"];
    assert_eq!(short_st.count, 1);
    assert_eq!(short_st.aborted_count, 0);
    assert!(
        short_st
            .median_duration_secs
            .is_some_and(|d| (d - 4.8).abs() < 0.05)
    );
}

#[test]
fn test_load_scenario_history_local_run_filter_and_session_duration() {
    let dir = TempDir::new().unwrap();
    let db = CacheDb::open_at(dir.path().join("cache.sqlite")).unwrap();
    db.replace_scenarios(&[
        ("10".to_string(), "beanTS".to_string(), 100_000, Some("Target Switching".to_string())),
        ("20".to_string(), "DriftMap".to_string(), 5_000, Some("Clicking".to_string())),
    ])
    .unwrap();

    // Record 3 hourly history points and verify load_scenario_history returns chronological order.
    let t0 = NaiveDateTime::parse_from_str("2026-12-05T10:00:00", "%Y-%m-%dT%H:%M:%S").unwrap();
    let t1 = NaiveDateTime::parse_from_str("2026-12-06T10:00:00", "%Y-%m-%dT%H:%M:%S").unwrap();
    let t2 = NaiveDateTime::parse_from_str("2026-12-07T10:00:00", "%Y-%m-%dT%H:%M:%S").unwrap();
    db.record_history_points(&[("10".to_string(), 99_500)], Some(t0))
        .unwrap();
    db.record_history_points(&[("10".to_string(), 99_800)], Some(t1))
        .unwrap();
    db.record_history_points(&[("10".to_string(), 100_000)], Some(t2))
        .unwrap();

    let hist = db.load_scenario_history("10").unwrap();
    assert_eq!(hist.len(), 3);
    assert_eq!(hist[0].1, 99_500);
    assert_eq!(hist[2].1, 100_000);
    assert!(db.load_scenario_history("missing").unwrap().is_empty());

    // Seed initial scores, then trigger one passive refresh drift and one local_run climb.
    db.upsert_scores_and_checks_batch(&[
        (
            "10".to_string(),
            100_000,
            Some(UserScore {
                rank: 10_000,
                score: "130".to_string(),
                date: "2026-12-06".to_string(),
            }),
            vec![],
            1_700_000_000,
        ),
        (
            "20".to_string(),
            5_000,
            Some(UserScore {
                rank: 500,
                score: "90".to_string(),
                date: "2026-12-06".to_string(),
            }),
            vec![],
            1_700_000_000,
        ),
    ])
    .unwrap();

    // Refresh passive drift on "20" (rank 500 -> 503).
    db.upsert_scores_and_checks_batch(&[(
        "20".to_string(),
        5_010,
        Some(UserScore {
            rank: 503,
            score: "90".to_string(),
            date: "2026-12-07".to_string(),
        }),
        vec![],
        1_700_000_200,
    )])
    .unwrap();

    // Local run climb on "10" (rank 10,000 -> 9,400).
    let mut ctx = HashMap::new();
    ctx.insert(
        "10".to_string(),
        ScoreEventContext {
            potential_before: Some(7_000),
            expected_pct_before: Some(97.0),
            recent_runs_count: 1,
            recent_duration_secs: Some(60.0),
            ..Default::default()
        },
    );
    let returned = db
        .upsert_scores_and_checks_batch_logged(
            &[(
                "10".to_string(),
                100_000,
                Some(UserScore {
                    rank: 9_400,
                    score: "135".to_string(),
                    date: "2026-12-07".to_string(),
                }),
                vec![],
                1_700_000_300,
            )],
            "local_run",
            Some(&ctx),
        )
        .unwrap();
    assert_eq!(returned.len(), 1);
    assert_eq!(returned[0].climb_points_delta, 600);

    // `load_local_run_score_events` excludes passive refresh drift events.
    let all_ev = db.load_recent_score_events(20).unwrap();
    assert_eq!(all_ev.len(), 2);
    let local_ev = db.load_local_run_score_events(20).unwrap();
    assert_eq!(local_ev.len(), 1);
    assert_eq!(local_ev[0].lid, "10");

    // `summarize_session_run_time` excludes aborted runs and sums clean durations cleanly.
    let stats_dir = dir.path().join("stats");
    fs::create_dir_all(&stats_dir).unwrap();
    fs::write(
        stats_dir.join("beanTS - Challenge - 2026.12.07-12.01.00 Stats.csv"),
        "Kills:,30\nChallenge Start:,12:00:00.000\nTime Remaining:,0.0\nScore:,130.0\n",
    )
    .unwrap();
    fs::write(
        stats_dir.join("beanTS - Challenge - 2026.12.07-12.01.10 Stats.csv"),
        "Kills:,0\nChallenge Start:,12:01:08.000\nTime Remaining:,58.0\nScore:,5.0\n",
    )
    .unwrap();
    fs::write(
        stats_dir.join("beanTS - Challenge - 2026.12.07-12.02.30 Stats.csv"),
        "Kills:,35\nChallenge Start:,12:01:30.000\nTime Remaining:,0.0\nScore:,135.0\n",
    )
    .unwrap();
    let mut cached = HashMap::new();
    let mut known = HashSet::new();
    let now = NaiveDateTime::parse_from_str("2026-12-07T12:10:00", "%Y-%m-%dT%H:%M:%S").unwrap();
    let upd = parse_local_stats_incremental(&stats_dir, &mut cached, &mut known, Some(now));
    db.save_local_stats_delta_with_runs(
        &upd.updated_records,
        &upd.newly_parsed_files,
        &upd.new_run_rows,
    )
    .unwrap();
    let (clean_runs, active_secs) = db.summarize_session_run_time("2026-12-07T00:00:00").unwrap();
    assert_eq!(clean_runs, 2);
    assert!((active_secs - 120.0).abs() < 0.1);
}

#[test]
fn test_analytics_metrics_feedback_coalescing_and_headless_render() {
    use kovaaks_tracker::db::ScoreEventRecord;
    use kovaaks_tracker::ui::analytics::{
        OpportunityFilter, compute_calibration_metrics, format_run_feedback_banner,
        paint_popularity_sparkline, render_analytics_view,
    };
    use kovaaks_tracker::ui::theme;
    use kovaaks_tracker::worker::{AnalyticsSnapshot, UiNotifier, WorkerEvent};
    use std::sync::Arc;

    let now_unix = 1_750_000_000i64;
    let ev_unpl = ScoreEventRecord {
        recorded_at: now_unix - 120,
        lid: "1".to_string(),
        scenario_name: "VT AvasiveTS Novice S5".to_string(),
        trigger: "local_run".to_string(),
        entries_before: None,
        entries_after: 8_000,
        rank_before: None,
        rank_after: 1_000,
        score_before: None,
        score_after: "120".to_string(),
        climb_points_delta: 7_001,
        net_points_delta: 7_001,
        potential_before: Some(7_500),
        expected_pct_before: Some(95.0),
        recent_runs_count: 1,
        recent_duration_secs: Some(60.0),
        ..Default::default()
    };
    let ev_pb = ScoreEventRecord {
        recorded_at: now_unix - 60,
        lid: "2".to_string(),
        scenario_name: "beanTS".to_string(),
        trigger: "local_run".to_string(),
        entries_before: Some(100_000),
        entries_after: 100_000,
        rank_before: Some(10_000),
        rank_after: 9_400,
        score_before: Some("130".to_string()),
        score_after: "135".to_string(),
        climb_points_delta: 600,
        net_points_delta: 600,
        potential_before: Some(7_000),
        expected_pct_before: Some(97.0),
        recent_runs_count: 2,
        recent_duration_secs: Some(120.0),
        ..Default::default()
    };
    let ev_flat = ScoreEventRecord {
        recorded_at: now_unix - 30,
        lid: "2".to_string(),
        scenario_name: "beanTS".to_string(),
        trigger: "local_run".to_string(),
        entries_before: Some(100_000),
        entries_after: 100_000,
        rank_before: Some(9_400),
        rank_after: 9_400,
        score_before: Some("135".to_string()),
        score_after: "135".to_string(),
        climb_points_delta: 0,
        net_points_delta: 0,
        potential_before: Some(6_400),
        expected_pct_before: Some(97.0),
        recent_runs_count: 3,
        recent_duration_secs: Some(180.0),
        ..Default::default()
    };

    let snap = AnalyticsSnapshot {
        local_run_events: vec![ev_flat.clone(), ev_pb.clone(), ev_unpl.clone()],
        session_runs_24h: 4,
        session_duration_secs_24h: 240.0, // 4 minutes -> 15x/hr
    };
    let m = compute_calibration_metrics(&snap, now_unix);
    assert_eq!(m.climb_24h, 7_601);
    assert_eq!(m.synced_runs_24h, 3);
    assert!((m.pts_per_hour_24h.unwrap() - 114_015.0).abs() < 1.0);
    assert!((m.played_hit_rate_pct.unwrap() - 50.0).abs() < 1e-6);
    assert!((m.unplayed_realization_pct.unwrap() - (7001.0 / 7500.0 * 100.0)).abs() < 0.01);

    let (msg_unpl, col_unpl) = format_run_feedback_banner(&ev_unpl);
    assert!(msg_unpl.contains("first rank #1,000"));
    assert_eq!(col_unpl, theme::AUTOPLAY_GREEN);
    let (msg_pb, _) = format_run_feedback_banner(&ev_pb);
    assert!(msg_pb.contains("+600 climb pts"));
    let (msg_flat, col_flat) = format_run_feedback_banner(&ev_flat);
    assert!(msg_flat.contains("no PB yet"));
    assert_eq!(col_flat, theme::TEXT_SECONDARY);

    // Coalescing queue retains only latest AnalyticsUpdated, ScenarioHistoryLoaded, and RunSyncedFeedback.
    let (notifier, rx) = UiNotifier::coalescing(Arc::new(|| {}));
    notifier.send(WorkerEvent::AnalyticsUpdated(AnalyticsSnapshot::default()));
    notifier.send(WorkerEvent::AnalyticsUpdated(snap.clone()));
    notifier.send(WorkerEvent::ScenarioHistoryLoaded {
        lid: "1".to_string(),
        points: vec![("2026-12-06T00:00:00".to_string(), 100)],
    });
    notifier.send(WorkerEvent::ScenarioHistoryLoaded {
        lid: "2".to_string(),
        points: vec![
            ("2026-12-06T00:00:00".to_string(), 1000),
            ("2026-12-07T00:00:00".to_string(), 1100),
        ],
    });
    notifier.send(WorkerEvent::RunSyncedFeedback {
        event: ev_pb.clone(),
        analytics: snap.clone(),
        allow_auto_rotate: true,
        was_local_dry_fast_path: false,
    });
    let drained = rx.drain();
    assert_eq!(drained.len(), 2, "RunSyncedFeedback supersedes AnalyticsUpdated; history coalesces");
    assert!(matches!(
        &drained[0],
        WorkerEvent::ScenarioHistoryLoaded { lid, .. } if lid == "2"
    ));
    assert!(matches!(&drained[1], WorkerEvent::RunSyncedFeedback { .. }));

    // Headless render of Opportunity Map, Calibration Chart, Recent Gains, and 7-day Popularity Sparkline.
    let scenarios = vec![
        ScenarioRecord {
            lid: "1".to_string(),
            name: "VT AvasiveTS Novice S5".to_string(),
            entries: 8_000,
            aim_type: Some("Target Switching".to_string()),
            popularity_trend: 25.0,
            new_entries_24h: 30,
            plays: 0,
            top_meta: None,
        },
        ScenarioRecord {
            lid: "2".to_string(),
            name: "beanTS".to_string(),
            entries: 100_000,
            aim_type: Some("Target Switching".to_string()),
            popularity_trend: 120.0,
            new_entries_24h: 150,
            plays: 0,
            top_meta: None,
        },
    ];
    let mut scores = HashMap::new();
    scores.insert(
        "2".to_string(),
        ScoreRecord {
            user: Some(UserScore {
                rank: 9_400,
                score: "135".to_string(),
                date: "2026-12-07".to_string(),
            }),
            friends: vec![],
        },
    );
    let (rows, stats) = build_table_rows(
        &scenarios,
        &scores,
        &HashMap::new(),
        &HashSet::new(),
        &HashSet::new(),
        false,
        90_601,
    );

    let ctx = egui::Context::default();
    theme::apply_theme(&ctx);
    let hist_pts = vec![
        ("2026-12-05T00:00:00".to_string(), 99_700),
        ("2026-12-06T00:00:00".to_string(), 99_850),
        ("2026-12-07T00:00:00".to_string(), 100_000),
    ];
    for screen_w in [1400.0_f32, 480.0_f32] {
        for mut logit_x in [false, true] {
            for mut filter in [
                OpportunityFilter::All,
                OpportunityFilter::Played,
                OpportunityFilter::Unplayed,
            ] {
                let raw = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::Vec2::new(screen_w, 600.0),
                    )),
                    ..Default::default()
                };
                let _ = ctx.run(raw, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let _ = render_analytics_view(
                            ui,
                            &rows,
                            &stats.fitted_curve,
                            &snap,
                            Some("beanTS"),
                            &mut filter,
                            &mut logit_x,
                        );
                        paint_popularity_sparkline(ui, &hist_pts, 150, 120.0);
                    });
                });
            }
        }
    }
}

#[test]
fn test_potential_v3_new_signals_custom_rules_and_sandboxed_formula() {
    use chrono::{NaiveDate, NaiveDateTime};
    use kovaaks_tracker::formula_expr::CompiledFormula;
    use kovaaks_tracker::potential::{
        CustomSubtagRule, PotentialModel, PotentialRules,
    };
    use std::sync::Arc;

    let ref_date = NaiveDate::from_ymd_opt(2026, 12, 7).unwrap();
    let mut scenarios = Vec::new();
    let mut scores = HashMap::new();
    for i in 0..12 {
        let lid = format!("b_{i}");
        let entries = 1_000 + i as i64 * 8_000;
        let rank = ((entries as f64) * 0.05).round().max(1.0) as i64;
        scenarios.push(ScenarioRecord {
            lid: lid.clone(),
            name: format!("Baseline Tracking {i}"),
            entries,
            aim_type: Some("Tracking".to_string()),
            popularity_trend: 0.0,
            new_entries_24h: 0,
            plays: entries * 5,
            top_meta: None,
        });
        scores.insert(
            lid,
            ScoreRecord {
                user: Some(UserScore {
                    rank,
                    score: "500".to_string(),
                    date: "2026-12-01".to_string(),
                }),
                friends: vec![],
            },
        );
    }

    // Old PB vs Fresh PB on identical scenario metrics.
    let sc_old = ScenarioRecord {
        lid: "old_pb".to_string(),
        name: "Tracking Arena".to_string(),
        entries: 40_000,
        aim_type: Some("Tracking".to_string()),
        popularity_trend: 1.5,
        new_entries_24h: 400,
        plays: 120_000,
        top_meta: None,
    };
    let sc_fresh = ScenarioRecord {
        lid: "fresh_pb".to_string(),
        name: "Tracking Arena".to_string(),
        entries: 40_000,
        aim_type: Some("Tracking".to_string()),
        popularity_trend: 0.0,
        new_entries_24h: 0,
        plays: 120_000,
        top_meta: None,
    };
    // Unplayed 30s map (name-inferred duration -> 2x pts/min!).
    let sc_30s = ScenarioRecord {
        lid: "u_30s".to_string(),
        name: "Tracking CustomTag 30s".to_string(),
        entries: 5_000,
        aim_type: Some("Tracking".to_string()),
        popularity_trend: 0.0,
        new_entries_24h: 0,
        plays: 15_000,
        top_meta: None,
    };
    scenarios.push(sc_old.clone());
    scenarios.push(sc_fresh.clone());
    scenarios.push(sc_30s.clone());
    scores.insert(
        "old_pb".to_string(),
        ScoreRecord {
            user: Some(UserScore {
                rank: 5_000,
                score: "100".to_string(),
                date: "2024-12-05".to_string(), // 2 years stale!
            }),
            friends: vec![],
        },
    );
    scores.insert(
        "fresh_pb".to_string(),
        ScoreRecord {
            user: Some(UserScore {
                rank: 5_000,
                score: "100".to_string(),
                date: "2026-12-07".to_string(), // Today
            }),
            friends: vec![],
        },
    );

    let rules = Arc::new(PotentialRules {
        custom_subtags: vec![CustomSubtagRule {
            tag: "my_custom".to_string(),
            keywords: vec!["customtag".to_string()],
            logit_bias: 0.0,
            multiplier: 1.2,
        }],
        scenario_overrides: HashMap::from([("fresh_pb".to_string(), 0.5)]),
    });
    let model = PotentialModel::fit_with_extras(
        &scenarios,
        &scores,
        PotentialProfile::default(),
        None,
        Some(Arc::clone(&rules)),
    )
    .with_reference_date(ref_date);

    let now_dt = NaiveDateTime::parse_from_str("2026-12-07T15:00:00", "%Y-%m-%dT%H:%M:%S").unwrap();
    let noisy_ls = LocalScenarioStats {
        count: 6,
        last_played: now_dt,
        trend: 1.0,
        runs_since_recent_pb: 1,
        best_score: Some(100.0),
        runs_since_pb: 1,
        pb_observations: 6,
        recent_sample_count: 6,
        runs_today: 2,
        median_duration_secs: Some(60.0),
        recent_median_score: Some(98.0),
        clean_recent_scores: vec![96.0, 99.0, 97.5, 98.5, 99.5, 98.0],
        aborted_count: 4, // 40% abort rate!
        recent_cm360: None,
    };
    let bd_old = model.evaluate_scenario(&sc_old, scores.get("old_pb"), Some(&noisy_ls), &HashSet::new());
    let bd_fresh = model.evaluate_scenario(&sc_fresh, scores.get("fresh_pb"), None, &HashSet::new());
    let bd_30s = model.evaluate_scenario(&sc_30s, None, None, &HashSet::new());

    assert!(bd_old.pb_age_days.unwrap() > 700.0);
    assert!(bd_old.pb_age_factor > 1.08);
    assert!(bd_old.popularity_factor > 1.04);
    assert!(bd_old.empirical_pb_prob.unwrap() > 0.05);
    assert!(bd_old.abort_factor < 0.96);
    assert!(bd_old.final_potential > bd_fresh.final_potential);
    assert!(bd_30s.duration_inferred);
    assert_eq!(bd_30s.duration_secs, Some(30.0));
    assert!(
        (bd_30s.duration_factor - (82.0 / 52.0)).abs() < 1e-6,
        "expected overhead-aware 82/52=1.577x, got {}",
        bd_30s.duration_factor
    );
    assert!(bd_30s.matched_subtags.iter().any(|t| t == "my_custom"));

    // Sandboxed custom formula script overrides final potential cleanly.
    let formula = Arc::new(
        CompiledFormula::compile(
            "if has_tag(\"my_custom\") { default_potential * 0.5 } else { default_potential }",
        )
        .unwrap(),
    );
    let formula_model = PotentialModel::fit_with_extras(
        &scenarios,
        &scores,
        PotentialProfile::default(),
        Some(formula),
        Some(rules),
    )
    .with_reference_date(ref_date);
    let bd_30s_custom = formula_model.evaluate_scenario(&sc_30s, None, None, &HashSet::new());
    assert!(bd_30s_custom.used_custom_formula);
    let ratio = bd_30s_custom.final_potential as f64 / bd_30s.final_potential as f64;
    assert!((ratio - 0.5).abs() < 0.02, "got ratio {ratio}");
}

#[test]
fn test_telemetry_schema_migration_profile_snapshots_user_actions_and_readonly_eval() {
    use kovaaks_tracker::db::{ProfileSnapshotRecord, UserActionRecord};
    use kovaaks_tracker::eval::{EvalDataset, diff_models, evaluate_model, optimize_profile};
    use kovaaks_tracker::potential::PotentialBreakdown;
    use rusqlite::Connection;

    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("cache.sqlite");

    // 1. Seed a legacy SQLite DB missing `scenarios.plays`, `profile_snapshots`, `user_actions`,
    //    and the 8 new `score_events` columns to prove backward-compatible migration + readonly reads.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE scenarios (
                lid TEXT PRIMARY KEY, name TEXT NOT NULL, entries INTEGER NOT NULL,
                aim_type TEXT, popularity_trend REAL NOT NULL DEFAULT 0.0,
                new_entries_24h INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE scores (
                lid TEXT PRIMARY KEY, user_rank INTEGER, user_score TEXT,
                user_date TEXT, friends_json TEXT
             );
             CREATE TABLE score_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                recorded_at INTEGER NOT NULL, lid TEXT NOT NULL, scenario_name TEXT NOT NULL,
                trigger TEXT NOT NULL, entries_before INTEGER, entries_after INTEGER NOT NULL,
                rank_before INTEGER, rank_after INTEGER NOT NULL, score_before TEXT,
                score_after TEXT NOT NULL, climb_points_delta INTEGER NOT NULL,
                net_points_delta INTEGER NOT NULL, potential_before INTEGER,
                expected_pct_before REAL, recent_runs_count INTEGER NOT NULL DEFAULT 0,
                recent_duration_secs REAL
             );
             INSERT INTO scenarios VALUES ('1', '1w6ts', 10000, 'Clicking', 0.0, 0);
             INSERT INTO scores VALUES ('1', 500, '120', '2025-05-01', NULL);
             INSERT INTO score_events(
                recorded_at, lid, scenario_name, trigger, entries_after, rank_before, rank_after,
                score_after, climb_points_delta, net_points_delta, potential_before, expected_pct_before
             ) VALUES (1700000000, '1', '1w6ts', 'local_run', 10000, 1000, 500, '120', 500, 500, 800, 95.0);",
        )
        .unwrap();
    }

    // Strictly read-only EvalDataset works BEFORE migration!
    let pre_mig = EvalDataset::load_readonly(&db_path, 100, HashSet::new()).unwrap();
    assert_eq!(pre_mig.scenarios.len(), 1);
    assert_eq!(pre_mig.local_run_events.len(), 1);
    assert!(pre_mig.local_run_events[0].profile_hash.is_none());

    // Opening with CacheDb::open_at runs safe ALTER TABLE migrations.
    let db = CacheDb::open_at(&db_path).unwrap();
    let snap = ProfileSnapshotRecord {
        profile_hash: "abc1234567890def".to_string(),
        created_at: 1_700_000_100,
        name: "Test Snap".to_string(),
        note: Some("unit test".to_string()),
        profile_json: serde_json::to_string(&PotentialProfile::default()).unwrap(),
        formula_expr: None,
    };
    db.upsert_profile_snapshot(&snap).unwrap();
    db.log_user_action(&UserActionRecord {
        recorded_at: 1_700_000_200,
        action: "skip".to_string(),
        lid: Some("1".to_string()),
        scenario_name: Some("1w6ts".to_string()),
        queue_rank: Some(1),
        potential_val: Some(800),
        profile_hash: Some(snap.profile_hash.clone()),
        detail: Some("runs=1 dry=1".to_string()),
    })
    .unwrap();

    // Log a rich local_run event with breakdown_before_json, achieved_score, overhead, selection_mode.
    let bd_json = serde_json::to_string(&PotentialBreakdown {
        final_potential: 1_200,
        expected_pct: 96.0,
        logit_gap: Some(1.4),
        pb_age_days: Some(365.0),
        ..Default::default()
    })
    .unwrap();
    let mut ctx_map = HashMap::new();
    ctx_map.insert(
        "1".to_string(),
        ScoreEventContext {
            potential_before: Some(1_200),
            expected_pct_before: Some(96.0),
            recent_runs_count: 2,
            recent_duration_secs: Some(120.0),
            profile_hash: Some(snap.profile_hash.clone()),
            breakdown_before_json: Some(bd_json),
            run_filename: Some("1w6ts - Challenge - 2026.12.07-15.00.00 Stats.csv".to_string()),
            achieved_score: Some(118.5),
            run_duration_secs: Some(59.8),
            overhead_secs: Some(8.2),
            queue_rank_before: Some(2),
            selection_mode: Some("explore".to_string()),
        },
    );
    let logged = db
        .upsert_scores_and_checks_batch_logged(
            &[(
                "1".to_string(),
                10_000,
                Some(UserScore {
                    rank: 500,
                    score: "120".to_string(),
                    date: "2025-05-01".to_string(),
                }),
                vec![],
                1_700_000_300,
            )],
            "local_run",
            Some(&ctx_map),
        )
        .unwrap();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].achieved_score, Some(118.5));
    assert_eq!(logged[0].overhead_secs, Some(8.2));
    assert_eq!(logged[0].selection_mode.as_deref(), Some("explore"));
    assert_eq!(logged[0].queue_rank_before, Some(2));

    // Add enough scenarios to exercise eval, diff, and optimize end-to-end.
    let mut bulk = vec![("1".to_string(), "1w6ts".to_string(), 10_000, Some("Clicking".to_string()))];
    let mut score_batch = Vec::new();
    for i in 2..=25 {
        let lid = i.to_string();
        let ent = 1_000 + i * 2_000;
        bulk.push((lid.clone(), format!("1w6ts map {i}"), ent, Some("Clicking".to_string())));
        if i <= 22 {
            score_batch.push((
                lid,
                Some(UserScore {
                    rank: (ent as f64 * 0.06).round() as i64,
                    score: "100".to_string(),
                    date: "2026-01-01".to_string(),
                }),
                vec![],
            ));
        }
    }
    db.replace_scenarios(&bulk).unwrap();
    db.upsert_scores_batch(&score_batch).unwrap();

    let ds = EvalDataset::load_readonly(&db_path, 100, HashSet::new()).unwrap();
    assert_eq!(ds.profile_snapshots.len(), 1);
    assert_eq!(ds.recent_user_actions.len(), 1);
    assert_eq!(ds.local_run_events.len(), 2);

    let rep = evaluate_model(&ds, &PotentialProfile::default(), None, None, 10);
    assert!(rep.loo.sample_count >= 20);
    assert_eq!(rep.feedback.counts_by_action.get("skip"), Some(&1));

    let cand = PotentialProfile {
        unplayed_multiplier: 1.4,
        ..PotentialProfile::default()
    };
    let diff = diff_models(&ds, &PotentialProfile::default(), None, None, &cand, None, None, 10);
    assert_eq!(diff.top_n, 10);

    let opt = optimize_profile(&ds, &PotentialProfile::default());
    assert!(opt.diff.cand_report.loo.logit_rmse <= opt.diff.base_report.loo.logit_rmse + 1e-4);
}

#[test]
fn test_live_config_watcher_reloads_formula_and_rules_and_keeps_valid_on_error() {
    use kovaaks_tracker::formula_expr::POTENTIAL_FORMULA_FILENAME;
    use kovaaks_tracker::potential::{
        CustomSubtagRule, POTENTIAL_PROFILE_FILENAME, POTENTIAL_RULES_FILENAME, PotentialRules,
        save_potential_profile,
    };
    use kovaaks_tracker::worker::{UiNotifier, WorkerEvent, spawn_live_config_watcher};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    let dir = TempDir::new().unwrap();
    let profile_path = dir.path().join(POTENTIAL_PROFILE_FILENAME);
    let formula_path = dir.path().join(POTENTIAL_FORMULA_FILENAME);
    let rules_path = dir.path().join(POTENTIAL_RULES_FILENAME);
    let initial = PotentialProfile::default();
    save_potential_profile(&profile_path, &initial).unwrap();

    let (notifier, rx) = UiNotifier::coalescing(Arc::new(|| {}));
    let stop = Arc::new(AtomicBool::new(false));
    spawn_live_config_watcher(
        profile_path,
        formula_path.clone(),
        rules_path.clone(),
        initial,
        None,
        PotentialRules::default(),
        Arc::clone(&stop),
        notifier,
    );
    std::thread::sleep(Duration::from_millis(120));

    // 1. Valid formula hot-reloads cleanly.
    fs::write(&formula_path, "default_potential * 1.15\n").unwrap();
    let mut got_formula = false;
    for _ in 0..30 {
        for ev in rx.drain() {
            if let WorkerEvent::PotentialFormulaReloaded { formula, error, .. } = ev
                && error.is_none()
                && formula.is_some()
            {
                got_formula = true;
            }
        }
        if got_formula {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(got_formula, "watcher should reload valid potential_formula.expr");

    // 2. Broken formula reports error while preserving previous compiled formula.
    fs::write(&formula_path, "totally_unknown_var * 2\n").unwrap();
    let mut got_error_keeping_prev = false;
    for _ in 0..30 {
        for ev in rx.drain() {
            if let WorkerEvent::PotentialFormulaReloaded { formula, error, .. } = ev
                && error.is_some()
                && formula.is_some()
            {
                got_error_keeping_prev = true;
            }
        }
        if got_error_keeping_prev {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        got_error_keeping_prev,
        "broken formula must report compile error while retaining prior valid formula"
    );

    // 3. External potential_rules.json hot-reloads cleanly.
    let rules = PotentialRules {
        custom_subtags: vec![CustomSubtagRule {
            tag: "flicktech".to_string(),
            keywords: vec!["flicktech".to_string()],
            logit_bias: 0.1,
            multiplier: 1.1,
        }],
        scenario_overrides: HashMap::from([("123".to_string(), 0.7)]),
    };
    fs::write(&rules_path, serde_json::to_string_pretty(&rules).unwrap()).unwrap();
    let mut got_rules = false;
    for _ in 0..30 {
        for ev in rx.drain() {
            if let WorkerEvent::PotentialRulesReloaded { rules: r, .. } = ev
                && r.custom_subtags.len() == 1
                && r.scenario_overrides.get("123") == Some(&0.7)
            {
                got_rules = true;
            }
        }
        if got_rules {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    stop.store(true, Ordering::Relaxed);
    assert!(got_rules, "watcher should reload potential_rules.json");
}

#[test]
fn test_smart_autoplay_hot_policy_and_exploration_slot() {
    use kovaaks_tracker::potential::AutoplayPolicy;
    use kovaaks_tracker::ui::{SmartAutoplayDecision, decide_smart_autoplay_step_with_policy};
    use std::collections::VecDeque;

    let candidates: Vec<(String, i64, bool)> = (1..=15)
        .map(|i| (format!("Map {i}"), 10_000 - i * 400, false))
        .collect();
    let recent = VecDeque::new();
    let policy = AutoplayPolicy {
        stay_potential_ratio: 0.90,
        decay_potential_ratio: 0.40,
        min_stay_potential: 500,
        max_runs_per_scenario: 4,
        max_dry_runs: Some(2),
        cooldown_len: 8,
        explore_every_n: 3,
        explore_rank_min: 6,
        explore_rank_max: 12,
    };

    // Policy `max_dry_runs: Some(2)` overrides settings value of 5 and forces rotation on 2nd dry run.
    let (dec_rot, is_exp_1) = decide_smart_autoplay_step_with_policy(
        "Map 1", 0, 2, 2, 5, 8_000, &candidates, &recent, &policy, 1,
    );
    assert!(!is_exp_1);
    assert!(matches!(
        dec_rot,
        SmartAutoplayDecision::RotateTo { ref next_scenario, .. } if next_scenario == "Map 2"
    ));

    // On rotation #3 (`explore_every_n == 3`), picks from the exploration rank window [6..=12]!
    let (dec_exp, is_exp_3) = decide_smart_autoplay_step_with_policy(
        "Map 1", 0, 2, 2, 5, 8_000, &candidates, &recent, &policy, 3,
    );
    assert!(is_exp_3);
    match dec_exp {
        SmartAutoplayDecision::RotateTo { next_scenario, reason } => {
            assert!(reason.contains("[Explore]"));
            let idx: usize = next_scenario.strip_prefix("Map ").unwrap().parse().unwrap();
            assert!((6..=12).contains(&idx), "picked Map {idx}");
        }
        other => panic!("expected Explore rotation, got {other:?}"),
    }
}

#[test]
fn test_potential_v35_token_ridge_friend_slope_jensen_overhead_effort_and_expr_replay() {
    use chrono::{NaiveDate, NaiveDateTime};
    use kovaaks_tracker::db::ScoreEventRecord;
    use kovaaks_tracker::eval::{EvalDataset, diff_models, evaluate_model};
    use kovaaks_tracker::formula_expr::CompiledFormula;
    use kovaaks_tracker::potential::PotentialModel;
    use std::sync::Arc;

    let ref_date = NaiveDate::from_ymd_opt(2026, 12, 7).unwrap();
    let mut scenarios = Vec::new();
    let mut scores = HashMap::new();

    // Build 44 played scenarios across two clear token archetypes:
    // - "Novice Entry" scenarios where user averages ~92%
    // - "Advanced Elite" scenarios where user averages ~60%
    // Plus two friends:
    // - "SignalFriend": closely correlated with user across scenarios
    // - "NoisyFriend": uncorrelated erratic ranks (slope ~ 0 -> should be shrunk!)
    for i in 0..44 {
        let lid = format!("s_{i}");
        let is_easy = i % 2 == 0;
        let entries = 2_000 + (i as i64 % 11) * 1_500;
        // Alternate slight spread so LOO variance is realistic.
        let user_pct = if is_easy {
            0.90 + (i % 5) as f64 * 0.012
        } else {
            0.55 + (i % 5) as f64 * 0.025
        };
        let u_rank = ((1.0 - user_pct) * entries as f64).round().clamp(1.0, entries as f64) as i64;
        let sig_pct = (user_pct - 0.03).clamp(0.10, 0.99);
        let sig_rank = ((1.0 - sig_pct) * entries as f64).round().clamp(1.0, entries as f64) as i64;
        // Noisy friend is inverted/random relative to user!
        let noisy_pct = if i % 3 == 0 { 0.92 } else { 0.35 };
        let noisy_rank =
            ((1.0 - noisy_pct) * entries as f64).round().clamp(1.0, entries as f64) as i64;

        scenarios.push(ScenarioRecord {
            lid: lid.clone(),
            name: if is_easy {
                format!("VT Novice Entry Map {i}")
            } else {
                format!("VT Advanced Elite Map {i}")
            },
            entries,
            aim_type: Some("Tracking".to_string()),
            popularity_trend: 2.0,
            new_entries_24h: 2,
            plays: entries * 4,
            top_meta: None,
        });
        scores.insert(
            lid,
            ScoreRecord {
                user: Some(UserScore {
                    rank: u_rank,
                    score: "500".to_string(),
                    date: "2026-12-01".to_string(),
                }),
                friends: vec![
                    FriendScore {
                        friend: "SignalFriend".to_string(),
                        rank: sig_rank,
                        score: "480".to_string(),
                        date: "2026-12-01".to_string(),
                    },
                    FriendScore {
                        friend: "NoisyFriend".to_string(),
                        rank: noisy_rank,
                        score: "400".to_string(),
                        date: "2026-12-01".to_string(),
                    },
                ],
            },
        );
    }

    // Two equal-entry unplayed scenarios with different expected_pct:
    // even with `unplayed_multiplier = 1.35`, they MUST stay differentiated (not clamped flat to E-1!).
    let u_easy = ScenarioRecord {
        lid: "u_easy".to_string(),
        name: "VT Novice Entry Unplayed".to_string(),
        entries: 5_000,
        aim_type: Some("Tracking".to_string()),
        popularity_trend: 50.0,
        new_entries_24h: 50,
        plays: 10_000,
        top_meta: None,
    };
    let u_hard = ScenarioRecord {
        lid: "u_hard".to_string(),
        name: "VT Advanced Elite Unplayed".to_string(),
        entries: 5_000,
        aim_type: Some("Tracking".to_string()),
        popularity_trend: 50.0,
        new_entries_24h: 50,
        plays: 10_000,
        top_meta: None,
    };
    scenarios.push(u_easy.clone());
    scenarios.push(u_hard.clone());

    let high_mult_prof = PotentialProfile {
        unplayed_multiplier: 1.35,
        unplayed_capture_rate: 0.80,
        ..PotentialProfile::default()
    };
    let model = PotentialModel::fit(&scenarios, &scores, high_mult_prof).with_reference_date(ref_date);

    let bd_easy = model.evaluate_scenario(&u_easy, None, None, &HashSet::new());
    let bd_hard = model.evaluate_scenario(&u_hard, None, None, &HashSet::new());
    assert!(
        bd_easy.expected_pct > bd_hard.expected_pct + 15.0,
        "joint token ridge must separate Novice Entry ({:.1}%) vs Advanced Elite ({:.1}%)",
        bd_easy.expected_pct,
        bd_hard.expected_pct
    );
    assert!(
        bd_easy.final_potential > bd_hard.final_potential + 500,
        "unplayed_multiplier=1.35 must not clamp both maps flat at E-1 ({} vs {})",
        bd_easy.final_potential,
        bd_hard.final_potential
    );
    assert!(bd_easy.pred_logit_std > 0.1 && bd_easy.pred_logit_std.is_finite());

    // Jensen expectation lowers expected_pct compared to jensen_correction_weight=0.0 on positive logits.
    let no_jensen_model = PotentialModel::fit(
        &scenarios,
        &scores,
        PotentialProfile {
            jensen_correction_weight: 0.0,
            ..PotentialProfile::default()
        },
    )
    .with_reference_date(ref_date);
    let bd_easy_no_jensen = no_jensen_model.evaluate_scenario(&u_easy, None, None, &HashSet::new());
    assert!(
        bd_easy.expected_pct < bd_easy_no_jensen.expected_pct,
        "Jensen correction should reduce concave sigmoid overestimation ({:.2}% vs {:.2}%)",
        bd_easy.expected_pct,
        bd_easy_no_jensen.expected_pct
    );

    // Overhead parameter cleanly switches 30s scaling: 0s -> 2.0x, 20s -> 1.60x.
    let sc_30s = ScenarioRecord {
        lid: "u_30s_ovh".to_string(),
        name: "VT Novice Entry 30s".to_string(),
        entries: 3_000,
        aim_type: Some("Tracking".to_string()),
        popularity_trend: 0.0,
        new_entries_24h: 0,
        plays: 0,
        top_meta: None,
    };
    let m_ovh0 = PotentialModel::fit(
        &scenarios,
        &scores,
        PotentialProfile {
            duration_overhead_secs: 0.0,
            ..PotentialProfile::default()
        },
    );
    let m_ovh20 = PotentialModel::fit(
        &scenarios,
        &scores,
        PotentialProfile {
            duration_overhead_secs: 20.0,
            ..PotentialProfile::default()
        },
    );
    assert!((m_ovh0.evaluate_scenario(&sc_30s, None, None, &HashSet::new()).duration_factor - 2.0).abs() < 1e-6);
    assert!((m_ovh20.evaluate_scenario(&sc_30s, None, None, &HashSet::new()).duration_factor - 1.6).abs() < 1e-6);

    // Prior-effort factor boosts 1-run cold follow-up and penalizes freshly grinded 15-run PB.
    let now_dt = NaiveDateTime::parse_from_str("2026-12-07T15:00:00", "%Y-%m-%dT%H:%M:%S").unwrap();
    let ls_1run = LocalScenarioStats {
        count: 1,
        last_played: now_dt,
        trend: 1.0,
        runs_since_recent_pb: 0,
        best_score: Some(500.0),
        runs_since_pb: 0,
        pb_observations: 1,
        recent_sample_count: 1,
        runs_today: 1,
        median_duration_secs: Some(60.0),
        recent_median_score: Some(500.0),
        clean_recent_scores: vec![500.0],
        aborted_count: 0,
        recent_cm360: None,
    };
    let ls_15runs = LocalScenarioStats {
        count: 15,
        pb_observations: 15,
        recent_sample_count: 10,
        ..ls_1run.clone()
    };
    let bd_1run = model.evaluate_scenario(&scenarios[0], scores.get("s_0"), Some(&ls_1run), &HashSet::new());
    let bd_15runs = model.evaluate_scenario(&scenarios[0], scores.get("s_0"), Some(&ls_15runs), &HashSet::new());
    assert!(bd_1run.effort_factor > 1.05, "1-run fresh PB follow-up boost: {}", bd_1run.effort_factor);
    assert!(bd_15runs.effort_factor < 0.96, "15-run fresh grind decay: {}", bd_15runs.effort_factor);

    // Dry 1-run opener well below an older leaderboard PB (360 vs 500 = 72%) MUST NOT receive the
    // cold-PB effort boost, and MUST immediately trigger confidence-scaled early readiness penalty.
    let ls_dry_opener = LocalScenarioStats {
        best_score: Some(360.0),
        recent_median_score: Some(360.0),
        clean_recent_scores: vec![360.0],
        ..ls_1run.clone()
    };
    let bd_dry_opener = model.evaluate_scenario(
        &scenarios[0],
        scores.get("s_0"),
        Some(&ls_dry_opener),
        &HashSet::new(),
    );
    assert_eq!(bd_dry_opener.runs_since_pb, 1);
    assert!((bd_dry_opener.effort_factor - 1.0).abs() < 1e-9, "dry opener must not get effort boost: {}", bd_dry_opener.effort_factor);
    assert!(bd_dry_opener.readiness_factor < 0.96, "72% dry opener must immediately penalize readiness: {}", bd_dry_opener.readiness_factor);

    // Verify eval.rs historical replay actually evaluates custom `.expr` formulas!
    let mut events = Vec::new();
    for (i, sc) in scenarios.iter().enumerate().take(8) {
        let lid = format!("s_{i}");
        events.push(ScoreEventRecord {
            recorded_at: 1_700_000_000 + i as i64 * 90,
            lid: lid.clone(),
            scenario_name: sc.name.clone(),
            trigger: "local_run".to_string(),
            entries_before: Some(sc.entries),
            entries_after: sc.entries,
            rank_before: if i % 2 == 0 { None } else { Some(sc.entries / 2) },
            rank_after: sc.entries / 5,
            score_before: None,
            score_after: "500".to_string(),
            climb_points_delta: if i % 2 == 0 { 2_500 } else { 400 },
            net_points_delta: if i % 2 == 0 { 2_500 } else { 400 },
            potential_before: Some(2_000),
            expected_pct_before: Some(85.0),
            run_duration_secs: Some(60.0),
            overhead_secs: Some(15.0),
            ..Default::default()
        });
    }
    let ds = EvalDataset {
        scenarios,
        scores,
        local_stats: HashMap::new(),
        zombies: HashSet::new(),
        user_played_lids: HashSet::new(),
        hidden_lids: HashSet::new(),
        local_run_events: events,
        profile_snapshots: Vec::new(),
        recent_user_actions: Vec::new(),
        reference_date: ref_date,
        benchmark_taxonomy: None,
    };
    let prof = PotentialProfile::default();
    let base_rep = evaluate_model(&ds, &prof, None, None, 10);
    let custom_expr = Arc::new(
        CompiledFormula::compile("if is_unplayed > 0.5 { default_potential * 2.0 } else { default_potential * 0.25 }")
            .unwrap(),
    );
    let diff = diff_models(&ds, &prof, None, None, &prof, Some(custom_expr), None, 10);
    assert!(
        diff.delta_replay_mae.unwrap().abs() > 10.0,
        "custom .expr formula must affect historical replay metrics (delta_mae={:?})",
        diff.delta_replay_mae
    );
    assert!(base_rep.loo.r2_logit > 0.50, "strict LOO R^2 should be strong, got {}", base_rep.loo.r2_logit);
}

#[test]
fn test_launch_tracker_preserves_every_run_overhead_and_selection_mode() {
    use kovaaks_tracker::worker::{
        LaunchContext, SharedLaunchTracker, record_launch_context, resolve_and_advance_launch,
    };
    use std::sync::{Arc, RwLock};

    let tracker: SharedLaunchTracker = Arc::new(RwLock::new(HashMap::new()));
    // 1. Autoplay launches Map A at t = 1000.
    record_launch_context(
        &tracker,
        LaunchContext {
            scenario_name: "Map A".to_string(),
            launched_at_unix: 1_000,
            selection_mode: "auto_every".to_string(),
        },
    );

    // 2. Map A finishes at t = 1078 (60s run + 18s launch overhead).
    //    Snapshot taken before `LocalScoreDetected`, then EveryRun immediately launches Map B at t = 1078.
    let snap = tracker.read().unwrap().clone();
    record_launch_context(
        &tracker,
        LaunchContext {
            scenario_name: "Map B".to_string(),
            launched_at_unix: 1_078,
            selection_mode: "auto_every".to_string(),
        },
    );

    // 3. Map A's background API sync finishes 2s later: must still resolve Map A's 18s overhead
    //    and `auto_every` selection mode without being clobbered by Map B!
    let (ovh_a, mode_a) =
        resolve_and_advance_launch(&tracker, &snap, "Map A", 1_078, Some(60.0));
    assert_eq!(ovh_a, Some(18.0));
    assert_eq!(mode_a.as_deref(), Some("auto_every"));

    // 4. Map B finishes 72s later (60s run + 12s overhead): its entry is intact!
    let snap_b = tracker.read().unwrap().clone();
    let (ovh_b, mode_b) =
        resolve_and_advance_launch(&tracker, &snap_b, "Map B", 1_150, Some(60.0));
    assert_eq!(ovh_b, Some(12.0));
    assert_eq!(mode_b.as_deref(), Some("auto_every"));

    // 5. Back-to-back replay on Map B advances timestamp to 1150 and marks `auto_stay`!
    let snap_b2 = tracker.read().unwrap().clone();
    let (ovh_b2, mode_b2) =
        resolve_and_advance_launch(&tracker, &snap_b2, "Map B", 1_214, Some(60.0));
    assert_eq!(ovh_b2, Some(4.0));
    assert_eq!(mode_b2.as_deref(), Some("auto_stay"));
}

// ---------------------------------------------------------------------------
// Projected Active Grind Time to Next Rank
// ---------------------------------------------------------------------------

#[test]
fn test_format_duration_compact_play_time_units() {
    assert_eq!(format_duration_compact(0.0), "0m");
    assert_eq!(format_duration_compact(-12.0), "0m");
    assert_eq!(format_duration_compact(f64::NAN), "0m");
    assert_eq!(format_duration_compact(30.0), "30s");
    assert_eq!(format_duration_compact(59.4), "59s");
    assert_eq!(format_duration_compact(59.5), "1m");
    assert_eq!(format_duration_compact(75.0), "1m");
    assert_eq!(format_duration_compact(2_700.0), "45m");
    assert_eq!(format_duration_compact(3_600.0), "1h");
    assert_eq!(format_duration_compact(5_100.0), "1h 25m");
    // Always play hours, never calendar days!
    assert_eq!(format_duration_compact(36.0 * 3600.0), "36h");
    assert_eq!(format_duration_compact(120.0 * 3600.0), "120h");
}

#[test]
fn test_queue_walk_grind_time_diminishing_returns_variance_aborts_and_exhaustion() {
    // 10 high-yield unplayed maps (2,500 pts/run, 60s) followed by 40 lower-yield played maps (500 pts/run, 60s).
    let mut candidates = Vec::new();
    for _ in 0..10 {
        candidates.push(QueueGrindCandidate {
            priority: 2_500,
            entries: 5_000,
            expected_pts_per_run: 2_500.0,
            capture_prob: 0.75,
            duration_secs: 60.0,
            abort_rate: 0.0,
            is_unplayed: true,
        });
    }
    for _ in 0..40 {
        candidates.push(QueueGrindCandidate {
            priority: 500,
            entries: 5_000,
            expected_pts_per_run: 500.0,
            capture_prob: 0.25,
            duration_secs: 60.0,
            abort_rate: 0.0,
            is_unplayed: false,
        });
    }

    let cal = GrindCalibration {
        unplayed_ratio: 1.0,
        played_ratio: 1.0,
        overhead_secs: 15.0,
        unplayed_samples: 0,
        played_samples: 0,
        overhead_samples: 0,
    };

    // Gap = 35,000 pts: first 10 runs earn 25,000 pts, then diminishing returns require 20 more runs (30 total).
    // Naive flat top-rate extrapolation would predict only 14 runs; queue-walk accurately predicts 30 runs (37.5m).
    let est = simulate_queue_grind_time(&candidates, 35_000, cal);
    assert!(!est.exhausted);
    assert_eq!(est.runs, 30);
    assert!((est.expected_secs - 30.0 * 75.0).abs() < 1e-6);
    assert!(est.optimistic_secs <= est.expected_secs);
    let cons = est.conservative_secs.expect("conservative bound fits within 50-item queue");
    assert!(cons >= est.expected_secs);

    // Abort rate increases wall-clock time smoothly without double-counting expected points.
    let mut aborty = candidates.clone();
    for c in &mut aborty {
        c.abort_rate = 0.50;
    }
    let est_abort = simulate_queue_grind_time(&aborty, 35_000, cal);
    assert_eq!(est_abort.runs, 30);
    assert!(est_abort.expected_secs > est.expected_secs * 1.25);
    assert!(est_abort.expected_secs < est.expected_secs * 1.60);

    // Queue exhaustion: total available is 25,000 + 20,000 = 45,000 pts; 60,000 gap reports 15,000 short.
    let exhausted = simulate_queue_grind_time(&candidates, 60_000, cal);
    assert!(exhausted.exhausted);
    assert_eq!(exhausted.runs, 50);
    assert_eq!(exhausted.shortfall_pts, 15_000);
    assert!((exhausted.expected_secs - 50.0 * 75.0).abs() < 1e-6);

    // Zero / negative gap completes immediately.
    let zero = simulate_queue_grind_time(&candidates, 0, cal);
    assert!(!zero.exhausted);
    assert_eq!(zero.runs, 0);
    assert_eq!(zero.expected_secs, 0.0);
}

#[test]
fn test_expected_pts_per_run_stays_physical_across_presets_and_duration() {
    let mut scenarios = Vec::new();
    let mut scores = HashMap::new();
    for i in 1..=20 {
        let lid = format!("{i}");
        scenarios.push(ScenarioRecord {
            lid: lid.clone(),
            name: format!("Map {i} 60s"),
            entries: 10_000,
            aim_type: Some("Clicking".to_string()),
            popularity_trend: 0.0,
            new_entries_24h: 0,
            plays: 0,
            top_meta: None,
        });
        scores.insert(
            lid,
            ScoreRecord {
                user: Some(UserScore {
                    rank: 1_000,
                    score: "100".to_string(),
                    date: "2026-12-01".to_string(),
                }),
                friends: Vec::new(),
            },
        );
    }
    // Add one short 30s unplayed map and one underperformed played map.
    let short_unplayed = ScenarioRecord {
        lid: "short_unpl".to_string(),
        name: "Fast Click 30s".to_string(),
        entries: 10_000,
        aim_type: Some("Clicking".to_string()),
        popularity_trend: 0.0,
        new_entries_24h: 0,
        plays: 0,
        top_meta: None,
    };
    let underperf_played = ScenarioRecord {
        lid: "played_low".to_string(),
        name: "Slow Grind 60s".to_string(),
        entries: 10_000,
        aim_type: Some("Clicking".to_string()),
        popularity_trend: 0.0,
        new_entries_24h: 0,
        plays: 0,
        top_meta: None,
    };
    scenarios.push(short_unplayed.clone());
    scenarios.push(underperf_played.clone());
    scores.insert(
        "played_low".to_string(),
        ScoreRecord {
            user: Some(UserScore {
                rank: 4_000,
                score: "60".to_string(),
                date: "2026-12-01".to_string(),
            }),
            friends: Vec::new(),
        },
    );

    let balanced_model =
        PotentialModel::fit(&scenarios, &scores, ClimbPreset::Balanced.to_profile());
    let pb_push_model = PotentialModel::fit(&scenarios, &scores, ClimbPreset::PbPush.to_profile());
    let max_vel_model =
        PotentialModel::fit(&scenarios, &scores, ClimbPreset::MaxVelocity.to_profile());

    // On a 30s unplayed map, duration_factor > 1.5 boosts `final_potential` (pts/min),
    // while `expected_pts_per_run` remains the physical single-run gain (not inflated by 30s or unplayed_multiplier).
    let bd_unpl_bal = balanced_model.evaluate_scenario(&short_unplayed, None, None, &HashSet::new());
    let bd_unpl_vel = max_vel_model.evaluate_scenario(&short_unplayed, None, None, &HashSet::new());
    assert!(bd_unpl_bal.duration_factor > 1.4);
    assert!(
        (bd_unpl_bal.final_potential as f64) > bd_unpl_bal.expected_pts_per_run * 1.3,
        "final_potential should reflect pts/min while expected_pts_per_run stays pts/run"
    );
    assert!(
        (bd_unpl_bal.expected_pts_per_run - bd_unpl_vel.expected_pts_per_run).abs() < 1e-6,
        "strategic unplayed_multiplier must not inflate physical expected_pts_per_run"
    );

    // Switching from Balanced (played_capture_weight=1.0) to PbPush (played_capture_weight=0.35)
    // raises ranking priority (`capture_factor`), without inflating physical `raw_capture_prob` to ~0.7+.
    let bd_play_bal = balanced_model.evaluate_scenario(
        &underperf_played,
        scores.get("played_low"),
        None,
        &HashSet::new(),
    );
    let bd_play_pb = pb_push_model.evaluate_scenario(
        &underperf_played,
        scores.get("played_low"),
        None,
        &HashSet::new(),
    );
    assert!(bd_play_pb.capture_factor > bd_play_bal.capture_factor + 0.10);
    assert!(bd_play_pb.raw_capture_prob < bd_play_pb.capture_factor);
    assert!(bd_play_pb.expected_pts_per_run < bd_play_pb.base_gain_pts as f64 * bd_play_pb.capture_factor);
}

#[test]
fn test_grind_calibration_and_next_rank_breakdown_with_pace_and_zombies() {
    let scenarios = vec![
        ScenarioRecord {
            lid: "1".to_string(),
            name: "Played Anchor".to_string(),
            entries: 10_000,
            aim_type: Some("Clicking".to_string()),
            popularity_trend: 0.0,
            new_entries_24h: 0,
            plays: 0,
            top_meta: None,
        },
        ScenarioRecord {
            lid: "2".to_string(),
            name: "Short Unplayed 30s".to_string(),
            entries: 8_000,
            aim_type: Some("Clicking".to_string()),
            popularity_trend: 0.0,
            new_entries_24h: 0,
            plays: 0,
            top_meta: None,
        },
        ScenarioRecord {
            lid: "3".to_string(),
            name: "Zombie Jackpot".to_string(),
            entries: 500_000,
            aim_type: Some("Clicking".to_string()),
            popularity_trend: 0.0,
            new_entries_24h: 0,
            plays: 0,
            top_meta: None,
        },
    ];
    let mut scores = HashMap::new();
    scores.insert(
        "1".to_string(),
        ScoreRecord {
            user: Some(UserScore {
                rank: 1_000,
                score: "100".to_string(),
                date: "2026-12-01".to_string(),
            }),
            friends: Vec::new(),
        },
    );
    let zombies = HashSet::from([normalize_scenario_name("Zombie Jackpot")]);
    let (_rows, stats) = build_table_rows(
        &scenarios,
        &scores,
        &HashMap::new(),
        &zombies,
        &HashSet::new(),
        false,
        9_001,
    );

    // Zombie must be excluded from both queue_candidates and scenarios_expected_gains.
    assert!(
        stats.queue_candidates.iter().all(|c| c.entries < 500_000),
        "zombies must not enter active grind queue"
    );
    assert!(
        stats.scenarios_expected_gains.iter().all(|&g| g < 50_000),
        "zombies must not enter scenarios_expected_gains"
    );

    // 1. Live gap already <= 0 reports instant 0m (next daily sync).
    let synced = compute_next_rank_breakdown(&stats, Some(9_001.0));
    assert_eq!(synced.grind_time_short.as_deref(), Some("0m"));
    assert_eq!(synced.grind_time_detail, "0m (next daily sync)");
    assert!(synced.pace_eta.is_none());

    // 2. Empirical calibration from logged local_run events (realizing 50% of predicted unplayed pts, 8s overhead).
    let mut events = Vec::new();
    for i in 0..12 {
        let legacy_bd = serde_json::to_string(&PotentialBreakdown {
            base_gain_pts: 2_000,
            capture_factor: 0.75,
            leverage_factor: 1.0,
            plateau_factor: 1.0,
            effort_factor: 1.0,
            readiness_factor: 1.0,
            trend_factor: 1.0,
            pb_age_factor: 1.0,
            ..Default::default()
        })
        .unwrap();
        events.push(ScoreEventRecord {
            recorded_at: 1_760_000_000 + i * 70,
            lid: format!("ev_{i}"),
            scenario_name: format!("Ev {i}"),
            trigger: "local_run".to_string(),
            entries_after: 5_000,
            rank_before: None,
            rank_after: 4_250,
            score_after: "50".to_string(),
            climb_points_delta: 750, // 50% of expected 1,500 pts/run
            net_points_delta: 750,
            potential_before: Some(1_500),
            breakdown_before_json: Some(legacy_bd),
            run_duration_secs: Some(60.0),
            overhead_secs: Some(8.0),
            ..Default::default()
        });
    }

    let cal = calibrate_grind_from_events(&events, 15.0);
    assert_eq!(cal.unplayed_samples, 12);
    assert!(cal.unplayed_ratio < 0.75 && cal.unplayed_ratio > 0.60);
    assert!(cal.overhead_secs < 11.0 && cal.overhead_secs > 9.0);

    // With explicit 24h recent pace, pace_eta displays that rate directly.
    let with_pace = compute_next_rank_breakdown_with_context(
        &stats,
        Some(12_001.0), // +3,000 gap
        NextRankPaceContext {
            local_run_events: &events,
            default_overhead_secs: 15.0,
            recent_pace: Some(("24h", 18_000.0)),
        },
    );
    assert_eq!(with_pace.live_gap, "+3,000");
    assert!(with_pace.grind_time_short.is_some());
    assert!(with_pace.grind_time_detail.contains("run"));
    assert_eq!(
        with_pace.pace_eta.as_deref(),
        Some("~10m (24h: 18,000/hr)")
    );
    assert!(
        with_pace
            .grind_calibration_note
            .as_deref()
            .is_some_and(|n| n.contains("calibrated on 12 runs"))
    );

    // Without explicit recent_pace, falls back to all-logged average pace (>= 5 runs).
    let fallback_pace = compute_next_rank_breakdown_with_context(
        &stats,
        Some(12_001.0),
        NextRankPaceContext {
            local_run_events: &events,
            default_overhead_secs: 15.0,
            recent_pace: None,
        },
    );
    assert!(
        fallback_pace
            .pace_eta
            .as_deref()
            .is_some_and(|p| p.contains("(avg:") && p.contains("/hr)"))
    );
}

#[test]
fn test_publisher_datasets_stream_into_desktop_sqlite_cache() {
    use kovaaks_tracker::publisher::{
        HISTORY_ASSET, SCENARIOS_ASSET, merge_sharded_datasets, write_gzip_json,
    };

    let dir = TempDir::new().unwrap();
    let out_dir = dir.path().join("published");
    let shards_dir = dir.path().join("shards");
    let discovered_path = dir.path().join("discovered.json.gz");

    write_gzip_json(
        &discovered_path,
        &json!([
            {
                "leaderboardId": 1001,
                "scenarioName": "1wall6targets TE",
                "counts": {"entries": 999999, "plays": 250000},
                "scenario": {"aimType": "Clicking", "counts": {"entries": 999999}}
            },
            {
                "leaderboardId": 1002,
                "scenarioName": "Smoothbot",
                "counts": {"entries": 888888, "plays": 120000},
                "scenario": {"aimType": "Tracking", "counts": {"entries": 888888}}
            }
        ]),
    )
    .unwrap();
    write_gzip_json(
        &shards_dir.join("shard-0.json.gz"),
        &json!({"shard_index": 0, "shard_count": 1, "counts": {"1001": 54321, "1002": 12345}}),
    )
    .unwrap();

    let now = chrono::NaiveDate::from_ymd_opt(2026, 9, 30)
        .unwrap()
        .and_hms_opt(12, 0, 0)
        .unwrap();
    assert!(merge_sharded_datasets(&discovered_path, &shards_dir, 1, &out_dir, Some(now)).unwrap());

    let db = CacheDb::open_at(dir.path().join("cache.sqlite")).unwrap();
    let cancel = AtomicBool::new(false);

    let sc_bytes = std::fs::read(out_dir.join(SCENARIOS_ASSET)).unwrap();
    let streamed = stream_scenarios_reader_to_db(
        flate2::read::GzDecoder::new(&sc_bytes[..]),
        &db,
        &cancel,
    )
    .unwrap();
    assert_eq!(streamed, 2);

    let hist_bytes = std::fs::read(out_dir.join(HISTORY_ASSET)).unwrap();
    let merged_pts = stream_history_reader_to_db(
        flate2::read::GzDecoder::new(&hist_bytes[..]),
        &db,
        &cancel,
    )
    .unwrap();
    assert_eq!(merged_pts, 2);

    let (scenarios, _) = db.load_filtered_scenarios_and_scores_readonly(1000).unwrap();
    assert_eq!(scenarios.len(), 2);
    assert_eq!(scenarios[0].lid, "1001");
    assert_eq!(scenarios[0].entries, 54_321);
    assert_eq!(scenarios[0].plays, 250_000);
    assert_eq!(scenarios[0].aim_type.as_deref(), Some("Clicking"));
    assert_eq!(scenarios[1].lid, "1002");
    assert_eq!(scenarios[1].entries, 12_345);
    assert_eq!(scenarios[1].aim_type.as_deref(), Some("Tracking"));
}

#[test]
fn test_csv_sensitivity_extraction_and_benchmark_db_roundtrip() {
    use std::sync::Arc;
    use kovaaks_tracker::api::parse_scenario_top_meta_bytes;
    use kovaaks_tracker::benchmarks::{
        RankHistoryFilter, build_benchmark_taxonomy, bundled_starter_benchmarks,
        compute_benchmark_rank_history, evaluate_benchmark, parse_benchmark_progress_bytes,
    };
    use kovaaks_tracker::formula_expr::CompiledFormula;
    use kovaaks_tracker::stats::parse_local_stats_incremental_with_dpi;

    let dir = TempDir::new().unwrap();
    let stats_dir = dir.path().join("stats");
    fs::create_dir_all(&stats_dir).unwrap();

    // Valorant 0.35 @ 800 DPI => (360 * 2.54) / (0.35 * 0.07 * 800) = 46.653 cm/360
    let csv = "\
Weapon,Shots,Hits,Damage Done,Damage Possible
Pistol,120,100,1000,1200

Kills:,45
Fight Time:,60.0
Time Remaining:,0.0
Challenge Start:,12:00:00.000
Pause Count:,0
Pause Duration:,0.0
Horiz Sens:,0.35
Sens Scale:,Valorant
FOV:,103
Score:,1050.5
";
    fs::write(
        stats_dir.join("VT Pasu Advanced S5 - Challenge - 2026.12.08-12.01.00 Stats.csv"),
        csv,
    )
    .unwrap();

    let mut records = HashMap::new();
    let mut known = HashSet::new();
    let upd = parse_local_stats_incremental_with_dpi(&stats_dir, &mut records, &mut known, None, 800);
    assert_eq!(upd.new_run_rows.len(), 1);
    let run = &upd.new_run_rows[0];
    assert_eq!(run.fov, Some(103.0));
    assert_eq!(run.sens_scale.as_deref(), Some("Valorant"));
    let cm = run.cm360.expect("expected cm360 from Valorant 0.35 @ 800 DPI");
    assert!((cm - 46.653).abs() < 0.05, "unexpected cm360: {cm}");

    // Persist runs, benchmark definition, and top-100 sensitivity meta into SQLite & reload read-only.
    let db = CacheDb::open_at(dir.path().join("cache.sqlite")).unwrap();
    db.save_local_stats_delta_with_runs(
        &upd.updated_records,
        &upd.newly_parsed_files,
        &upd.new_run_rows,
    )
    .unwrap();

    let raw_bench = br##"{
        "ranks": [
            {"name": "No Rank", "color": "#000000"},
            {"name": "Grandmaster", "color": "#FFD700"},
            {"name": "Nova", "color": "#7900FF"}
        ],
        "categories": {
            "Clicking": {
                "scenarios": {
                    "VT Pasu Advanced S5": {
                        "score": 100000,
                        "leaderboard_rank": 150,
                        "rank_maxes": [910, 1020],
                        "leaderboard_id": 98023
                    }
                }
            }
        }
    }"##;
    let def = parse_benchmark_progress_bytes(460, raw_bench, 1_796_000_000, Some("76561198000000001"))
        .unwrap();
    db.save_benchmark_definition(&def).unwrap();
    let loaded_defs = db.load_all_benchmark_definitions_readonly().unwrap();
    assert!(loaded_defs.contains_key(&460));

    let raw_top = br#"{
        "total": 12000,
        "data": [
            {"rank": 1, "webappUsername": "matty", "score": 1440.5, "steamId": "76561198065865918",
             "attributes": {"cm360": 34.5, "fov": 103, "avgFps": 540.0, "accuracyDamage": 94500, "epoch": 1786904121949}},
            {"rank": 2, "webappUsername": "viscose", "score": 1410.0, "steamId": "76561198065865919",
             "attributes": {"cm360": 42.0, "fov": 106, "avgFps": 480.0, "accuracyDamage": 92000, "epoch": 1786904121949}}
        ]
    }"#;
    let meta = parse_scenario_top_meta_bytes("98023", raw_top, 1_796_000_000).unwrap();
    assert_eq!(meta.sens.sample_count, 2);
    assert!((meta.sens.median - 38.25).abs() < 1e-6);
    assert_eq!(meta.top_players[0].accuracy, Some(94.5));
    db.save_scenario_top_meta(&meta).unwrap();
    assert!(db.load_scenario_top_meta_readonly("98023").unwrap().is_some());

    // Local CSV score (1050.5) beats benchmark API score (1000.0) -> live Nova!
    let starters = bundled_starter_benchmarks();
    let vt_s5 = &starters[0];
    let eval = evaluate_benchmark(
        vt_s5,
        2,
        &def,
        &[],
        &HashMap::new(),
        &upd.stats,
        &HashMap::new(),
        &HashMap::new(),
        None,
    )
    .unwrap();
    assert!((eval.scenarios[0].score - 1050.5).abs() < 1e-6);
    assert_eq!(eval.scenarios[0].rank_idx, 2); // Nova!

    // Replay rank history directly from SQLite `run_history`.
    let hist_runs = db
        .load_run_history_for_scenarios_readonly(&["VT Pasu Advanced S5".to_string()])
        .unwrap();
    assert_eq!(hist_runs.len(), 1);
    let hist = compute_benchmark_rank_history(
        vt_s5,
        2,
        &def,
        &hist_runs,
        &RankHistoryFilter::default(),
    );
    assert_eq!(hist.points.len(), 1);
    assert_eq!(hist.points[0].overall_rank_idx, 2);

    // Benchmark taxonomy injects curated tags & active benchmark variables into `potential_formula.expr`.
    let tax = Arc::new(build_benchmark_taxonomy(
        &starters,
        &loaded_defs,
        Some(&eval),
        &HashMap::new(),
        &upd.stats,
    ));
    let sc = ScenarioRecord {
        lid: "98023".to_string(),
        name: "VT Pasu Advanced S5".to_string(),
        entries: 12_000,
        aim_type: Some("Clicking".to_string()),
        popularity_trend: 0.0,
        new_entries_24h: 0,
        plays: 0,
        top_meta: None,
    };
    let formula = Arc::new(
        CompiledFormula::compile_optional(
            "if in_active_benchmark > 0 && has_tag(\"bench_vt\") { default_potential + bench_potential } else { default_potential }",
        )
        .unwrap()
        .unwrap(),
    );
    let model = PotentialModel::fit_with_taxonomy(
        &[sc.clone()],
        &HashMap::new(),
        PotentialProfile::default(),
        Some(formula),
        None,
        Some(tax),
    );
    let bd = model.evaluate_scenario(&sc, None, None, &HashSet::new());
    assert!(bd.used_custom_formula);
    assert!(bd.matched_subtags.iter().any(|t| t == "bench_vt"));
    assert!(bd.matched_subtags.iter().any(|t| t == "bench_skill_clicking"));
    assert_eq!(
        kovaaks_tracker::benchmarks::canonical_benchmark_skill_tags("Clicking", "Dynamic"),
        vec!["bench_skill_clicking", "bench_skill_dynamic"]
    );
}

#[test]
fn test_stream_top_meta_and_potential_v3_upgrades() {
    use kovaaks_tracker::api::stream_scenarios_reader_to_db;
    use kovaaks_tracker::benchmarks::{ActiveBenchmarkScenarioSignal, BenchmarkTaxonomy};
    use kovaaks_tracker::formula_expr::CompiledFormula;
    use kovaaks_tracker::http::CompactTopMeta;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    let tmp = TempDir::new().unwrap();
    let db = CacheDb::open_at(tmp.path().join("cache.sqlite")).unwrap();
    let payload = br##"[
        {
            "leaderboardId": 5001,
            "scenarioName": "VT Smoothsphere Advanced S5",
            "counts": {"entries": 20000, "plays": 250000},
            "scenario": {"aimType": "Tracking"},
            "topMeta": {
                "n": 85,
                "cm": [20.0, 26.0, 32.0, 38.0, 48.0],
                "fov": 103.0,
                "fps": 360.0,
                "sc": [4200.0, 4050.0, 3960.0, 3890.0, 3820.0]
            }
        }
    ]"##;
    let cancel = AtomicBool::new(false);
    let inserted = stream_scenarios_reader_to_db(&payload[..], &db, &cancel).unwrap();
    assert_eq!(inserted, 1);

    let (scenarios, _) = db.load_filtered_scenarios_and_scores(1000).unwrap();
    assert_eq!(scenarios.len(), 1);
    let sc = &scenarios[0];
    let tm = sc.top_meta.as_ref().expect("streamed topMeta persisted in SQLite");
    assert_eq!(tm.n, 85);
    assert_eq!(tm.cm, Some([20.0, 26.0, 32.0, 38.0, 48.0]));

    // Friend-free Top-100 ladder anchor leverage fires when user sits within 10% of Rank #100.
    let mut scores = HashMap::new();
    scores.insert(
        "5001".to_string(),
        ScoreRecord {
            user: Some(UserScore {
                rank: 450,
                score: "3650".to_string(),
                date: "2026-12-01".to_string(),
            }),
            friends: Vec::new(),
        },
    );

    let mut local_map = HashMap::new();
    local_map.insert(
        sc.name.clone(),
        LocalScenarioStats {
            count: 5,
            last_played: chrono::Local::now().naive_local(),
            trend: 1.0,
            runs_since_recent_pb: 1,
            best_score: Some(3650.0),
            runs_since_pb: 1,
            pb_observations: 5,
            recent_sample_count: 5,
            runs_today: 1,
            median_duration_secs: Some(60.0),
            recent_median_score: Some(3520.0),
            clean_recent_scores: vec![3480.0, 3510.0, 3520.0, 3560.0, 3650.0],
            aborted_count: 0,
            recent_cm360: Some(34.0),
        },
    );

    let mut tax = BenchmarkTaxonomy::default();
    tax.active_signals.insert(
        "5001".to_string(),
        ActiveBenchmarkScenarioSignal {
            in_active_benchmark: true,
            progress_pct: 88.0,
            bench_potential: 360,
            unblocks_rank: true,
        },
    );
    let tax = Arc::new(tax);

    let base_model = PotentialModel::fit_with_context(
        &scenarios,
        &scores,
        PotentialProfile::default(),
        None,
        None,
        Some(Arc::clone(&tax)),
        Some(&local_map),
    );
    let bd_base = base_model.evaluate_scenario(
        sc,
        scores.get("5001"),
        local_map.get(&sc.name),
        &HashSet::new(),
    );
    assert!(
        bd_base.leverage_pts_per_1pct.is_some(),
        "Top-100 ladder anchor should compute friend-free leverage"
    );
    assert!(bd_base.score_to_top100_ratio.unwrap() > 0.90);
    assert_eq!(bd_base.top100_cm360_p50, Some(32.0));
    assert!((bd_base.benchmark_boost_factor - 1.0).abs() < 1e-6);

    // Enabling `benchmark_boost` lifts active benchmark scenarios cleanly.
    let mut boosted_profile = PotentialProfile::default();
    boosted_profile.benchmark_boost = 0.5;
    let boost_model = PotentialModel::fit_with_context(
        &scenarios,
        &scores,
        boosted_profile,
        None,
        None,
        Some(Arc::clone(&tax)),
        Some(&local_map),
    );
    let bd_boost = boost_model.evaluate_scenario(
        sc,
        scores.get("5001"),
        local_map.get(&sc.name),
        &HashSet::new(),
    );
    assert!(bd_boost.benchmark_boost_factor > 1.25);
    assert!(bd_boost.final_potential > bd_base.final_potential);

    // Custom formula script can read all new Top-100 & sensitivity variables.
    let expr = CompiledFormula::compile_optional(
        "if has_top_meta > 0 && top100_cm360_p50 > 20 && user_cm360 > 20 && score_to_top100_ratio > 0.5 { default_potential + 111 } else { default_potential }",
    )
    .unwrap()
    .unwrap();
    let formula_model = PotentialModel::fit_with_context(
        &scenarios,
        &scores,
        PotentialProfile::default(),
        Some(Arc::new(expr)),
        None,
        Some(tax),
        Some(&local_map),
    );
    let bd_expr = formula_model.evaluate_scenario(
        sc,
        scores.get("5001"),
        local_map.get(&sc.name),
        &HashSet::new(),
    );
    assert!(bd_expr.used_custom_formula);
    assert_eq!(bd_expr.final_potential, bd_base.final_potential + 111);

    // Confirm CompactTopMeta helper round-trips.
    let compact_copy = CompactTopMeta {
        n: 85,
        cm: Some([20.0, 26.0, 32.0, 38.0, 48.0]),
        fov: Some(103.0),
        fps: Some(360.0),
        sc: Some([4200.0, 4050.0, 3960.0, 3890.0, 3820.0]),
    };
    assert_eq!(tm, &compact_copy);
}

#[test]
fn test_calibration_uses_live_jensen_dl_calibrates_overhead_and_resists_legacy_grind_poison() {
    use chrono::NaiveDate;
    use kovaaks_tracker::db::{ScenarioRecord, ScoreEventRecord, ScoreRecord, UserScore};
    use kovaaks_tracker::eval::{EvalDataset, evaluate_model, optimize_profile};
    use kovaaks_tracker::potential::{
        PotentialBreakdown, PotentialProfile, calibrate_profile_from_events,
    };
    use kovaaks_tracker::table::calibrate_grind_from_events;

    // 1. Calibration honors pre-Jensen `bd.logit_gap` from `breakdown_before_json`, calibrates
    //    `capture_floor` + `capture_span` jointly, and auto-calibrates empirical `duration_overhead_secs`.
    let make_played_events = |with_jensen_bd: bool| -> Vec<ScoreEventRecord> {
        let mut out = Vec::new();
        // 4 unplayed runs at ~80% realization + 28s overhead.
        for i in 0..4 {
            out.push(ScoreEventRecord {
                recorded_at: 1_760_000_000 + i * 90,
                lid: format!("u_{i}"),
                scenario_name: format!("Unpl {i}"),
                trigger: "local_run".to_string(),
                entries_after: 5_000,
                rank_before: None,
                rank_after: 1_400,
                score_after: "100".to_string(),
                climb_points_delta: 3_600,
                net_points_delta: 3_600,
                potential_before: Some(3_400),
                expected_pct_before: Some(90.0),
                run_duration_secs: Some(60.0),
                overhead_secs: Some(28.0),
                ..Default::default()
            });
        }
        // 6 played dry runs where post-Jensen `expected_pct = 98.8%` vs `cur = 97.5%` gives
        // `dl_cal = +0.75`, while live pre-Jensen `bd.logit_gap = +1.55`!
        for i in 0..6 {
            let bd_json = with_jensen_bd.then(|| {
                serde_json::to_string(&PotentialBreakdown {
                    expected_pct: 98.8,
                    expected_logit: 5.21,
                    current_pct: Some(97.5),
                    logit_gap: Some(1.55),
                    base_gain_pts: 1_300,
                    capture_factor: 0.30,
                    raw_capture_prob: 0.30,
                    expected_pts_per_run: 390.0,
                    ..Default::default()
                })
                .unwrap()
            });
            out.push(ScoreEventRecord {
                recorded_at: 1_760_001_000 + i * 90,
                lid: format!("dry_{i}"),
                scenario_name: format!("MegaDry {i}"),
                trigger: "local_run".to_string(),
                entries_after: 100_000,
                rank_before: Some(2_500),
                rank_after: 2_500,
                score_before: Some("100".to_string()),
                score_after: "90".to_string(),
                climb_points_delta: 0,
                net_points_delta: 0,
                potential_before: Some(400),
                expected_pct_before: Some(98.8),
                breakdown_before_json: bd_json,
                run_duration_secs: Some(60.0),
                overhead_secs: Some(28.0),
                ..Default::default()
            });
        }
        // 4 played PB hits where `dl_cal = +1.55` while live pre-Jensen `bd.logit_gap = +2.35`!
        for i in 0..4 {
            let bd_json = with_jensen_bd.then(|| {
                serde_json::to_string(&PotentialBreakdown {
                    expected_pct: 95.0,
                    expected_logit: 3.74,
                    current_pct: Some(80.0),
                    logit_gap: Some(2.35),
                    base_gain_pts: 1_500,
                    capture_factor: 0.55,
                    raw_capture_prob: 0.55,
                    expected_pts_per_run: 825.0,
                    ..Default::default()
                })
                .unwrap()
            });
            out.push(ScoreEventRecord {
                recorded_at: 1_760_002_000 + i * 90,
                lid: format!("hit_{i}"),
                scenario_name: format!("BigHit {i}"),
                trigger: "local_run".to_string(),
                entries_after: 10_000,
                rank_before: Some(2_000),
                rank_after: 1_000,
                score_before: Some("80".to_string()),
                score_after: "100".to_string(),
                climb_points_delta: 1_000,
                net_points_delta: 1_000,
                potential_before: Some(900),
                expected_pct_before: Some(95.0),
                breakdown_before_json: bd_json,
                run_duration_secs: Some(60.0),
                overhead_secs: Some(28.0),
                ..Default::default()
            });
        }
        out
    };

    let base = PotentialProfile::default();
    let cal_no_bd = calibrate_profile_from_events(&base, &make_played_events(false)).unwrap();
    let cal_with_bd = calibrate_profile_from_events(&base, &make_played_events(true)).unwrap();
    assert!(
        cal_with_bd.profile.capture_logit_center > cal_no_bd.profile.capture_logit_center + 0.35,
        "using live pre-Jensen bd.logit_gap must shift center up to match live dL ({:.2} vs {:.2})",
        cal_with_bd.profile.capture_logit_center,
        cal_no_bd.profile.capture_logit_center
    );
    assert!(
        ((cal_with_bd.profile.capture_floor + cal_with_bd.profile.capture_span)
            - (base.capture_floor + base.capture_span))
            .abs()
            < 0.02,
        "joint floor calibration must preserve upper capture asymptote"
    );
    assert!(
        cal_with_bd.profile.duration_overhead_secs > 23.0
            && cal_with_bd.profile.duration_overhead_secs <= 28.0,
        "empirical 28s overhead should pull duration_overhead_secs from 15s toward ~25s, got {}",
        cal_with_bd.profile.duration_overhead_secs
    );

    // 2. `calibrate_grind_from_events` isolates modern `expected_pts_per_run` runs (>= 8) from
    //    legacy inflated `potential_before` rows so `played_ratio` is never poisoned to 0.35.
    let mut mixed_events = Vec::new();
    for i in 0..20 {
        mixed_events.push(ScoreEventRecord {
            recorded_at: 1_750_000_000 + i * 60,
            lid: format!("leg_{i}"),
            scenario_name: format!("Legacy {i}"),
            trigger: "local_run".to_string(),
            entries_after: 80_000,
            rank_before: Some(10_000),
            rank_after: 10_000,
            score_after: "100".to_string(),
            climb_points_delta: 0,
            net_points_delta: 0,
            potential_before: Some(15_000), // legacy inflated pot without breakdown_before_json
            ..Default::default()
        });
    }
    for i in 0..10 {
        let modern_bd = serde_json::to_string(&PotentialBreakdown {
            expected_pts_per_run: 1_000.0,
            ..Default::default()
        })
        .unwrap();
        mixed_events.push(ScoreEventRecord {
            recorded_at: 1_760_000_000 + i * 60,
            lid: format!("mod_{i}"),
            scenario_name: format!("Modern {i}"),
            trigger: "local_run".to_string(),
            entries_after: 10_000,
            rank_before: Some(2_000),
            rank_after: 1_300,
            score_after: "100".to_string(),
            climb_points_delta: 700,
            net_points_delta: 700,
            potential_before: Some(1_100),
            breakdown_before_json: Some(modern_bd),
            overhead_secs: Some(26.0),
            ..Default::default()
        });
    }
    let grind_cal = calibrate_grind_from_events(&mixed_events, 15.0);
    assert_eq!(
        grind_cal.played_samples, 10,
        "should use only the 10 exact modern EPR samples, ignoring 20 legacy rows"
    );
    assert!(
        grind_cal.played_ratio > 0.78 && grind_cal.played_ratio < 0.92,
        "modern played_ratio should reflect 0.70 empirical shrunk toward 1.0 (~0.85), got {}",
        grind_cal.played_ratio
    );

    // 3. Stage-2 RMSE optimizer does not collapse zero-inflated played expectations to 0.
    let mut scenarios = Vec::new();
    let mut scores = HashMap::new();
    for i in 0..24 {
        let lid = format!("opt_{i}");
        let entries = 2_000 + i as i64 * 1_500;
        scenarios.push(ScenarioRecord {
            lid: lid.clone(),
            name: format!("1w6ts opt {i}"),
            entries,
            aim_type: Some("Clicking".to_string()),
            popularity_trend: 0.0,
            new_entries_24h: 0,
            plays: 0,
            top_meta: None,
        });
        scores.insert(
            lid,
            ScoreRecord {
                user: Some(UserScore {
                    rank: (entries as f64 * 0.12).round().max(1.0) as i64,
                    score: "100".to_string(),
                    date: "2026-06-01".to_string(),
                }),
                friends: vec![],
            },
        );
    }
    // 30 played events at dL = +2.0, gap = 3,000: 70% dry (0 pts), 30% hit (+3,000 pts -> mean 900).
    let mut opt_events = Vec::new();
    for i in 0..30 {
        let hit = i % 10 < 3;
        let bd_json = serde_json::to_string(&PotentialBreakdown {
            expected_pct: 95.0,
            expected_logit: 2.944,
            current_pct: Some(72.0),
            logit_gap: Some(2.0),
            base_gain_pts: 3_000,
            capture_factor: 0.30,
            raw_capture_prob: 0.30,
            expected_pts_per_run: 900.0,
            leverage_factor: 1.0,
            duration_secs: Some(60.0),
            duration_factor: 1.0,
            readiness_factor: 1.0,
            trend_factor: 1.0,
            plateau_factor: 1.0,
            effort_factor: 1.0,
            pb_age_factor: 1.0,
            abort_factor: 1.0,
            popularity_factor: 1.0,
            benchmark_boost_factor: 1.0,
            ..Default::default()
        })
        .unwrap();
        opt_events.push(ScoreEventRecord {
            recorded_at: 1_760_100_000 + i * 75,
            lid: format!("opt_{}", i % 24),
            scenario_name: format!("1w6ts opt {}", i % 24),
            trigger: "local_run".to_string(),
            entries_after: 13_000,
            rank_before: Some(3_650), // gap to 95% (#650) = 3,000
            rank_after: if hit { 650 } else { 3_650 },
            score_before: Some("80".to_string()),
            score_after: if hit { "110" } else { "79" }.to_string(),
            climb_points_delta: if hit { 3_000 } else { 0 },
            net_points_delta: if hit { 3_000 } else { 0 },
            potential_before: Some(900),
            expected_pct_before: Some(95.0),
            breakdown_before_json: Some(bd_json),
            run_duration_secs: Some(60.0),
            overhead_secs: Some(20.0),
            ..Default::default()
        });
    }
    let ds = EvalDataset {
        scenarios,
        scores,
        local_stats: HashMap::new(),
        zombies: HashSet::new(),
        user_played_lids: HashSet::new(),
        hidden_lids: HashSet::new(),
        local_run_events: opt_events,
        profile_snapshots: Vec::new(),
        recent_user_actions: Vec::new(),
        reference_date: NaiveDate::from_ymd_opt(2026, 12, 9).unwrap(),
        benchmark_taxonomy: None,
    };
    let opt = optimize_profile(&ds, &PotentialProfile::default());
    let eval_after = evaluate_model(&ds, &opt.optimized_profile, None, None, 10);
    assert!(eval_after.replay.candidate_replay_rmse.is_some());
    // Under L1 MAE on 70% zeros, capture_logit_center would peg at 2.75 and floor at 0.03;
    // under proper-scoring RMSE, predicted capture at dL=2.0 stays right near the true 30% mean!
    let cap_at_2 = kovaaks_tracker::potential::played_capture_probability_curved(
        2.0,
        opt.optimized_profile.capture_logit_center,
        opt.optimized_profile.capture_floor,
        opt.optimized_profile.capture_span,
        opt.optimized_profile.capture_scale,
    );
    assert!(
        cap_at_2 >= 0.20 && cap_at_2 <= 0.45,
        "RMSE optimizer should keep capture@dL=2.0 near true 30% mean instead of collapsing to 0, got {cap_at_2:.3} (center={}, floor={})",
        opt.optimized_profile.capture_logit_center,
        opt.optimized_profile.capture_floor
    );
}

#[test]
fn test_autoplay_fast_dry_run_classification_pb_sync_and_config() {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, RwLock};
    use std::time::{Duration, Instant};

    use kovaaks_tracker::api::parse_friends_response_bytes_with_epoch;
    use kovaaks_tracker::config::{AppConfig, load_config, save_config};
    use kovaaks_tracker::db::{CachedLeaderboardScore, ScoreEventContext, UserScore};
    use kovaaks_tracker::worker::{
        LocalRunClassification, RunSyncStage, SharedAuth, UiNotifier, WorkerEvent,
        api_score_confirms_run, classify_local_run, spawn_stats_watcher, within_rotation_deadline,
    };

    // 1. Config persistence & clamping for new audio cue & rotation deadline fields.
    let dir = TempDir::new().unwrap();
    let cfg_path = dir.path().join("config.json");
    let mut cfg = AppConfig::default();
    assert!(cfg.autoplay_audio_cues);
    assert!((cfg.autoplay_audio_volume - 0.45).abs() < 1e-4);
    assert_eq!(cfg.autoplay_rotation_deadline_secs, 5);
    cfg.autoplay_audio_cues = false;
    cfg.autoplay_audio_volume = 0.72;
    cfg.autoplay_rotation_deadline_secs = 8;
    save_config(&cfg_path, &cfg).unwrap();
    let reloaded = load_config(dir.path()).config;
    assert!(!reloaded.autoplay_audio_cues);
    assert!((reloaded.autoplay_audio_volume - 0.72).abs() < 1e-4);
    assert_eq!(reloaded.autoplay_rotation_deadline_secs, 8);

    fs::write(
        &cfg_path,
        r#"{"autoplay_audio_volume": 9.5, "autoplay_rotation_deadline_secs": 999}"#,
    )
    .unwrap();
    let clamped = load_config(dir.path()).config;
    assert!((clamped.autoplay_audio_volume - 1.0).abs() < 1e-4);
    assert_eq!(clamped.autoplay_rotation_deadline_secs, 30);

    // 2. Local run classification against cached leaderboard scores.
    let cached_std = CachedLeaderboardScore {
        scenario_name: "TestMap".to_string(),
        rank: Some(500),
        score: Some("120.0".to_string()),
        date: Some("2026-12-08".to_string()),
        checked_at: Some(1_760_000_000),
        checked_entries: Some(10_000),
        has_scores: Some(true),
    };
    assert_eq!(
        classify_local_run(Some(112.5), Some(&cached_std)),
        LocalRunClassification::KnownDryRun {
            achieved_score: 112.5,
            cached_pb: 120.0,
            cached_rank: 500,
        }
    );
    assert_eq!(
        classify_local_run(Some(124.0), Some(&cached_std)),
        LocalRunClassification::NeedsApiSync {
            achieved_score: Some(124.0),
            cached_pb: Some(120.0),
            expect_score_increase: true,
        }
    );
    // Exact tie / near-tie conservatively polls API.
    assert!(matches!(
        classify_local_run(Some(120.0), Some(&cached_std)),
        LocalRunClassification::NeedsApiSync {
            expect_score_increase: true,
            ..
        }
    ));
    // Unplayed scenario always polls API.
    assert!(matches!(
        classify_local_run(Some(90.0), None),
        LocalRunClassification::NeedsApiSync {
            expect_score_increase: true,
            ..
        }
    ));
    // Percentage-formatted API score with 0..1 CSV ratio stays conservative (NeedsApiSync).
    let cached_pct = CachedLeaderboardScore {
        score: Some("84.5%".to_string()),
        ..cached_std.clone()
    };
    assert!(matches!(
        classify_local_run(Some(0.89), Some(&cached_pct)),
        LocalRunClassification::NeedsApiSync { .. }
    ));
    // Matching percentage scale (78.0 < 84.5%) classifies cleanly as KnownDryRun.
    assert!(matches!(
        classify_local_run(Some(78.0), Some(&cached_pct)),
        LocalRunClassification::KnownDryRun { .. }
    ));

    // 3. API confirmation via score or fresh attributes.epoch + rotation deadline helper.
    let stale_user = UserScore {
        rank: 500,
        score: "120".to_string(),
        date: "2026-12-01".to_string(),
    };
    assert!(!api_score_confirms_run(
        None,
        None,
        125.0,
        true,
        1_760_000_500
    ));
    assert!(!api_score_confirms_run(
        Some(&stale_user),
        Some(1_750_000_000_000),
        125.0,
        true,
        1_760_000_500
    ));
    // Fresh epoch within 120s confirms server updated even if score format differs.
    assert!(api_score_confirms_run(
        Some(&stale_user),
        Some(1_760_000_490_000),
        125.0,
        true,
        1_760_000_500
    ));
    let updated_user = UserScore {
        rank: 350,
        score: "125.2".to_string(),
        date: "2026-12-09".to_string(),
    };
    assert!(api_score_confirms_run(
        Some(&updated_user),
        None,
        125.0,
        true,
        1_760_000_500
    ));

    assert!(within_rotation_deadline(Duration::from_secs(4), 5));
    assert!(within_rotation_deadline(Duration::from_secs(5), 5));
    assert!(!within_rotation_deadline(Duration::from_secs(6), 5));
    assert!(within_rotation_deadline(Duration::from_secs(90), 0));

    // Friends parser preserves user attributes.epoch in milliseconds.
    let friends_json = br#"{"data":[{"webappUsername":"nax","rank":12,"score":125.5,"attributes":{"epoch":1760000495000}}]}"#;
    let (u, f, epoch) = parse_friends_response_bytes_with_epoch(friends_json, "nax").unwrap();
    assert_eq!(u.unwrap().rank, 12);
    assert!(f.is_empty());
    assert_eq!(epoch, Some(1_760_000_495_000));

    // 4. DB record_local_dry_run_event logs score_events without clobbering score_checks.checked_at.
    let db = CacheDb::open_at(dir.path().join("cache.sqlite")).unwrap();
    db.replace_scenarios(&[(
        "42".to_string(),
        "FastDryMap".to_string(),
        10_000,
        None,
    )])
    .unwrap();
    db.upsert_scores_and_checks_batch(&[(
        "42".to_string(),
        10_000,
        Some(UserScore {
            rank: 500,
            score: "120".to_string(),
            date: "2026-12-08".to_string(),
        }),
        Vec::new(),
        1_760_000_000,
    )])
    .unwrap();

    let cached = db.load_cached_leaderboard_score("42").unwrap().unwrap();
    assert_eq!(cached.rank, Some(500));
    assert_eq!(cached.score.as_deref(), Some("120"));
    assert_eq!(cached.checked_at, Some(1_760_000_000));

    let dry_ev = db
        .record_local_dry_run_event(
            "42",
            10_000,
            1_760_001_000,
            &ScoreEventContext {
                achieved_score: Some(111.0),
                run_filename: Some("FastDryMap - Challenge - 2026.12.09-12.00.00 Stats.csv".into()),
                recent_runs_count: 2,
                ..Default::default()
            },
        )
        .unwrap()
        .expect("dry run event should be recorded");
    assert_eq!(dry_ev.climb_points_delta, 0);
    assert_eq!(dry_ev.rank_before, Some(500));
    assert_eq!(dry_ev.rank_after, 500);
    assert_eq!(dry_ev.achieved_score, Some(111.0));
    // Verify score_checks.checked_at was NOT overwritten by the local fast path.
    assert_eq!(
        db.load_cached_leaderboard_score("42").unwrap().unwrap().checked_at,
        Some(1_760_000_000)
    );

    // 5. End-to-end watcher test (fully offline/headless):
    //    (a) Non-PB CSV resolves via local fast path with zero API/login needed.
    //    (b) Delayed-flush non-PB CSV (empty on create, written after 220ms like slow Windows I/O)
    //        still parses and resolves via local fast path without falling back to API sync.
    //    (c) PB CSV without login emits SyncingPb -> SyncUnavailable and does NOT log a fake dry run.
    let stats_dir = dir.path().join("stats");
    fs::create_dir_all(&stats_dir).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let auth = Arc::new(Mutex::new(SharedAuth::default()));
    let (notifier, rx) = UiNotifier::coalescing(Arc::new(|| {}));
    let watcher_ready = spawn_stats_watcher(
        db.clone(),
        stats_dir.clone(),
        Arc::clone(&auth),
        Arc::new(RwLock::new(HashMap::new())),
        Arc::new(RwLock::new(HashMap::new())),
        Arc::clone(&stop),
        notifier,
    );
    watcher_ready
        .recv_timeout(Duration::from_secs(5))
        .expect("stats watcher should arm before dropping new CSVs");

    let dry_csv = stats_dir.join("FastDryMap - Challenge - 2026.12.09-12.05.00 Stats.csv");
    fs::write(
        &dry_csv,
        "Kills:,80\nFight Time:,60.0\nTime Remaining:,0.0\nScore:,110.5\n",
    )
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got_fast_dry = false;
    while Instant::now() < deadline {
        for ev in rx.drain() {
            if let WorkerEvent::RunSyncedFeedback {
                event,
                allow_auto_rotate,
                was_local_dry_fast_path,
                ..
            } = ev
                && event.scenario_name == "FastDryMap"
                && was_local_dry_fast_path
                && allow_auto_rotate
                && event.climb_points_delta == 0
                && event.achieved_score == Some(110.5)
            {
                got_fast_dry = true;
            }
        }
        if got_fast_dry {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        got_fast_dry,
        "non-PB CSV should emit fast local RunSyncedFeedback without network or login"
    );

    let delayed_dry_csv =
        stats_dir.join("FastDryMap - Challenge - 2026.12.09-12.05.30 Stats.csv");
    fs::write(&delayed_dry_csv, "").unwrap();
    std::thread::sleep(Duration::from_millis(220));
    fs::write(
        &delayed_dry_csv,
        "Kills:,82\nFight Time:,60.0\nTime Remaining:,0.0\nScore:,112.0\n",
    )
    .unwrap();

    let delayed_deadline = Instant::now() + Duration::from_secs(5);
    let mut got_delayed_dry = false;
    while Instant::now() < delayed_deadline {
        for ev in rx.drain() {
            if let WorkerEvent::RunSyncedFeedback {
                event,
                allow_auto_rotate,
                was_local_dry_fast_path,
                ..
            } = ev
                && event.scenario_name == "FastDryMap"
                && was_local_dry_fast_path
                && allow_auto_rotate
                && event.climb_points_delta == 0
                && event.achieved_score == Some(112.0)
            {
                got_delayed_dry = true;
            }
        }
        if got_delayed_dry {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        got_delayed_dry,
        "delayed-flush non-PB CSV should still resolve via fast local RunSyncedFeedback"
    );

    let events_before_pb = db.load_local_run_score_events(50).unwrap().len();
    let pb_csv = stats_dir.join("FastDryMap - Challenge - 2026.12.09-12.06.00 Stats.csv");
    fs::write(
        &pb_csv,
        "Kills:,95\nFight Time:,60.0\nTime Remaining:,0.0\nScore:,132.0\n",
    )
    .unwrap();

    let pb_deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_syncing_pb = false;
    let mut saw_unavailable_pb = false;
    let mut saw_fake_dry = false;
    while Instant::now() < pb_deadline {
        for ev in rx.drain() {
            match ev {
                WorkerEvent::RunSyncStatus {
                    scenario_name,
                    stage,
                    ..
                } if scenario_name == "FastDryMap" => match stage {
                    RunSyncStage::SyncingPb { .. } => saw_syncing_pb = true,
                    RunSyncStage::SyncUnavailable {
                        expect_pb: true, ..
                    } => saw_unavailable_pb = true,
                    _ => {}
                },
                WorkerEvent::RunSyncedFeedback { event, .. }
                    if event.achieved_score == Some(132.0) =>
                {
                    saw_fake_dry = true;
                }
                _ => {}
            }
        }
        if saw_unavailable_pb {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    stop.store(true, Ordering::Relaxed);
    assert!(saw_unavailable_pb, "unlogged PB CSV should emit SyncUnavailable(expect_pb=true)");
    assert!(
        !saw_fake_dry,
        "failed PB sync must never emit a fake 0-climb RunSyncedFeedback"
    );
    assert_eq!(
        db.load_local_run_score_events(50).unwrap().len(),
        events_before_pb,
        "failed PB sync must not pollute score_events with a fake dry run"
    );
    let _ = saw_syncing_pb; // may coalesce into SyncUnavailable if fast
}

#[test]
fn test_route3_early_dry_decay_and_route2_cv_guarded_background_auto_tune() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    use chrono::{NaiveDate, NaiveDateTime};
    use kovaaks_tracker::config::{AppConfig, load_config, save_config};
    use kovaaks_tracker::db::{ScenarioRecord, ScoreEventRecord, ScoreRecord, UserScore};
    use kovaaks_tracker::eval::{EvalDataset, auto_tune_profile};
    use kovaaks_tracker::potential::{
        CalibrationMeta, ClimbPreset, PotentialBreakdown, PotentialModel, PotentialProfile,
        calibrate_profile_from_events,
    };
    use kovaaks_tracker::stats::LocalScenarioStats;
    use kovaaks_tracker::worker::{
        AutoTunePlan, AutoTuneRequest, UiNotifier, WorkerEvent, plan_background_auto_tune,
        spawn_auto_tune_potential,
    };

    // 1. Config persistence for `auto_tune_potential` (default true).
    let dir = TempDir::new().unwrap();
    let cfg_path = dir.path().join("config.json");
    let mut cfg = AppConfig::default();
    assert!(cfg.auto_tune_potential);
    cfg.auto_tune_potential = false;
    save_config(&cfg_path, &cfg).unwrap();
    assert!(!load_config(dir.path()).config.auto_tune_potential);

    // 2. Live early dry-run decay dampens Run 1 dry (below older API PB) immediately without
    //    waiting for Run 3 empirical PB distribution.
    let mut scenarios = Vec::new();
    let mut scores = HashMap::new();
    for i in 0..24 {
        let lid = format!("sc_{i}");
        let entries = 2_000 + i as i64 * 2_000;
        scenarios.push(ScenarioRecord {
            lid: lid.clone(),
            name: format!("1w6ts map {i}"),
            entries,
            aim_type: Some("Clicking".to_string()),
            popularity_trend: 0.0,
            new_entries_24h: 0,
            plays: 0,
            top_meta: None,
        });
        scores.insert(
            lid,
            ScoreRecord {
                user: Some(UserScore {
                    rank: (entries as f64 * 0.08).round().max(1.0) as i64,
                    score: "100".to_string(),
                    date: "2026-06-01".to_string(),
                }),
                friends: Vec::new(),
            },
        );
    }
    let target_sc = ScenarioRecord {
        lid: "dry_target".to_string(),
        name: "1w6ts dry target".to_string(),
        entries: 20_000,
        aim_type: Some("Clicking".to_string()),
        popularity_trend: 0.0,
        new_entries_24h: 0,
        plays: 0,
        top_meta: None,
    };
    scenarios.push(target_sc.clone());
    scores.insert(
        "dry_target".to_string(),
        ScoreRecord {
            user: Some(UserScore {
                rank: 5_000,
                score: "100".to_string(),
                date: "2026-06-01".to_string(),
            }),
            friends: Vec::new(),
        },
    );
    let model = PotentialModel::fit(&scenarios, &scores, PotentialProfile::default());
    let bd_before = model.evaluate_scenario(&target_sc, scores.get("dry_target"), None, &HashSet::new());
    let now_dt = NaiveDateTime::parse_from_str("2026-12-09T12:00:00", "%Y-%m-%dT%H:%M:%S").unwrap();
    let ls_1dry = LocalScenarioStats {
        count: 1,
        last_played: now_dt,
        trend: 1.0,
        runs_since_recent_pb: 0,
        best_score: Some(88.0), // below API PB 100
        runs_since_pb: 0,
        pb_observations: 1,
        recent_sample_count: 1,
        runs_today: 1,
        median_duration_secs: Some(60.0),
        recent_median_score: Some(88.0),
        clean_recent_scores: vec![88.0],
        aborted_count: 0,
        recent_cm360: None,
    };
    let bd_after_1dry = model.evaluate_scenario(
        &target_sc,
        scores.get("dry_target"),
        Some(&ls_1dry),
        &HashSet::new(),
    );
    assert_eq!(bd_after_1dry.runs_since_pb, 1);
    assert!(bd_after_1dry.empirical_pb_prob.is_none());
    assert!(
        (bd_after_1dry.raw_capture_prob - bd_before.raw_capture_prob * 0.8).abs() < 1e-6,
        "Run 1 dry should apply 4/5 Beta posterior decay ({} vs {})",
        bd_after_1dry.raw_capture_prob,
        bd_before.raw_capture_prob
    );

    // 3. Scenario-weighted calibration prevents 12 repeated dry runs on one trap scenario from
    //    overriding 6 distinct hit scenarios, and preserves PbPush strategy layer.
    let mut events = Vec::new();
    for i in 0..4 {
        events.push(ScoreEventRecord {
            recorded_at: 1_760_000_000 + i * 90,
            lid: format!("unpl_{i}"),
            scenario_name: format!("Unpl {i}"),
            trigger: "local_run".to_string(),
            entries_after: 5_000,
            rank_before: None,
            rank_after: 1_250,
            score_after: "100".to_string(),
            climb_points_delta: 3_750,
            net_points_delta: 3_750,
            potential_before: Some(3_400),
            expected_pct_before: Some(90.0),
            run_duration_secs: Some(60.0),
            overhead_secs: Some(30.0),
            ..Default::default()
        });
    }
    // 6 distinct played scenarios hitting at dL = +2.10.
    for i in 0..6 {
        let bd_json = serde_json::to_string(&PotentialBreakdown {
            expected_pct: 95.0,
            expected_logit: 3.10,
            current_pct: Some(73.1),
            logit_gap: Some(2.10),
            ..Default::default()
        })
        .unwrap();
        events.push(ScoreEventRecord {
            recorded_at: 1_760_001_000 + i * 90,
            lid: format!("hit_sc_{i}"),
            scenario_name: format!("Hit {i}"),
            trigger: "local_run".to_string(),
            entries_after: 10_000,
            rank_before: Some(2_690),
            rank_after: 800,
            score_before: Some("80".to_string()),
            score_after: "105".to_string(),
            climb_points_delta: 1_890,
            net_points_delta: 1_890,
            potential_before: Some(1_100),
            expected_pct_before: Some(95.0),
            breakdown_before_json: Some(bd_json),
            run_duration_secs: Some(60.0),
            overhead_secs: Some(30.0),
            ..Default::default()
        });
    }
    // 12 repeated dry runs on a SINGLE trap scenario at dL = +1.50.
    for i in 0..12 {
        let bd_json = serde_json::to_string(&PotentialBreakdown {
            expected_pct: 95.0,
            expected_logit: 2.94,
            current_pct: Some(80.8),
            logit_gap: Some(1.50),
            runs_since_pb: i as u32,
            ..Default::default()
        })
        .unwrap();
        events.push(ScoreEventRecord {
            recorded_at: 1_760_002_000 + i * 90,
            lid: "single_trap_map".to_string(),
            scenario_name: "Tile Frenzy Trap".to_string(),
            trigger: "local_run".to_string(),
            entries_after: 20_000,
            rank_before: Some(3_840),
            rank_after: 3_840,
            score_before: Some("100".to_string()),
            score_after: "90".to_string(),
            climb_points_delta: 0,
            net_points_delta: 0,
            potential_before: Some(900),
            expected_pct_before: Some(95.0),
            breakdown_before_json: Some(bd_json),
            run_duration_secs: Some(60.0),
            overhead_secs: Some(30.0),
            ..Default::default()
        });
    }
    let pb_push = ClimbPreset::PbPush.to_profile();
    let cal = calibrate_profile_from_events(&pb_push, &events).unwrap();
    assert_eq!(cal.distinct_played_scenarios, 7);
    assert_eq!(cal.profile.name, "PB Push");
    assert_eq!(cal.profile.matching_preset(), Some(ClimbPreset::PbPush));
    assert!((cal.profile.played_capture_weight - 0.35).abs() < 1e-9);
    assert!(cal.cv_rmse.is_some());
    assert!(cal.cv_spearman_rho.is_some());
    assert!(
        cal.profile.capture_logit_center <= 2.15,
        "12 repeats on one trap map must not push center past the 6 distinct +2.10 hits, got {}",
        cal.profile.capture_logit_center
    );
    assert!(cal.profile.duration_overhead_secs >= 26.0);
    assert!(cal.profile.calibration.is_some());

    // 4. Background trigger policy (`plan_background_auto_tune`).
    assert_eq!(plan_background_auto_tune(15, 5, None), None);
    assert_eq!(
        plan_background_auto_tune(100, 15, None),
        Some(AutoTunePlan {
            run_stage1: true,
            run_stage2: true,
        })
    );
    let fresh_cal = CalibrationMeta {
        tuned_at_unix: 1_760_000_000,
        loo_scenarios: 100,
        replay_runs: 15,
        replay_played_scenarios: 7,
        loo_logit_rmse: Some(0.95),
        cv_replay_rmse: Some(800.0),
        cv_spearman_rho: Some(0.70),
    };
    assert_eq!(plan_background_auto_tune(120, 24, Some(&fresh_cal)), None);
    assert_eq!(
        plan_background_auto_tune(120, 25, Some(&fresh_cal)),
        Some(AutoTunePlan {
            run_stage1: false,
            run_stage2: true,
        })
    );
    assert_eq!(
        plan_background_auto_tune(155, 25, Some(&fresh_cal)),
        Some(AutoTunePlan {
            run_stage1: true,
            run_stage2: true,
        })
    );

    // 5. Cancellation exits immediately, and `spawn_auto_tune_potential` runs cleanly off-thread.
    let ds = EvalDataset {
        scenarios: scenarios.clone(),
        scores: scores.clone(),
        local_stats: HashMap::new(),
        zombies: HashSet::new(),
        user_played_lids: HashSet::new(),
        hidden_lids: HashSet::new(),
        local_run_events: events.clone(),
        profile_snapshots: Vec::new(),
        recent_user_actions: Vec::new(),
        reference_date: NaiveDate::from_ymd_opt(2026, 12, 9).unwrap(),
        benchmark_taxonomy: None,
    };
    let pre_cancelled = AtomicBool::new(true);
    assert!(auto_tune_profile(&ds, &pb_push, true, Some(&pre_cancelled)).is_none());

    let (notifier, rx) = UiNotifier::coalescing(Arc::new(|| {}));
    let cancel = Arc::new(AtomicBool::new(false));
    spawn_auto_tune_potential(
        AutoTuneRequest {
            scenarios,
            scores,
            local_stats: HashMap::new(),
            user_played_lids: HashSet::new(),
            local_run_events: events,
            benchmark_taxonomy: None,
            base_profile: pb_push,
            run_stage1: true,
            is_manual: true,
        },
        cancel,
        notifier,
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut received = None;
    while Instant::now() < deadline {
        for ev in rx.drain() {
            if let WorkerEvent::PotentialAutoTuned {
                profile,
                summary,
                is_manual,
                ..
            } = ev
            {
                received = Some((profile, summary, is_manual));
            }
        }
        if received.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let (tuned_prof, summary, is_manual) =
        received.expect("background auto-tune thread should emit PotentialAutoTuned");
    assert!(is_manual);
    assert!(summary.contains("Auto-tune"));
    assert_eq!(tuned_prof.matching_preset(), Some(ClimbPreset::PbPush));
    assert!(tuned_prof.calibration.as_ref().is_some_and(|c| c.loo_scenarios >= 20 && c.replay_runs >= 10));
}
