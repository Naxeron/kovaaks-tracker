//! KovaaKs HTTP client, streaming GitHub dataset sync, global rank lookup, and zombie detection.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::{BufReader, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use chrono::{Local, TimeZone};
use flate2::read::GzDecoder;
use reqwest::StatusCode;
use reqwest::blocking::Client;
use rusqlite::{OptionalExtension, params};
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde_json::Value;

use crate::benchmarks::{
    BenchmarkDefinition, KovaaksCatalogBenchmark, ProfileBenchmark, ScenarioTopMeta,
    TopLeaderboardPlayer, compute_sensitivity_distribution, extract_evxl_asset_urls,
    extract_evxl_benchmarks_from_chunk, extract_evxl_link_header_urls,
    extract_evxl_priority_node_ids, parse_benchmark_progress_bytes, parse_evxl_node_id_from_url,
};
use crate::constants::{
    API_FETCH_WORKERS, GITHUB_DATA_BASE, MAX_HISTORY_POINTS,
};
use crate::db::{CacheDb, FriendScore, UserScore, pack_u32_counts, unpack_u32_counts};
pub use crate::http::{
    ApiError, CompactTopMeta, api_request_with_retry, api_request_with_retry_priority,
    build_http_client, get_accurate_entry_count, is_cancelled, json_value_to_display_string,
    json_value_to_i64, retry_wait, shared_http_client, shared_pacer,
};
use crate::scoring::{
    estimate_fetch_count, estimate_matching_count, normalize_scenario_name, parse_iso_dt,
};
use crate::twin::GlobalLeaderboardRow;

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
    let (user, friends, _) = parse_friends_response_bytes_with_epoch(bytes, username)?;
    Ok((user, friends))
}

/// Same as [`parse_friends_response_bytes`], also returning the user's raw `attributes.epoch`
/// timestamp (in milliseconds) when present so post-run sync can detect newly uploaded scores.
pub fn parse_friends_response_bytes_with_epoch(
    bytes: &[u8],
    username: &str,
) -> Result<(Option<UserScore>, Vec<FriendScore>, Option<i64>), ApiError> {
    let parsed: RawFriendsResponse = serde_json::from_slice(bytes)
        .map_err(|e| ApiError::Parse(format!("Invalid friends JSON: {e}")))?;
    let entries = parsed.data.unwrap_or_default();
    let user_lower = username.to_lowercase();
    let mut user_entry = None;
    let mut user_epoch_ms = None;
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
            user_epoch_ms = epoch_ms;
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

    Ok((user_entry, friend_entries, user_epoch_ms))
}

/// Probe once whether `/leaderboard/scores/friends` is public for this account.
/// Returns `Ok(false)` on HTTP 412 `Private Friends List`.
pub fn kovaaks_probe_friends_list_access(
    client: &Client,
    token: &str,
    leaderboard_id: &str,
    cancel: &AtomicBool,
) -> Result<bool, ApiError> {
    kovaaks_probe_friends_list_access_from_base(
        client,
        "https://kovaaks.com/webapp-backend",
        token,
        leaderboard_id,
        cancel,
    )
}

fn kovaaks_probe_friends_list_access_from_base(
    client: &Client,
    api_base: &str,
    token: &str,
    leaderboard_id: &str,
    cancel: &AtomicBool,
) -> Result<bool, ApiError> {
    let url = format!("{api_base}/leaderboard/scores/friends");
    let mut headers = kovaaks_base_headers();
    headers.push(("Authorization", format!("Bearer {token}")));
    let query = [
        ("leaderboardId", leaderboard_id.to_string()),
        ("page", "0".to_string()),
        ("max", "1".to_string()),
    ];
    match api_request_with_retry_priority(
        client,
        reqwest::Method::GET,
        &url,
        &query,
        &headers,
        Duration::from_secs(15),
        1,
        cancel,
        true,
    ) {
        Ok(_) => Ok(true),
        Err(ApiError::HttpStatus { status: 412, .. }) => Ok(false),
        Err(err) => Err(err),
    }
}

#[allow(clippy::too_many_arguments)]
fn fetch_scores_with_epoch_from_base(
    client: &Client,
    api_base: &str,
    token: &str,
    username: &str,
    leaderboard_id: &str,
    timeout: Duration,
    max_retries: usize,
    cancel: &AtomicBool,
    high_priority: bool,
    friends_available: bool,
) -> Result<(Option<UserScore>, Vec<FriendScore>, Option<i64>), ApiError> {
    if friends_available {
        let url = format!("{api_base}/leaderboard/scores/friends");
        let mut headers = kovaaks_base_headers();
        headers.push(("Authorization", format!("Bearer {token}")));
        let query = [
            ("leaderboardId", leaderboard_id.to_string()),
            ("page", "0".to_string()),
            ("max", "50".to_string()),
        ];
        match api_request_with_retry_priority(
            client,
            reqwest::Method::GET,
            &url,
            &query,
            &headers,
            timeout,
            max_retries,
            cancel,
            high_priority,
        ) {
            Ok(resp) => {
                let bytes = resp.bytes().map_err(|e| {
                    ApiError::Transport(format!("Failed reading friends response: {e}"))
                })?;
                return parse_friends_response_bytes_with_epoch(&bytes, username);
            }
            Err(ApiError::HttpStatus { status: 412, .. }) => {
                log::debug!(
                    "Friends leaderboard private for lid={leaderboard_id}; using global self lookup"
                );
            }
            Err(err) => return Err(err),
        }
    }

    let url = format!("{api_base}/leaderboard/scores/global");
    let mut headers = kovaaks_base_headers();
    headers.push(("Authorization", format!("Bearer {token}")));
    let query = [
        ("leaderboardId", leaderboard_id.to_string()),
        ("page", "0".to_string()),
        ("max", "50".to_string()),
        ("usernameSearch", username.to_string()),
    ];
    let resp = api_request_with_retry_priority(
        client,
        reqwest::Method::GET,
        &url,
        &query,
        &headers,
        timeout,
        max_retries,
        cancel,
        high_priority,
    )?;
    let bytes = resp
        .bytes()
        .map_err(|e| ApiError::Transport(format!("Failed reading global score response: {e}")))?;
    let (user, _other_rows, epoch) = parse_friends_response_bytes_with_epoch(&bytes, username)?;
    Ok((user, Vec::new(), epoch))
}

/// Fetch and directly parse friends leaderboard entries with optional high priority.
///
/// When the account's friends list is private (HTTP 412), falls back to the global
/// leaderboard `usernameSearch` lookup for the user's own rank/score.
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
    friends_available: bool,
) -> Result<(Option<UserScore>, Vec<FriendScore>), ApiError> {
    let (user, friends, _) = kovaaks_get_friends_scores_parsed_with_epoch(
        client,
        token,
        username,
        leaderboard_id,
        timeout,
        max_retries,
        cancel,
        high_priority,
        friends_available,
    )?;
    Ok((user, friends))
}

/// Same as [`kovaaks_get_friends_scores_parsed`], also returning the user's raw `attributes.epoch`
/// timestamp (in milliseconds) when present.
#[allow(clippy::too_many_arguments)]
pub fn kovaaks_get_friends_scores_parsed_with_epoch(
    client: &Client,
    token: &str,
    username: &str,
    leaderboard_id: &str,
    timeout: Duration,
    max_retries: usize,
    cancel: &AtomicBool,
    high_priority: bool,
    friends_available: bool,
) -> Result<(Option<UserScore>, Vec<FriendScore>, Option<i64>), ApiError> {
    fetch_scores_with_epoch_from_base(
        client,
        "https://kovaaks.com/webapp-backend",
        token,
        username,
        leaderboard_id,
        timeout,
        max_retries,
        cancel,
        high_priority,
        friends_available,
    )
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

/// Stream-deserialize one scenario object extracting only the used fields (plus optional `topMeta`).
struct CompactScenarioRow {
    lid: String,
    name: String,
    entries: i64,
    aim_type: Option<String>,
    plays: i64,
    top_meta_json: Option<String>,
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
                let mut top_meta_json: Option<String> = None;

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
                        "topMeta" => {
                            if let Ok(Some(tm)) = map.next_value::<Option<CompactTopMeta>>()
                                && tm.is_useful()
                            {
                                top_meta_json = serde_json::to_string(&tm).ok();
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
                    top_meta_json,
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
            plays INTEGER NOT NULL DEFAULT 0,
            top_meta_json TEXT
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
                            "INSERT OR REPLACE INTO _stream_scenarios(lid, name, entries, aim_type, plays, top_meta_json)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        )
                        .map_err(de::Error::custom)?;
                    let mut count = 0usize;
                    while let Some(row) = seq.next_element::<CompactScenarioRow>()? {
                        if self.cancel.load(Ordering::Relaxed) {
                            return Err(de::Error::custom("__CANCELLED__"));
                        }
                        stmt.execute(params![
                            row.lid,
                            row.name,
                            row.entries,
                            row.aim_type,
                            row.plays,
                            row.top_meta_json
                        ])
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
                CASE WHEN n.plays > 0 THEN n.plays ELSE COALESCE(o.plays, 0) END AS plays,
                COALESCE(n.top_meta_json, o.top_meta_json) AS top_meta_json
         FROM _stream_scenarios n
         LEFT JOIN scenarios o ON o.lid = n.lid;
         DELETE FROM scenarios;
         INSERT INTO scenarios(lid, name, entries, aim_type, popularity_trend, new_entries_24h, plays, top_meta_json)
         SELECT lid, name, entries, aim_type, popularity_trend, new_entries_24h, plays, top_meta_json FROM _merged_s;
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

#[derive(serde::Deserialize)]
struct RawTopGlobalPage {
    #[serde(default)]
    total: Option<Value>,
    #[serde(default)]
    data: Option<Vec<RawTopGlobalEntry>>,
}

#[derive(serde::Deserialize)]
struct RawTopGlobalEntry {
    #[serde(rename = "steamId", default)]
    steam_id: Option<String>,
    #[serde(rename = "webappUsername", default)]
    webapp_username: Option<String>,
    #[serde(rename = "steamAccountName", default)]
    steam_account_name: Option<String>,
    #[serde(default)]
    country: Option<String>,
    #[serde(default)]
    rank: Option<Value>,
    #[serde(default)]
    score: Option<Value>,
    #[serde(default)]
    attributes: Option<RawTopGlobalAttributes>,
}

#[derive(serde::Deserialize)]
struct RawTopGlobalAttributes {
    #[serde(default)]
    cm360: Option<Value>,
    #[serde(default)]
    fov: Option<Value>,
    #[serde(rename = "avgFps", default)]
    avg_fps: Option<Value>,
    #[serde(rename = "accuracyDamage", default)]
    accuracy_damage: Option<Value>,
    #[serde(default)]
    epoch: Option<Value>,
}

fn json_value_to_f64_opt(val: Option<&Value>) -> Option<f64> {
    match val? {
        Value::Number(n) => n.as_f64().filter(|v| v.is_finite()),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|v| v.is_finite()),
        _ => None,
    }
}

/// Parse a page-0 `/webapp-backend/leaderboard/scores/global` payload into
/// top-100 sensitivity/FOV/FPS distributions plus top-25 leaderboard player rows.
pub fn parse_scenario_top_meta_bytes(
    lid: &str,
    bytes: &[u8],
    fetched_at: i64,
) -> Option<ScenarioTopMeta> {
    let parsed: RawTopGlobalPage = serde_json::from_slice(bytes).ok()?;
    let total_entries = json_value_to_i64(parsed.total.as_ref()).unwrap_or(0);
    let items = parsed.data.unwrap_or_default();

    let mut raw_cm360 = Vec::with_capacity(items.len());
    let mut raw_fov = Vec::with_capacity(items.len());
    let mut raw_fps = Vec::with_capacity(items.len());
    let mut raw_scores = Vec::with_capacity(items.len());
    let mut top_players = Vec::with_capacity(items.len().min(25));

    for item in items {
        let rank = json_value_to_i64(item.rank.as_ref()).unwrap_or(0);
        let score = json_value_to_f64_opt(item.score.as_ref()).unwrap_or(0.0);
        if score.is_finite() && score > 0.0 {
            raw_scores.push(score);
        }
        let webapp = item.webapp_username.unwrap_or_default().trim().to_string();
        let steam = item.steam_account_name.unwrap_or_default().trim().to_string();
        let display_name = if !webapp.is_empty() { webapp } else { steam };

        let (cm360, fov, avg_fps, accuracy, date) = if let Some(attr) = item.attributes {
            let cm = json_value_to_f64_opt(attr.cm360.as_ref()).filter(|v| *v > 0.0);
            let f = json_value_to_f64_opt(attr.fov.as_ref()).filter(|v| *v > 0.0);
            let fps = json_value_to_f64_opt(attr.avg_fps.as_ref()).filter(|v| *v > 0.0);
            let acc = json_value_to_f64_opt(attr.accuracy_damage.as_ref()).and_then(|v| {
                if v <= 0.0 {
                    None
                } else if v <= 1.0 {
                    Some(v * 100.0)
                } else if v <= 100.0 {
                    Some(v)
                } else if v <= 100_000.0 {
                    Some(v / 1000.0)
                } else {
                    None
                }
            });
            let epoch_ms = json_value_to_i64(attr.epoch.as_ref());
            let d = epoch_ms
                .and_then(|ms| Local.timestamp_millis_opt(ms).single())
                .map(|dt| dt.format("%Y-%m-%d").to_string())
                .unwrap_or_default();
            (cm, f, fps, acc, d)
        } else {
            (None, None, None, None, String::new())
        };

        if let Some(c) = cm360 {
            raw_cm360.push(c);
        }
        if let Some(f) = fov {
            raw_fov.push(f);
        }
        if let Some(fps) = avg_fps {
            raw_fps.push(fps);
        }

        if top_players.len() < 25 && rank >= 1 && !display_name.is_empty() {
            top_players.push(TopLeaderboardPlayer {
                rank,
                display_name,
                score,
                accuracy,
                cm360,
                fov,
                avg_fps,
                country: item.country.filter(|c| !c.trim().is_empty()),
                steam_id: item.steam_id.filter(|s| !s.trim().is_empty()),
                date,
            });
        }
    }

    let sens = compute_sensitivity_distribution(&raw_cm360, &raw_fov, &raw_fps);
    let score_anchors = if raw_scores.len() >= 10 {
        raw_scores.sort_by(|a, b| b.total_cmp(a));
        let last = raw_scores.len() - 1;
        Some([
            raw_scores[0],
            raw_scores[9.min(last)],
            raw_scores[24.min(last)],
            raw_scores[49.min(last)],
            raw_scores[99.min(last)],
        ])
    } else {
        None
    };
    Some(ScenarioTopMeta {
        lid: lid.to_string(),
        fetched_at,
        total_entries,
        sens,
        top_players,
        score_anchors,
    })
}

/// Fetch top-100 global leaderboard telemetry (`cm/360`, FOV, FPS, top players) for one scenario.
pub fn kovaaks_fetch_scenario_top_meta(
    client: &Client,
    leaderboard_id: &str,
    cancel: &AtomicBool,
) -> Result<ScenarioTopMeta, ApiError> {
    let url = "https://kovaaks.com/webapp-backend/leaderboard/scores/global";
    let query = [
        ("leaderboardId", leaderboard_id.to_string()),
        ("page", "0".to_string()),
        ("max", "100".to_string()),
    ];
    let resp = api_request_with_retry_priority(
        client,
        reqwest::Method::GET,
        url,
        &query,
        &kovaaks_base_headers(),
        Duration::from_secs(15),
        2,
        cancel,
        true,
    )?;
    let bytes = resp
        .bytes()
        .map_err(|e| ApiError::Transport(format!("Failed reading top-100 leaderboard: {e}")))?;
    let now = chrono::Utc::now().timestamp();
    parse_scenario_top_meta_bytes(leaderboard_id, &bytes, now)
        .ok_or_else(|| ApiError::Parse("Could not parse scenario top-100 metadata".to_string()))
}

/// Resolve a player's 17-digit Steam ID from `/leaderboard/scores/global?usernameSearch=...`
/// across up to 3 played scenarios (public endpoint, zero auth required).
pub fn kovaaks_resolve_steam_id(
    client: &Client,
    username: &str,
    sample_lids: &[String],
    cancel: &AtomicBool,
) -> Result<Option<String>, ApiError> {
    let target = username.trim();
    if target.is_empty() {
        return Ok(None);
    }
    let target_lower = target.to_ascii_lowercase();
    let url = "https://kovaaks.com/webapp-backend/leaderboard/scores/global";

    for lid in sample_lids.iter().take(4) {
        if is_cancelled(cancel) {
            return Err(ApiError::Cancelled);
        }
        let query = [
            ("leaderboardId", lid.clone()),
            ("page", "0".to_string()),
            ("max", "25".to_string()),
            ("usernameSearch", target.to_string()),
        ];
        let resp = match api_request_with_retry_priority(
            client,
            reqwest::Method::GET,
            url,
            &query,
            &kovaaks_base_headers(),
            Duration::from_secs(12),
            1,
            cancel,
            true,
        ) {
            Ok(r) => r,
            Err(ApiError::Cancelled) => return Err(ApiError::Cancelled),
            Err(_) => continue,
        };
        let Ok(bytes) = resp.bytes() else {
            continue;
        };
        let Ok(parsed) = serde_json::from_slice::<RawTopGlobalPage>(&bytes) else {
            continue;
        };
        for item in parsed.data.unwrap_or_default() {
            let wu = item.webapp_username.as_deref().unwrap_or("").trim();
            let sa = item.steam_account_name.as_deref().unwrap_or("").trim();
            let matched = wu.eq_ignore_ascii_case(&target_lower)
                || (wu.is_empty() && sa.eq_ignore_ascii_case(&target_lower));
            if matched
                && let Some(sid) = item.steam_id.map(|s| s.trim().to_string())
                && sid.len() >= 10
                && sid.chars().all(|c| c.is_ascii_digit())
            {
                return Ok(Some(sid));
            }
        }
    }
    Ok(None)
}

/// Neutral public Steam ID used when fetching benchmark definitions/thresholds without a user Steam ID.
const NEUTRAL_BENCHMARK_STEAM_ID: &str = "76561198000000000";

/// Fetch ordered scenario definitions, `rank_maxes`, ranks, and optional player scores for a
/// `kovaaksBenchmarkId` from KovaaK's public `/webapp-backend/benchmarks/player-progress-rank-benchmark`.
pub fn kovaaks_fetch_benchmark_definition(
    client: &Client,
    benchmark_id: u64,
    steam_id: Option<&str>,
    cancel: &AtomicBool,
) -> Result<BenchmarkDefinition, ApiError> {
    let url = "https://kovaaks.com/webapp-backend/benchmarks/player-progress-rank-benchmark";
    let clean_sid = steam_id
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()));
    let query_sid = clean_sid.unwrap_or(NEUTRAL_BENCHMARK_STEAM_ID);
    let query = [
        ("benchmarkId", benchmark_id.to_string()),
        ("steamId", query_sid.to_string()),
        ("page", "0".to_string()),
        ("max", "100".to_string()),
    ];
    let resp = api_request_with_retry_priority(
        client,
        reqwest::Method::GET,
        url,
        &query,
        &kovaaks_base_headers(),
        Duration::from_secs(20),
        2,
        cancel,
        true,
    )?;
    let bytes = resp
        .bytes()
        .map_err(|e| ApiError::Transport(format!("Failed reading benchmark {benchmark_id}: {e}")))?;
    let now = chrono::Utc::now().timestamp();
    parse_benchmark_progress_bytes(benchmark_id, &bytes, now, clean_sid).map_err(ApiError::Parse)
}

/// Parse `/webapp-backend/benchmarks/benchmark-list` JSON bytes, tolerating explicit `null`
/// fields (e.g. `"description": null`, `"author": null`, `"scenarios": null`) and skipping any
/// malformed individual entries instead of aborting the whole catalog.
pub fn parse_kovaaks_catalog_bytes(bytes: &[u8]) -> Result<Vec<KovaaksCatalogBenchmark>, String> {
    let root: Value =
        serde_json::from_slice(bytes).map_err(|e| format!("Invalid benchmark catalog JSON: {e}"))?;
    let raw_list = if let Some(arr) = root.get("benchmarks").and_then(Value::as_array) {
        arr.as_slice()
    } else if let Some(arr) = root.as_array() {
        arr.as_slice()
    } else {
        return Err("Benchmark catalog JSON missing 'benchmarks' array".to_string());
    };

    let mut items = Vec::with_capacity(raw_list.len());
    let mut skipped = 0usize;
    for raw in raw_list {
        match serde_json::from_value::<KovaaksCatalogBenchmark>(raw.clone()) {
            Ok(b) if b.id > 0 && !b.name.trim().is_empty() => items.push(b),
            Ok(_) => {}
            Err(_) => {
                skipped += 1;
            }
        }
    }
    if skipped > 0 {
        log::debug!("Skipped {skipped} malformed benchmark catalog entries");
    }
    items.sort_by(|a, b| b.play_count.cmp(&a.play_count).then_with(|| a.name.cmp(&b.name)));
    Ok(items)
}

/// Fetch the public catalog of KovaaK's benchmarks (`/webapp-backend/benchmarks/benchmark-list`).
pub fn kovaaks_fetch_benchmark_catalog(
    client: &Client,
    cancel: &AtomicBool,
) -> Result<Vec<KovaaksCatalogBenchmark>, ApiError> {
    let url = "https://kovaaks.com/webapp-backend/benchmarks/benchmark-list";
    let resp = api_request_with_retry_priority(
        client,
        reqwest::Method::GET,
        url,
        &[],
        &kovaaks_base_headers(),
        Duration::from_secs(25),
        2,
        cancel,
        true,
    )?;
    let bytes = resp
        .bytes()
        .map_err(|e| ApiError::Transport(format!("Failed reading benchmark catalog: {e}")))?;
    parse_kovaaks_catalog_bytes(&bytes).map_err(ApiError::Parse)
}

/// Live-load all public KovaaK's `ProfileBenchmark` definitions (~151 visible benchmarks) from
/// `evxl.app`'s static SvelteKit immutable chunks without calling `api.evxl.app`.
///
/// Discovers the content-hashed chunk URL dynamically from `https://evxl.app/benchmark-builder`
/// (with fallback to `https://evxl.app/`) so it stays resilient across `evxl.app` redeploys.
pub fn evxl_fetch_benchmark_catalog(
    client: &Client,
    cancel: &AtomicBool,
) -> Result<Vec<ProfileBenchmark>, ApiError> {
    evxl_fetch_benchmark_catalog_from_origin(client, "https://evxl.app", cancel)
}

fn evxl_fetch_benchmark_catalog_from_origin(
    client: &Client,
    base_origin: &str,
    cancel: &AtomicBool,
) -> Result<Vec<ProfileBenchmark>, ApiError> {
    let origin = base_origin.trim_end_matches('/');
    let evxl_headers = vec![
        ("Referer", format!("{origin}/")),
        ("Accept", "text/html,application/javascript,*/*;q=0.8".to_string()),
    ];

    let mut page_html = None;
    let mut link_header_urls: Vec<String> = Vec::new();
    let builder_url = format!("{origin}/benchmark-builder");
    let root_url = format!("{origin}/");
    let mut page_url = builder_url.as_str();
    for url in [builder_url.as_str(), root_url.as_str()] {
        if is_cancelled(cancel) {
            return Err(ApiError::Cancelled);
        }
        match api_request_with_retry_priority(
            client,
            reqwest::Method::GET,
            url,
            &[],
            &evxl_headers,
            Duration::from_secs(20),
            1,
            cancel,
            true,
        ) {
            Ok(resp) => {
                let mut hdr_links = Vec::new();
                for val in resp.headers().get_all(reqwest::header::LINK) {
                    if let Ok(s) = val.to_str() {
                        hdr_links.extend(extract_evxl_link_header_urls(s, url));
                    }
                }
                if let Ok(text) = resp.text()
                    && (text.contains("_app/immutable/") || !hdr_links.is_empty())
                {
                    page_html = Some(text);
                    link_header_urls = hdr_links;
                    page_url = url;
                    break;
                }
            }
            Err(ApiError::Cancelled) => return Err(ApiError::Cancelled),
            Err(err) => {
                log::debug!("evxl page fetch failed for {url}: {err}");
            }
        }
    }

    let html = page_html.ok_or_else(|| {
        ApiError::Transport(
            "Could not load evxl.app page assets (site unreachable or challenge-gated)".to_string(),
        )
    })?;

    let mut initial_assets = extract_evxl_asset_urls(&html, page_url);
    for u in link_header_urls {
        if !initial_assets.contains(&u) {
            initial_assets.push(u);
        }
    }
    if initial_assets.is_empty() {
        return Err(ApiError::Parse(
            "No SvelteKit chunk links found on evxl.app".to_string(),
        ));
    }

    let mut priority_node_ids = extract_evxl_priority_node_ids(&html);
    let mut entry_urls: Vec<String> = Vec::new();
    let mut discovered_nodes: Vec<String> = Vec::new();
    let mut seen_nodes: HashSet<String> = HashSet::new();
    let mut direct_chunk_queue: std::collections::VecDeque<String> =
        std::collections::VecDeque::new();
    let mut fallback_chunk_queue: std::collections::VecDeque<String> =
        std::collections::VecDeque::new();
    let mut seen_chunks: HashSet<String> = HashSet::new();

    for url in initial_assets {
        if url.contains("/entry/") {
            if url.contains("/entry/app.") {
                entry_urls.insert(0, url);
            } else {
                entry_urls.push(url);
            }
        } else if url.contains("/nodes/") && seen_nodes.insert(url.clone()) {
            discovered_nodes.push(url);
        } else if url.contains("/chunks/") && seen_chunks.insert(url.clone()) {
            fallback_chunk_queue.push_back(url);
        }
    }

    // 1. Traverse SvelteKit's `entry/app.*.js` manifest whenever the target route node wasn't
    //    already surfaced via HTTP `Link` preload headers.
    let have_priority_node = priority_node_ids.first().is_some_and(|&top_id| {
        discovered_nodes
            .iter()
            .any(|u| parse_evxl_node_id_from_url(u) == Some(top_id))
    });
    if !have_priority_node {
        for entry_url in entry_urls.into_iter().take(2) {
            if is_cancelled(cancel) {
                return Err(ApiError::Cancelled);
            }
            let Ok(resp) = api_request_with_retry_priority(
                client,
                reqwest::Method::GET,
                &entry_url,
                &[],
                &evxl_headers,
                Duration::from_secs(15),
                1,
                cancel,
                true,
            ) else {
                continue;
            };
            let Ok(js) = resp.text() else {
                continue;
            };
            if let Ok(profiles) = extract_evxl_benchmarks_from_chunk(&js)
                && profiles.len() >= 5
            {
                return Ok(profiles);
            }
            let mut route_ids = extract_evxl_priority_node_ids(&js);
            for id in priority_node_ids {
                if !route_ids.contains(&id) {
                    route_ids.push(id);
                }
            }
            priority_node_ids = route_ids;

            for child in extract_evxl_asset_urls(&js, &entry_url) {
                if child.contains("/nodes/") && seen_nodes.insert(child.clone()) {
                    discovered_nodes.push(child);
                } else if child.contains("/chunks/") && seen_chunks.insert(child.clone()) {
                    fallback_chunk_queue.push_back(child);
                }
            }
        }
    }

    // Order discovered route nodes so `/benchmark-builder` and `/benchmarks/*` nodes go first.
    discovered_nodes.sort_by_key(|url| {
        let rank = parse_evxl_node_id_from_url(url)
            .and_then(|id| priority_node_ids.iter().position(|&p| p == id))
            .unwrap_or(usize::MAX);
        (rank, url.clone())
    });

    let mut inspected_chunks = 0usize;
    let max_chunk_fetches = 80usize;

    let scan_chunk_queue = |queue: &mut std::collections::VecDeque<String>,
                            seen: &mut HashSet<String>,
                            inspected: &mut usize,
                            follow_children: bool|
     -> Result<Option<Vec<ProfileBenchmark>>, ApiError> {
        while let Some(chunk_url) = queue.pop_front() {
            if *inspected >= max_chunk_fetches {
                break;
            }
            if is_cancelled(cancel) {
                return Err(ApiError::Cancelled);
            }
            *inspected += 1;
            let Ok(resp) = api_request_with_retry_priority(
                client,
                reqwest::Method::GET,
                &chunk_url,
                &[],
                &evxl_headers,
                Duration::from_secs(20),
                1,
                cancel,
                true,
            ) else {
                continue;
            };
            let Ok(js) = resp.text() else {
                continue;
            };
            if let Ok(profiles) = extract_evxl_benchmarks_from_chunk(&js)
                && profiles.len() >= 5
            {
                log::info!(
                    "Loaded {} KovaaK's benchmarks live from evxl.app ({chunk_url})",
                    profiles.len()
                );
                return Ok(Some(profiles));
            }
            if follow_children {
                for child in extract_evxl_asset_urls(&js, &chunk_url) {
                    if child.contains("/chunks/") && seen.insert(child.clone()) {
                        queue.push_back(child);
                    }
                }
            }
        }
        Ok(None)
    };

    // 2. Inspect prioritized route nodes one by one; after each node, immediately scan its
    //    directly imported chunks so we hit the KovaaK's benchmarks bundle on the very first node!
    let mut node_seen_chunks: HashSet<String> = HashSet::new();
    for node_url in discovered_nodes.into_iter().take(6) {
        if is_cancelled(cancel) {
            return Err(ApiError::Cancelled);
        }
        let Ok(resp) = api_request_with_retry_priority(
            client,
            reqwest::Method::GET,
            &node_url,
            &[],
            &evxl_headers,
            Duration::from_secs(15),
            1,
            cancel,
            true,
        ) else {
            continue;
        };
        let Ok(js) = resp.text() else {
            continue;
        };
        if let Ok(profiles) = extract_evxl_benchmarks_from_chunk(&js)
            && profiles.len() >= 5
        {
            return Ok(profiles);
        }
        // Vite/Rollup emits Svelte runtime imports first and page-specific data chunks last,
        // so reverse-enqueueing checks the benchmarks bundle in just a handful of requests.
        for child in extract_evxl_asset_urls(&js, &node_url).into_iter().rev() {
            if child.contains("/chunks/") && node_seen_chunks.insert(child.clone()) {
                direct_chunk_queue.push_back(child);
            }
        }
        if let Some(found) = scan_chunk_queue(
            &mut direct_chunk_queue,
            &mut node_seen_chunks,
            &mut inspected_chunks,
            true,
        )? {
            return Ok(found);
        }
    }

    // 3. Fallback: scan remaining chunks referenced in `entry/app.*.js`.
    fallback_chunk_queue.retain(|u| !node_seen_chunks.contains(u));
    if let Some(found) = scan_chunk_queue(
        &mut fallback_chunk_queue,
        &mut node_seen_chunks,
        &mut inspected_chunks,
        false,
    )? {
        return Ok(found);
    }

    Err(ApiError::Parse(
        "Could not locate KovaaK's benchmark definitions in evxl.app chunks".to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::tests::{MockHttpServer, test_http_client};

    #[test]
    fn private_friends_list_probe_and_global_fallback() {
        let client = test_http_client();
        let cancel = AtomicBool::new(false);
        let private_body = r#"{"error":"Private Friends List"}"#.to_string();

        let private = MockHttpServer::start(vec![(412, vec![], private_body.clone())]);
        let base = format!("{}/webapp-backend", private.url);
        assert!(
            !kovaaks_probe_friends_list_access_from_base(&client, &base, "tok", "103262", &cancel)
                .unwrap()
        );

        let public = MockHttpServer::start(vec![(200, vec![], r#"{"data":[]}"#.to_string())]);
        let base = format!("{}/webapp-backend", public.url);
        assert!(
            kovaaks_probe_friends_list_access_from_base(&client, &base, "tok", "103262", &cancel)
                .unwrap()
        );

        let global = r#"{"total":1,"data":[
            {"rank":95640,"score":260,"webappUsername":"koxx12","steamAccountName":"koxx12","attributes":{"epoch":1797888890005}},
            {"rank":12,"score":99,"webappUsername":"koxx12alt","steamAccountName":"koxx12alt","attributes":{"epoch":1797888890005}}
        ]}"#;
        let server = MockHttpServer::start(vec![
            (412, vec![], private_body),
            (200, vec![], global.to_string()),
        ]);
        let base = format!("{}/webapp-backend", server.url);
        let (user, friends, epoch) = fetch_scores_with_epoch_from_base(
            &client,
            &base,
            "tok",
            "koxx12",
            "103262",
            Duration::from_secs(5),
            2,
            &cancel,
            false,
            true,
        )
        .unwrap();
        assert_eq!(user.unwrap().rank, 95640);
        assert!(friends.is_empty());
        assert!(epoch.is_some());
        let reqs = server.requests();
        assert_eq!(reqs.len(), 2);
        assert!(reqs[0].starts_with("GET /webapp-backend/leaderboard/scores/friends?"));
        assert!(reqs[1].starts_with("GET /webapp-backend/leaderboard/scores/global?"));
        assert!(reqs[1].contains("usernameSearch=koxx12"));

        let direct = MockHttpServer::start(vec![(200, vec![], global.to_string())]);
        let base = format!("{}/webapp-backend", direct.url);
        let (user, friends, _) = fetch_scores_with_epoch_from_base(
            &client,
            &base,
            "tok",
            "koxx12",
            "103262",
            Duration::from_secs(5),
            2,
            &cancel,
            false,
            false,
        )
        .unwrap();
        assert_eq!(user.unwrap().rank, 95640);
        assert!(friends.is_empty());
        assert_eq!(direct.requests().len(), 1);
    }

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

    #[test]
    fn evxl_fetch_traverses_sveltekit_entry_app_to_route_node_and_chunk() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");

        let chunk_payload = r##"const o=JSON.parse(`[{"benchmarkName":"Bench 1","rankCalculation":"vt-energy","abbreviation":"B1","color":"#02A2DA","difficulties":[{"difficultyName":"Main","kovaaksBenchmarkId":101}]},{"benchmarkName":"Bench 2","rankCalculation":"basic","abbreviation":"B2","color":"#FF0000","difficulties":[{"difficultyName":"Main","kovaaksBenchmarkId":102}]},{"benchmarkName":"Bench 3","rankCalculation":"basic","abbreviation":"B3","color":"#00FF00","difficulties":[{"difficultyName":"Main","kovaaksBenchmarkId":103}]},{"benchmarkName":"Bench 4","rankCalculation":"basic","abbreviation":"B4","color":"#0000FF","difficulties":[{"difficultyName":"Main","kovaaksBenchmarkId":104}]},{"benchmarkName":"Bench 5","rankCalculation":"basic","abbreviation":"B5","color":"#FFFF00","difficulties":[{"difficultyName":"Main","kovaaksBenchmarkId":105}]}]`);export{o as c};"##;

        let html_body = r##"<!doctype html><html><body><script>
            Promise.all([
                import("./_app/immutable/entry/start.abc.js"),
                import("./_app/immutable/entry/app.xyz.js")
            ]).then(([kit, app]) => {
                kit.start(app, el, { node_ids: [0, 8] });
            });
        </script></body></html>"##;

        let app_body = r#"const n=[()=>import("../nodes/0.zero.js"),()=>import("../nodes/8.bldr.js")];const d={"/benchmark-builder":[8]};"#;
        let node8_body = r#"import"../chunks/other.js";import{c as b}from"../chunks/benchdata.js";"#;
        let other_body = "export const x = 1;";

        let server = std::thread::spawn(move || {
            for _ in 0..8 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (status, ctype, body) = match path {
                    "/benchmark-builder" => ("200 OK", "text/html", html_body),
                    "/_app/immutable/entry/app.xyz.js" => ("200 OK", "application/javascript", app_body),
                    "/_app/immutable/entry/start.abc.js" => ("200 OK", "application/javascript", other_body),
                    "/_app/immutable/nodes/8.bldr.js" => ("200 OK", "application/javascript", node8_body),
                    "/_app/immutable/chunks/other.js" => ("200 OK", "application/javascript", other_body),
                    "/_app/immutable/chunks/benchdata.js" => ("200 OK", "application/javascript", chunk_payload),
                    _ => ("404 Not Found", "text/plain", "not found"),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                if path == "/_app/immutable/chunks/benchdata.js" {
                    break;
                }
            }
        });

        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .build()
            .unwrap();
        let cancel = AtomicBool::new(false);
        let profiles =
            evxl_fetch_benchmark_catalog_from_origin(&client, &origin, &cancel).unwrap();
        let _ = server.join();
        assert_eq!(profiles.len(), 5);
        assert_eq!(profiles[0].benchmark_name, "Bench 1");
        assert!(profiles.iter().all(|p| p.is_evxl_catalog));
    }

    #[test]
    fn parses_kovaaks_catalog_bytes_with_null_fields_and_scenarios() {
        let raw = br#"{
            "benchmarks": [
                {
                    "id": 460,
                    "name": "VT S5 Advanced",
                    "description": null,
                    "author": null,
                    "playCount": null,
                    "algorithm": null,
                    "scenarios": ["1w4ts reload", null, "Smoothbot Voltaic"]
                },
                {
                    "id": 459,
                    "name": "VT S5 Novice",
                    "description": "Novice pack",
                    "author": "Voltaic",
                    "playCount": 120000,
                    "algorithm": "vt-energy",
                    "scenarios": null
                }
            ]
        }"#;
        let parsed = parse_kovaaks_catalog_bytes(raw).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].id, 459);
        assert!(parsed[0].scenarios.is_empty());
        assert_eq!(parsed[1].id, 460);
        assert_eq!(parsed[1].description, "");
        assert_eq!(parsed[1].author, "");
        assert_eq!(parsed[1].play_count, 0);
        assert_eq!(parsed[1].scenarios, vec!["1w4ts reload", "Smoothbot Voltaic"]);
    }

    #[test]
    #[ignore = "hits live https://kovaaks.com benchmark-list over the network"]
    fn live_kovaaks_catalog_fetch() {
        let client = build_http_client().unwrap();
        let cancel = AtomicBool::new(false);
        let items = kovaaks_fetch_benchmark_catalog(&client, &cancel).unwrap();
        eprintln!("Fetched {} live KovaaK's catalog benchmarks", items.len());
        assert!(items.len() >= 100, "expected 100+ catalog benchmarks, got {}", items.len());
    }

    #[test]
    #[ignore = "hits live https://evxl.app over the network"]
    fn live_evxl_catalog_fetch() {
        let client = build_http_client().unwrap();
        let cancel = AtomicBool::new(false);
        let profiles = evxl_fetch_benchmark_catalog(&client, &cancel).unwrap();
        eprintln!("Fetched {} live KovaaK's benchmarks from evxl.app", profiles.len());
        assert!(profiles.len() >= 100, "expected 100+ evxl benchmarks, got {}", profiles.len());
        assert!(profiles.iter().any(|p| p.benchmark_name.contains("Voltaic")));
    }
}
