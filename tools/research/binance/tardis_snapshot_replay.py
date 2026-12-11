"""Map real Tardis top-25 CSVs into Myrmeon's existing native history schema."""
import argparse
import csv
import gzip
import hashlib
from itertools import islice
import json
from pathlib import Path
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "polymarket"))
from project_capture import canonical, make_event


def read(path):
    opener = gzip.open if path.suffix == ".gz" else Path.open
    with opener(path, "rt", newline="", encoding="utf-8-sig") as stream:
        yield from csv.DictReader(stream)


def native_input(replay, folder, venue, product, channel, schema, entries):
    name = channel.lower()
    book = channel == "BOOK_SNAPSHOT"
    binding = dict(schema="myrmeon-source-binding/1", alias=name, venue=venue, product=product,
                   instrument="BTCUSDT", channel=channel, schema_version=schema,
                   required_depth=1 if book else 0, required_fields=["bids", "asks"] if book else [],
                   freshness_ns=0, authorized_scope="data:public:binance")
    provenance = f"TARDIS:{venue}:{channel}"
    path = folder / (name + ".jsonl")
    with path.open("w", encoding="utf-8", newline="\n") as out:
        for i, (stamp, received, payload) in enumerate(entries, 1):
            row = make_event(binding, i, stamp, received, f"tardis:{name}:{i}", payload,
                             provenance=provenance, rules="tardis-sampled-observations/1",
                             timeline="tardis-receipt")
            row["continuity"] = "COMPLETE"
            # Each archived row is a complete independent top-25 snapshot or
            # a mark observation. No exchange update ID is synthesized.
            row["continuity_reason"] = "INDEPENDENT_ARCHIVED_OBSERVATION"
            row["digest"] = hashlib.sha256(canonical({k: v for k, v in row.items()
                                                     if k not in ("digest", "logical_time")}).encode()).hexdigest()
            out.write(canonical(row) + "\n")
    feed = dict(path=str(path), format="NORMALIZED_MARKET_EVENT_JSONL", provenance=provenance,
                rules_version="tardis-sampled-observations/1")
    request = dict(action="history", offset=0, limit=2, feed=dict(feed, binding=binding))
    result = subprocess.run([replay, "--research"], input=json.dumps(request), encoding="utf-8",
                            stdout=subprocess.PIPE, check=True)
    (folder / (name + "-history.json")).write_text(result.stdout, encoding="utf-8")
    return binding, dict(feed, source=name), dict(alias=name, sha256=hashlib.sha256(path.read_bytes()).hexdigest())


def time(row, field):
    return int(row[field]) * 1000


def book_entries(rows):
    def levels(row, side):
        return [{"price": row[f"{side}[{i}].price"], "qty": row[f"{side}[{i}].amount"]}
                for i in range(25) if row[f"{side}[{i}].price"] and row[f"{side}[{i}].amount"]]
    return [(time(r, "timestamp"), time(r, "local_timestamp"),
             {"kind": "BOOK", "is_snapshot": True, "update_id": None,
              "bids": levels(r, "bids"), "asks": levels(r, "asks")}) for r in rows]


def rule(target, operation, name):
    return {"id": name, "when": {"kind": "COMPARE", "left": {"kind": "POSITION"}, "op": operation,
                                "right": {"kind": "CONST", "value": "0"}},
            "action": {"kind": "TARGET_POSITION_IOC", "quantity": {"kind": "CONST", "value": target},
                       "price_offset_bps": 0}}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--replay", type=Path, required=True)
    parser.add_argument("--market", choices=("spot", "usdm"), required=True)
    parser.add_argument("--book", type=Path, required=True, help="Tardis BTCUSDT book_snapshot_25 CSV or CSV.gz")
    parser.add_argument("--marks", type=Path, help="Tardis BTCUSDT derivative_ticker CSV or CSV.gz for USD-M")
    parser.add_argument("--max-snapshots", type=int, default=1000)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    if (args.market == "usdm") != bool(args.marks) or args.max_snapshots < 1:
        parser.error("USD-M requires --marks and --max-snapshots must be positive")
    replay, folder = args.replay.resolve(), args.output.resolve()
    if args.market == "spot":
        exchange, venue, product, schema = "binance", "binance-spot", "SPOT", "binance-spot-wire/1"
    else:
        exchange, venue, product, schema = "binance-futures", "binance-perp", "PERP", "binance-usdm-wire/1"
    rows = list(islice(read(args.book), args.max_snapshots))
    if not rows or any((r["exchange"], r["symbol"]) != (exchange, "BTCUSDT") for r in rows):
        parser.error("Expected nonempty BTCUSDT snapshots for the selected Tardis exchange")
    entries = book_entries(rows)
    earliest = entries[0][1]
    end = entries[-1][1]
    marks = []
    if product == "PERP":
        for row in read(args.marks):
            if (row["exchange"], row["symbol"]) != (exchange, "BTCUSDT"):
                parser.error("Expected BTCUSDT USD-M derivative ticker rows")
            received = time(row, "local_timestamp")
            if received > end:
                break
            if received >= earliest - 1_000_000_000 and row["mark_price"]:
                marks.append((time(row, "timestamp"), received, {"kind": "PERP_MARK", "price": row["mark_price"]}))
        if not marks:
            parser.error("No USD-M mark observations cover the selected snapshot sample")
    folder.mkdir(parents=True)
    feeds = [native_input(replay, folder, venue, product, "BOOK_SNAPSHOT", schema, entries)]
    if marks:
        feeds.append(native_input(replay, folder, venue, product, "PERP_MARK", schema, marks))
    config = {
        "logical_run": exchange, "timeline": exchange, "mode": "BACKTEST", "product": product,
        "base": "BTC", "quote": "USDT", "fee_bps": 5,
        "domain": dict(domain_id=exchange, risk_domain=exchange, venue=venue, account="simulated", instrument="BTCUSDT"),
        "balances": {"USDT": "500", "BTC": "0"}, "allocations": [dict(strategy="book-check", asset="USDT", amount="500")],
        "strategy": {"id": "book-check", "version": "1.0.0", "decision_triggers": ["BOOK_SNAPSHOT"],
                     "authorized_capabilities": ["READ_MARKET", product + "_IOC"],
                     "component_plan": dict(schema="myrmeon-calculation-plan/1", plan_id="book-check",
                                            artifact_digest="0" * 64, instances=[], edges=[], max_depth=6, max_nodes=15),
                     "program": {"schema": "myrmeon-strategy-ir/1", "rules": [rule("0.002", "EQ", "open"), rule("0", "GT", "close")]}},
        "source_bindings": [b for b, _, _ in feeds], "historical_feeds": [f for _, f, _ in feeds],
        "research_input": [h for _, _, h in feeds], "max_events": len(entries) + len(marks),
    }
    path, report = folder / "config.json", folder / "result.json"
    path.write_text(json.dumps(config, indent=2), encoding="utf-8")
    subprocess.run([str(replay), "--config", str(path), "--out", str(report)], stdout=subprocess.DEVNULL, check=True)
    r = json.loads(report.read_text(encoding="utf-8"))
    print(exchange, r["market_events"], r["fills"], r["fees"], r["equity_summary"]["closing_equity"], flush=True)


if __name__ == "__main__":
    main()
