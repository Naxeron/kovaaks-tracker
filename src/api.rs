//! KovaaKs HTTP client, streaming GitHub dataset sync, global rank lookup, and zombie detection.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::{BufReader, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use base64::Engine;
use chrono::{Local, TimeZone};
use flate2::read::GzDecoder;
use reqwest::StatusCode;
use reqwest::blocking::{Client, Response};
use rusqlite::{OptionalExtension, params};
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde_json::Value;

use crate::constants::{
    API_FETCH_WORKERS, GITHUB_DATA_BASE, MAX_HISTORY_POINTS,
};
use crate::db::{CacheDb, FriendScore, UserScore, pack_u32_counts, unpack_u32_counts};
use crate::rate_limit::{RequestPacer, parse_rate_limit_reset, parse_retry_after};
use crate::scoring::{
    estimate_fetch_count, estimate_matching_count, normalize_scenario_name, parse_iso_dt,
};
use crate::twin::GlobalLeaderboardRow;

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

fn is_kovaaks_host(url: &str) -> bool {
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
                retry_wait(wait, cancel)?;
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
                retry_wait(wait, cancel)?;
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
            retry_wait(wait, cancel)?;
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

fn kovaaks_base_headers() -> Vec<(&'static str, String)> {
    vec![
        ("Origin", "https://kovaaks.com".to_string()),
        ("Referer", "https://kovaaks.com/".to_string()),
        ("Accept", "*/*".to_string()),
    ]
}

/// Login to KovaaKs webapp and extract the JWT token.
pub fn kovaaks_login(
    client: &Client,
    username: &str,
    password: &str,
    cancel: &AtomicBool,
) -> Result<String, ApiError> {
    log::debug!("Logging in to KovaaKs as '{username}'");
    let url = "https://kovaaks.com/auth/webapp/login";
    let creds = base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"));
    let mut headers = kovaaks_base_headers();
    headers.push(("Authorization", format!("Basic {creds}")));

    let resp = api_request_with_retry_priority(
        client,
        reqwest::Method::POST,
        url,
        &[],
        &headers,
        Duration::from_secs(15),
        3,
        cancel,
        true,
    )?;
    let data: Value = resp
        .json()
        .map_err(|e| ApiError::Parse(format!("Invalid login JSON: {e}")))?;

    if let Some(auth) = data.get("auth").and_then(|v| v.as_object()) {
        for key in ["jwt", "token", "access_token", "firebaseJWT"] {
            if let Some(tok) = auth.get(key).and_then(|v| v.as_str())
                && tok.starts_with("eyJ")
            {
                log::info!("Login successful (token from auth.{key}, len={})", tok.len());
                return Ok(tok.to_string());
            }
        }
    }

    Err(ApiError::Parse("Could not find JWT in login response".to_string()))
}

/// Fetch friends leaderboard entries for a given `leaderboard_id`.
pub fn kovaaks_get_friends_scores(
    client: &Client,
    token: &str,
    leaderboard_id: &str,
    timeout: Duration,
    max_retries: usize,
    cancel: &AtomicBool,
) -> Result<Vec<Value>, ApiError> {
    let url = "https://kovaaks.com/webapp-backend/leaderboard/scores/friends";
    let mut headers = kovaaks_base_headers();
    headers.push(("Authorization", format!("Bearer {token}")));
    let query = [
        ("leaderboardId", leaderboard_id.to_string()),
        ("page", "0".to_string()),
        ("max", "50".to_string()),
    ];

    let resp = api_request_with_retry(
        client,
        reqwest::Method::GET,
        url,
        &query,
        &headers,
        timeout,
        max_retries,
        cancel,
    )?;
    let data: Value = resp
        .json()
        .map_err(|e| ApiError::Parse(format!("Invalid friends JSON: {e}")))?;
    Ok(data
        .get("data")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default())
}

#[derive(serde::Deserialize)]
struct RawFriendsResponse {
    #[serde(default)]
    data: Option<Vec<RawLeaderboardEntry>>,
}

#[derive(serde::Deserialize)]
struct RawLeaderboardEntry {
    #[serde(rename = "webappUsername", default)]
    webapp_username: Option<String>,
    #[serde(rename = "steamAccountName", default)]
    steam_account_name: Option<String>,
    #[serde(default)]
    rank: Option<Value>,
    #[serde(default)]
    score: Option<Value>,
    #[serde(default)]
    attributes: Option<RawEntryAttributes>,
}

#[derive(serde::Deserialize)]
struct RawEntryAttributes {
    #[serde(default)]
    epoch: Option<Value>,
}

/// Fast typed parser for `/leaderboard/scores/friends` JSON matching `parse_leaderboard_entries`
/// without allocating a full `serde_json::Value` tree for unused attribute fields.
pub fn parse_friends_response_bytes(
    bytes: &[u8],
    username: &str,
) -> Result<(Option<UserScore>, Vec<FriendScore>), ApiError> {
    let parsed: RawFriendsResponse = serde_json::from_slice(bytes)
        .map_err(|e| ApiError::Parse(format!("Invalid friends JSON: {e}")))?;
    let entries = parsed.data.unwrap_or_default();
    let user_lower = username.to_lowercase();
    let mut user_entry = None;
    let mut friend_entries = Vec::with_capacity(entries.len());

    for entry in entries {
        let name = entry
            .webapp_username
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(entry.steam_account_name.as_deref())
            .unwrap_or("");

        let epoch_ms = entry
            .attributes
            .as_ref()
            .and_then(|a| a.epoch.as_ref())
            .and_then(|v| json_value_to_i64(Some(v)));
        let score_date = epoch_ms
            .and_then(|ms| Local.timestamp_millis_opt(ms).single())
            .map(|dt| dt.format("%Y-%m-%d").to_string())
            .unwrap_or_default();

        let rank = json_value_to_i64(entry.rank.as_ref()).unwrap_or(0);
        let score = json_value_to_display_string(entry.score.as_ref());

        if name.to_lowercase() == user_lower {
            user_entry = Some(UserScore {
                rank,
                score,
                date: score_date,
            });
        } else {
            friend_entries.push(FriendScore {
                friend: name.to_string(),
                rank,
                score,
                date: score_date,
            });
        }
    }

    Ok((user_entry, friend_entries))
}

/// Fetch and directly parse friends leaderboard entries with optional high priority.
#[allow(clippy::too_many_arguments)]
pub fn kovaaks_get_friends_scores_parsed(
    client: &Client,
    token: &str,
    username: &str,
    leaderboard_id: &str,
    timeout: Duration,
    max_retries: usize,
    cancel: &AtomicBool,
    high_priority: bool,
) -> Result<(Option<UserScore>, Vec<FriendScore>), ApiError> {
    let url = "https://kovaaks.com/webapp-backend/leaderboard/scores/friends";
    let mut headers = kovaaks_base_headers();
    headers.push(("Authorization", format!("Bearer {token}")));
    let query = [
        ("leaderboardId", leaderboard_id.to_string()),
        ("page", "0".to_string()),
        ("max", "50".to_string()),
    ];

    let resp = api_request_with_retry_priority(
        client,
        reqwest::Method::GET,
        url,
        &query,
        &headers,
        timeout,
        max_retries,
        cancel,
        high_priority,
    )?;
    let bytes = resp
        .bytes()
        .map_err(|e| ApiError::Transport(format!("Failed reading friends response: {e}")))?;
    parse_friends_response_bytes(&bytes, username)
}

#[derive(serde::Deserialize)]
struct RawTotalPlayPage {
    #[serde(default)]
    total: Option<Value>,
    #[serde(default)]
    data: Option<Vec<RawTotalPlayItem>>,
}

/// Discovered `(total_played_count, Vec<(leaderboard_id, display_score)>)` from `/user/scenario/total-play`.
pub type UserPlayedDiscovery = (usize, Vec<(String, String)>);

#[derive(serde::Deserialize)]
struct RawTotalPlayItem {
    #[serde(rename = "leaderboardId", default)]
    leaderboard_id: Option<Value>,
    #[serde(default)]
    score: Option<Value>,
}

/// Query `/user/scenario/total-play` (`page=0&max=1`) for the total number of scenarios `username`
/// has played. Used purely as a lightweight change/discovery probe (ranks from this endpoint are
/// known to drift slightly from live leaderboards and are never stored).
pub fn kovaaks_get_user_played_total(
    client: &Client,
    username: &str,
    cancel: &AtomicBool,
) -> Result<Option<usize>, ApiError> {
    let url = "https://kovaaks.com/webapp-backend/user/scenario/total-play";
    let query = [
        ("username", username.to_string()),
        ("page", "0".to_string()),
        ("max", "1".to_string()),
        ("sort_param[]", "count".to_string()),
    ];
    let resp = match api_request_with_retry(
        client,
        reqwest::Method::GET,
        url,
        &query,
        &kovaaks_base_headers(),
        Duration::from_secs(15),
        1,
        cancel,
    ) {
        Ok(r) => r,
        Err(ApiError::Cancelled) => return Err(ApiError::Cancelled),
        Err(err) => {
            log::debug!("Could not check total-play count for '{username}': {err}");
            return Ok(None);
        }
    };
    let bytes = match resp.bytes() {
        Ok(b) => b,
        Err(_) => return Ok(None),
    };
    let parsed: RawTotalPlayPage = match serde_json::from_slice(&bytes) {
        Ok(p) => p,
        Err(_) => return Ok(None),
    };
    Ok(json_value_to_i64(parsed.total.as_ref()).and_then(|v| usize::try_from(v).ok()))
}

/// Paginate `/user/scenario/total-play` (`max=100`) across `API_FETCH_WORKERS` threads to discover
/// every `(leaderboardId, score)` the user has played.
///
/// NOTE: Only `leaderboardId` and `score` are extracted for queue prioritization and change
/// detection. Authoritative ranks, scores, dates, and friend scores are always fetched via
/// `/leaderboard/scores/friends`.
pub fn kovaaks_discover_user_played<F>(
    client: &Client,
    username: &str,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<Option<UserPlayedDiscovery>, ApiError>
where
    F: FnMut(usize, usize) + Send,
{
    let url = "https://kovaaks.com/webapp-backend/user/scenario/total-play";
    let base_headers = kovaaks_base_headers();
    let fetch_page = |page: usize| -> Result<Option<UserPlayedDiscovery>, ApiError> {
        let query = [
            ("username", username.to_string()),
            ("page", page.to_string()),
            ("max", "100".to_string()),
            ("sort_param[]", "count".to_string()),
        ];
        let resp = match api_request_with_retry(
            client,
            reqwest::Method::GET,
            url,
            &query,
            &base_headers,
            Duration::from_secs(15),
            2,
            cancel,
        ) {
            Ok(r) => r,
            Err(ApiError::Cancelled) => return Err(ApiError::Cancelled),
            Err(err) => {
                log::debug!("total-play page {page} failed for '{username}': {err}");
                return Ok(None);
            }
        };
        let bytes = match resp.bytes() {
            Ok(b) => b,
            Err(_) => return Ok(None),
        };
        let parsed: RawTotalPlayPage = match serde_json::from_slice(&bytes) {
            Ok(p) => p,
            Err(_) => return Ok(None),
        };
        let rows = parsed.data.unwrap_or_default();
        let total = json_value_to_i64(parsed.total.as_ref())
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(rows.len());
        let mut items = Vec::with_capacity(rows.len());
        for it in rows {
            let lid = json_value_to_display_string(it.leaderboard_id.as_ref());
            if !lid.is_empty() {
                let score = json_value_to_display_string(it.score.as_ref());
                items.push((lid, score));
            }
        }
        Ok(Some((total, items)))
    };

    let Some((total, first_items)) = fetch_page(0)? else {
        return Ok(None);
    };
    let total_pages = total.div_ceil(100);
    on_progress(1.min(total_pages), total_pages);

    let mut combined: HashMap<String, String> = HashMap::with_capacity(total.min(20_000));
    for (lid, score) in first_items {
        combined.entry(lid).or_insert(score);
    }

    if total_pages <= 1 {
        let out: Vec<(String, String)> = combined.into_iter().collect();
        return Ok(Some((total, out)));
    }

    let next_page = AtomicUsize::new(1);
    let pages_done = AtomicUsize::new(1);
    let cancelled_hit = AtomicBool::new(false);
    let failed_page = AtomicBool::new(false);
    let collected: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
    let progress_cb = Mutex::new(&mut on_progress);

    std::thread::scope(|s| {
        for _ in 0..API_FETCH_WORKERS {
            s.spawn(|| loop {
                if is_cancelled(cancel) || cancelled_hit.load(Ordering::Relaxed) {
                    break;
                }
                let page = next_page.fetch_add(1, Ordering::Relaxed);
                if page >= total_pages {
                    break;
                }
                match fetch_page(page) {
                    Ok(Some((_, items))) => {
                        if !items.is_empty()
                            && let Ok(mut guard) = collected.lock()
                        {
                            guard.extend(items);
                        }
                        let done = pages_done.fetch_add(1, Ordering::Relaxed) + 1;
                        if (done.is_multiple_of(5) || done == total_pages)
                            && let Ok(mut cb) = progress_cb.lock()
                        {
                            cb(done, total_pages);
                        }
                    }
                    Ok(None) => {
                        failed_page.store(true, Ordering::Relaxed);
                    }
                    Err(ApiError::Cancelled) => {
                        cancelled_hit.store(true, Ordering::Relaxed);
                        break;
                    }
                    Err(_) => {
                        failed_page.store(true, Ordering::Relaxed);
                    }
                }
            });
        }
    });

    if is_cancelled(cancel) || cancelled_hit.load(Ordering::Relaxed) {
        return Err(ApiError::Cancelled);
    }

    for (lid, score) in collected.into_inner().unwrap_or_default() {
        combined.entry(lid).or_insert(score);
    }

    // If any page failed, still return discovered lids for prioritization, but don't mark
    // the full count complete by signaling None only if we got nothing at all.
    if failed_page.load(Ordering::Relaxed) && combined.is_empty() {
        return Ok(None);
    }
    let effective_total = if failed_page.load(Ordering::Relaxed) {
        0 // Forces re-check on next run rather than caching a partial discovery.
    } else {
        total
    };
    Ok(Some((effective_total, combined.into_iter().collect())))
}

fn json_value_to_display_string(val: Option<&Value>) -> String {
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

fn json_value_to_i64(val: Option<&Value>) -> Option<i64> {
    match val {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok()))
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// Parse a friends-leaderboard API array into `(user_entry, friend_entries)`.
pub fn parse_leaderboard_entries(
    entries: &[Value],
    username: &str,
) -> (Option<UserScore>, Vec<FriendScore>) {
    let user_lower = username.to_lowercase();
    let mut user_entry = None;
    let mut friend_entries = Vec::new();

    for entry in entries {
        let name = entry
            .get("webappUsername")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| entry.get("steamAccountName").and_then(|v| v.as_str()))
            .unwrap_or("");

        let epoch_ms = entry
            .get("attributes")
            .and_then(|a| a.get("epoch"))
            .and_then(|v| json_value_to_i64(Some(v)));
        let score_date = epoch_ms
            .and_then(|ms| Local.timestamp_millis_opt(ms).single())
            .map(|dt| dt.format("%Y-%m-%d").to_string())
            .unwrap_or_default();

        let rank = json_value_to_i64(entry.get("rank")).unwrap_or(0);
        let score = json_value_to_display_string(entry.get("score"));

        if name.to_lowercase() == user_lower {
            user_entry = Some(UserScore {
                rank,
                score,
                date: score_date,
            });
        } else {
            friend_entries.push(FriendScore {
                friend: name.to_string(),
                rank,
                score,
                date: score_date,
            });
        }
    }

    (user_entry, friend_entries)
}

/// Fetch the accurate unique-player entry count from `/leaderboard/scores/global`.
pub fn get_accurate_entry_count(
    client: &Client,
    leaderboard_id: &str,
    cancel: &AtomicBool,
) -> Result<Option<i64>, ApiError> {
    let url = "https://kovaaks.com/webapp-backend/leaderboard/scores/global";
    let query = [
        ("leaderboardId", leaderboard_id.to_string()),
        ("page", "0".to_string()),
        ("max", "1".to_string()),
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
            return Ok(None);
        }
    };
    let data: Value = match resp.json() {
        Ok(v) => v,
        Err(err) => {
            log::debug!("Invalid global count JSON for lid={leaderboard_id}: {err}");
            return Ok(None);
        }
    };
    Ok(json_value_to_i64(data.get("total")))
}

/// Candidate row extracted from `/webapp-backend/user/scenario/total-play`.
#[derive(Debug, Clone, PartialEq)]
pub struct TotalPlayCandidateRow {
    pub lid: String,
    pub rank: i64,
    pub plays: i64,
    pub score: String,
}

#[derive(serde::Deserialize)]
struct RawGlobalPage {
    #[serde(default)]
    total: Option<Value>,
    #[serde(default)]
    data: Option<Vec<RawGlobalEntry>>,
}

#[derive(serde::Deserialize)]
struct RawGlobalEntry {
    #[serde(rename = "webappUsername", default)]
    webapp_username: Option<String>,
    #[serde(rename = "steamAccountName", default)]
    steam_account_name: Option<String>,
    #[serde(default)]
    rank: Option<Value>,
    #[serde(default)]
    score: Option<Value>,
}

/// Parse a `/webapp-backend/leaderboard/scores/global` JSON payload into `(total, rows)`.
pub fn parse_global_leaderboard_page_bytes(
    bytes: &[u8],
) -> Option<(i64, Vec<GlobalLeaderboardRow>)> {
    let parsed: RawGlobalPage = serde_json::from_slice(bytes).ok()?;
    let total = json_value_to_i64(parsed.total.as_ref()).unwrap_or(0);
    let mut rows = Vec::new();
    for item in parsed.data.unwrap_or_default() {
        let webapp = item.webapp_username.unwrap_or_default().trim().to_string();
        let steam = item
            .steam_account_name
            .unwrap_or_default()
            .trim()
            .to_string();
        let display = if !webapp.is_empty() {
            webapp.clone()
        } else {
            steam
        };
        let rank = json_value_to_i64(item.rank.as_ref()).unwrap_or(0);
        if display.is_empty() || rank < 1 {
            continue;
        }
        let score = json_value_to_display_string(item.score.as_ref());
        rows.push(GlobalLeaderboardRow {
            webapp_username: webapp,
            display_name: display,
            rank,
            score,
        });
    }
    Some((total, rows))
}

/// Fetch one page of a scenario's global leaderboard (`/leaderboard/scores/global`).
pub fn kovaaks_get_global_leaderboard_page(
    client: &Client,
    leaderboard_id: &str,
    page: usize,
    max: usize,
    cancel: &AtomicBool,
) -> Result<Option<(i64, Vec<GlobalLeaderboardRow>)>, ApiError> {
    let url = "https://kovaaks.com/webapp-backend/leaderboard/scores/global";
    let query = [
        ("leaderboardId", leaderboard_id.to_string()),
        ("page", page.to_string()),
        ("max", max.to_string()),
    ];
    let resp = match api_request_with_retry(
        client,
        reqwest::Method::GET,
        url,
        &query,
        &kovaaks_base_headers(),
        Duration::from_secs(15),
        2,
        cancel,
    ) {
        Ok(r) => r,
        Err(ApiError::Cancelled) => return Err(ApiError::Cancelled),
        Err(err) => {
            log::debug!("Global page fetch failed lid={leaderboard_id} page={page}: {err}");
            return Ok(None);
        }
    };
    let bytes = match resp.bytes() {
        Ok(b) => b,
        Err(_) => return Ok(None),
    };
    Ok(parse_global_leaderboard_page_bytes(&bytes))
}

/// Search a specific player's live ground-truth rank on `/leaderboard/scores/global?usernameSearch=...`.
///
/// Returns `Some((exact_rank, live_total, score_str))` when an exact match is found.
pub fn kovaaks_search_global_leaderboard_user(
    client: &Client,
    leaderboard_id: &str,
    username: &str,
    cancel: &AtomicBool,
) -> Result<Option<(i64, i64, String)>, ApiError> {
    let url = "https://kovaaks.com/webapp-backend/leaderboard/scores/global";
    let query = [
        ("leaderboardId", leaderboard_id.to_string()),
        ("page", "0".to_string()),
        ("max", "25".to_string()),
        ("usernameSearch", username.to_string()),
    ];
    let resp = match api_request_with_retry(
        client,
        reqwest::Method::GET,
        url,
        &query,
        &kovaaks_base_headers(),
        Duration::from_secs(15),
        2,
        cancel,
    ) {
        Ok(r) => r,
        Err(ApiError::Cancelled) => return Err(ApiError::Cancelled),
        Err(err) => {
            log::debug!(
                "Global user search failed lid={leaderboard_id} user={username}: {err}"
            );
            return Ok(None);
        }
    };
    let bytes = match resp.bytes() {
        Ok(b) => b,
        Err(_) => return Ok(None),
    };
    let Some((live_total, rows)) = parse_global_leaderboard_page_bytes(&bytes) else {
        return Ok(None);
    };
    let target_lower = username.trim().to_ascii_lowercase();
    for row in rows {
        let wu_lower = row.webapp_username.to_ascii_lowercase();
        let dn_lower = row.display_name.to_ascii_lowercase();
        if wu_lower == target_lower || (wu_lower.is_empty() && dn_lower == target_lower) {
            return Ok(Some((row.rank, live_total, row.score)));
        }
    }
    Ok(None)
}

#[derive(serde::Deserialize)]
struct RawTotalPlayCandidatePage {
    #[serde(default)]
    total: Option<Value>,
    #[serde(default)]
    data: Option<Vec<RawTotalPlayCandidateItem>>,
}

#[derive(serde::Deserialize)]
struct RawTotalPlayCandidateCounts {
    #[serde(default)]
    plays: Option<Value>,
}

#[derive(serde::Deserialize)]
struct RawTotalPlayCandidateItem {
    #[serde(rename = "leaderboardId", default)]
    leaderboard_id: Option<Value>,
    #[serde(default)]
    rank: Option<Value>,
    #[serde(default)]
    score: Option<Value>,
    #[serde(default)]
    counts: Option<RawTotalPlayCandidateCounts>,
}

/// Parse one page of `/user/scenario/total-play` into `(total_reported, rows)`.
pub fn parse_total_play_candidate_page_bytes(
    bytes: &[u8],
) -> Option<(usize, Vec<TotalPlayCandidateRow>)> {
    let parsed: RawTotalPlayCandidatePage = serde_json::from_slice(bytes).ok()?;
    let rows = parsed.data.unwrap_or_default();
    let total = json_value_to_i64(parsed.total.as_ref())
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(rows.len());
    let mut out = Vec::with_capacity(rows.len());
    for it in rows {
        let lid = json_value_to_display_string(it.leaderboard_id.as_ref());
        if lid.is_empty() {
            continue;
        }
        let rank = json_value_to_i64(it.rank.as_ref()).unwrap_or(0);
        let plays = it
            .counts
            .as_ref()
            .and_then(|c| json_value_to_i64(c.plays.as_ref()))
            .unwrap_or(0);
        let score = json_value_to_display_string(it.score.as_ref());
        out.push(TotalPlayCandidateRow {
            lid,
            rank,
            plays,
            score,
        });
    }
    Some((total, out))
}

/// Fetch the top `max_pages * 100` most-played scenarios for `username` via `/user/scenario/total-play`.
///
/// NOTE: Per `docs/KOVAAKS_API_QUIRKS.md`, ranks from `total-play` can drift for inactive accounts;
/// callers should use this only for broad scenario discovery/screening and verify finalists via
/// [`kovaaks_search_global_leaderboard_user`].
pub fn kovaaks_get_user_total_play_top(
    client: &Client,
    username: &str,
    max_pages: usize,
    cancel: &AtomicBool,
) -> Result<Option<(usize, Vec<TotalPlayCandidateRow>)>, ApiError> {
    let url = "https://kovaaks.com/webapp-backend/user/scenario/total-play";
    let headers = kovaaks_base_headers();
    let mut all_rows: Vec<TotalPlayCandidateRow> = Vec::new();
    let mut total_reported = 0usize;

    for page in 0..max_pages.max(1) {
        if is_cancelled(cancel) {
            return Err(ApiError::Cancelled);
        }
        let query = [
            ("username", username.to_string()),
            ("page", page.to_string()),
            ("max", "100".to_string()),
            ("sort_param[]", "count".to_string()),
        ];
        let resp = match api_request_with_retry(
            client,
            reqwest::Method::GET,
            url,
            &query,
            &headers,
            Duration::from_secs(15),
            2,
            cancel,
        ) {
            Ok(r) => r,
            Err(ApiError::Cancelled) => return Err(ApiError::Cancelled),
            Err(err) => {
                log::debug!("total-play candidate fetch failed user={username} page={page}: {err}");
                break;
            }
        };
        let bytes = match resp.bytes() {
            Ok(b) => b,
            Err(_) => break,
        };
        let Some((total, page_rows)) = parse_total_play_candidate_page_bytes(&bytes) else {
            break;
        };
        if page == 0 {
            total_reported = total;
        }
        let page_len = page_rows.len();
        all_rows.extend(page_rows);
        if page_len < 100 {
            break;
        }
    }

    if total_reported == 0 && all_rows.is_empty() {
        return Ok(None);
    }
    Ok(Some((total_reported.max(all_rows.len()), all_rows)))
}

/// Paginated API fallback for fetching scenarios when GitHub releases are unavailable.
///
/// Evaluates pagination early-exit against the *original inflated* counts BEFORE
/// replacing them with accurate global leaderboard counts.
pub type FallbackScenarioRow = (String, String, i64, Option<String>);

pub fn fetch_all_scenarios_fallback<F>(
    client: &Client,
    min_entries: u32,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<Vec<FallbackScenarioRow>, ApiError>
where
    F: FnMut(usize, usize, String),
{
    let url = "https://kovaaks.com/webapp-backend/scenario/popular";
    let est_total = (estimate_fetch_count(min_entries) + estimate_matching_count(min_entries))
        .max(1.0);
    let start = std::time::Instant::now();
    let mut page: usize = 0;
    let mut results: Vec<(String, String, i64, Option<String>)> = Vec::new();

    loop {
        if is_cancelled(cancel) {
            return Err(ApiError::Cancelled);
        }
        let query = [("page", page.to_string()), ("max", "100".to_string())];
        let resp = api_request_with_retry(
            client,
            reqwest::Method::GET,
            url,
            &query,
            &[],
            Duration::from_secs(30),
            3,
            cancel,
        )?;
        let data: Value = resp
            .json()
            .map_err(|e| ApiError::Parse(format!("Invalid popular scenarios JSON: {e}")))?;
        let Some(items) = data.get("data").and_then(|v| v.as_array()) else {
            break;
        };
        if items.is_empty() {
            break;
        }

        // Evaluate pagination stop condition on ORIGINAL inflated counts before overwrite!
        let max_on_page = items
            .iter()
            .filter_map(|it| {
                json_value_to_i64(it.get("counts").and_then(|c| c.get("entries")))
            })
            .max()
            .unwrap_or(0);

        let page_items: Vec<(String, String, Option<String>)> = items
            .iter()
            .filter_map(|it| {
                let lid = json_value_to_display_string(it.get("leaderboardId"));
                if lid.is_empty() {
                    return None;
                }
                let name = it
                    .get("scenarioName")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let aim = it
                    .get("scenario")
                    .and_then(|s| s.get("aimType"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                Some((lid, name, aim))
            })
            .collect();

        // Fetch accurate entry counts in parallel across API_FETCH_WORKERS threads.
        let cursor = AtomicUsize::new(0);
        let out_counts: Mutex<Vec<Option<i64>>> = Mutex::new(vec![None; page_items.len()]);
        let cancelled_hit = AtomicBool::new(false);

        std::thread::scope(|s| {
            for _ in 0..API_FETCH_WORKERS {
                s.spawn(|| loop {
                    if is_cancelled(cancel) || cancelled_hit.load(Ordering::Relaxed) {
                        break;
                    }
                    let idx = cursor.fetch_add(1, Ordering::Relaxed);
                    if idx >= page_items.len() {
                        break;
                    }
                    match get_accurate_entry_count(client, &page_items[idx].0, cancel) {
                        Ok(count) => {
                            if let Ok(mut guard) = out_counts.lock() {
                                guard[idx] = count;
                            }
                        }
                        Err(ApiError::Cancelled) => {
                            cancelled_hit.store(true, Ordering::Relaxed);
                            break;
                        }
                        Err(_) => {}
                    }
                });
            }
        });

        if is_cancelled(cancel) || cancelled_hit.load(Ordering::Relaxed) {
            return Err(ApiError::Cancelled);
        }

        let counts = out_counts.into_inner().unwrap_or_default();
        for ((lid, name, aim), count) in page_items.into_iter().zip(counts) {
            results.push((lid, name, count.unwrap_or(0), aim));
        }

        let done = results.len();
        let elapsed = start.elapsed().as_secs_f64().max(0.001);
        let rate = done as f64 / elapsed;
        let rem_est = (est_total - done as f64).max(0.0);
        let eta_s = if rate > 0.0 { (rem_est / rate) as u64 } else { 0 };
        let (mins, secs) = (eta_s / 60, eta_s % 60);
        let eta_str = if mins > 0 {
            format!("{mins}m{secs:02}s")
        } else {
            format!("{secs}s")
        };
        let display_total = (est_total as usize).max(done);
        on_progress(
            done,
            display_total,
            format!("Fetching scenarios... {done}/{display_total} - ETA {eta_str}"),
        );

        if min_entries > 0 && max_on_page < min_entries as i64 {
            log::info!(
                "Stopping at page {page} - max entries {max_on_page} < {min_entries}"
            );
            break;
        }

        let total = json_value_to_i64(data.get("total")).unwrap_or(0) as usize;
        page += 1;
        if results.len() >= total {
            break;
        }
        retry_wait(0.1, cancel)?;
    }

    log::info!(
        "Fetched {} total scenarios with accurate counts",
        results.len()
    );
    Ok(results)
}

#[derive(Debug, Clone)]
pub struct NextRankLookup {
    pub next_points: f64,
    pub user_official_points: Option<f64>,
}

fn item_points(item: &Value, default: f64) -> f64 {
    match item.get("points") {
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()).unwrap_or(default),
        Some(Value::String(s)) => s
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .unwrap_or(default),
        _ => default,
    }
}

fn item_matches_user(item: &Value, user_lower: &str) -> bool {
    let w = item
        .get("webappUsername")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_lowercase();
    let s = item
        .get("steamAccountName")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_lowercase();
    w == user_lower || s == user_lower
}

/// Binary-search KovaaKs global leaderboard to find the points of the player directly above `username`.
pub fn get_next_leaderboard_position_points(
    client: &Client,
    username: &str,
    local_points: f64,
    cancel: &AtomicBool,
) -> Result<NextRankLookup, ApiError> {
    let url = "https://kovaaks.com/webapp-backend/leaderboard/global/scores";
    let user_lower = username.to_lowercase();
    let mut pages: HashMap<i64, Value> = HashMap::new();

    let mut get_page = |page: i64| -> Result<Option<Value>, ApiError> {
        if let Some(cached) = pages.get(&page) {
            return Ok(Some(cached.clone()));
        }
        let query = [("page", page.to_string()), ("max", "100".to_string())];
        let resp = api_request_with_retry(
            client,
            reqwest::Method::GET,
            url,
            &query,
            &[],
            Duration::from_secs(30),
            3,
            cancel,
        )?;
        let json: Value = resp
            .json()
            .map_err(|e| ApiError::Parse(format!("Invalid global leaderboard JSON: {e}")))?;
        pages.insert(page, json.clone());
        Ok(Some(json))
    };

    // 1. Quick check on page 0 (top 100).
    if let Ok(Some(page0)) = get_page(0)
        && let Some(items) = page0.get("data").and_then(|v| v.as_array())
    {
        for (i, item) in items.iter().enumerate() {
            if item_matches_user(item, &user_lower) {
                let user_pts = item_points(item, local_points);
                let next_pts = if i > 0 {
                    item_points(&items[i - 1], user_pts)
                } else {
                    user_pts
                };
                return Ok(NextRankLookup {
                    next_points: next_pts,
                    user_official_points: Some(user_pts),
                });
            }
        }
        if let Some(first) = items.first()
            && local_points >= item_points(first, 0.0)
        {
            return Ok(NextRankLookup {
                next_points: item_points(first, local_points),
                user_official_points: Some(local_points),
            });
        }
    }

    // 2. Binary search across global leaderboard pages.
    let Some(page0) = get_page(0)? else {
        return Ok(NextRankLookup {
            next_points: local_points,
            user_official_points: None,
        });
    };
    let total_players = json_value_to_i64(page0.get("total")).unwrap_or(0);
    if total_players <= 0 {
        return Ok(NextRankLookup {
            next_points: local_points,
            user_official_points: None,
        });
    }

    let mut low: i64 = 0;
    let mut high: i64 = total_players / 100;
    let mut best_points_above: Option<f64> = None;

    while low <= high {
        let mid = (low + high) / 2;
        let Some(page_val) = get_page(mid)? else {
            break;
        };
        let Some(items) = page_val.get("data").and_then(|v| v.as_array()) else {
            break;
        };
        if items.is_empty() {
            break;
        }

        for (i, it) in items.iter().enumerate() {
            if item_matches_user(it, &user_lower) {
                let user_pts = item_points(it, local_points);
                let next_pts = if i > 0 {
                    item_points(&items[i - 1], user_pts)
                } else if mid > 0 {
                    get_page(mid - 1)
                        .ok()
                        .flatten()
                        .and_then(|prev| {
                            prev.get("data")
                                .and_then(|d| d.as_array())
                                .and_then(|arr| arr.last())
                                .map(|last| item_points(last, user_pts))
                        })
                        .unwrap_or(user_pts)
                } else {
                    user_pts
                };
                return Ok(NextRankLookup {
                    next_points: next_pts,
                    user_official_points: Some(user_pts),
                });
            }
        }

        let first_score = item_points(&items[0], 0.0);
        let last_score = item_points(&items[items.len() - 1], 0.0);

        if let Some(candidate) = items
            .iter()
            .map(|it| item_points(it, 0.0))
            .rfind(|&p| p > local_points)
        {
            best_points_above = Some(match best_points_above {
                Some(prev) => prev.min(candidate),
                None => candidate,
            });
        }

        if local_points > first_score {
            high = mid - 1;
        } else if local_points < last_score {
            low = mid + 1;
        } else if best_points_above.is_some_and(|b| b <= first_score) {
            break;
        } else {
            high = mid - 1;
        }
    }

    Ok(NextRankLookup {
        next_points: best_points_above.unwrap_or(local_points),
        user_official_points: None,
    })
}

// ---------------------------------------------------------------------------
// Zombie scenario detection (local .sce check + Steam Workshop search)
// ---------------------------------------------------------------------------

pub fn is_scenario_downloaded(name: &str, stats_dir: &Path) -> bool {
    if !stats_dir.exists() {
        return false;
    }
    let target = normalize_scenario_name(name);
    let Some(fps_trainer_dir) = stats_dir.parent() else {
        return false;
    };
    let local_scenarios_dir = fps_trainer_dir.join("Saved").join("SaveGames").join("Scenarios");
    if has_matching_sce(&local_scenarios_dir, &target) {
        return true;
    }

    // Walk up 3 levels from FPSAimTrainer -> FPSAimTrainer -> common -> steamapps
    if let Some(steamapps_dir) = fps_trainer_dir
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
    {
        let workshop_dir = steamapps_dir.join("workshop").join("content").join("824270");
        if let Ok(entries) = fs::read_dir(&workshop_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() && has_matching_sce(&path, &target) {
                    return true;
                }
            }
        }
    }
    false
}

fn has_matching_sce(dir: &Path, normalized_target: &str) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if let Some(s) = name.to_str()
            && let Some(stem) = s.strip_suffix(".sce")
            && normalize_scenario_name(stem) == normalized_target
        {
            return true;
        }
    }
    false
}

pub fn is_scenario_zombie(
    client: &Client,
    name: &str,
    stats_dir: &Path,
    cached_zombies: &HashSet<String>,
) -> bool {
    let norm = normalize_scenario_name(name);
    if cached_zombies.contains(&norm) {
        return true;
    }
    if is_scenario_downloaded(name, stats_dir) {
        return false;
    }

    let raw_query = format!("\"{name}\"");
    let quoted = urlencoding::encode(&raw_query);
    let url = format!(
        "https://steamcommunity.com/workshop/browse/?appid=824270&searchtext={quoted}&childpublishedfileid=0&browsesort=textsearch&section=readytouseitems"
    );
    let resp = match client
        .get(&url)
        .header("Accept-Language", "en-US,en;q=0.9")
        .timeout(Duration::from_secs(10))
        .send()
    {
        Ok(r) if r.status() == StatusCode::OK => r,
        _ => return false,
    };
    let Ok(html) = resp.text() else {
        return false;
    };

    let titles = extract_workshop_titles(&html);
    for title in &titles {
        if normalize_scenario_name(title) == norm {
            return false;
        }
    }

    let total_count = extract_workshop_total_count(&html);
    match total_count {
        Some(total) => total <= titles.len(),
        None => false,
    }
}

fn extract_workshop_titles(html: &str) -> Vec<String> {
    // Matches escaped JS object entries like title\":\"Scenario Name\"
    let mut out = Vec::new();
    let needle = "title\\";
    let mut pos = 0;
    while let Some(found) = html[pos..].find(needle) {
        let mut i = pos + found + needle.len();
        let bytes = html.as_bytes();
        while i < bytes.len() && bytes[i] == b'\\' {
            i += 1;
        }
        if i + 2 >= bytes.len() || bytes[i] != b'"' || bytes[i + 1] != b':' {
            pos += found + needle.len();
            continue;
        }
        i += 2;
        if i >= bytes.len() || bytes[i] != b'\\' {
            pos = i;
            continue;
        }
        while i < bytes.len() && bytes[i] == b'\\' {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'"' {
            pos = i;
            continue;
        }
        i += 1;
        let start = i;
        while i < bytes.len() && bytes[i] != b'"' && bytes[i] != b'\\' {
            i += 1;
        }
        if i > start {
            out.push(html[start..i].trim_end_matches('\\').to_string());
        }
        pos = i;
    }
    out
}

fn extract_workshop_total_count(html: &str) -> Option<usize> {
    if html.contains("No items matching your search criteria were found") {
        return Some(0);
    }
    // Check workshopBrowsePagingInfo: "... of 1,234 entries" or "12 entries"
    if let Some(idx) = html.find("workshopBrowsePagingInfo") {
        let slice = &html[idx..html.len().min(idx + 300)];
        if let Some(gt) = slice.find('>') {
            let after = &slice[gt + 1..];
            let lower = after.to_ascii_lowercase();
            if let Some(ent_idx) = lower.find("entries") {
                let before = after[..ent_idx].trim();
                let num_token = before.split_whitespace().last().unwrap_or("");
                let clean: String = num_token.chars().filter(|c| c.is_ascii_digit()).collect();
                if let Ok(n) = clean.parse::<usize>() {
                    return Some(n);
                }
            }
        }
    }
    // Fallback: JSON total_count
    if let Some(idx) = html.find("total_count") {
        let slice = &html[idx + "total_count".len()..html.len().min(idx + 60)];
        if let Some(colon) = slice.find(':') {
            let digits: String = slice[colon + 1..]
                .trim_start()
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if let Ok(n) = digits.parse::<usize>() {
                return Some(n);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Memory-bounded streaming gzip-JSON GitHub release downloads into SQLite
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum DatasetDownload {
    Unchanged,
    Updated {
        etag: Option<String>,
        last_modified: Option<String>,
        count: usize,
    },
}

struct CancellableReader<R> {
    inner: R,
    cancel: Arc<AtomicBool>,
}

impl<R: Read> Read for CancellableReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "Fetch cancelled",
            ));
        }
        let n = self.inner.read(buf)?;
        if self.cancel.load(Ordering::Relaxed) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "Fetch cancelled",
            ));
        }
        Ok(n)
    }
}

/// Stream-deserialize one scenario object extracting ONLY the 5 used fields.
struct CompactScenarioRow {
    lid: String,
    name: String,
    entries: i64,
    aim_type: Option<String>,
    plays: i64,
}

impl<'de> serde::Deserialize<'de> for CompactScenarioRow {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct KeyedRowVisitor;
        impl<'de> Visitor<'de> for KeyedRowVisitor {
            type Value = CompactScenarioRow;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a KovaaKs scenario JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                #[derive(serde::Deserialize)]
                struct CountsPart {
                    entries: Option<Value>,
                    plays: Option<Value>,
                }
                #[derive(serde::Deserialize)]
                struct ScenarioPart {
                    #[serde(rename = "aimType")]
                    aim_type: Option<String>,
                }

                let mut lid: Option<String> = None;
                let mut name = String::new();
                let mut entries: Option<i64> = None;
                let mut aim_type: Option<String> = None;
                let mut plays: i64 = 0;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "leaderboardId" => {
                            let v: Value = map.next_value()?;
                            let s = json_value_to_display_string(Some(&v));
                            if !s.is_empty() {
                                lid = Some(s);
                            }
                        }
                        "scenarioName" => {
                            if let Ok(Some(s)) = map.next_value::<Option<String>>() {
                                name = s;
                            }
                        }
                        "counts" => {
                            let c: CountsPart = map.next_value()?;
                            entries = json_value_to_i64(c.entries.as_ref());
                            plays = json_value_to_i64(c.plays.as_ref()).unwrap_or(0).max(0);
                        }
                        "scenario" => {
                            if let Ok(Some(s)) = map.next_value::<Option<ScenarioPart>>() {
                                aim_type = s.aim_type;
                            }
                        }
                        _ => {
                            let _: serde::de::IgnoredAny = map.next_value()?;
                        }
                    }
                }

                let lid = lid.ok_or_else(|| de::Error::custom("Missing leaderboardId"))?;
                let entries = entries.ok_or_else(|| de::Error::custom("Missing counts.entries"))?;
                Ok(CompactScenarioRow {
                    lid,
                    name,
                    entries,
                    aim_type,
                    plays,
                })
            }
        }
        deserializer.deserialize_map(KeyedRowVisitor)
    }
}

/// Download `scenarios.json.gz` with conditional headers, stream-parsing directly into SQLite.
pub fn download_scenarios_to_db(
    client: &Client,
    db: &CacheDb,
    cached_etag: Option<&str>,
    cached_last_modified: Option<&str>,
    cancel: &Arc<AtomicBool>,
) -> Result<DatasetDownload, ApiError> {
    let url = format!("{GITHUB_DATA_BASE}/scenarios.json.gz");
    let mut headers = Vec::new();
    if let Some(etag) = cached_etag
        && !etag.is_empty()
    {
        headers.push(("If-None-Match", etag.to_string()));
    } else if let Some(lm) = cached_last_modified
        && !lm.is_empty()
    {
        headers.push(("If-Modified-Since", lm.to_string()));
    }

    for attempt in 0..3 {
        if is_cancelled(cancel) {
            return Err(ApiError::Cancelled);
        }
        let resp = match api_request_with_retry(
            client,
            reqwest::Method::GET,
            &url,
            &[],
            &headers,
            Duration::from_secs(30),
            3,
            cancel,
        ) {
            Ok(r) => r,
            Err(ApiError::HttpStatus { status: 404, .. }) if attempt < 2 => {
                retry_wait(0.5 * (attempt + 1) as f64, cancel)?;
                continue;
            }
            Err(err) => return Err(err),
        };

        if resp.status() == StatusCode::NOT_MODIFIED {
            if !headers.is_empty() && db.scenario_count().unwrap_or(0) > 0 {
                return Ok(DatasetDownload::Unchanged);
            }
            headers.clear();
            if attempt < 2 {
                continue;
            }
            return Err(ApiError::Parse(
                "Dataset returned 304 without cached scenarios".to_string(),
            ));
        }

        let etag = resp
            .headers()
            .get("ETag")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let last_modified = resp
            .headers()
            .get("Last-Modified")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);

        let reader = BufReader::with_capacity(
            64 * 1024,
            GzDecoder::new(CancellableReader {
                inner: resp,
                cancel: Arc::clone(cancel),
            }),
        );

        match stream_scenarios_reader_to_db(reader, db, cancel) {
            Ok(count) => {
                return Ok(DatasetDownload::Updated {
                    etag,
                    last_modified,
                    count,
                });
            }
            Err(ApiError::Cancelled) => return Err(ApiError::Cancelled),
            Err(err) if attempt < 2 => {
                log::warn!(
                    "Interrupted download/parse of scenarios.json.gz; retrying: {err}"
                );
                retry_wait(0.5 * (attempt + 1) as f64, cancel)?;
            }
            Err(err) => return Err(err),
        }
    }

    Err(ApiError::Transport(
        "Failed to download scenarios.json.gz".to_string(),
    ))
}

/// Stream-parse a JSON array of scenario objects from `reader` directly into SQLite in batches.
pub fn stream_scenarios_reader_to_db<R: Read>(
    mut reader: R,
    db: &CacheDb,
    cancel: &AtomicBool,
) -> Result<usize, ApiError> {
    let mut conn = db.connect()?;
    let tx = conn.transaction()?;
    tx.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS _stream_scenarios (
            lid TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            entries INTEGER NOT NULL,
            aim_type TEXT,
            plays INTEGER NOT NULL DEFAULT 0
        );
        DELETE FROM _stream_scenarios;",
    )?;

    struct ScenariosArraySeed<'a> {
        tx: &'a rusqlite::Transaction<'a>,
        cancel: &'a AtomicBool,
    }

    impl<'de, 'a> DeserializeSeed<'de> for ScenariosArraySeed<'a> {
        type Value = usize;

        fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<usize, D::Error> {
            struct SeqVisitor<'a> {
                tx: &'a rusqlite::Transaction<'a>,
                cancel: &'a AtomicBool,
            }
            impl<'de, 'a> Visitor<'de> for SeqVisitor<'a> {
                type Value = usize;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a JSON array of scenarios")
                }
                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<usize, A::Error> {
                    let mut stmt = self
                        .tx
                        .prepare(
                            "INSERT OR REPLACE INTO _stream_scenarios(lid, name, entries, aim_type, plays)
                             VALUES (?1, ?2, ?3, ?4, ?5)",
                        )
                        .map_err(de::Error::custom)?;
                    let mut count = 0usize;
                    while let Some(row) = seq.next_element::<CompactScenarioRow>()? {
                        if self.cancel.load(Ordering::Relaxed) {
                            return Err(de::Error::custom("__CANCELLED__"));
                        }
                        stmt.execute(params![row.lid, row.name, row.entries, row.aim_type, row.plays])
                            .map_err(de::Error::custom)?;
                        count += 1;
                    }
                    Ok(count)
                }
            }
            deserializer.deserialize_seq(SeqVisitor {
                tx: self.tx,
                cancel: self.cancel,
            })
        }
    }

    let mut de = serde_json::Deserializer::from_reader(&mut reader);
    let count = match (ScenariosArraySeed { tx: &tx, cancel }).deserialize(&mut de) {
        Ok(c) => c,
        Err(err) => {
            if is_cancelled(cancel) || err.to_string().contains("__CANCELLED__") {
                return Err(ApiError::Cancelled);
            }
            return Err(ApiError::Parse(format!("Invalid scenarios JSON: {err}")));
        }
    };
    de.end()
        .map_err(|e| ApiError::Parse(format!("Trailing content after scenarios JSON: {e}")))?;

    // Drain gzip footer/CRC check to reject truncated streams.
    let mut tail = [0u8; 64];
    loop {
        match reader.read(&mut tail) {
            Ok(0) => break,
            Ok(_) => {}
            Err(err) => {
                if is_cancelled(cancel) {
                    return Err(ApiError::Cancelled);
                }
                return Err(ApiError::Transport(format!("Truncated gzip stream: {err}")));
            }
        }
    }

    if count == 0 {
        return Err(ApiError::Parse("Scenario dataset is empty".to_string()));
    }

    tx.execute_batch(
        "CREATE TEMP TABLE _merged_s AS
         SELECT n.lid, n.name, n.entries, n.aim_type,
                COALESCE(o.popularity_trend, 0.0) AS popularity_trend,
                COALESCE(o.new_entries_24h, 0) AS new_entries_24h,
                CASE WHEN n.plays > 0 THEN n.plays ELSE COALESCE(o.plays, 0) END AS plays
         FROM _stream_scenarios n
         LEFT JOIN scenarios o ON o.lid = n.lid;
         DELETE FROM scenarios;
         INSERT INTO scenarios(lid, name, entries, aim_type, popularity_trend, new_entries_24h, plays)
         SELECT lid, name, entries, aim_type, popularity_trend, new_entries_24h, plays FROM _merged_s;
         DROP TABLE _merged_s;
         DELETE FROM _stream_scenarios;",
    )?;
    tx.commit()?;
    Ok(count)
}

/// Download `scenarios_history.json.gz` with conditional headers and stream-merge into SQLite
/// using a temporary SQLite staging table so peak RAM stays under ~10 MiB.
pub fn download_and_merge_history_to_db(
    client: &Client,
    db: &CacheDb,
    cached_etag: Option<&str>,
    cached_last_modified: Option<&str>,
    cancel: &Arc<AtomicBool>,
) -> Result<DatasetDownload, ApiError> {
    let url = format!("{GITHUB_DATA_BASE}/scenarios_history.json.gz");
    let mut headers = Vec::new();
    if let Some(etag) = cached_etag
        && !etag.is_empty()
    {
        headers.push(("If-None-Match", etag.to_string()));
    } else if let Some(lm) = cached_last_modified
        && !lm.is_empty()
    {
        headers.push(("If-Modified-Since", lm.to_string()));
    }

    for attempt in 0..3 {
        if is_cancelled(cancel) {
            return Err(ApiError::Cancelled);
        }
        let resp = match api_request_with_retry(
            client,
            reqwest::Method::GET,
            &url,
            &[],
            &headers,
            Duration::from_secs(30),
            3,
            cancel,
        ) {
            Ok(r) => r,
            Err(ApiError::HttpStatus { status: 404, .. }) if attempt < 2 => {
                retry_wait(0.5 * (attempt + 1) as f64, cancel)?;
                continue;
            }
            Err(err) => return Err(err),
        };

        if resp.status() == StatusCode::NOT_MODIFIED {
            if !headers.is_empty() {
                return Ok(DatasetDownload::Unchanged);
            }
            if attempt < 2 {
                continue;
            }
            return Err(ApiError::Parse(
                "History returned 304 without cached data".to_string(),
            ));
        }

        let etag = resp
            .headers()
            .get("ETag")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let last_modified = resp
            .headers()
            .get("Last-Modified")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);

        let reader = BufReader::with_capacity(
            64 * 1024,
            GzDecoder::new(CancellableReader {
                inner: resp,
                cancel: Arc::clone(cancel),
            }),
        );

        match stream_history_reader_to_db(reader, db, cancel) {
            Ok(merged_points) => {
                return Ok(DatasetDownload::Updated {
                    etag,
                    last_modified,
                    count: merged_points,
                });
            }
            Err(ApiError::Cancelled) => return Err(ApiError::Cancelled),
            Err(err) if attempt < 2 => {
                log::warn!(
                    "Interrupted download/parse of scenarios_history.json.gz; retrying: {err}"
                );
                retry_wait(0.5 * (attempt + 1) as f64, cancel)?;
            }
            Err(err) => return Err(err),
        }
    }

    Err(ApiError::Transport(
        "Failed to download scenarios_history.json.gz".to_string(),
    ))
}

const NULL_SENTINEL: u32 = u32::MAX;

/// Stream-parse `{"history": {lid: [int|null, ...]}, "timestamps": [...]}` directly via a temp
/// SQLite staging table, validate lengths, merge into `history_series`, prune to 168h, and
/// recompute scenario popularity metrics.
pub fn stream_history_reader_to_db<R: Read>(
    mut reader: R,
    db: &CacheDb,
    cancel: &AtomicBool,
) -> Result<usize, ApiError> {
    let mut conn = db.connect()?;
    let tx = conn.transaction()?;
    tx.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS _history_stage (
            lid TEXT PRIMARY KEY,
            sample_len INTEGER NOT NULL,
            counts_blob BLOB NOT NULL
        );
        DELETE FROM _history_stage;",
    )?;

    struct HistoryMapSeed<'a> {
        tx: &'a rusqlite::Transaction<'a>,
        cancel: &'a AtomicBool,
    }

    impl<'de, 'a> DeserializeSeed<'de> for HistoryMapSeed<'a> {
        type Value = ();
        fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
            struct InnerVisitor<'a> {
                tx: &'a rusqlite::Transaction<'a>,
                cancel: &'a AtomicBool,
            }
            impl<'de, 'a> Visitor<'de> for InnerVisitor<'a> {
                type Value = ();
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a map of leaderboardId to count arrays")
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                    let mut stmt = self
                        .tx
                        .prepare(
                            "INSERT OR REPLACE INTO _history_stage(lid, sample_len, counts_blob)
                             VALUES (?1, ?2, ?3)",
                        )
                        .map_err(de::Error::custom)?;
                    let mut buf: Vec<u8> = Vec::with_capacity(MAX_HISTORY_POINTS * 4);
                    while let Some(lid) = map.next_key::<String>()? {
                        if self.cancel.load(Ordering::Relaxed) {
                            return Err(de::Error::custom("__CANCELLED__"));
                        }
                        let row: Vec<Option<i64>> = map.next_value()?;
                        buf.clear();
                        buf.reserve(row.len() * 4);
                        for val in &row {
                            let encoded = match val {
                                Some(v) if *v >= 0 && (*v as u64) < NULL_SENTINEL as u64 => {
                                    *v as u32
                                }
                                _ => NULL_SENTINEL,
                            };
                            buf.extend_from_slice(&encoded.to_le_bytes());
                        }
                        stmt.execute(params![lid, row.len() as i64, &buf])
                            .map_err(de::Error::custom)?;
                    }
                    Ok(())
                }
            }
            deserializer.deserialize_map(InnerVisitor {
                tx: self.tx,
                cancel: self.cancel,
            })
        }
    }

    struct RootHistorySeed<'a> {
        tx: &'a rusqlite::Transaction<'a>,
        cancel: &'a AtomicBool,
    }

    impl<'de, 'a> DeserializeSeed<'de> for RootHistorySeed<'a> {
        type Value = Vec<String>;
        fn deserialize<D: serde::Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Vec<String>, D::Error> {
            struct RootVisitor<'a> {
                tx: &'a rusqlite::Transaction<'a>,
                cancel: &'a AtomicBool,
            }
            impl<'de, 'a> Visitor<'de> for RootVisitor<'a> {
                type Value = Vec<String>;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a history dataset object with timestamps and history")
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Vec<String>, A::Error> {
                    let mut timestamps: Option<Vec<String>> = None;
                    let mut saw_history = false;
                    while let Some(key) = map.next_key::<String>()? {
                        match key.as_str() {
                            "timestamps" => {
                                timestamps = Some(map.next_value()?);
                            }
                            "history" => {
                                map.next_value_seed(HistoryMapSeed {
                                    tx: self.tx,
                                    cancel: self.cancel,
                                })?;
                                saw_history = true;
                            }
                            _ => {
                                let _: serde::de::IgnoredAny = map.next_value()?;
                            }
                        }
                    }
                    if !saw_history {
                        return Err(de::Error::custom("Missing history field"));
                    }
                    timestamps.ok_or_else(|| de::Error::custom("Missing timestamps field"))
                }
            }
            deserializer.deserialize_map(RootVisitor {
                tx: self.tx,
                cancel: self.cancel,
            })
        }
    }

    let mut de = serde_json::Deserializer::from_reader(&mut reader);
    let timestamps = match (RootHistorySeed { tx: &tx, cancel }).deserialize(&mut de) {
        Ok(ts) => ts,
        Err(err) => {
            if is_cancelled(cancel) || err.to_string().contains("__CANCELLED__") {
                return Err(ApiError::Cancelled);
            }
            return Err(ApiError::Parse(format!("Invalid history JSON: {err}")));
        }
    };
    de.end()
        .map_err(|e| ApiError::Parse(format!("Trailing content after history JSON: {e}")))?;

    // Drain gzip footer/CRC check.
    let mut tail = [0u8; 64];
    loop {
        match reader.read(&mut tail) {
            Ok(0) => break,
            Ok(_) => {}
            Err(err) => {
                if is_cancelled(cancel) {
                    return Err(ApiError::Cancelled);
                }
                return Err(ApiError::Transport(format!("Truncated gzip stream: {err}")));
            }
        }
    }

    // Validate every staged row has exactly `timestamps.len()` entries.
    let mismatched: i64 = tx.query_row(
        "SELECT COUNT(*) FROM _history_stage WHERE sample_len != ?1",
        [timestamps.len() as i64],
        |r| r.get(0),
    )?;
    if mismatched > 0 {
        return Err(ApiError::Parse(
            "History sample length did not match timestamps".to_string(),
        ));
    }

    // Merge staged rows into `history_series` inside the same transaction.
    let now = chrono::Utc::now().naive_utc();
    let cutoff = now + chrono::Duration::hours(1);

    let mut timelines: HashMap<i64, Vec<String>> = HashMap::new();
    let mut timeline_to_tid: HashMap<Vec<String>, i64> = HashMap::new();
    {
        let mut stmt = tx.prepare("SELECT tid, timestamps_json FROM history_timelines")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        for r in rows {
            let (tid, json_str) = r?;
            if let Ok(ts) = serde_json::from_str::<Vec<String>>(&json_str) {
                timeline_to_tid.insert(ts.clone(), tid);
                timelines.insert(tid, ts);
            }
        }
    }

    // Precompute valid deduplicated incoming indices once.
    let mut valid_in_indices: Vec<usize> = Vec::with_capacity(timestamps.len());
    let mut seen_in: HashSet<&str> = HashSet::new();
    for (idx, ts) in timestamps.iter().enumerate() {
        if seen_in.insert(ts.as_str())
            && parse_iso_dt(ts).is_some_and(|dt| dt <= cutoff)
        {
            valid_in_indices.push(idx);
        }
    }

    let mut merged_points = 0usize;
    let mut stage_stmt = tx.prepare("SELECT lid, counts_blob FROM _history_stage")?;
    let mut lookup_stmt =
        tx.prepare("SELECT tid, counts_u32 FROM history_series WHERE lid = ?1")?;
    let mut upsert_stmt = tx.prepare(
        "INSERT OR REPLACE INTO history_series(lid, tid, counts_u32) VALUES (?1, ?2, ?3)",
    )?;
    let mut insert_tl_stmt =
        tx.prepare("INSERT OR IGNORE INTO history_timelines(timestamps_json) VALUES (?1)")?;
    let mut select_tl_stmt =
        tx.prepare("SELECT tid FROM history_timelines WHERE timestamps_json = ?1")?;

    let mut stage_rows = stage_stmt.query([])?;
    while let Some(row) = stage_rows.next()? {
        if is_cancelled(cancel) {
            return Err(ApiError::Cancelled);
        }
        let lid: String = row.get(0)?;
        let blob: Vec<u8> = row.get(1)?;
        let raw_counts = unpack_u32_counts(&blob);

        let existing: Option<(i64, Vec<u8>)> = lookup_stmt
            .query_row([&lid], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;

        let mut pairs: Vec<(String, u32)> = Vec::new();
        let mut seen_keys: HashSet<String> = HashSet::new();
        if let Some((old_tid, ref old_blob)) = existing
            && let Some(old_ts) = timelines.get(&old_tid)
        {
            for (ts, cnt) in old_ts.iter().zip(unpack_u32_counts(old_blob)) {
                if seen_keys.insert(ts.clone()) {
                    pairs.push((ts.clone(), cnt));
                }
            }
        }

        let mut added = 0usize;
        for &idx in &valid_in_indices {
            let val = raw_counts.get(idx).copied().unwrap_or(NULL_SENTINEL);
            if val != NULL_SENTINEL {
                let ts = &timestamps[idx];
                if !seen_keys.contains(ts) {
                    seen_keys.insert(ts.clone());
                    pairs.push((ts.clone(), val));
                    added += 1;
                }
            }
        }

        if added == 0 && existing.is_some() {
            continue;
        }

        // Prune to newest 168 valid samples.
        let mut valid_idx: Vec<(chrono::NaiveDateTime, usize)> = pairs
            .iter()
            .enumerate()
            .filter_map(|(i, (ts, _))| {
                let dt = parse_iso_dt(ts)?;
                (dt <= cutoff).then_some((dt, i))
            })
            .collect();
        if valid_idx.len() > MAX_HISTORY_POINTS {
            valid_idx.sort_by_key(|(dt, _)| *dt);
            valid_idx.drain(0..valid_idx.len() - MAX_HISTORY_POINTS);
        }
        let keep: HashSet<usize> = valid_idx.into_iter().map(|(_, i)| i).collect();
        let mut cur = 0usize;
        pairs.retain(|_| {
            let ok = keep.contains(&cur);
            cur += 1;
            ok
        });

        merged_points += added;
        if pairs.is_empty() {
            continue;
        }

        let ts_vec: Vec<String> = pairs.iter().map(|(t, _)| t.clone()).collect();
        let packed = pack_u32_counts(pairs.iter().map(|(_, c)| *c));
        let tid = if let Some(&id) = timeline_to_tid.get(&ts_vec) {
            id
        } else {
            let json_str = serde_json::to_string(&ts_vec).unwrap_or_else(|_| "[]".to_string());
            insert_tl_stmt.execute([&json_str])?;
            let id: i64 = select_tl_stmt.query_row([&json_str], |r| r.get(0))?;
            timelines.insert(id, ts_vec.clone());
            timeline_to_tid.insert(ts_vec, id);
            id
        };
        upsert_stmt.execute(params![lid, tid, packed])?;
    }

    drop(stage_rows);
    drop(stage_stmt);
    drop(lookup_stmt);
    drop(upsert_stmt);
    drop(insert_tl_stmt);
    drop(select_tl_stmt);

    tx.execute_batch(
        "DROP TABLE IF EXISTS _history_stage;
         DELETE FROM history_timelines WHERE tid NOT IN (SELECT DISTINCT tid FROM history_series);",
    )?;
    tx.commit()?;

    db.recompute_popularity_metrics()?;
    Ok(merged_points)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_global_leaderboard_page_and_handles_missing_webapp_username() {
        let raw = br#"{
            "total": 10917,
            "data": [
                {"webappUsername": "aimslvt", "steamAccountName": "aimslvt_steam", "rank": 1183, "score": 98.5},
                {"webappUsername": "", "steamAccountName": "SteamOnly", "rank": 1184, "score": 98},
                {"webappUsername": "", "steamAccountName": "", "rank": 1185, "score": 97}
            ]
        }"#;
        let (total, rows) = parse_global_leaderboard_page_bytes(raw).unwrap();
        assert_eq!(total, 10_917);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].webapp_username, "aimslvt");
        assert_eq!(rows[0].display_name, "aimslvt");
        assert_eq!(rows[0].rank, 1183);
        assert_eq!(rows[0].score, "98.5");
        assert_eq!(rows[1].webapp_username, "");
        assert_eq!(rows[1].display_name, "SteamOnly");
        assert_eq!(rows[1].rank, 1184);
        assert_eq!(rows[1].score, "98");
    }

    #[test]
    fn parses_total_play_candidate_page_bytes() {
        let raw = br#"{
            "total": 1830,
            "data": [
                {"leaderboardId": 8680, "rank": 340, "score": 4820, "counts": {"plays": 42}},
                {"leaderboardId": "11", "rank": "1917", "score": 141.0, "counts": {"plays": 19}}
            ]
        }"#;
        let (total, rows) = parse_total_play_candidate_page_bytes(raw).unwrap();
        assert_eq!(total, 1830);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].lid, "8680");
        assert_eq!(rows[0].rank, 340);
        assert_eq!(rows[0].plays, 42);
        assert_eq!(rows[0].score, "4820");
        assert_eq!(rows[1].lid, "11");
        assert_eq!(rows[1].rank, 1917);
        assert_eq!(rows[1].plays, 19);
        assert_eq!(rows[1].score, "141");
    }
}
