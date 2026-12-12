"""Fetch or import PendulumFlow v3 Polymarket book updates and trades."""

import argparse
import time
import collections
from datetime import datetime
from decimal import Decimal
import json
from pathlib import Path
import sys
from urllib.parse import urlsplit

from project_capture import client_levels, fixed, make_event, write_dataset
from record_reader import write
from replay_segments import utc


def fetch_archive(source, market_ids, start, end, limit):
    import duckdb

    url = urlsplit(source)
    if "://" in source and (url.scheme != "https" or url.netloc != "dl.pendulumflow.com" or url.query
                            or url.fragment or not url.path.startswith("/v3/") or not url.path.endswith(".parquet")):
        raise ValueError("Choose a local PendulumFlow parquet file or an official HTTPS v3 shard")
    if "://" not in source:
        source = str(Path(source).resolve(strict=True))
    placeholders = ", ".join("from_hex(?)" for _ in market_ids)
    with duckdb.connect() as db:
        db.execute("SET TimeZone='UTC'")
        cursor = db.execute(f"""
            SELECT event_type, epoch_ns(timestamp_received) AS received_ns,
                   epoch_ns(timestamp) AS exchange_ns, sequence, hex(market) AS market,
                   hex(asset_id) AS asset_hex, bids, asks, price, size, side
            FROM read_parquet(?)
            WHERE market IN ({placeholders})
              AND timestamp_received >= ?::TIMESTAMPTZ AND timestamp_received < ?::TIMESTAMPTZ
            ORDER BY timestamp_received, sequence LIMIT ?
        """, [source, *market_ids, start, end, limit + 1])
        keys = [field[0] for field in cursor.description]
        rows = cursor.fetchall()
    if len(rows) > limit:
        raise ValueError("Row limit exceeded; retry with a narrower time window")
    return [dict(zip(keys, row)) for row in rows]


def audit_book(events):
    """Compare reconstructed depth with the next observed full snapshot on the receive clock."""
    sides = {"BUY": {}, "SELL": {}}
    baseline = False
    updates = 0
    baseline_at = None
    stats = collections.Counter()
    checks = []
    for event in events:
        kind = event["event_type"]
        if kind == "book":
            snapshot = {
                side: {Decimal(row["price"]): Decimal(row["size"]) for row in (event[key] or [])}
                for side, key in (("BUY", "bids"), ("SELL", "asks"))
            }
            if baseline:
                differing = {
                    side: sum(sides[side].get(p, 0) != levels.get(p, 0)
                              for p in sides[side].keys() | levels.keys())
                    for side, levels in snapshot.items()
                }
                stats["snapshot_matches" if not any(differing.values()) else "snapshot_mismatches"] += 1
                checks.append({"start_ns": baseline_at, "end_ns": clocks(event)[1], "applied_updates": updates,
                               "checkpoint_status": "MISMATCH" if any(differing.values()) else "MATCH",
                               "execution_continuity": "PARTIAL",
                               "differing_price_levels": differing})
            sides, baseline, updates = snapshot, True, 0
            baseline_at = clocks(event)[1]
        elif kind == "price_change":
            if not baseline:
                stats["updates_without_baseline"] += 1
                continue
            levels = sides.get(event["side"])
            if levels is None or event["price"] is None or event["size"] is None:
                stats["invalid_updates"] += 1
                baseline = False
                continue
            price, size = Decimal(event["price"]), Decimal(event["size"])
            if size > 0:
                levels[price] = size
            else:
                levels.pop(price, None)
            updates += 1
            stats["applied_updates"] += 1
        elif kind in ("tick_size_change", "market_resolved"):
            baseline = False
            stats["book_boundaries"] += 1
    return {"counts": dict(stats), "snapshot_checks": checks, "time_basis": "MERGED_RECORDER_RECEIPT_ORDER"}


def clocks(event):
    if "received_ns" in event:
        return event["exchange_ns"], event["received_ns"]
    return event["exchange_ms"] * 1_000_000, event["received_ms"] * 1_000_000


def independent_snapshots(events, binding):
    snapshots = [event for event in events if event["event_type"] == "book"]
    times = collections.Counter(clocks(event)[1] for event in snapshots)
    accepted, excluded = [], []
    latest = None
    for event in snapshots:
        occurred, received = clocks(event)
        reason = None
        if occurred is None or not 0 <= occurred <= received or (latest is not None and received < latest):
            reason = "INVALID_OBSERVATION_CLOCK"
        elif times[received] > 1:
            reason = "AMBIGUOUS_RECEIPT_TIME"
        else:
            bids, asks = client_levels(event["bids"] or [], True), client_levels(event["asks"] or [], False)
            prices = ([Decimal(row["price"]) for row in bids], [Decimal(row["price"]) for row in asks])
            if not bids or not asks or prices[0][0] >= prices[1][0]:
                reason = "NO_UNCROSSED_TWO_SIDED_BOOK"
            elif any(len(set(side)) != len(side) for side in prices):
                reason = "DUPLICATE_BOOK_PRICE"
            elif any(not 0 < Decimal(row["price"]) < 1 or Decimal(row["qty"]) <= 0
                     for row in bids + asks):
                reason = "INVALID_PRICE_OR_SIZE"
        if reason:
            excluded.append({"available_at_ns": received, "reason": reason})
            continue
        latest = received
        accepted.append(make_event(
            binding, len(accepted) + 1, occurred, received, f"pf-v3:book:{event['sequence']}:{received}",
            {"kind": "BOOK", "is_snapshot": True, "update_id": None, "bids": bids, "asks": asks},
            provenance="PENDULUMFLOW_PM_V3", rules="v3-independent-book-snapshot/1",
            reason="VERIFIED_INDEPENDENT_RAW_SNAPSHOT", timeline="pendulumflow-recorder", continuity="COMPLETE",
        ))
    return accepted, excluded


def project(markets, tape, dest, program, snapshot_only):
    registered = []
    captures = []
    for market in markets:
        market_events = [event for event in tape if event["market"] and
                         ("0x" + event["market"].lower()) == market["conditionId"]]
        for claim in market["outcomes"]:
            streams = collections.defaultdict(list)
            bindings = {binding["channel"]: binding for binding in claim["source_bindings"]}
            events = [event for event in market_events if
                      (event["asset_hex"] and str(int(event["asset_hex"], 16)) == claim["asset_id"])
                      or event["event_type"] == "market_resolved"]
            observed_snapshot = False
            ordinal = 0
            for event in events:
                if event["event_type"] == "book":
                    channel = "BOOK_SNAPSHOT"
                    observed_snapshot = True
                    payload = {"kind": "BOOK", "is_snapshot": True, "update_id": None,
                               "bids": client_levels(event["bids"], True), "asks": client_levels(event["asks"], False)}
                elif event["event_type"] == "price_change" and observed_snapshot:
                    channel = "BOOK_DELTA"
                    side = event["side"]
                    if side not in ("BUY", "SELL") or event["price"] is None or event["size"] is None:
                        continue
                    level = {"price": fixed(event["price"]), "qty": fixed(event["size"])}
                    payload = {"kind": "BOOK", "is_snapshot": False, "update_id": None,
                               "bids": [level] if side == "BUY" else [],
                               "asks": [level] if side == "SELL" else []}
                elif event["event_type"] == "last_trade_price":
                    channel = "TRADE"
                    payload = {"kind": "TRADE", "qty": fixed(event["size"]), "price": fixed(event["price"]),
                               "side": event["side"]}
                else:
                    if event["event_type"] in ("tick_size_change", "market_resolved"):
                        observed_snapshot = False
                    continue
                occurred, received = clocks(event)
                ordinal += 1
                row = make_event(bindings[channel], ordinal, occurred, received,
                                 f"pf-v3:{event['sequence']}:{ordinal}", payload,
                                 provenance="PENDULUMFLOW_PM_V3", rules="v3-merged-receipt-projection/1",
                                 reason="MERGED_CAPTURE_CONTINUITY_UNPROVEN", timeline="pendulumflow-recorder")
                streams[channel].append(row)
            datasets = []
            for channel, rows in streams.items():
                name = f"pm-pf-{market['id']}-o{claim['index']}-{channel.lower().replace('_', '-')}"
                dataset = write_dataset(dest, name, bindings[channel], rows, program, content_addressed=True)
                dataset["path"] = Path(dataset["path"]).name
                datasets.append(dataset)
            if not datasets:
                continue
            registered.extend(datasets)
            start = min(rows[0]["available_at_ns"] for rows in streams.values())
            end = max(rows[-1]["available_at_ns"] for rows in streams.values())
            captures.append({
                "market_id": market["id"], "outcome": claim["name"],
                "raw_event_types": collections.Counter(event["event_type"] for event in events),
                "book_reconstruction": audit_book(events),
                "segments": [{
                    "id": f"pf-{market['id']}-o{claim['index']}", "status": "PARTIAL",
                    "reason": "MERGED_CAPTURE_CONTINUITY_UNPROVEN", "start_ns": start, "end_ns": end,
                    "start_utc": utc(start), "end_utc": utc(end), "duration_ns": end - start,
                    "channels": {channel: len(rows) for channel, rows in streams.items()},
                    "datasets": datasets,
                }],
            })
            if snapshot_only:
                snapshots, excluded = independent_snapshots(events, bindings["BOOK_SNAPSHOT"])
                captures[-1]["snapshot_exclusions"] = excluded
                if snapshots:
                    segment_id = f"pf-{market['id']}-o{claim['index']}-snapshots"
                    dataset = write_dataset(dest, segment_id, bindings["BOOK_SNAPSHOT"], snapshots, program,
                                            content_addressed=True)
                    dataset["path"] = Path(dataset["path"]).name
                    registered.append(dataset)
                    start, end = snapshots[0]["available_at_ns"], snapshots[-1]["available_at_ns"]
                    captures[-1]["segments"].append({
                        "id": segment_id, "status": "SNAPSHOT_ONLY", "start_ns": start, "end_ns": end,
                        "start_utc": utc(start), "end_utc": utc(end), "duration_ns": end - start,
                        "channels": {"BOOK_SNAPSHOT": len(snapshots)}, "datasets": [dataset],
                    })
    return registered, captures


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--program", type=Path, required=True)
    parser.add_argument("raw", type=Path, help="directory for saved input and market metadata")
    parser.add_argument("output", type=Path)
    parser.add_argument("market_ids", nargs="+", type=int)
    parser.add_argument("--archive", help="local Parquet file or an official PendulumFlow v3 HTTPS shard")
    parser.add_argument("--start", help="inclusive ISO 8601 receive time with timezone")
    parser.add_argument("--end", help="exclusive ISO 8601 receive time with timezone")
    parser.add_argument("--max-rows", type=int, default=100000)
    parser.add_argument("--independent-snapshots", action="store_true",
                        help="also make a point-in-time execution dataset from verified raw book rows")
    args = parser.parse_args()
    if not 1 <= args.max_rows <= 100000 or any(market <= 0 for market in args.market_ids):
        parser.error("use numeric Gamma market IDs and a row limit in 1–100000")
    if args.archive:
        if not args.start or not args.end:
            parser.error("archive reads require a bounded --start and --end")
        start, end = map(datetime.fromisoformat, (args.start, args.end))
        if start.utcoffset() is None or end.utcoffset() is None or start >= end:
            parser.error("choose an increasing range with explicit timezones")

    program = args.program.resolve()
    sys.path.insert(0, str(program / "mcp"))
    from myrmeon_mcp_polymarket import GAMMA, describe, read_public
    from myrmeon_mcp_rustbridge import RustBridge

    bridge = RustBridge(program, program / "bin/examples/list_components.exe",
                        program / "bin/examples/validate_strategy_manifest.exe",
                        program / "bin/myrmeon-replay.exe", program / "bin/myrmeon-control.exe", program)
    if args.archive:
        args.raw.mkdir(parents=True, exist_ok=True)
    markets = []
    for market_id in args.market_ids:
        metadata = args.raw / f"{market_id}_meta.json"
        if metadata.exists():
            markets.append(json.loads(metadata.read_text(encoding="utf-8-sig")))
        elif args.archive:
            market, _ = read_public(GAMMA, f"/markets/{market_id}", {})
            with metadata.open("x", encoding="utf-8") as out:
                json.dump(market, out, ensure_ascii=False, default=str)
            markets.append(json.loads(metadata.read_text(encoding="utf-8")))
        else:
            parser.error(f"Provide the saved metadata for Gamma market {market_id}")
    catalog = describe(markets, bridge)
    if {row["id"] for row in catalog} != {str(mid) for mid in args.market_ids} or any(row["mapping"] != "RESOLVED" for row in catalog):
        raise ValueError("The input does not resolve the requested Gamma markets to exact outcome assets")

    path = args.raw / "historical-events.jsonl"
    if args.archive:
        tape = fetch_archive(args.archive, [row["conditionId"][2:] for row in catalog], start, end, args.max_rows)
        with path.open("x", encoding="utf-8") as out:
            for event in tape:
                out.write(json.dumps(event, default=str) + "\n")
        with (args.raw / "archive-source.json").open("x", encoding="utf-8") as out:
            json.dump({"source": args.archive, "start": args.start, "end": args.end, "rows": len(tape),
                       "retrieved_at_ns": time.time_ns()}, out)
        # Use the same persisted input for the first import and subsequent retries.
    with path.open(encoding="utf-8") as data:
        tape = []
        for line in data:
            if len(tape) >= args.max_rows:
                raise ValueError("Saved capture exceeds the row limit")
            tape.append(json.loads(line))
    args.output.mkdir(parents=True, exist_ok=True)
    datasets, captures = project(catalog, tape, args.output, program, args.independent_snapshots)
    if not datasets:
        raise ValueError("No matching snapshots or trades; verify symbol, outcome and coverage")
    with (args.output / "research-catalog.json").open("x", encoding="utf-8") as out:
        json.dump({"schema": "myrmeon-research-catalog/1", "datasets": datasets, "targets": []}, out, indent=2)
    provenance = args.raw / "archive-source.json"
    retrieval = json.loads(provenance.read_bytes()).get("retrieved_at_ns") if provenance.exists() else None
    write(args.output / "capture-result.json", {
        "retrieved_at_ns": retrieval, "receipt_clock": "ARCHIVE_COLLECTOR",
        "source": "PENDULUMFLOW_PM_V3", "input_event_types": collections.Counter(row["event_type"] for row in tape),
        "captures": captures,
    })


if __name__ == "__main__":
    main()
