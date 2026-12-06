#!/usr/bin/env python3
import json
import time
import concurrent.futures
import logging
import os
import sys
import gzip
import datetime
import argparse
import tempfile
from pathlib import Path

import requests

# Add parent directory to path for module imports
sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from kovaaks.api import API_FETCH_WORKERS, api_request_with_retry, get_accurate_entry_count
from kovaaks.data_processing import safe_int

# Configure logging
logging.basicConfig(level=logging.INFO, format='%(asctime)s [%(levelname)s] %(message)s')
logger = logging.getLogger("fetch_scenarios")

DEFAULT_OUTPUT_DIR = Path(__file__).resolve().parent.parent / "data"
MAX_HISTORY = 168
SHARD_BATCH_SIZE = 200
SHARD_PROGRESS_INTERVAL = 500


def _apply_accurate_count(item, accurate_count, existing_scenarios=None):
    """Apply an accurate global entry count to a scenario record with safe fallback."""
    if accurate_count is None and existing_scenarios:
        old_item = existing_scenarios.get(item.get("leaderboardId"))
        if old_item:
            accurate_count = safe_int(old_item.get("counts", {}).get("entries", 0))
    if accurate_count is None:
        accurate_count = 0
    if "counts" not in item or not isinstance(item["counts"], dict):
        item["counts"] = {}
    item["counts"]["entries"] = accurate_count
    if (
        "scenario" in item
        and isinstance(item["scenario"], dict)
        and isinstance(item["scenario"].get("counts"), dict)
    ):
        item["scenario"]["counts"]["entries"] = accurate_count
    return item


def discover_scenarios(pages_limit=0, entries_limit=100):
    """Paginate /scenario/popular using original API counts without per-scenario lookups."""
    url = "https://kovaaks.com/webapp-backend/scenario/popular"
    all_data = []
    page = 0
    session = requests.Session()
    try:
        while True:
            if pages_limit > 0 and page >= pages_limit:
                logger.info(f"Reached page limit of {pages_limit}")
                break

            logger.info(f"Discovering page {page}")
            params = {"page": page, "max": 100}
            try:
                resp = api_request_with_retry("get", url, params=params, session=session)
                if resp is None:
                    raise RuntimeError("request returned no response")
                data = resp.json()
            except Exception as e:
                logger.error(f"Failed to fetch page {page}: {e}")
                raise RuntimeError(f"Failed to fetch scenario page {page}") from e

            items = data.get("data", [])
            if not items:
                break

            # Evaluate pagination stopping condition on the original inflated counts.
            max_on_page = max(
                (safe_int(it.get("counts", {}).get("entries", 0)) for it in items),
                default=0,
            )
            should_stop = max_on_page < entries_limit

            all_data.extend(items)

            if should_stop:
                logger.info(f"Stopping at page {page} - max entries {max_on_page} < {entries_limit}")
                break

            total = safe_int(data.get("total", 0))
            page += 1
            if len(all_data) >= total:
                break

            time.sleep(0.1)
    finally:
        session.close()

    logger.info(f"Discovered {len(all_data)} total scenarios")
    return all_data


def count_scenarios_shard(scenarios, shard_index, shard_count):
    """Fetch accurate entry counts for one round-robin shard of discovered scenarios."""
    if shard_count < 1:
        raise ValueError("shard_count must be at least 1")
    if not (0 <= shard_index < shard_count):
        raise ValueError(f"shard_index {shard_index} out of range for shard_count {shard_count}")

    shard_lids = []
    seen = set()
    for idx, item in enumerate(scenarios):
        if idx % shard_count != shard_index:
            continue
        lid = item.get("leaderboardId")
        if lid and str(lid) not in seen:
            seen.add(str(lid))
            shard_lids.append(lid)

    total = len(shard_lids)
    logger.info(
        "Shard %d/%d: fetching accurate entry counts for %d scenarios",
        shard_index, shard_count, total,
    )

    counts = {}
    if total == 0:
        return {"shard_index": shard_index, "shard_count": shard_count, "counts": counts}

    session = requests.Session()
    adapter = requests.adapters.HTTPAdapter(
        pool_connections=API_FETCH_WORKERS, pool_maxsize=API_FETCH_WORKERS
    )
    session.mount("https://", adapter)
    session.mount("http://", adapter)

    start_time = time.monotonic()
    completed = 0
    executor = concurrent.futures.ThreadPoolExecutor(max_workers=API_FETCH_WORKERS)
    try:
        for batch_start in range(0, total, SHARD_BATCH_SIZE):
            batch = shard_lids[batch_start:batch_start + SHARD_BATCH_SIZE]
            future_to_lid = {
                executor.submit(get_accurate_entry_count, lid, session): lid
                for lid in batch
            }
            for future in concurrent.futures.as_completed(future_to_lid):
                lid = future_to_lid[future]
                counts[str(lid)] = future.result()
                completed += 1
                if completed % SHARD_PROGRESS_INTERVAL == 0 or completed == total:
                    elapsed = max(time.monotonic() - start_time, 0.001)
                    rate = completed / elapsed
                    eta_min = (total - completed) / rate / 60.0 if rate > 0 else 0.0
                    logger.info(
                        "Shard %d/%d: %d/%d (%.2f req/s, ETA %.1fm)",
                        shard_index, shard_count, completed, total, rate, eta_min,
                    )
    finally:
        executor.shutdown(wait=False, cancel_futures=True)
        session.close()

    return {"shard_index": shard_index, "shard_count": shard_count, "counts": counts}


def load_discovered_scenarios(path):
    """Load and validate the discovered scenarios list from gzipped JSON."""
    path = Path(path)
    with gzip.open(path, "rt", encoding="utf-8") as stream:
        data = json.load(stream)
    if (
        not isinstance(data, list)
        or not data
        or any(not isinstance(item, dict) for item in data)
        or not any(item.get("leaderboardId") for item in data)
    ):
        raise ValueError(f"Invalid discovered scenario dataset: {path}")
    return data


def load_shard_counts(shards_dir, shard_count):
    """Load and validate all shard count files 0..shard_count-1."""
    if shard_count < 1:
        raise ValueError("shard_count must be at least 1")
    shards_dir = Path(shards_dir)
    combined = {}
    for shard_index in range(shard_count):
        shard_path = shards_dir / f"shard-{shard_index}.json.gz"
        if not shard_path.exists():
            raise FileNotFoundError(f"Missing shard file: {shard_path}")
        with gzip.open(shard_path, "rt", encoding="utf-8") as stream:
            payload = json.load(stream)
        if (
            not isinstance(payload, dict)
            or payload.get("shard_index") != shard_index
            or payload.get("shard_count") != shard_count
            or not isinstance(payload.get("counts"), dict)
        ):
            raise ValueError(f"Invalid shard payload: {shard_path}")
        for key, value in payload["counts"].items():
            if not isinstance(key, str):
                raise ValueError(f"Invalid shard count key in {shard_path}")
            if value is not None and (isinstance(value, bool) or not isinstance(value, int) or value < 0):
                raise ValueError(f"Invalid shard count value for {key} in {shard_path}: {value!r}")
            combined[key] = value
    return combined


def merge_sharded_datasets(discovered_path, shards_dir, shard_count, output_dir=DEFAULT_OUTPUT_DIR, now=None):
    """Apply sharded accurate counts onto discovered scenarios and update release datasets."""
    output_dir = Path(output_dir)
    scenarios_path = output_dir / "scenarios.json.gz"
    history_path = output_dir / "scenarios_history.json.gz"

    # Validate existing release pair before mutating anything.
    existing_scenarios = load_scenarios(scenarios_path)
    history_data = load_history(history_path)

    discovered = load_discovered_scenarios(discovered_path)
    shard_counts = load_shard_counts(shards_dir, shard_count)

    missing_lids = [
        str(item["leaderboardId"])
        for item in discovered
        if item.get("leaderboardId") and str(item["leaderboardId"]) not in shard_counts
    ]
    if missing_lids:
        raise ValueError(
            f"Shards are missing accurate counts for {len(missing_lids)} discovered scenarios "
            f"(first: {missing_lids[0]})"
        )

    updated_scenarios = []
    for item in discovered:
        lid = item.get("leaderboardId")
        if not lid:
            continue
        _apply_accurate_count(item, shard_counts[str(lid)], existing_scenarios)
        updated_scenarios.append(item)

    if not updated_scenarios:
        raise RuntimeError("No scenarios merged; refusing to publish stale or empty datasets")

    merged_list = merge_scenarios(existing_scenarios, updated_scenarios)
    history_data = update_history(history_data, merged_list, now=now)

    scenarios_changed = write_gzip_json(scenarios_path, merged_list)
    logger.info("Merged %s total scenarios into %s (changed=%s)", len(merged_list), scenarios_path, scenarios_changed)
    history_changed = write_gzip_json(history_path, history_data)
    logger.info("Saved compressed history to %s (changed=%s)", history_path, history_changed)
    return scenarios_changed or history_changed


def fetch_all_scenarios(pages_limit=0, entries_limit=100, existing_scenarios=None):
    url = "https://kovaaks.com/webapp-backend/scenario/popular"
    all_data = []
    page = 0
    session = requests.Session()
    
    # Increase connection pool size to match max_workers in ThreadPoolExecutor
    adapter = requests.adapters.HTTPAdapter(
        pool_connections=API_FETCH_WORKERS, pool_maxsize=API_FETCH_WORKERS)
    session.mount("https://", adapter)
    session.mount("http://", adapter)
    
    # Single executor for the entire fetch (perf: was per-page before)
    executor = concurrent.futures.ThreadPoolExecutor(max_workers=API_FETCH_WORKERS)
    try:
        while True:
            if pages_limit > 0 and page >= pages_limit:
                logger.info(f"Reached page limit of {pages_limit}")
                break

            logger.info(f"Fetching page {page}")
            params = {"page": page, "max": 100}
            try:
                resp = api_request_with_retry("get", url, params=params, session=session)
                if resp is None:
                    raise RuntimeError("request returned no response")
                data = resp.json()
            except Exception as e:
                logger.error(f"Failed to fetch page {page}: {e}")
                raise RuntimeError(f"Failed to fetch scenario page {page}") from e
                
            items = data.get("data", [])
            if not items:
                break

            # Check if we should stop based on the original API counts (before accurate overwrite)
            max_on_page = max(
                (safe_int(it.get("counts", {}).get("entries", 0)) for it in items),
                default=0,
            )
            should_stop = max_on_page < entries_limit

            # Fetch accurate entry counts in parallel for the current page
            future_to_item = {
                executor.submit(get_accurate_entry_count, it.get("leaderboardId"), session): it
                for it in items
            }
            for future in concurrent.futures.as_completed(future_to_item):
                item = future_to_item[future]
                _apply_accurate_count(item, future.result(), existing_scenarios)

            all_data.extend(items)
            
            if should_stop:
                logger.info(f"Stopping at page {page} - max entries {max_on_page} < {entries_limit}")
                break

            total = safe_int(data.get("total", 0))
            page += 1
            if len(all_data) >= total:
                break
            
            # Respectful delay
            time.sleep(0.2)
    finally:
        executor.shutdown(wait=False, cancel_futures=True)
        session.close()

    logger.info(f"Fetched {len(all_data)} total scenarios")
    return all_data


def load_scenarios(path):
    """Load scenario data, aborting on unreadable or malformed existing files."""
    path = Path(path)
    if not path.exists():
        return {}
    # Load existing scenarios if file exists
    with gzip.open(path, "rt", encoding="utf-8") as stream:
        data = json.load(stream)
    if not isinstance(data, list) or any(
        not isinstance(item, dict) or not isinstance(item.get("counts", {}), dict)
        for item in data
    ):
        raise ValueError(f"Invalid scenario dataset: {path}")
    # Use leaderboardId as key for deduplication
    existing = {item["leaderboardId"]: item for item in data if item.get("leaderboardId")}
    logger.info("Loaded %s existing scenarios from %s", len(existing), path)
    return existing


def load_history(path):
    """Load history before modifying either output, preserving corrupt sources."""
    path = Path(path)
    if not path.exists():
        return {"timestamps": [], "history": {}}
    with gzip.open(path, "rt", encoding="utf-8") as stream:
        data = json.load(stream)
    if (
        not isinstance(data, dict)
        or not isinstance(data.get("timestamps"), list)
        or not all(isinstance(stamp, str) for stamp in data["timestamps"])
        or not isinstance(data.get("history"), dict)
        or any(
            not isinstance(counts, list) or len(counts) > len(data["timestamps"])
            for counts in data["history"].values()
        )
    ):
        raise ValueError(f"Invalid history dataset: {path}")
    for stamp in data["timestamps"]:
        try:
            datetime.datetime.fromisoformat(stamp.replace("Z", "+00:00"))
        except ValueError as exc:
            raise ValueError(f"Invalid history timestamp in {path}: {stamp}") from exc
    logger.info("Loaded history with %s timestamps", len(data["timestamps"]))
    return data


def merge_scenarios(existing_scenarios, new_scenarios):
    """Merge fetched scenarios with retained data and produce a stable ordering."""
    # Merge new into existing (new overwrites old for same leaderboardId)
    merged = dict(existing_scenarios)
    for scenario in new_scenarios:
        leaderboard_id = scenario.get("leaderboardId")
        if leaderboard_id:
            merged[leaderboard_id] = scenario
    # Convert back to list and clean up
    # Sort by entries count descending; equal counts have a stable ID order.
    return sorted(
        merged.values(),
        key=lambda item: (-safe_int(item.get("counts", {}).get("entries")), str(item["leaderboardId"])),
    )


def update_history(history_data, scenarios, now=None):
    """Update the current hourly sample and retain the last seven days of history."""
    # --- History Tracking ---
    # Add current timestamp
    now = now or datetime.datetime.now(datetime.timezone.utc)
    if now.tzinfo is not None:
        now = now.astimezone(datetime.timezone.utc).replace(tzinfo=None)
    timestamps = list(history_data["timestamps"])
    current_history = {lid: list(counts) for lid, counts in history_data["history"].items()}
    replace_latest = False
    if timestamps:
        try:
            last_dt = datetime.datetime.fromisoformat(timestamps[-1].replace("Z", "+00:00"))
            if last_dt.tzinfo is not None:
                last_dt = last_dt.astimezone(datetime.timezone.utc).replace(tzinfo=None)
            replace_latest = 0 <= (now - last_dt).total_seconds() < 3600
        except ValueError:
            pass

    if not replace_latest:
        timestamps.append(now.isoformat())
    # Ensure all existing LIDs also get a value (None if not in current fetch)
    for counts in current_history.values():
        counts.extend([None] * (len(timestamps) - len(counts)))

    # Update history for all merged scenarios
    for scenario in scenarios:
        lid = str(scenario["leaderboardId"])
        if lid not in current_history:
            # Initialize with nulls for past timestamps to keep alignment
            current_history[lid] = [None] * len(timestamps)
        current_history[lid][-1] = safe_int(scenario.get("counts", {}).get("entries"))

    # Prune to last 168 records (7 days if 1 point per hour)
    return {
        "timestamps": timestamps[-MAX_HISTORY:],
        "history": {lid: counts[-MAX_HISTORY:] for lid, counts in current_history.items()},
    }


def write_gzip_json(path, data):
    """Atomically write deterministic compressed JSON unless its content is unchanged."""
    path = Path(path)
    serialized = json.dumps(data, separators=(",", ":"), sort_keys=True).encode("utf-8")
    if path.exists():
        # Do not rewrite files whose logical content did not change.
        with gzip.open(path, "rt", encoding="utf-8") as stream:
            if json.load(stream) == data:
                return False
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary_path = None
    try:
        with tempfile.NamedTemporaryFile(
            dir=path.parent, prefix=f".{path.name}.{os.getpid()}.", suffix=".tmp", delete=False
        ) as stream:
            temporary_path = Path(stream.name)
            # Suppress temporary filenames and timestamps in the gzip header.
            with gzip.GzipFile(filename="", mode="wb", fileobj=stream, mtime=0) as compressed:
                compressed.write(serialized)
        os.replace(temporary_path, path)
    finally:
        if temporary_path is not None:
            temporary_path.unlink(missing_ok=True)
    return True


def generate_datasets(output_dir=DEFAULT_OUTPUT_DIR, pages_limit=0, entries_limit=1000, now=None):
    """Fetch and merge release datasets, retaining prior history in output_dir."""
    output_dir = Path(output_dir)
    scenarios_path = output_dir / "scenarios.json.gz"
    history_path = output_dir / "scenarios_history.json.gz"
    # Validate both existing files before fetching or writing either output.
    existing_scenarios = load_scenarios(scenarios_path)
    history_data = load_history(history_path)

    # Fetch new scenarios
    new_scenarios = fetch_all_scenarios(
        pages_limit=pages_limit, entries_limit=entries_limit, existing_scenarios=existing_scenarios
    )
    if not new_scenarios or not any(item.get("leaderboardId") for item in new_scenarios):
        raise RuntimeError("No scenarios fetched; refusing to publish stale or empty datasets")
    merged_list = merge_scenarios(existing_scenarios, new_scenarios)
    history_data = update_history(history_data, merged_list, now=now)

    scenarios_changed = write_gzip_json(scenarios_path, merged_list)
    logger.info("Merged %s total scenarios into %s (changed=%s)", len(merged_list), scenarios_path, scenarios_changed)
    # Save compressed history
    history_changed = write_gzip_json(history_path, history_data)
    logger.info("Saved compressed history to %s (changed=%s)", history_path, history_changed)
    return scenarios_changed or history_changed


def _main_discover(argv):
    parser = argparse.ArgumentParser(
        prog="fetch_scenarios.py discover",
        description="Discover KovaaKs scenarios via /scenario/popular without counting leaderboards.",
    )
    parser.add_argument("--pages", type=int, default=0, help="Number of pages to fetch (0 for all)")
    parser.add_argument("--min-entries", type=int, default=10, help="Stop discovering when max entries on a page falls below this")
    parser.add_argument("--output", type=Path, required=True, help="Output gzipped JSON path for discovered scenarios")
    args = parser.parse_args(argv)
    if args.pages < 0 or args.min_entries < 0:
        parser.error("--pages and --min-entries must be nonnegative")
    try:
        items = discover_scenarios(pages_limit=args.pages, entries_limit=args.min_entries)
        if not items or not any(item.get("leaderboardId") for item in items):
            raise RuntimeError("No scenarios discovered")
        write_gzip_json(args.output, items)
        logger.info("Wrote %d discovered scenarios to %s", len(items), args.output)
    except Exception as exc:
        logger.error("Error in discover stage: %s", exc)
        return 1
    return 0


def _main_count_shard(argv):
    parser = argparse.ArgumentParser(
        prog="fetch_scenarios.py count-shard",
        description="Fetch accurate leaderboard entry counts for one shard of discovered scenarios.",
    )
    parser.add_argument("--discovered", type=Path, required=True, help="Input discovered.json.gz path")
    parser.add_argument("--shard-index", type=int, required=True, help="Zero-based shard index")
    parser.add_argument("--shard-count", type=int, required=True, help="Total number of shards")
    parser.add_argument("--output", type=Path, required=True, help="Output gzipped JSON path for shard counts")
    args = parser.parse_args(argv)
    if args.shard_count < 1 or not (0 <= args.shard_index < args.shard_count):
        parser.error("--shard-index must satisfy 0 <= shard-index < shard-count")
    try:
        scenarios = load_discovered_scenarios(args.discovered)
        payload = count_scenarios_shard(scenarios, args.shard_index, args.shard_count)
        write_gzip_json(args.output, payload)
        logger.info("Wrote %d counts to %s", len(payload["counts"]), args.output)
    except Exception as exc:
        logger.error("Error in count-shard stage: %s", exc)
        return 1
    return 0


def _main_merge(argv):
    parser = argparse.ArgumentParser(
        prog="fetch_scenarios.py merge",
        description="Merge sharded accurate counts into release scenario and history datasets.",
    )
    parser.add_argument("--discovered", type=Path, required=True, help="Input discovered.json.gz path")
    parser.add_argument("--shards-dir", type=Path, required=True, help="Directory containing shard-0.json.gz .. shard-(N-1).json.gz")
    parser.add_argument("--shard-count", type=int, required=True, help="Total number of expected shards")
    parser.add_argument("--output-dir", type=Path, default=DEFAULT_OUTPUT_DIR, help="Writable dataset directory (default: %(default)s)")
    args = parser.parse_args(argv)
    if args.shard_count < 1:
        parser.error("--shard-count must be at least 1")
    try:
        merge_sharded_datasets(args.discovered, args.shards_dir, args.shard_count, output_dir=args.output_dir)
    except Exception as exc:
        logger.error("Error in merge stage: %s", exc)
        return 1
    return 0


def main(argv=None):
    """Command-line entry point; failed fetches never count as successful publication."""
    raw_argv = list(sys.argv[1:] if argv is None else argv)
    if raw_argv and raw_argv[0] == "discover":
        return _main_discover(raw_argv[1:])
    if raw_argv and raw_argv[0] == "count-shard":
        return _main_count_shard(raw_argv[1:])
    if raw_argv and raw_argv[0] == "merge":
        return _main_merge(raw_argv[1:])

    parser = argparse.ArgumentParser(description="Fetch KovaaKs scenarios and update release datasets.")
    parser.add_argument("--pages", type=int, default=0, help="Number of pages to fetch (0 for all)")
    parser.add_argument("--min-entries", type=int, default=1000, help="Stop fetching when max entries on a page falls below this")
    parser.add_argument("--output-dir", type=Path, default=DEFAULT_OUTPUT_DIR, help="Writable dataset directory (default: %(default)s)")
    args = parser.parse_args(raw_argv)
    if args.pages < 0 or args.min_entries < 0:
        parser.error("--pages and --min-entries must be nonnegative")
    try:
        generate_datasets(args.output_dir, pages_limit=args.pages, entries_limit=args.min_entries)
    except Exception as exc:
        logger.error("Error in fetch script: %s", exc)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
