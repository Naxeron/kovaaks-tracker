//! Headless integration and regression tests for the Rust scenario dataset publisher.
//!
//! Runs under both `cargo test` and `cargo test --no-default-features` without accessing
//! production `data/`, credentials, or the network.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use chrono::{NaiveDate, NaiveDateTime, TimeDelta};
use flate2::{Compression, GzBuilder};
use serde_json::{Value, json};
use tempfile::TempDir;

use kovaaks_tracker::http::CompactTopMeta;
use kovaaks_tracker::publisher::{
    ASSET_NAMES, GhRunner, HISTORY_ASSET, HistoryDataset, HttpResponse, KovaaKsSource,
    LEGACY_SEED_REF, PublishError, RELEASE_TAG, ReleaseTransport, SCENARIOS_ASSET,
    TOP_META_MIN_RAW_ENTRIES, bootstrap_datasets, compress_gzip_deterministic,
    count_scenarios_shard, discover_scenarios, execute_cli, fetch_all_scenarios, format_iso_naive,
    generate_datasets, load_shard_payloads, merge_scenarios, merge_sharded_datasets,
    publish_datasets, read_gzip_json, release_asset_url, update_history, validate_dataset,
    write_gzip_json,
};

const REPO: &str = "owner/tracker";

fn scenario(lid: impl Into<Value>, entries: impl Into<Value>, name: &str) -> Value {
    json!({
        "leaderboardId": lid.into(),
        "scenarioName": name,
        "counts": {"entries": entries.into()},
    })
}

fn compressed_json(val: &Value) -> Vec<u8> {
    let raw = serde_json::to_vec(val).unwrap();
    compress_gzip_deterministic(&raw).unwrap()
}

fn sample_scenarios() -> Value {
    json!([{"leaderboardId": 42, "counts": {"entries": 250}}])
}

fn sample_history() -> Value {
    json!({"timestamps": ["2026-09-30T12:00:00"], "history": {"42": [250]}})
}

fn release_json(overrides: Value) -> Value {
    let mut base = json!({
        "tag_name": RELEASE_TAG,
        "draft": false,
        "prerelease": true,
        "immutable": false,
        "assets": [{"name": SCENARIOS_ASSET}, {"name": HISTORY_ASSET}],
    });
    if let (Some(base_obj), Some(ov_obj)) = (base.as_object_mut(), overrides.as_object()) {
        for (k, v) in ov_obj {
            base_obj.insert(k.clone(), v.clone());
        }
    }
    base
}

fn write_release_pair(dir: &Path, scenarios: &Value, history: &Value) -> BTreeMap<&'static str, Vec<u8>> {
    fs::create_dir_all(dir).unwrap();
    let mut out = BTreeMap::new();
    let s_bytes = compressed_json(scenarios);
    let h_bytes = compressed_json(history);
    fs::write(dir.join(SCENARIOS_ASSET), &s_bytes).unwrap();
    fs::write(dir.join(HISTORY_ASSET), &h_bytes).unwrap();
    out.insert(SCENARIOS_ASSET, s_bytes);
    out.insert(HISTORY_ASSET, h_bytes);
    out
}

fn dt(y: i32, m: u32, d: u32, h: u32, min: u32, s: u32) -> NaiveDateTime {
    NaiveDate::from_ymd_opt(y, m, d)
        .unwrap()
        .and_hms_opt(h, min, s)
        .unwrap()
}

// ---------------------------------------------------------------------------
// Mock sources, transport, and gh runner
// ---------------------------------------------------------------------------

type CountFn = Box<dyn Fn(&str) -> Result<Option<i64>, PublishError> + Send + Sync>;

struct MockKovaaKsSource {
    pages: Mutex<VecDeque<Result<Value, PublishError>>>,
    page_calls: Mutex<Vec<usize>>,
    count_fn: CountFn,
    count_calls: Mutex<Vec<String>>,
}

impl MockKovaaKsSource {
    fn new(
        pages: Vec<Result<Value, PublishError>>,
        count_fn: impl Fn(&str) -> Result<Option<i64>, PublishError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            pages: Mutex::new(pages.into()),
            page_calls: Mutex::new(Vec::new()),
            count_fn: Box::new(count_fn),
            count_calls: Mutex::new(Vec::new()),
        }
    }

    fn page_call_count(&self) -> usize {
        self.page_calls.lock().unwrap().len()
    }

    fn count_calls(&self) -> Vec<String> {
        self.count_calls.lock().unwrap().clone()
    }
}

impl KovaaKsSource for MockKovaaKsSource {
    fn fetch_popular_page(&self, page: usize) -> Result<Value, PublishError> {
        self.page_calls.lock().unwrap().push(page);
        self.pages
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(PublishError::Runtime("unexpected page fetch".to_string())))
    }

    fn fetch_accurate_count(&self, leaderboard_id: &str) -> Result<Option<i64>, PublishError> {
        self.count_calls
            .lock()
            .unwrap()
            .push(leaderboard_id.to_string());
        (self.count_fn)(leaderboard_id)
    }
}

struct RecordedGet {
    url: String,
    headers: Vec<(String, String)>,
}

struct MockTransport {
    responses: Mutex<VecDeque<Result<HttpResponse, PublishError>>>,
    calls: Mutex<Vec<RecordedGet>>,
    sleeps: Mutex<Vec<Duration>>,
}

impl MockTransport {
    fn new(responses: Vec<Result<HttpResponse, PublishError>>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
            calls: Mutex::new(Vec::new()),
            sleeps: Mutex::new(Vec::new()),
        }
    }

    fn json_ok(val: &Value) -> Result<HttpResponse, PublishError> {
        Ok(HttpResponse {
            status: 200,
            body: serde_json::to_vec(val).unwrap(),
        })
    }

    fn bytes_ok(body: Vec<u8>) -> Result<HttpResponse, PublishError> {
        Ok(HttpResponse { status: 200, body })
    }

    fn status(code: u16) -> Result<HttpResponse, PublishError> {
        Ok(HttpResponse {
            status: code,
            body: Vec::new(),
        })
    }

    fn calls(&self) -> Vec<RecordedGet> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|c| RecordedGet {
                url: c.url.clone(),
                headers: c.headers.clone(),
            })
            .collect()
    }

    fn sleeps(&self) -> Vec<Duration> {
        self.sleeps.lock().unwrap().clone()
    }
}

impl ReleaseTransport for MockTransport {
    fn get(
        &self,
        url: &str,
        headers: &[(&str, String)],
        _timeout: Duration,
    ) -> Result<HttpResponse, PublishError> {
        self.calls.lock().unwrap().push(RecordedGet {
            url: url.to_string(),
            headers: headers
                .iter()
                .map(|(k, v)| ((*k).to_string(), v.clone()))
                .collect(),
        });
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(PublishError::Network("unexpected HTTP call".to_string())))
    }

    fn sleep(&self, duration: Duration) {
        self.sleeps.lock().unwrap().push(duration);
    }
}

struct MockGh {
    calls: Mutex<Vec<(Vec<String>, Duration)>>,
    fail_with: Option<String>,
}

impl MockGh {
    fn ok() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            fail_with: None,
        }
    }

    fn failing(msg: &str) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            fail_with: Some(msg.to_string()),
        }
    }

    fn calls(&self) -> Vec<(Vec<String>, Duration)> {
        self.calls.lock().unwrap().clone()
    }
}

impl GhRunner for MockGh {
    fn run(&self, args: &[String], timeout: Duration) -> Result<(), PublishError> {
        self.calls.lock().unwrap().push((args.to_vec(), timeout));
        if let Some(ref msg) = self.fail_with {
            return Err(PublishError::Command(format!("GitHub CLI failed: {msg}")));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Fetch & Pagination Tests
// ---------------------------------------------------------------------------

#[test]
fn fetch_all_fetches_single_page_and_stops_on_empty_page() {
    let source = MockKovaaKsSource::new(
        vec![Ok(json!({
            "data": [
                {"leaderboardId": "lid-1", "counts": {"entries": 5000}},
                {"leaderboardId": "lid-2", "counts": {"entries": 3000}},
            ],
            "total": 2,
        }))],
        |_| Ok(None),
    );
    let result = fetch_all_scenarios(&source, 1, 100, None, Duration::ZERO).unwrap();
    assert_eq!(result.len(), 2);
    assert_eq!(result[0]["counts"]["entries"], 0);

    let source2 = MockKovaaKsSource::new(
        vec![
            Ok(json!({"data": [{"leaderboardId": "lid-1", "counts": {"entries": 5000}}], "total": 100})),
            Ok(json!({"data": [], "total": 100})),
        ],
        |_| Ok(None),
    );
    let result2 = fetch_all_scenarios(&source2, 0, 0, None, Duration::ZERO).unwrap();
    assert_eq!(result2.len(), 1);
}

#[test]
fn pagination_uses_original_counts_before_accurate_overwrite() {
    let source = MockKovaaKsSource::new(
        vec![
            Ok(json!({"data": [{"leaderboardId": "first", "counts": {"entries": 5000}}], "total": 2})),
            Ok(json!({"data": [{"leaderboardId": "second", "counts": {"entries": 3000}}], "total": 2})),
        ],
        |lid| match lid {
            "first" => Ok(Some(1)),
            "second" => Ok(Some(2000)),
            _ => Ok(None),
        },
    );

    let result = fetch_all_scenarios(&source, 0, 1000, None, Duration::ZERO).unwrap();
    assert_eq!(source.page_call_count(), 2);
    assert_eq!(source.count_calls().len(), 2);
    assert_eq!(
        result
            .iter()
            .map(|it| it["counts"]["entries"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        vec![1, 2000]
    );
}

#[test]
fn below_threshold_page_still_fetches_accurate_counts_and_updates_nested_counts() {
    let source = MockKovaaKsSource::new(
        vec![Ok(json!({
            "data": [{
                "leaderboardId": "first",
                "counts": {"entries": 50},
                "scenario": {"counts": {"entries": 50}}
            }],
            "total": 2,
        }))],
        |_| Ok(Some(25)),
    );

    let result = fetch_all_scenarios(&source, 0, 1000, None, Duration::ZERO).unwrap();
    assert_eq!(source.page_call_count(), 1);
    assert_eq!(source.count_calls().len(), 1);
    assert_eq!(result[0]["counts"]["entries"], 25);
    assert_eq!(result[0]["scenario"]["counts"]["entries"], 25);
}

#[test]
fn failed_accurate_lookup_uses_safe_existing_count_and_invalid_popularity_does_not_skip() {
    for (prev, expected) in [(json!("77"), 77), (json!("bad"), 0)] {
        let source = MockKovaaKsSource::new(
            vec![Ok(json!({"data": [{"leaderboardId": "first", "counts": {"entries": 50000}}], "total": 1}))],
            |_| Ok(None),
        );
        let mut existing = BTreeMap::new();
        existing.insert("first".to_string(), scenario("first", prev, "Scenario"));
        let result = fetch_all_scenarios(&source, 0, 100, Some(&existing), Duration::ZERO).unwrap();
        assert_eq!(source.count_calls().len(), 1);
        assert_eq!(result[0]["counts"]["entries"], expected);
    }

    let source = MockKovaaKsSource::new(
        vec![Ok(json!({"data": [{"leaderboardId": "first", "counts": {"entries": "bad"}}], "total": 1}))],
        |_| Ok(Some(123)),
    );
    let result = fetch_all_scenarios(&source, 0, 100, None, Duration::ZERO).unwrap();
    assert_eq!(result[0]["counts"]["entries"], 123);
    assert_eq!(source.count_calls().len(), 1);
}

// ---------------------------------------------------------------------------
// Scenario Merging & History Tracking Tests
// ---------------------------------------------------------------------------

#[test]
fn merge_scenarios_overwrites_preserves_sorts_stably_and_skips_missing_ids() {
    let mut existing = BTreeMap::new();
    existing.insert("lid-1".to_string(), scenario("lid-1", 1000, "Old Name"));
    existing.insert("lid-old".to_string(), scenario("lid-old", 100, "Ancient"));

    let merged = merge_scenarios(
        &existing,
        &[
            scenario("lid-1", 2000, "New Name"),
            scenario("lid-2", 500, "Brand New"),
            json!({"counts": {"entries": 99999}}),
        ],
    );
    assert_eq!(
        merged
            .iter()
            .map(|v| v["scenarioName"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["New Name", "Brand New", "Ancient"]
    );
    assert_eq!(existing["lid-1"]["scenarioName"], "Old Name");

    let fetched = vec![
        scenario("lid-b", "100", "B"),
        scenario("lid-a", 100, "A"),
        scenario("bad", "invalid", "Bad"),
    ];
    let mut reversed = fetched.clone();
    reversed.reverse();
    let forward = merge_scenarios(&BTreeMap::new(), &fetched);
    let backward = merge_scenarios(&BTreeMap::new(), &reversed);
    assert_eq!(forward, backward);
    assert_eq!(
        forward
            .iter()
            .map(|v| v["leaderboardId"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["lid-a", "lid-b", "bad"]
    );
}

#[test]
fn history_tracking_replaces_within_hour_aligns_new_prunes_to_168_and_handles_tz() {
    // 1. Replace latest within hour
    let now = dt(2026, 9, 30, 12, 0, 0);
    let recent = format_iso_naive(now - TimeDelta::minutes(30));
    let mut orig_hist = BTreeMap::new();
    orig_hist.insert("lid-1".to_string(), vec![Some(3000)]);
    let original = HistoryDataset {
        timestamps: vec![recent.clone()],
        history: orig_hist,
    };
    let updated = update_history(&original, &[scenario("lid-1", 4000, "S")], now);
    assert_eq!(updated.timestamps, vec![recent]);
    assert_eq!(updated.history["lid-1"], vec![Some(4000)]);
    assert_eq!(original.history["lid-1"], vec![Some(3000)]);

    // 2. Append after >1h and align existing/gone/new
    let old = format_iso_naive(now - TimeDelta::hours(2));
    let mut hist2 = BTreeMap::new();
    hist2.insert("lid-1".to_string(), vec![Some(3000)]);
    hist2.insert("gone".to_string(), vec![Some(10)]);
    let updated2 = update_history(
        &HistoryDataset {
            timestamps: vec![old.clone()],
            history: hist2,
        },
        &[scenario("lid-1", 4000, "S"), scenario("new", 50, "N")],
        now,
    );
    assert_eq!(updated2.timestamps, vec![old, "2026-09-30T12:00:00".to_string()]);
    assert_eq!(updated2.history["lid-1"], vec![Some(3000), Some(4000)]);
    assert_eq!(updated2.history["gone"], vec![Some(10), None]);
    assert_eq!(updated2.history["new"], vec![None, Some(50)]);

    // 3. Prune to 168 records
    let start = dt(2026, 1, 1, 0, 0, 0);
    let timestamps: Vec<String> = (0..200)
        .map(|i| format_iso_naive(start + TimeDelta::hours(i)))
        .collect();
    let mut hist3 = BTreeMap::new();
    hist3.insert("lid-1".to_string(), (0..200).map(Some).collect());
    let updated3 = update_history(
        &HistoryDataset {
            timestamps: timestamps.clone(),
            history: hist3,
        },
        &[scenario("lid-1", 999, "S")],
        start + TimeDelta::hours(200),
    );
    assert_eq!(updated3.timestamps.len(), 168);
    assert_eq!(updated3.timestamps[0], timestamps[33]);
    let mut expected_series: Vec<Option<i64>> = (33..200).map(Some).collect();
    expected_series.push(Some(999));
    assert_eq!(updated3.history["lid-1"], expected_series);

    // 4. Timezone-aware last timestamp (+05:00 -> 11:30 UTC, within 1h of 12:00 UTC)
    let mut hist4 = BTreeMap::new();
    hist4.insert("lid-1".to_string(), vec![Some(10)]);
    let updated4 = update_history(
        &HistoryDataset {
            timestamps: vec!["2026-09-30T16:30:00+05:00".to_string()],
            history: hist4,
        },
        &[scenario("lid-1", 20, "S")],
        dt(2026, 9, 30, 12, 0, 0),
    );
    assert_eq!(updated4.timestamps, vec!["2026-09-30T16:30:00+05:00"]);
    assert_eq!(updated4.history["lid-1"], vec![Some(20)]);

    // 5. Future timestamp does NOT replace latest
    let mut hist5 = BTreeMap::new();
    hist5.insert("lid-1".to_string(), vec![Some(10)]);
    let updated5 = update_history(
        &HistoryDataset {
            timestamps: vec!["2026-09-30T13:00:00".to_string()],
            history: hist5,
        },
        &[scenario("lid-1", 20, "S")],
        dt(2026, 9, 30, 12, 0, 0),
    );
    assert_eq!(updated5.timestamps.len(), 2);
}

// ---------------------------------------------------------------------------
// Deterministic Gzip Writes
// ---------------------------------------------------------------------------

#[test]
fn deterministic_gzip_writes_strip_filename_and_mtime_and_preserve_unchanged() {
    let dir = TempDir::new().unwrap();
    let first = dir.path().join("first/scenarios.json.gz");
    let second = dir.path().join("second/different-name.json.gz");
    assert!(write_gzip_json(&first, &json!({"z": 1, "a": 2})).unwrap());
    assert!(write_gzip_json(&second, &json!({"a": 2, "z": 1})).unwrap());

    let bytes1 = fs::read(&first).unwrap();
    let bytes2 = fs::read(&second).unwrap();
    assert_eq!(bytes1, bytes2);
    assert_eq!(bytes1[3] & 8, 0, "gzip FNAME flag must be cleared");
    assert_eq!(&bytes1[4..8], &[0, 0, 0, 0], "gzip mtime must be zero");

    // Unchanged logical JSON (even pretty-printed originally) is a no-op preserving bytes & mtime
    let pretty_path = dir.path().join("pretty.json.gz");
    let pretty_raw = serde_json::to_vec_pretty(&json!({"z": 1, "a": 2})).unwrap();
    let mut enc = GzBuilder::new().mtime(12345).write(Vec::new(), Compression::default());
    enc.write_all(&pretty_raw).unwrap();
    let original_bytes = enc.finish().unwrap();
    fs::write(&pretty_path, &original_bytes).unwrap();
    let orig_mtime = fs::metadata(&pretty_path).unwrap().modified().unwrap();
    std::thread::sleep(Duration::from_millis(20));
    assert!(!write_gzip_json(&pretty_path, &json!({"a": 2, "z": 1})).unwrap());
    assert_eq!(fs::read(&pretty_path).unwrap(), original_bytes);
    assert_eq!(fs::metadata(&pretty_path).unwrap().modified().unwrap(), orig_mtime);

    // Corrupt existing file must not be overwritten
    let corrupt_path = dir.path().join("corrupt.json.gz");
    fs::write(&corrupt_path, b"corrupt").unwrap();
    assert!(write_gzip_json(&corrupt_path, &json!({"a": 2})).is_err());
    assert_eq!(fs::read(&corrupt_path).unwrap(), b"corrupt");
}

// ---------------------------------------------------------------------------
// Generate Datasets & Corruption Safety
// ---------------------------------------------------------------------------

#[test]
fn generate_datasets_preserves_existing_and_is_idempotent_within_hour() {
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("release-data");
    let old = scenario("retained", 20, "Retained");
    write_gzip_json(&out.join(SCENARIOS_ASSET), &json!([old.clone()])).unwrap();
    write_gzip_json(
        &out.join(HISTORY_ASSET),
        &json!({"timestamps": ["2026-09-30T10:00:00"], "history": {"retained": [20]}}),
    )
    .unwrap();

    let source = MockKovaaKsSource::new(
        vec![Ok(json!({"data": [scenario("new", 5000, "New")], "total": 1}))],
        |_| Ok(Some(40)),
    );
    assert!(
        generate_datasets(&source, &out, 3, 10, Some(dt(2026, 9, 30, 12, 0, 0)), Duration::ZERO)
            .unwrap()
    );
    assert_eq!(
        read_gzip_json(&out.join(SCENARIOS_ASSET)).unwrap(),
        json!([scenario("new", 40, "New"), old])
    );
    assert_eq!(
        read_gzip_json(&out.join(HISTORY_ASSET)).unwrap()["history"],
        json!({"retained": [20, 20], "new": [null, 40]})
    );

    // Identical fetch in the same hour is a no-op preserving exact bytes & mtime
    let orig_s = fs::read(out.join(SCENARIOS_ASSET)).unwrap();
    let orig_h = fs::read(out.join(HISTORY_ASSET)).unwrap();
    let source_same = MockKovaaKsSource::new(
        vec![Ok(json!({"data": [scenario("new", 5000, "New")], "total": 1}))],
        |_| Ok(Some(40)),
    );
    assert!(
        !generate_datasets(
            &source_same,
            &out,
            0,
            10,
            Some(dt(2026, 9, 30, 12, 30, 0)),
            Duration::ZERO
        )
        .unwrap()
    );
    assert_eq!(fs::read(out.join(SCENARIOS_ASSET)).unwrap(), orig_s);
    assert_eq!(fs::read(out.join(HISTORY_ASSET)).unwrap(), orig_h);
}

#[test]
fn generate_datasets_aborts_on_empty_fetch_failed_page_or_corrupt_sources() {
    // Empty fetch does not create missing dir
    let dir = TempDir::new().unwrap();
    let new_out = dir.path().join("new-dir");
    let empty_src = MockKovaaKsSource::new(vec![Ok(json!({"data": [], "total": 0}))], |_| Ok(None));
    assert!(generate_datasets(&empty_src, &new_out, 0, 10, None, Duration::ZERO).is_err());
    assert!(!new_out.exists());

    // Failed later page preserves both datasets
    let out = dir.path().join("existing");
    write_gzip_json(
        &out.join(SCENARIOS_ASSET),
        &json!([scenario("first", 10, "First"), scenario("lower", 20, "Lower")]),
    )
    .unwrap();
    write_gzip_json(
        &out.join(HISTORY_ASSET),
        &json!({"timestamps": ["2026-09-30T10:00:00"], "history": {"first": [10], "lower": [20]}}),
    )
    .unwrap();
    let orig_s = fs::read(out.join(SCENARIOS_ASSET)).unwrap();
    let orig_h = fs::read(out.join(HISTORY_ASSET)).unwrap();

    let failing_src = MockKovaaKsSource::new(
        vec![
            Ok(json!({"data": [scenario("first", 5000, "First")], "total": 2})),
            Err(PublishError::Network("offline".to_string())),
        ],
        |_| Ok(Some(100)),
    );
    let err = generate_datasets(
        &failing_src,
        &out,
        0,
        10,
        Some(dt(2026, 9, 30, 12, 0, 0)),
        Duration::ZERO,
    )
    .unwrap_err();
    assert!(err.to_string().contains("Failed to fetch scenario page 1"));
    assert_eq!(fs::read(out.join(SCENARIOS_ASSET)).unwrap(), orig_s);
    assert_eq!(fs::read(out.join(HISTORY_ASSET)).unwrap(), orig_h);

    // Corrupt existing sources abort BEFORE any fetch
    for filename in ASSET_NAMES {
        for corrupt_bytes in [
            b"broken gzip".to_vec(),
            compress_gzip_deterministic(b"not JSON").unwrap(),
            compress_gzip_deterministic(b"null").unwrap(),
        ] {
            let sub = TempDir::new().unwrap();
            write_gzip_json(&sub.path().join(SCENARIOS_ASSET), &json!([scenario("lid-1", 10, "S")])).unwrap();
            write_gzip_json(&sub.path().join(HISTORY_ASSET), &json!({"timestamps": [], "history": {}})).unwrap();
            fs::write(sub.path().join(filename), &corrupt_bytes).unwrap();

            let spy = MockKovaaKsSource::new(vec![], |_| Ok(None));
            assert!(generate_datasets(&spy, sub.path(), 0, 10, None, Duration::ZERO).is_err());
            assert_eq!(spy.page_call_count(), 0);
            assert_eq!(fs::read(sub.path().join(filename)).unwrap(), corrupt_bytes);
        }
    }

    // Invalid history structures abort before fetch
    for bad_hist in [
        json!({"timestamps": ["bad timestamp"], "history": {"lid-1": [10]}}),
        json!({"timestamps": [], "history": {"lid-1": [10]}}),
        json!({"timestamps": [], "history": {"lid-1": "bad series"}}),
    ] {
        let sub = TempDir::new().unwrap();
        write_gzip_json(&sub.path().join(HISTORY_ASSET), &bad_hist).unwrap();
        let spy = MockKovaaKsSource::new(vec![], |_| Ok(None));
        let err = generate_datasets(&spy, sub.path(), 0, 10, None, Duration::ZERO).unwrap_err();
        assert!(err.to_string().contains("Invalid history"));
        assert_eq!(spy.page_call_count(), 0);
    }
}

// ---------------------------------------------------------------------------
// Sharded Pipeline Tests
// ---------------------------------------------------------------------------

#[test]
fn discover_uses_original_inflated_counts_without_leaderboard_lookups() {
    let source = MockKovaaKsSource::new(
        vec![
            Ok(json!({"data": [scenario(101, 5000, "Top"), scenario(102, 2000, "Mid")], "total": 4})),
            Ok(json!({"data": [scenario(103, 50, "Tail")], "total": 4})),
        ],
        |_| panic!("discover must never fetch accurate counts"),
    );

    let discovered = discover_scenarios(&source, 0, 100, Duration::ZERO).unwrap();
    assert_eq!(source.page_call_count(), 2);
    assert!(source.count_calls().is_empty());
    assert_eq!(
        discovered
            .iter()
            .map(|v| v["leaderboardId"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        vec![101, 102, 103]
    );
    assert_eq!(
        discovered
            .iter()
            .map(|v| v["counts"]["entries"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        vec![5000, 2000, 50]
    );
}

#[test]
fn count_shards_partition_round_robin_and_preserve_none() {
    let discovered: Vec<Value> = (1..=10)
        .map(|i| scenario(i, 99999, &format!("Scen {i}")))
        .collect();
    let source = MockKovaaKsSource::new(vec![], |lid| {
        let id: i64 = lid.parse().unwrap();
        Ok(if id == 5 { None } else { Some(id * 10) })
    });

    let shards: Vec<_> = (0..3)
        .map(|idx| count_scenarios_shard(&source, &discovered, idx, 3).unwrap())
        .collect();

    assert_eq!(
        shards.iter().map(|s| s.counts.len()).collect::<Vec<_>>(),
        vec![4, 3, 3]
    );
    let mut merged = BTreeMap::new();
    for shard in shards {
        for (k, v) in shard.counts {
            assert!(merged.insert(k, v).is_none());
        }
    }
    assert_eq!(merged.len(), 10);
    assert_eq!(merged["5"], None);
    assert_eq!(merged["10"], Some(100));
}

#[test]
fn sharded_cli_end_to_end_matches_single_process_merge() {
    let dir = TempDir::new().unwrap();
    let out_dir = dir.path().join("release-data");
    let shards_dir = dir.path().join("shards");
    let discovered_path = dir.path().join("discovered.json.gz");

    write_gzip_json(
        &out_dir.join(SCENARIOS_ASSET),
        &json!([scenario(20, 77, "Old 20"), scenario(99, 15, "Retained 99")]),
    )
    .unwrap();
    write_gzip_json(
        &out_dir.join(HISTORY_ASSET),
        &json!({"timestamps": ["2026-09-30T10:00:00"], "history": {"20": [77], "99": [15]}}),
    )
    .unwrap();

    let source = MockKovaaKsSource::new(
        vec![Ok(json!({
            "data": [
                {"leaderboardId": 10, "scenarioName": "Scen 10", "counts": {"entries": 99999}, "scenario": {"counts": {"entries": 99999}}},
                {"leaderboardId": 20, "scenarioName": "Scen 20", "counts": {"entries": 88888}},
                {"leaderboardId": 30, "scenarioName": "Scen 30", "counts": {"entries": 77777}},
            ],
            "total": 3,
        }))],
        |lid| match lid {
            "10" => Ok(Some(500)),
            "20" => Ok(None),
            "30" => Ok(Some(120)),
            _ => Ok(None),
        },
    );
    let transport = MockTransport::new(vec![]);
    let gh = MockGh::ok();

    let code = execute_cli(
        &[
            "discover".into(),
            "--min-entries".into(),
            "10".into(),
            "--output".into(),
            discovered_path.to_string_lossy().into(),
        ],
        None,
        None,
        &source,
        &transport,
        &gh,
        Duration::ZERO,
    );
    assert_eq!(code, 0);

    for idx in 0..2 {
        let shard_out = shards_dir.join(format!("shard-{idx}.json.gz"));
        let code = execute_cli(
            &[
                "count-shard".into(),
                "--discovered".into(),
                discovered_path.to_string_lossy().into(),
                "--shard-index".into(),
                idx.to_string(),
                "--shard-count".into(),
                "2".into(),
                "--output".into(),
                shard_out.to_string_lossy().into(),
            ],
            None,
            None,
            &source,
            &transport,
            &gh,
            Duration::ZERO,
        );
        assert_eq!(code, 0);
    }

    assert!(
        merge_sharded_datasets(
            &discovered_path,
            &shards_dir,
            2,
            &out_dir,
            Some(dt(2026, 9, 30, 12, 0, 0)),
        )
        .unwrap()
    );

    let merged = read_gzip_json(&out_dir.join(SCENARIOS_ASSET)).unwrap();
    let pairs: Vec<(i64, i64)> = merged
        .as_array()
        .unwrap()
        .iter()
        .map(|it| {
            (
                it["leaderboardId"].as_i64().unwrap(),
                it["counts"]["entries"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(pairs, vec![(10, 500), (30, 120), (20, 77), (99, 15)]);
    assert_eq!(merged[0]["scenario"]["counts"]["entries"], 500);

    let history = read_gzip_json(&out_dir.join(HISTORY_ASSET)).unwrap();
    assert_eq!(
        history,
        json!({
            "timestamps": ["2026-09-30T10:00:00", "2026-09-30T12:00:00"],
            "history": {
                "10": [null, 500],
                "20": [77, 77],
                "30": [null, 120],
                "99": [15, 15],
            }
        })
    );
}

#[test]
fn merge_rejects_missing_incomplete_or_invalid_shards_and_preserves_existing() {
    let dir = TempDir::new().unwrap();
    let out_dir = dir.path().join("release-data");
    let shards_dir = dir.path().join("shards");
    let discovered_path = dir.path().join("discovered.json.gz");

    write_gzip_json(&out_dir.join(SCENARIOS_ASSET), &json!([scenario(1, 50, "S")])).unwrap();
    write_gzip_json(
        &out_dir.join(HISTORY_ASSET),
        &json!({"timestamps": ["2026-09-30T10:00:00"], "history": {"1": [50]}}),
    )
    .unwrap();
    let orig_s = fs::read(out_dir.join(SCENARIOS_ASSET)).unwrap();
    let orig_h = fs::read(out_dir.join(HISTORY_ASSET)).unwrap();

    write_gzip_json(
        &discovered_path,
        &json!([scenario(1, 5000, "S1"), scenario(2, 4000, "S2")]),
    )
    .unwrap();
    write_gzip_json(
        &shards_dir.join("shard-0.json.gz"),
        &json!({"shard_index": 0, "shard_count": 2, "counts": {"1": 100}}),
    )
    .unwrap();

    let err = merge_sharded_datasets(&discovered_path, &shards_dir, 2, &out_dir, None).unwrap_err();
    assert!(err.to_string().contains("shard-1"));
    assert_eq!(fs::read(out_dir.join(SCENARIOS_ASSET)).unwrap(), orig_s);
    assert_eq!(fs::read(out_dir.join(HISTORY_ASSET)).unwrap(), orig_h);

    // Missing lid 2 in single-shard payload
    write_gzip_json(
        &shards_dir.join("shard-0.json.gz"),
        &json!({"shard_index": 0, "shard_count": 1, "counts": {"1": 100}}),
    )
    .unwrap();
    let err2 = merge_sharded_datasets(&discovered_path, &shards_dir, 1, &out_dir, None).unwrap_err();
    assert!(err2.to_string().contains("missing accurate counts"));

    // Negative count
    write_gzip_json(
        &shards_dir.join("shard-0.json.gz"),
        &json!({"shard_index": 0, "shard_count": 1, "counts": {"1": -1, "2": 5}}),
    )
    .unwrap();
    let err3 = merge_sharded_datasets(&discovered_path, &shards_dir, 1, &out_dir, None).unwrap_err();
    assert!(err3.to_string().contains("Invalid shard count value"));
}

#[test]
fn cli_rejects_invalid_limits_and_out_of_range_shard_index() {
    let dir = TempDir::new().unwrap();
    let src = MockKovaaKsSource::new(vec![], |_| Ok(None));
    let transport = MockTransport::new(vec![]);
    let gh = MockGh::ok();

    for flag in ["--pages", "--min-entries"] {
        let code = execute_cli(
            &[
                "fetch".into(),
                "--output-dir".into(),
                dir.path().to_string_lossy().into(),
                flag.into(),
                "-1".into(),
            ],
            None,
            None,
            &src,
            &transport,
            &gh,
            Duration::ZERO,
        );
        assert_eq!(code, 2);
    }

    let code = execute_cli(
        &[
            "count-shard".into(),
            "--discovered".into(),
            dir.path().join("d.json.gz").to_string_lossy().into(),
            "--shard-index".into(),
            "8".into(),
            "--shard-count".into(),
            "8".into(),
            "--output".into(),
            dir.path().join("s.json.gz").to_string_lossy().into(),
        ],
        None,
        None,
        &src,
        &transport,
        &gh,
        Duration::ZERO,
    );
    assert_eq!(code, 2);
}

// ---------------------------------------------------------------------------
// GitHub Release Bootstrap & Publish Tests
// ---------------------------------------------------------------------------

#[test]
fn bootstrap_downloads_complete_release_pair_without_leaking_token_to_asset_downloads() {
    let dir = TempDir::new().unwrap();
    let s_bytes = compressed_json(&sample_scenarios());
    let h_bytes = compressed_json(&sample_history());
    let transport = MockTransport::new(vec![
        MockTransport::json_ok(&release_json(json!({}))),
        MockTransport::bytes_ok(s_bytes.clone()),
        MockTransport::bytes_ok(h_bytes.clone()),
    ]);

    bootstrap_datasets(REPO, dir.path(), Some("test-token"), LEGACY_SEED_REF, &transport).unwrap();

    assert_eq!(fs::read(dir.path().join(SCENARIOS_ASSET)).unwrap(), s_bytes);
    assert_eq!(fs::read(dir.path().join(HISTORY_ASSET)).unwrap(), h_bytes);
    let calls = transport.calls();
    assert_eq!(calls.len(), 3);
    assert_eq!(
        calls[0].url,
        format!("https://api.github.com/repos/{REPO}/releases/tags/{RELEASE_TAG}")
    );
    assert!(calls[0]
        .headers
        .contains(&("Authorization".to_string(), "Bearer test-token".to_string())));
    assert_eq!(calls[1].url, release_asset_url(REPO, SCENARIOS_ASSET));
    assert_eq!(calls[2].url, release_asset_url(REPO, HISTORY_ASSET));
    assert!(calls[1].headers.is_empty(), "must not leak auth header to asset downloads");
    assert!(calls[2].headers.is_empty(), "must not leak auth header to asset downloads");
    let entries: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries.len(), 2);
}

#[test]
fn bootstrap_legacy_seed_fallback_and_validation() {
    let dir = TempDir::new().unwrap();
    let transport = MockTransport::new(vec![
        MockTransport::status(404),
        MockTransport::bytes_ok(compressed_json(&sample_scenarios())),
        MockTransport::bytes_ok(compressed_json(&sample_history())),
    ]);
    bootstrap_datasets(REPO, dir.path(), None, LEGACY_SEED_REF, &transport).unwrap();
    let calls = transport.calls();
    assert_eq!(
        calls[1].url,
        format!("https://raw.githubusercontent.com/{REPO}/{LEGACY_SEED_REF}/data/{SCENARIOS_ASSET}")
    );
    assert_eq!(
        calls[2].url,
        format!("https://raw.githubusercontent.com/{REPO}/{LEGACY_SEED_REF}/data/{HISTORY_ASSET}")
    );

    // Rejects unpinned seed ref
    let dir2 = TempDir::new().unwrap();
    let t2 = MockTransport::new(vec![MockTransport::status(404)]);
    let err = bootstrap_datasets(REPO, dir2.path(), None, "main", &t2).unwrap_err();
    assert!(err.to_string().contains("full commit SHA"));
    assert_eq!(t2.calls().len(), 1);

    // Rejects malformed repo before any network call
    let t3 = MockTransport::new(vec![]);
    let err3 = bootstrap_datasets("../tracker?token=bad", dir2.path(), None, LEGACY_SEED_REF, &t3).unwrap_err();
    assert!(err3.to_string().contains("OWNER/REPO"));
    assert!(t3.calls().is_empty());
}

#[test]
fn bootstrap_metadata_errors_partial_release_and_corrupt_download_preserve_existing() {
    for status in [401u16, 403, 429, 500, 503] {
        let dir = TempDir::new().unwrap();
        let originals = write_release_pair(dir.path(), &sample_scenarios(), &sample_history());
        let transport = MockTransport::new(vec![MockTransport::status(status)]);
        assert!(bootstrap_datasets(REPO, dir.path(), None, LEGACY_SEED_REF, &transport).is_err());
        assert_eq!(transport.calls().len(), 1);
        for name in ASSET_NAMES {
            assert_eq!(fs::read(dir.path().join(name)).unwrap(), originals[name]);
        }
    }

    // Partial release never falls back to legacy
    let dir_partial = TempDir::new().unwrap();
    let t_partial = MockTransport::new(vec![MockTransport::json_ok(&release_json(json!({
        "assets": [{"name": SCENARIOS_ASSET}]
    })))]);
    let err = bootstrap_datasets(REPO, dir_partial.path(), None, LEGACY_SEED_REF, &t_partial).unwrap_err();
    assert!(err.to_string().contains("missing assets"));
    assert_eq!(t_partial.calls().len(), 1);
    assert_eq!(fs::read_dir(dir_partial.path()).unwrap().count(), 0);

    // Corrupt second download preserves BOTH existing files
    let dir_corrupt = TempDir::new().unwrap();
    let originals = write_release_pair(dir_corrupt.path(), &sample_scenarios(), &sample_history());
    let updated = json!([{"leaderboardId": 42, "counts": {"entries": 500}}]);
    let t_corrupt = MockTransport::new(vec![
        MockTransport::json_ok(&release_json(json!({}))),
        MockTransport::bytes_ok(compressed_json(&updated)),
        MockTransport::bytes_ok(b"truncated gzip".to_vec()),
    ]);
    let err = bootstrap_datasets(REPO, dir_corrupt.path(), None, LEGACY_SEED_REF, &t_corrupt).unwrap_err();
    assert!(err.to_string().contains("Invalid dataset"));
    for name in ASSET_NAMES {
        assert_eq!(fs::read(dir_corrupt.path().join(name)).unwrap(), originals[name]);
    }
}

#[test]
fn bootstrap_retries_transient_release_asset_404_but_never_retries_seed_404() {
    let dir = TempDir::new().unwrap();
    let t = MockTransport::new(vec![
        MockTransport::json_ok(&release_json(json!({}))),
        MockTransport::status(404),
        MockTransport::bytes_ok(compressed_json(&sample_scenarios())),
        MockTransport::bytes_ok(compressed_json(&sample_history())),
    ]);
    bootstrap_datasets(REPO, dir.path(), None, LEGACY_SEED_REF, &t).unwrap();
    assert_eq!(t.calls().len(), 4);
    assert_eq!(t.sleeps(), vec![Duration::from_secs(2)]);

    // Bounded to 3 attempts and never falls back to raw.githubusercontent.com
    let dir2 = TempDir::new().unwrap();
    let t2 = MockTransport::new(vec![
        MockTransport::json_ok(&release_json(json!({}))),
        MockTransport::status(404),
        MockTransport::status(404),
        MockTransport::status(404),
    ]);
    assert!(bootstrap_datasets(REPO, dir2.path(), None, LEGACY_SEED_REF, &t2).is_err());
    assert_eq!(t2.calls().len(), 4);
    assert_eq!(t2.sleeps(), vec![Duration::from_secs(2), Duration::from_secs(2)]);
    assert!(t2.calls().iter().all(|c| !c.url.contains("raw.githubusercontent.com")));

    // Missing seed does NOT retry
    let dir3 = TempDir::new().unwrap();
    let t3 = MockTransport::new(vec![MockTransport::status(404), MockTransport::status(404)]);
    assert!(bootstrap_datasets(REPO, dir3.path(), None, LEGACY_SEED_REF, &t3).is_err());
    assert_eq!(t3.calls().len(), 2);
    assert!(t3.sleeps().is_empty());
}

#[test]
fn validate_dataset_rejects_unusable_and_corrupt_payloads() {
    for bad_scenarios in [
        json!([]),
        json!({}),
        json!([{"leaderboardId": 42}]),
        json!([{"leaderboardId": 42, "counts": {"entries": "250"}}]),
        json!([{"leaderboardId": 42, "counts": {"entries": -1}}]),
        json!([{"leaderboardId": 42, "counts": {"entries": true}}]),
    ] {
        let err = validate_dataset(SCENARIOS_ASSET, &compressed_json(&bad_scenarios)).unwrap_err();
        assert!(err.to_string().contains("Invalid dataset structure"));
    }

    for bad_history in [
        json!([]),
        json!({}),
        json!({"timestamps": "invalid", "history": {}}),
        json!({"timestamps": [null], "history": {}}),
        json!({"timestamps": ["2026-09-30"], "history": {"42": []}}),
        json!({"timestamps": ["2026-09-30"], "history": {"42": 42}}),
    ] {
        let err = validate_dataset(HISTORY_ASSET, &compressed_json(&bad_history)).unwrap_err();
        assert!(err.to_string().contains("Invalid dataset structure"));
    }

    let valid_gz = compressed_json(&sample_scenarios());
    let truncated = valid_gz[..valid_gz.len() - 4].to_vec();
    for bad_bytes in [
        b"not gzip".to_vec(),
        truncated,
        compress_gzip_deterministic(b"not JSON").unwrap(),
    ] {
        let err = validate_dataset(SCENARIOS_ASSET, &bad_bytes).unwrap_err();
        assert!(err.to_string().contains("Invalid dataset"));
    }
}

#[test]
fn publish_creates_replaces_changed_skips_identical_and_guards_release_state() {
    // 1. Creates prerelease when 404
    let dir = TempDir::new().unwrap();
    write_release_pair(dir.path(), &sample_scenarios(), &sample_history());
    let t1 = MockTransport::new(vec![MockTransport::status(404)]);
    let gh1 = MockGh::ok();
    assert!(publish_datasets(REPO, dir.path(), None, &t1, &gh1).unwrap());
    let calls1 = gh1.calls();
    assert_eq!(calls1.len(), 1);
    let args1 = &calls1[0].0;
    assert_eq!(&args1[..3], &["release", "create", RELEASE_TAG]);
    assert!(args1.contains(&"--prerelease".to_string()));
    assert!(args1.contains(&"--latest=false".to_string()));
    assert_eq!(calls1[0].1, Duration::from_secs(180));

    // 2. Replaces ONLY changed asset
    let dir2 = TempDir::new().unwrap();
    let updated_history = json!({"timestamps": ["2026-09-30T12:05:00"], "history": {"42": [250]}});
    write_release_pair(dir2.path(), &sample_scenarios(), &updated_history);
    let t2 = MockTransport::new(vec![
        MockTransport::json_ok(&release_json(json!({}))),
        MockTransport::bytes_ok(compressed_json(&sample_scenarios())),
        MockTransport::bytes_ok(compressed_json(&sample_history())),
    ]);
    let gh2 = MockGh::ok();
    assert!(publish_datasets(REPO, dir2.path(), None, &t2, &gh2).unwrap());
    assert_eq!(
        gh2.calls()[0].0,
        vec![
            "release",
            "upload",
            RELEASE_TAG,
            &dir2.path().join(HISTORY_ASSET).to_string_lossy(),
            "--repo",
            REPO,
            "--clobber",
        ]
    );

    // 3. Skips identical datasets
    let dir3 = TempDir::new().unwrap();
    let contents3 = write_release_pair(dir3.path(), &sample_scenarios(), &sample_history());
    let t3 = MockTransport::new(vec![
        MockTransport::json_ok(&release_json(json!({}))),
        MockTransport::bytes_ok(contents3[SCENARIOS_ASSET].clone()),
        MockTransport::bytes_ok(contents3[HISTORY_ASSET].clone()),
    ]);
    let gh3 = MockGh::ok();
    assert!(!publish_datasets(REPO, dir3.path(), None, &t3, &gh3).unwrap());
    assert!(gh3.calls().is_empty());

    // 4. Refuses immutable, non-prerelease, and draft releases
    for (overrides, needle) in [
        (json!({"immutable": true}), "immutable"),
        (json!({"prerelease": false}), "prerelease"),
        (json!({"draft": true}), "draft"),
    ] {
        let t = MockTransport::new(vec![MockTransport::json_ok(&release_json(overrides))]);
        let gh = MockGh::ok();
        let err = publish_datasets(REPO, dir3.path(), None, &t, &gh).unwrap_err();
        assert!(err.to_string().contains(needle));
        assert_eq!(t.calls().len(), 1);
        assert!(gh.calls().is_empty());
    }

    // 5. Refuses corrupt local history before any remote access
    let dir5 = TempDir::new().unwrap();
    write_release_pair(dir5.path(), &sample_scenarios(), &sample_history());
    fs::write(dir5.path().join(HISTORY_ASSET), b"broken").unwrap();
    let t5 = MockTransport::new(vec![]);
    let gh5 = MockGh::ok();
    assert!(publish_datasets(REPO, dir5.path(), None, &t5, &gh5).is_err());
    assert!(t5.calls().is_empty());
    assert!(gh5.calls().is_empty());

    // 6. Refuses corrupt remote data instead of overwriting
    let t6 = MockTransport::new(vec![
        MockTransport::json_ok(&release_json(json!({}))),
        MockTransport::bytes_ok(b"broken".to_vec()),
    ]);
    let gh6 = MockGh::ok();
    assert!(publish_datasets(REPO, dir3.path(), None, &t6, &gh6).is_err());
    assert!(gh6.calls().is_empty());

    // 7. Upload failure preserves local generated pair for recovery
    let dir7 = TempDir::new().unwrap();
    let generated = write_release_pair(
        dir7.path(),
        &json!([{"leaderboardId": 42, "counts": {"entries": 300}}]),
        &json!({"timestamps": ["2026-09-30T12:05:00"], "history": {"42": [300]}}),
    );
    let t7 = MockTransport::new(vec![
        MockTransport::json_ok(&release_json(json!({}))),
        MockTransport::bytes_ok(compressed_json(&sample_scenarios())),
        MockTransport::bytes_ok(compressed_json(&sample_history())),
    ]);
    let gh7 = MockGh::failing("permission denied");
    let src7 = MockKovaaKsSource::new(vec![], |_| Ok(None));
    let code = execute_cli(
        &[
            "publish".into(),
            "--output-dir".into(),
            dir7.path().to_string_lossy().into(),
        ],
        Some(REPO),
        None,
        &src7,
        &t7,
        &gh7,
        Duration::ZERO,
    );
    assert_eq!(code, 1);
    for name in ASSET_NAMES {
        assert_eq!(fs::read(dir7.path().join(name)).unwrap(), generated[name]);
    }
}

#[test]
fn end_to_end_bootstrap_generate_and_publish_preserves_history_and_uses_accurate_counts() {
    let dir = TempDir::new().unwrap();
    let prev_scenarios = json!([
        {"leaderboardId": 42, "counts": {"entries": 250}},
        {"leaderboardId": 7, "counts": {"entries": 90}},
    ]);
    let prev_history = json!({
        "timestamps": ["2026-09-30T10:00:00"],
        "history": {"42": [250], "7": [90]},
    });
    let old_s = compressed_json(&prev_scenarios);
    let old_h = compressed_json(&prev_history);

    let transport = MockTransport::new(vec![
        MockTransport::json_ok(&release_json(json!({}))),
        MockTransport::bytes_ok(old_s.clone()),
        MockTransport::bytes_ok(old_h.clone()),
        MockTransport::json_ok(&release_json(json!({}))),
        MockTransport::bytes_ok(old_s),
        MockTransport::bytes_ok(old_h),
    ]);
    let source = MockKovaaKsSource::new(
        vec![Ok(json!({
            "data": [
                {"leaderboardId": 42, "counts": {"entries": 900000}},
                {"leaderboardId": 43, "counts": {"entries": 500000}},
            ],
            "total": 2,
        }))],
        |lid| match lid {
            "42" => Ok(Some(275)),
            "43" => Ok(Some(50)),
            _ => Ok(None),
        },
    );
    let gh = MockGh::ok();

    bootstrap_datasets(REPO, dir.path(), None, LEGACY_SEED_REF, &transport).unwrap();
    assert!(
        generate_datasets(
            &source,
            dir.path(),
            0,
            10,
            Some(dt(2026, 9, 30, 12, 0, 0)),
            Duration::ZERO,
        )
        .unwrap()
    );
    assert!(publish_datasets(REPO, dir.path(), None, &transport, &gh).unwrap());

    let gen_s = validate_dataset(SCENARIOS_ASSET, &fs::read(dir.path().join(SCENARIOS_ASSET)).unwrap()).unwrap();
    let gen_h = validate_dataset(HISTORY_ASSET, &fs::read(dir.path().join(HISTORY_ASSET)).unwrap()).unwrap();

    assert_eq!(
        gen_s,
        json!([
            {"leaderboardId": 42, "counts": {"entries": 275}},
            {"leaderboardId": 7, "counts": {"entries": 90}},
            {"leaderboardId": 43, "counts": {"entries": 50}},
        ])
    );
    assert_eq!(
        gen_h,
        json!({
            "timestamps": ["2026-09-30T10:00:00", "2026-09-30T12:00:00"],
            "history": {"42": [250, 275], "7": [90, 90], "43": [null, 50]},
        })
    );
    assert_eq!(gh.calls().len(), 1);
    assert_eq!(
        gh.calls()[0].0,
        vec![
            "release",
            "upload",
            RELEASE_TAG,
            &dir.path().join(SCENARIOS_ASSET).to_string_lossy(),
            &dir.path().join(HISTORY_ASSET).to_string_lossy(),
            "--repo",
            REPO,
            "--clobber",
        ]
    );
}

#[test]
fn top_meta_sharded_capture_merge_and_legacy_shard_compatibility() {
    struct MetaMockSource {
        flags: Mutex<Vec<(String, bool)>>,
    }
    impl KovaaKsSource for MetaMockSource {
        fn fetch_popular_page(&self, _page: usize) -> Result<Value, PublishError> {
            Ok(json!({"data": [], "total": 0}))
        }
        fn fetch_accurate_count(&self, _lid: &str) -> Result<Option<i64>, PublishError> {
            Ok(None)
        }
        fn fetch_accurate_count_and_meta(
            &self,
            lid: &str,
            fetch_top_meta: bool,
        ) -> Result<(Option<i64>, Option<CompactTopMeta>), PublishError> {
            self.flags
                .lock()
                .unwrap()
                .push((lid.to_string(), fetch_top_meta));
            let count = if lid == "big" { 4200 } else { 120 };
            let meta = fetch_top_meta.then(|| CompactTopMeta {
                n: 82,
                cm: Some([22.0, 28.5, 35.0, 42.5, 55.0]),
                fov: Some(103.0),
                fps: Some(360.0),
                sc: Some([1500.0, 1430.0, 1390.0, 1350.0, 1300.0]),
            });
            Ok((Some(count), meta))
        }
    }

    let dir = TempDir::new().unwrap();
    let shards_dir = dir.path().join("shards");
    fs::create_dir_all(&shards_dir).unwrap();
    let discovered = vec![
        scenario("big", TOP_META_MIN_RAW_ENTRIES + 500, "Popular Map"),
        scenario("small", TOP_META_MIN_RAW_ENTRIES - 100, "Niche Map"),
    ];
    let disc_path = dir.path().join("discovered.json.gz");
    write_gzip_json(&disc_path, &Value::Array(discovered.clone())).unwrap();

    let src = MetaMockSource {
        flags: Mutex::new(Vec::new()),
    };
    let shard = count_scenarios_shard(&src, &discovered, 0, 1).unwrap();
    assert_eq!(shard.top_meta.len(), 1);
    assert!(shard.top_meta.contains_key("big"));
    assert!(!shard.top_meta.contains_key("small"));
    let flags = src.flags.lock().unwrap().clone();
    assert!(flags.contains(&("big".to_string(), true)));
    assert!(flags.contains(&("small".to_string(), false)));

    write_gzip_json(
        &shards_dir.join("shard-0.json.gz"),
        &serde_json::to_value(&shard).unwrap(),
    )
    .unwrap();
    let out_dir = dir.path().join("out");
    fs::create_dir_all(&out_dir).unwrap();
    merge_sharded_datasets(
        &disc_path,
        &shards_dir,
        1,
        &out_dir,
        Some(dt(2026, 12, 8, 12, 0, 0)),
    )
    .unwrap();

    let merged = read_gzip_json(&out_dir.join(SCENARIOS_ASSET)).unwrap();
    let arr = merged.as_array().unwrap();
    let big_obj = arr
        .iter()
        .find(|v| v.get("leaderboardId").and_then(|x| x.as_str()) == Some("big"))
        .unwrap();
    assert!(big_obj.get("topMeta").is_some());

    // Legacy shard file without `top_meta` key still loads and preserves previously published `topMeta`.
    let legacy_shard = json!({
        "shard_index": 0,
        "shard_count": 1,
        "counts": {"big": 4250, "small": 125}
    });
    write_gzip_json(&shards_dir.join("shard-0.json.gz"), &legacy_shard).unwrap();
    let (loaded_counts, loaded_meta) = load_shard_payloads(&shards_dir, 1).unwrap();
    assert_eq!(loaded_counts.get("big"), Some(&Some(4250)));
    assert!(loaded_meta.is_empty());

    merge_sharded_datasets(
        &disc_path,
        &shards_dir,
        1,
        &out_dir,
        Some(dt(2026, 12, 8, 13, 0, 0)),
    )
    .unwrap();
    let merged2 = read_gzip_json(&out_dir.join(SCENARIOS_ASSET)).unwrap();
    let big_obj2 = merged2
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v.get("leaderboardId").and_then(|x| x.as_str()) == Some("big"))
        .unwrap();
    assert_eq!(
        big_obj2["counts"]["entries"].as_i64(),
        Some(4250),
        "updated count applied"
    );
    assert!(
        big_obj2.get("topMeta").is_some(),
        "previously published topMeta preserved across legacy shard merge"
    );
}
