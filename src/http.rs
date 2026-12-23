//! Core HTTP client, shared 429 pacing/retry logic, and lightweight JSON helpers.
//!
//! Shared by both the desktop tracker (`src/api.rs`) and the headless CI
//! dataset publisher (`src/publisher.rs`) without pulling in GUI or SQLite deps.

use std::fmt;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use reqwest::StatusCode;
use reqwest::blocking::{Client, Response};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::constants::API_FETCH_WORKERS;
use crate::rate_limit::{RequestPacer, parse_rate_limit_reset, parse_retry_after};

const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

static KOVAAKS_PACER: OnceLock<RequestPacer> = OnceLock::new();
static SHARED_HTTP_CLIENT: OnceLock<Client> = OnceLock::new();

pub fn shared_pacer() -> &'static RequestPacer {
    KOVAAKS_PACER.get_or_init(RequestPacer::default)
}

/// Process-wide HTTP/2-capable client that keeps TLS sessions and keep-alive pools warm.
pub fn shared_http_client() -> Result<&'static Client, ApiError> {
    if let Some(c) = SHARED_HTTP_CLIENT.get() {
        return Ok(c);
    }
    let client = build_http_client()?;
    Ok(SHARED_HTTP_CLIENT.get_or_init(|| client))
}

#[derive(Debug)]
pub enum ApiError {
    Cancelled,
    HttpStatus { status: u16, message: String },
    Transport(String),
    Parse(String),
    Database(String),
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("Fetch cancelled"),
            Self::HttpStatus { status, message } => write!(f, "HTTP {status}: {message}"),
            Self::Transport(msg) => f.write_str(msg),
            Self::Parse(msg) => f.write_str(msg),
            Self::Database(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ApiError {}

#[cfg(feature = "app")]
impl From<rusqlite::Error> for ApiError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Database(err.to_string())
    }
}

pub fn build_http_client() -> Result<Client, ApiError> {
    Client::builder()
        .pool_max_idle_per_host(API_FETCH_WORKERS.max(8))
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_keepalive(Duration::from_secs(30))
        .http2_adaptive_window(true)
        .timeout(Duration::from_secs(30))
        .user_agent(USER_AGENT)
        .build()
        .map_err(|e| ApiError::Transport(e.to_string()))
}

pub fn is_cancelled(cancel: &AtomicBool) -> bool {
    cancel.load(Ordering::Relaxed)
}

pub fn retry_wait(seconds: f64, cancel: &AtomicBool) -> Result<(), ApiError> {
    let mut remaining = seconds.max(0.0);
    while remaining > 0.0 {
        if is_cancelled(cancel) {
            return Err(ApiError::Cancelled);
        }
        let step = remaining.min(0.1);
        std::thread::sleep(Duration::from_secs_f64(step));
        remaining -= step;
    }
    if is_cancelled(cancel) {
        return Err(ApiError::Cancelled);
    }
    Ok(())
}

pub(crate) fn is_kovaaks_host(url: &str) -> bool {
    url.strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .and_then(|rest| rest.split('/').next())
        .map(|host| host.split(':').next().unwrap_or(host).to_ascii_lowercase())
        .is_some_and(|h| h == "kovaaks.com" || h == "www.kovaaks.com")
}

fn extract_rate_limit_delay(headers: &reqwest::header::HeaderMap) -> Option<f64> {
    let retry_after = headers
        .get("Retry-After")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| parse_retry_after(Some(s), None));
    let reset = headers
        .get("X-RateLimit-Reset")
        .or_else(|| headers.get("RateLimit-Reset"))
        .and_then(|v| v.to_str().ok())
        .and_then(|s| parse_rate_limit_reset(Some(s), None));
    match (retry_after, reset) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn extract_rate_limit_remaining(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get("X-RateLimit-Remaining")
        .or_else(|| headers.get("RateLimit-Remaining"))
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
}

/// Perform an HTTP GET or POST with shared 429 cooldowns, 5xx/network backoff, and cancellation.
#[allow(clippy::too_many_arguments)]
pub fn api_request_with_retry(
    client: &Client,
    method: reqwest::Method,
    url: &str,
    query: &[(&str, String)],
    headers: &[(&str, String)],
    timeout: Duration,
    max_retries: usize,
    cancel: &AtomicBool,
) -> Result<Response, ApiError> {
    api_request_with_retry_priority(
        client,
        method,
        url,
        query,
        headers,
        timeout,
        max_retries,
        cancel,
        false,
    )
}

/// Perform an HTTP GET or POST with optional priority admission ahead of bulk background workers.
#[allow(clippy::too_many_arguments)]
pub fn api_request_with_retry_priority(
    client: &Client,
    method: reqwest::Method,
    url: &str,
    query: &[(&str, String)],
    headers: &[(&str, String)],
    timeout: Duration,
    max_retries: usize,
    cancel: &AtomicBool,
    high_priority: bool,
) -> Result<Response, ApiError> {
    let pacer = is_kovaaks_host(url).then(shared_pacer);
    api_request_with_retry_inner(
        client,
        method,
        url,
        query,
        headers,
        timeout,
        max_retries,
        cancel,
        high_priority,
        pacer,
        &retry_wait,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn api_request_with_retry_inner<F>(
    client: &Client,
    method: reqwest::Method,
    url: &str,
    query: &[(&str, String)],
    headers: &[(&str, String)],
    timeout: Duration,
    max_retries: usize,
    cancel: &AtomicBool,
    high_priority: bool,
    pacer: Option<&RequestPacer>,
    wait_fn: &F,
) -> Result<Response, ApiError>
where
    F: Fn(f64, &AtomicBool) -> Result<(), ApiError>,
{
    let cancel_fn = || is_cancelled(cancel);

    for attempt in 0..=max_retries {
        if cancel_fn() {
            return Err(ApiError::Cancelled);
        }
        if let Some(p) = pacer
            && !p.wait_with_priority(Some(&cancel_fn), high_priority)
        {
            return Err(ApiError::Cancelled);
        }
        if cancel_fn() {
            return Err(ApiError::Cancelled);
        }

        let mut req = client.request(method.clone(), url).timeout(timeout);
        if !query.is_empty() {
            req = req.query(query);
        }
        for (k, v) in headers {
            req = req.header(*k, v.as_str());
        }
        if method == reqwest::Method::POST {
            req = req.body("");
        }

        let resp = match req.send() {
            Ok(r) => r,
            Err(err) => {
                if attempt == max_retries {
                    return Err(ApiError::Transport(err.to_string()));
                }
                let wait = (1u64 << (attempt + 1)).min(60) as f64;
                log::warn!(
                    "Connection error {err}; retrying {}/{max_retries} in {wait:.0}s",
                    attempt + 1
                );
                wait_fn(wait, cancel)?;
                continue;
            }
        };

        let status = resp.status();
        if status == StatusCode::TOO_MANY_REQUESTS {
            let hint_secs = extract_rate_limit_delay(resp.headers());
            let wait = if let Some(p) = pacer {
                p.record_rate_limit_hint(hint_secs)
            } else {
                hint_secs
                    .unwrap_or(0.0)
                    .max((1u64 << (attempt + 1)).min(60) as f64)
            };
            if attempt == max_retries {
                log::warn!("Rate limit (429) from {url}; cooldown {wait:.1}s; retries exhausted");
                return Err(ApiError::HttpStatus {
                    status: 429,
                    message: "Rate limited (429)".to_string(),
                });
            }
            log::warn!(
                "Rate limit (429); {}cooldown {wait:.1}s, retrying {}/{max_retries}",
                if pacer.is_some() { "shared " } else { "" },
                attempt + 1
            );
            drop(resp);
            if pacer.is_none() {
                wait_fn(wait, cancel)?;
            }
            continue;
        }

        if status.is_server_error() && attempt < max_retries {
            let wait = (1u64 << (attempt + 1)).min(60) as f64;
            log::warn!(
                "Server error {}; retrying {}/{max_retries} in {wait:.0}s",
                status.as_u16(),
                attempt + 1
            );
            drop(resp);
            wait_fn(wait, cancel)?;
            continue;
        }

        if status == StatusCode::NOT_MODIFIED || status.is_success() {
            if let Some(p) = pacer {
                p.record_success();
                if let Some(rem) = extract_rate_limit_remaining(resp.headers()) {
                    let reset = extract_rate_limit_delay(resp.headers());
                    p.record_quota_hint(Some(rem), reset);
                }
            }
            if attempt > 0 {
                log::info!("Recovered {} {url} after {attempt} retries", method.as_str());
            }
            return Ok(resp);
        }

        return Err(ApiError::HttpStatus {
            status: status.as_u16(),
            message: status.canonical_reason().unwrap_or("HTTP error").to_string(),
        });
    }

    Err(ApiError::Transport("Request exhausted retries".to_string()))
}

pub fn json_value_to_display_string(val: Option<&Value>) -> String {
    match val {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else if let Some(f) = n.as_f64() {
                if f.fract() == 0.0 && f.abs() < 1e15 {
                    format!("{:.0}", f)
                } else {
                    f.to_string()
                }
            } else {
                n.to_string()
            }
        }
        _ => String::new(),
    }
}

pub fn json_value_to_i64(val: Option<&Value>) -> Option<i64> {
    match val {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok()))
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn is_zero_u16(v: &u16) -> bool {
    *v == 0
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round_score(v: f64) -> f64 {
    if v.abs() >= 1000.0 {
        (v * 10.0).round() / 10.0
    } else {
        (v * 100.0).round() / 100.0
    }
}

fn quantile_sorted_f64(sorted: &[f64], p: f64) -> f64 {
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

fn median_in_range(values: &[f64], lo: f64, hi: f64) -> Option<f64> {
    let mut clean: Vec<f64> = values
        .iter()
        .copied()
        .filter(|v| v.is_finite() && *v >= lo && *v <= hi)
        .collect();
    if clean.is_empty() {
        return None;
    }
    clean.sort_by(|a, b| a.total_cmp(b));
    Some(quantile_sorted_f64(&clean, 0.5))
}

/// Compact top-100 global leaderboard telemetry (`cm/360` quantiles, FOV, FPS, score anchors).
///
/// Published inline on popular scenarios inside `scenarios.json.gz` at zero extra HTTP request
/// cost during `scenario-publisher`'s accurate entry-count sweep, and consumed directly by both
/// the Potential model and the Potential Inspector sensitivity boxplot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct CompactTopMeta {
    /// Count of valid `cm/360` samples (post-IQR trimming) in the top-100 page.
    #[serde(default, skip_serializing_if = "is_zero_u16")]
    pub n: u16,
    /// `[p10, p25, p50, p75, p90]` sensitivity quantiles in `cm/360`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cm: Option<[f64; 5]>,
    /// Median top-100 FOV.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fov: Option<f64>,
    /// Median top-100 average FPS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<f64>,
    /// Score anchors `[rank_1, rank_10, rank_25, rank_50, rank_100]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sc: Option<[f64; 5]>,
}

impl CompactTopMeta {
    pub fn is_useful(&self) -> bool {
        self.cm.is_some() || self.sc.is_some() || self.fov.is_some() || self.fps.is_some()
    }

    /// Relative spread across the top-100 score ladder: `(rank_1 - rank_100) / rank_100`.
    pub fn top100_score_spread(&self) -> Option<f64> {
        let [s1, _, _, _, s100] = self.sc?;
        if s1.is_finite() && s100.is_finite() && s100 > 1e-6 && s1 >= s100 {
            Some((s1 - s100) / s100)
        } else {
            None
        }
    }

    /// Approximate local score density at the top of the leaderboard: score drop from `#10` to `#100`
    /// normalized by `#100` (robust to #1 outliers/cheaters).
    pub fn robust_top100_spread(&self) -> Option<f64> {
        let [_, s10, _, _, s100] = self.sc?;
        if s10.is_finite() && s100.is_finite() && s100 > 1e-6 && s10 >= s100 {
            Some((s10 - s100) / s100)
        } else {
            None
        }
    }
}

#[derive(Deserialize)]
struct RawGlobalMetaPage {
    #[serde(default)]
    total: Option<Value>,
    #[serde(default)]
    data: Option<Vec<RawGlobalMetaRow>>,
}

#[derive(Deserialize)]
struct RawGlobalMetaRow {
    #[serde(default)]
    score: Option<Value>,
    #[serde(default)]
    attributes: Option<RawGlobalMetaAttrs>,
}

#[derive(Deserialize)]
struct RawGlobalMetaAttrs {
    #[serde(default)]
    cm360: Option<Value>,
    #[serde(default)]
    fov: Option<Value>,
    #[serde(rename = "avgFps", default)]
    avg_fps: Option<Value>,
}

fn json_val_f64(val: Option<&Value>) -> Option<f64> {
    match val? {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()),
        _ => None,
    }
}

/// Parse `/webapp-backend/leaderboard/scores/global` bytes into `(accurate_total, compact_top_meta)`.
///
/// When `extract_meta` is `false`, only `total` is returned (matching `max=1` behavior).
pub fn parse_accurate_count_and_meta_bytes(
    bytes: &[u8],
    extract_meta: bool,
) -> Result<(Option<i64>, Option<CompactTopMeta>), ApiError> {
    let parsed: RawGlobalMetaPage = serde_json::from_slice(bytes)
        .map_err(|e| ApiError::Parse(format!("Invalid global leaderboard JSON: {e}")))?;
    let total = json_value_to_i64(parsed.total.as_ref());
    if !extract_meta {
        return Ok((total, None));
    }

    let rows = parsed.data.unwrap_or_default();
    if rows.is_empty() {
        return Ok((total, None));
    }

    let mut raw_cm: Vec<f64> = Vec::with_capacity(rows.len());
    let mut raw_fov: Vec<f64> = Vec::with_capacity(rows.len());
    let mut raw_fps: Vec<f64> = Vec::with_capacity(rows.len());
    let mut scores: Vec<f64> = Vec::with_capacity(rows.len());

    for row in &rows {
        if let Some(s) = json_val_f64(row.score.as_ref())
            && s > 0.0
        {
            scores.push(s);
        }
        if let Some(ref attrs) = row.attributes {
            if let Some(c) = json_val_f64(attrs.cm360.as_ref())
                && (2.0..=250.0).contains(&c)
            {
                raw_cm.push(c);
            }
            if let Some(f) = json_val_f64(attrs.fov.as_ref()) {
                raw_fov.push(f);
            }
            if let Some(fps) = json_val_f64(attrs.avg_fps.as_ref()) {
                raw_fps.push(fps);
            }
        }
    }

    raw_cm.sort_by(|a, b| a.total_cmp(b));
    if raw_cm.len() >= 8 {
        let q1 = quantile_sorted_f64(&raw_cm, 0.25);
        let q3 = quantile_sorted_f64(&raw_cm, 0.75);
        let iqr = (q3 - q1).max(1.0);
        let lo = (q1 - 1.5 * iqr).max(2.0);
        let hi = (q3 + 1.5 * iqr).min(250.0);
        let trimmed: Vec<f64> = raw_cm
            .iter()
            .copied()
            .filter(|&x| x >= lo && x <= hi)
            .collect();
        if trimmed.len() >= 4 {
            raw_cm = trimmed;
        }
    }

    let (n, cm) = if raw_cm.is_empty() {
        (0, None)
    } else {
        (
            raw_cm.len().min(u16::MAX as usize) as u16,
            Some([
                round1(quantile_sorted_f64(&raw_cm, 0.10)),
                round1(quantile_sorted_f64(&raw_cm, 0.25)),
                round1(quantile_sorted_f64(&raw_cm, 0.50)),
                round1(quantile_sorted_f64(&raw_cm, 0.75)),
                round1(quantile_sorted_f64(&raw_cm, 0.90)),
            ]),
        )
    };

    let fov = median_in_range(&raw_fov, 40.0, 179.0).map(round1);
    let fps = median_in_range(&raw_fps, 15.0, 2500.0).map(|v| v.round());

    let sc = if scores.len() >= 10 {
        scores.sort_by(|a, b| b.total_cmp(a));
        let last = scores.len() - 1;
        Some([
            round_score(scores[0]),
            round_score(scores[9.min(last)]),
            round_score(scores[24.min(last)]),
            round_score(scores[49.min(last)]),
            round_score(scores[99.min(last)]),
        ])
    } else {
        None
    };

    let meta = CompactTopMeta {
        n,
        cm,
        fov,
        fps,
        sc,
    };
    Ok((total, meta.is_useful().then_some(meta)))
}

/// Fetch the accurate unique-player entry count from `/leaderboard/scores/global`.
pub fn get_accurate_entry_count(
    client: &Client,
    leaderboard_id: &str,
    cancel: &AtomicBool,
) -> Result<Option<i64>, ApiError> {
    get_accurate_entry_count_from_url(
        client,
        "https://kovaaks.com/webapp-backend/leaderboard/scores/global",
        leaderboard_id,
        cancel,
    )
}

pub(crate) fn get_accurate_entry_count_from_url(
    client: &Client,
    url: &str,
    leaderboard_id: &str,
    cancel: &AtomicBool,
) -> Result<Option<i64>, ApiError> {
    let (count, _) = get_accurate_entry_count_and_meta_from_url(
        client,
        url,
        leaderboard_id,
        false,
        cancel,
    )?;
    Ok(count)
}

/// Fetch accurate unique-player entry count and (when `fetch_top_meta` is true) compact Top-100
/// sensitivity/score quantiles in a single `/leaderboard/scores/global` request.
pub(crate) fn get_accurate_entry_count_and_meta_from_url(
    client: &Client,
    url: &str,
    leaderboard_id: &str,
    fetch_top_meta: bool,
    cancel: &AtomicBool,
) -> Result<(Option<i64>, Option<CompactTopMeta>), ApiError> {
    let max_param = if fetch_top_meta { "100" } else { "1" };
    let query = [
        ("leaderboardId", leaderboard_id.to_string()),
        ("page", "0".to_string()),
        ("max", max_param.to_string()),
    ];
    let resp = match api_request_with_retry(
        client,
        reqwest::Method::GET,
        url,
        &query,
        &[],
        Duration::from_secs(15),
        2,
        cancel,
    ) {
        Ok(r) => r,
        Err(ApiError::Cancelled) => return Err(ApiError::Cancelled),
        Err(err) => {
            log::debug!("Failed to fetch accurate count for lid={leaderboard_id}: {err}");
            return Ok((None, None));
        }
    };
    let bytes = match resp.bytes() {
        Ok(b) => b,
        Err(err) => {
            log::debug!("Failed reading global count body for lid={leaderboard_id}: {err}");
            return Ok((None, None));
        }
    };
    match parse_accurate_count_and_meta_bytes(&bytes, fetch_top_meta) {
        Ok(res) => Ok(res),
        Err(err) => {
            log::debug!("Invalid global count JSON for lid={leaderboard_id}: {err}");
            Ok((None, None))
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};

    use super::*;

    pub(crate) fn test_http_client() -> Client {
        Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .expect("test http client")
    }

    pub(crate) struct MockHttpServer {
        addr: SocketAddr,
        pub(crate) url: String,
        requests: Arc<Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    pub(crate) type MockResponse = (u16, Vec<(String, String)>, String);

    impl MockHttpServer {
        pub(crate) fn start(responses: Vec<MockResponse>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
            let addr = listener.local_addr().expect("local addr");
            let requests = Arc::new(Mutex::new(Vec::new()));
            let req_clone = Arc::clone(&requests);
            let stop = Arc::new(AtomicBool::new(false));
            let stop_clone = Arc::clone(&stop);

            let handle = std::thread::spawn(move || {
                for (status, headers, body) in responses {
                    let Ok((mut stream, _)) = listener.accept() else {
                        break;
                    };
                    if stop_clone.load(Ordering::Relaxed) {
                        break;
                    }
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req_text = String::from_utf8_lossy(&buf[..n]).to_string();
                    let first_line = req_text.lines().next().unwrap_or("").to_string();
                    req_clone.lock().unwrap().push(first_line);

                    let reason = match status {
                        200 => "OK",
                        401 => "Unauthorized",
                        403 => "Forbidden",
                        404 => "Not Found",
                        429 => "Too Many Requests",
                        500 => "Internal Server Error",
                        _ => "Status",
                    };
                    let mut resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
                        body.len()
                    );
                    for (k, v) in headers {
                        resp.push_str(&format!("{k}: {v}\r\n"));
                    }
                    resp.push_str("\r\n");
                    resp.push_str(&body);
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
            });

            Self {
                addr,
                url: format!("http://{addr}"),
                requests,
                stop,
                handle: Some(handle),
            }
        }

        fn call_count(&self) -> usize {
            self.requests.lock().unwrap().len()
        }

        pub(crate) fn requests(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Drop for MockHttpServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            let _ = TcpStream::connect(self.addr);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    #[test]
    fn kovaaks_host_matching_isolates_other_hosts() {
        assert!(is_kovaaks_host("https://kovaaks.com/webapp-backend/scenario/popular"));
        assert!(is_kovaaks_host("https://www.kovaaks.com/webapp-backend/leaderboard/scores/global"));
        assert!(is_kovaaks_host("https://KOVAAKS.COM:443/path"));
        assert!(!is_kovaaks_host("https://kovaaks.com.example.org/path"));
        assert!(!is_kovaaks_host("https://github.com/Naxeron/kovaaks-tracker/releases"));
        assert!(!is_kovaaks_host("http://127.0.0.1:8080/test"));
    }

    #[test]
    fn retry_succeeds_on_first_try_and_supports_post() {
        let server = MockHttpServer::start(vec![
            (200, vec![], r#"{"ok":true}"#.to_string()),
            (200, vec![], r#"{"posted":true}"#.to_string()),
        ]);
        let client = test_http_client();
        let cancel = AtomicBool::new(false);

        let resp = api_request_with_retry(
            &client,
            reqwest::Method::GET,
            &format!("{}/test", server.url),
            &[],
            &[],
            Duration::from_secs(5),
            3,
            &cancel,
        )
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let post_resp = api_request_with_retry(
            &client,
            reqwest::Method::POST,
            &format!("{}/post", server.url),
            &[],
            &[],
            Duration::from_secs(5),
            1,
            &cancel,
        )
        .unwrap();
        assert_eq!(post_resp.status(), StatusCode::OK);
        assert_eq!(server.call_count(), 2);
        assert!(server.requests()[1].starts_with("POST /post"));
    }

    #[test]
    fn retries_on_500_and_fails_immediately_on_4xx() {
        let server = MockHttpServer::start(vec![
            (500, vec![], "err".to_string()),
            (200, vec![], r#"{"ok":true}"#.to_string()),
            (403, vec![], "forbidden".to_string()),
        ]);
        let client = test_http_client();
        let cancel = AtomicBool::new(false);
        let sleeps = Mutex::new(Vec::new());
        let fake_wait = |secs: f64, _c: &AtomicBool| {
            sleeps.lock().unwrap().push(secs);
            Ok(())
        };

        let ok = api_request_with_retry_inner(
            &client,
            reqwest::Method::GET,
            &format!("{}/flaky", server.url),
            &[],
            &[],
            Duration::from_secs(5),
            3,
            &cancel,
            false,
            None,
            &fake_wait,
        )
        .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(sleeps.lock().unwrap().as_slice(), &[2.0]);

        let err = api_request_with_retry_inner(
            &client,
            reqwest::Method::GET,
            &format!("{}/denied", server.url),
            &[],
            &[],
            Duration::from_secs(5),
            3,
            &cancel,
            false,
            None,
            &fake_wait,
        )
        .unwrap_err();
        assert!(matches!(err, ApiError::HttpStatus { status: 403, .. }));
        assert_eq!(server.call_count(), 3);
        assert_eq!(sleeps.lock().unwrap().len(), 1);
    }

    #[test]
    fn rate_limit_429_respects_retry_after_and_cools_down_shared_pacer() {
        let server = MockHttpServer::start(vec![
            (
                429,
                vec![("Retry-After".to_string(), "37".to_string())],
                "{}".to_string(),
            ),
            (200, vec![], "{}".to_string()),
        ]);
        let client = test_http_client();
        let cancel = AtomicBool::new(false);
        let sleeps = Mutex::new(Vec::new());
        let fake_wait = |secs: f64, _c: &AtomicBool| {
            sleeps.lock().unwrap().push(secs);
            Ok(())
        };

        // Unpaced host uses wait_fn with Retry-After floor.
        let resp = api_request_with_retry_inner(
            &client,
            reqwest::Method::GET,
            &format!("{}/limited", server.url),
            &[],
            &[],
            Duration::from_secs(5),
            1,
            &cancel,
            false,
            None,
            &fake_wait,
        )
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(sleeps.lock().unwrap().as_slice(), &[37.0]);

        // Shared pacer records cooldown even when retries are exhausted.
        let server2 = MockHttpServer::start(vec![(
            429,
            vec![("Retry-After".to_string(), "41".to_string())],
            "{}".to_string(),
        )]);
        let pacer = RequestPacer::new(0.001, 15.0, 4.0);
        let err = api_request_with_retry_inner(
            &client,
            reqwest::Method::GET,
            &format!("{}/exhausted", server2.url),
            &[],
            &[],
            Duration::from_secs(5),
            0,
            &cancel,
            false,
            Some(&pacer),
            &fake_wait,
        )
        .unwrap_err();
        assert!(matches!(err, ApiError::HttpStatus { status: 429, .. }));
        // Subsequent waiter observes the imposed cooldown immediately when cancelled.
        let immediate_cancel = || true;
        assert!(!pacer.wait(Some(&immediate_cancel)));
    }

    #[test]
    fn cancellation_prevents_requests_and_interrupts_backoff() {
        let server = MockHttpServer::start(vec![(500, vec![], "err".to_string())]);
        let client = test_http_client();

        let pre_cancelled = AtomicBool::new(true);
        let err = api_request_with_retry(
            &client,
            reqwest::Method::GET,
            &format!("{}/never", server.url),
            &[],
            &[],
            Duration::from_secs(5),
            2,
            &pre_cancelled,
        )
        .unwrap_err();
        assert!(matches!(err, ApiError::Cancelled));
        assert_eq!(server.call_count(), 0);

        let cancel_on_wait = AtomicBool::new(false);
        let wait_and_cancel = |_secs: f64, c: &AtomicBool| {
            c.store(true, Ordering::Relaxed);
            Err(ApiError::Cancelled)
        };
        let err2 = api_request_with_retry_inner(
            &client,
            reqwest::Method::GET,
            &format!("{}/once", server.url),
            &[],
            &[],
            Duration::from_secs(5),
            2,
            &cancel_on_wait,
            false,
            None,
            &wait_and_cancel,
        )
        .unwrap_err();
        assert!(matches!(err2, ApiError::Cancelled));
        assert_eq!(server.call_count(), 1);
    }

    #[test]
    fn accurate_entry_count_handles_success_bad_json_and_cancellation() {
        let server = MockHttpServer::start(vec![
            (200, vec![], r#"{"total":7777}"#.to_string()),
            (200, vec![], "not-json".to_string()),
        ]);
        let client = test_http_client();
        let cancel = AtomicBool::new(false);

        let count = get_accurate_entry_count_from_url(
            &client,
            &format!("{}/global", server.url),
            "lid-test",
            &cancel,
        )
        .unwrap();
        assert_eq!(count, Some(7777));

        let invalid = get_accurate_entry_count_from_url(
            &client,
            &format!("{}/global", server.url),
            "lid-bad",
            &cancel,
        )
        .unwrap();
        assert_eq!(invalid, None);

        let cancelled = AtomicBool::new(true);
        let err = get_accurate_entry_count_from_url(
            &client,
            &format!("{}/global", server.url),
            "lid-cancel",
            &cancelled,
        )
        .unwrap_err();
        assert!(matches!(err, ApiError::Cancelled));
        assert_eq!(server.call_count(), 2);
    }

    #[test]
    fn parse_accurate_count_and_meta_extracts_quantiles_and_score_anchors() {
        let mut rows = Vec::new();
        for i in 0..20 {
            let cm = if i == 19 { 245.0 } else { 25.0 + i as f64 }; // 245.0 is a high outlier
            let score = 1500.0 - (i as f64) * 10.0;
            rows.push(format!(
                r#"{{"score":{score},"attributes":{{"cm360":{cm},"fov":103,"avgFps":360}}}}"#
            ));
        }
        let payload = format!(r#"{{"total":12345,"data":[{}]}}"#, rows.join(","));

        // With extract_meta = false (max=1 path), only total is returned.
        let (total_only, meta_none) =
            parse_accurate_count_and_meta_bytes(payload.as_bytes(), false).unwrap();
        assert_eq!(total_only, Some(12_345));
        assert!(meta_none.is_none());

        // With extract_meta = true (max=100 path), compact quantiles & score anchors are extracted.
        let (total, meta_opt) =
            parse_accurate_count_and_meta_bytes(payload.as_bytes(), true).unwrap();
        assert_eq!(total, Some(12_345));
        let meta = meta_opt.expect("compact top meta");
        assert_eq!(meta.n, 19); // outlier 245.0 trimmed
        let cm = meta.cm.expect("cm360 quantiles");
        assert!(cm[0] < cm[1] && cm[1] < cm[2] && cm[2] < cm[3] && cm[3] < cm[4]);
        assert!((cm[2] - 34.0).abs() < 0.2);
        assert_eq!(meta.fov, Some(103.0));
        assert_eq!(meta.fps, Some(360.0));
        let sc = meta.sc.expect("score anchors");
        assert!((sc[0] - 1500.0).abs() < 0.1);
        assert!((sc[1] - 1410.0).abs() < 0.1);
        assert!(meta.robust_top100_spread().unwrap() > 0.05);
    }
}
