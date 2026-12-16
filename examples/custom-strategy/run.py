"""Run one synthetic book through declarative, linked Rust and Python strategies."""
import argparse
import json
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory

from inventory_target import on_event

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools" / "research"))
from myrmeon_strategy import run_replay, source_sha256

NAME, VERSION = "inventory_target", 1
BIDS = (103, 100, 99, 103, 105, 106)


def constant(value):
    return {"kind": "CONST", "value": str(value)}


def target(rule_id, when, quantity):
    return {"id": rule_id, "when": when, "action": {
        "kind": "TARGET_POSITION_IOC", "quantity": quantity, "price_offset_bps": 0,
    }}


def declarative_rules():
    def compare(key, op, value):
        return {"kind": "COMPARE", "left": {"kind": key}, "op": op, "right": constant(value)}

    enter = {"kind": "AND", "items": [compare("BEST_BID", "LE", 100), compare("POSITION", "EQ", 0)]}
    return [target("enter", enter, constant(1)),
            target("exit", compare("BEST_BID", "GE", 105), constant(0))]


def custom_rules(language, digest):
    action = {
        "kind": "CUSTOM_STRATEGY", "language": language, "name": NAME, "version": VERSION,
        "source_sha256": digest,
        "inputs": {"bid": {"kind": "BEST_BID"}, "position": {"kind": "POSITION"},
                   "entry": constant(100), "exit": constant(105), "size": constant(1)},
        "outputs": ["target"],
    }
    return [
        {"id": "custom", "when": {"kind": "ALWAYS"}, "action": action},
        target("trade", {"kind": "ALWAYS"}, {"kind": "STRATEGY_OUTPUT", "name": "target"}),
    ]


def write_book(directory):
    with (directory / "book.jsonl").open("w", encoding="utf-8") as stream:
        for i, bid in enumerate(BIDS):
            row = {"ts_ns": 100 + 10 * i, "bids": [{"price": str(bid), "qty": "10"}],
                   "asks": [{"price": str(bid + 1), "qty": "10"}]}
            print(json.dumps(row), file=stream)


def write_config(path, rules):
    config = {
        "logical_run": "inventory", "timeline": "research", "mode": "BACKTEST",
        "product": "SPOT", "base": "BTC", "quote": "USDT", "fee_bps": 0,
        "domain": {"domain_id": "research", "risk_domain": "risk", "venue": "sim",
                   "account": "fixture", "instrument": "BTCUSDT"},
        "balances": {"USDT": "500", "BTC": "0"},
        "allocations": [{"strategy": "s", "asset": "USDT", "amount": "500"}],
        "strategy": {
            "id": "s", "version": "v1", "decision_triggers": ["BOOK_SNAPSHOT"],
            "authorized_capabilities": ["READ_MARKET", "SPOT_IOC"],
            "component_plan": {"schema": "myrmeon-calculation-plan/1", "plan_id": "p",
                               "artifact_digest": "0" * 64, "instances": [], "edges": [],
                               "max_depth": 6, "max_nodes": 15},
            "program": {"schema": "myrmeon-strategy-ir/1", "rules": rules},
        },
        "source_bindings": [{
            "schema": "myrmeon-source-binding/1", "alias": "book", "channel": "BOOK_SNAPSHOT",
            "product": "SPOT", "instrument": "BTCUSDT", "venue": "sim", "authorized_scope": "data:test",
            "schema_version": "fixture/1", "freshness_ns": 1000, "required_depth": 1,
            "required_fields": ["bids", "asks"],
        }],
        "historical_feeds": [{"source": "book", "path": "book.jsonl", "format": "SYNTHETIC_SPOT_BOOK_JSONL",
                              "provenance": "synthetic", "rules_version": "test/1"}],
        "runs": 2, "max_events": 1000,
    }
    path.write_text(json.dumps(config, indent=2), encoding="utf-8")


def rust_hash(replay):
    catalog = json.loads(subprocess.check_output(
        [replay, "--research"], input=b'{"action":"rust_functions"}', timeout=15))
    entry, = (s for s in catalog["strategies"] if (s["name"], s["version"]) == (NAME, VERSION))
    return entry["source_sha256"]


def run_three(replay, directory):
    write_book(directory)
    reports = {}
    for route, rules in (
        ("declarative", declarative_rules()),
        ("rust", custom_rules("RUST", rust_hash(replay))),
        ("python", custom_rules("PYTHON", source_sha256(on_event))),
    ):
        config = directory / f"{route}.json"
        out = directory / f"{route}-report.json"
        write_config(config, rules)
        if route == "python":
            report = run_replay(replay, config, out, name=NAME, version=VERSION, on_event=on_event)
        else:
            subprocess.run([replay, "--config", config, "--out", out],
                           stdout=subprocess.DEVNULL, timeout=60, check=True)
            report = json.loads(out.read_bytes())
        if report["outcome"]["status"] != "COMPLETE" or not report["deterministic"]:
            raise RuntimeError(f"{route} replay failed to complete deterministically")
        reports[route] = report
    return reports


def balances(report):
    return {r["asset"]: r["free"] for r in report["ledger"]["strategies"][0]["balances"]}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--replay", required=True, type=Path, help="Path to myrmeon-replay")
    args = parser.parse_args()
    with TemporaryDirectory(prefix="myrmeon-inventory-") as temp:
        for route, report in run_three(args.replay.resolve(strict=True), Path(temp)).items():
            print(route, "fills", report["fills"], "free", balances(report), "ledger", report["ledger_digest"])
