"""Opt-in offline native integration helper. No Supervisor, lane, grant or network.

Run with explicit --native-bin and a NEW --output directory under an isolated test
root. Exercises real composition/validation, JSONL history, native Parquet
normalization/history and deterministic Replay, keeping inspectable evidence.
"""
from __future__ import annotations

import argparse
from hashlib import sha256
import json
from pathlib import Path
from types import SimpleNamespace

from myrmeon_mcp_ledger import canonical_json, sha256_text
from myrmeon_mcp_product import Product
from myrmeon_mcp_rustbridge import RustBridge
from myrmeon_mcp_workbench import prepare_example, prepare_example_v1


def verify(native_bin: Path, output: Path):
    output.mkdir(parents=True, exist_ok=False)
    root = Path(__file__).resolve().parents[2]
    suffix = ".exe" if (native_bin / "myrmeon-replay.exe").is_file() else ""
    def binary(name):
        choices = (native_bin / (name + suffix), native_bin / "examples" / (name + suffix))
        return next((path for path in choices if path.is_file()), choices[0])
    bridge = RustBridge(root, binary("list_components"), binary("validate_strategy_manifest"),
                        binary("myrmeon-replay"), binary("myrmeon-control"),
                        root / "native/myrmeon-runtime/src/market_adapter.rs")
    catalog = output / "catalog.json"
    catalog.write_text('{"schema":"myrmeon-research-catalog/1","datasets":[],"targets":[]}', encoding="utf-8")
    product = Product(catalog, output / "principal", bridge, "isolated-v2-test", output / "unused-control.json")
    ledger = SimpleNamespace(iter_tasks=lambda: iter(()))
    v1 = prepare_example_v1(product, ledger)
    v1_paths = [path for path in product.state.rglob("*") if path.is_file()]
    before = {str(path): path.read_bytes() for path in v1_paths}
    v2 = prepare_example(product, ledger)
    assert prepare_example(product, ledger) == v2
    for path, content in before.items():
        assert Path(path).read_bytes() == content, f"v1 was changed: {path}"
    assert catalog.read_text(encoding="utf-8") == '{"schema":"myrmeon-research-catalog/1","datasets":[],"targets":[]}'
    assert len(v2["submit"]["datasets"]) == 2
    assert v2["submit"]["window"]["start_ns"] % 60_000_000_000 == 0
    assert v2["submit"]["window"]["end_ns"] - v2["submit"]["window"]["start_ns"] == 715_000_000_000
    summary = {"native_replay": str(bridge.replay_bin), "binary_sha256": bridge.binary_sha256(bridge.replay_bin)}
    for version, prepared in (("v1", v1), ("v2", v2)):
        config, validation = product.experiment(prepared["submit"], ledger)
        assert validation["ok"] is True
        bridge.validate_backtest_config(config, sha256_text(config.read_text(encoding="utf-8")))
        result_path = output / f"{version}-report.json"
        native = bridge.run_json(bridge.replay_bin, ["--config", str(config), "--out", str(result_path)], label="isolated native Replay")
        report = native["json"]
        assert report["outcome"]["status"] == "COMPLETE", report.get("outcome")
        assert report["data_quality"]["result_may_be_presented_as_complete"] is True
        assert report["fills"] == 2
        assert [(row["side"], row["price"], row["qty"]) for row in report["fills_log"]] == [("BUY", "100", "1"), ("SELL", "111", "1")]
        assert report["equity_summary"]["opening_equity"] == "500"
        assert report["equity_summary"]["closing_equity"] == "511"
        for book in report["ledger"]["strategies"]:
            for asset in book.get("balances", []):
                if asset.get("asset") == "BTC":
                    assert asset["free"] == "0" and asset["reserved"] == "0", asset
        summary[version] = {"fills": report["fills"], "opening_equity": "500", "closing_equity": "511",
                            "report_sha256": sha256(result_path.read_bytes()).hexdigest(),
                            "sources": [{key: row.get(key) for key in ("alias", "channel", "input_sha256", "status")} for row in report["data_quality"]["sources"]]}
        (output / f"{version}-prepared.json").write_text(canonical_json(prepared), encoding="utf-8")
    trade = product._find("datasets", "workbench-example-trades-v2")
    feed = {**trade["feed"], "binding": trade["binding"], "path": trade["path"]}
    history = product._native("history", {"feed": feed, "offset": 0, "limit": 100})
    tail = product._native("history", {"feed": feed, "offset": 100, "limit": 100})
    rows = history["rows"] + tail["rows"]
    assert len(rows) == 144 and tail["next_offset"] is None
    assert history["quality"]["status"] == "COMPLETE", history["quality"]
    assert all(row["channel"] == "INDIVIDUAL_TRADE" and row["provenance"] == "CONTROLLED_SYNTHETIC" for row in rows)
    assert len({row["payload"]["price"] for row in rows}) > 12
    assert len({row["payload"]["qty"] for row in rows}) == 7
    assert all(b["occurred_at_ns"] - a["occurred_at_ns"] == 5_000_000_000 for a, b in zip(rows, rows[1:]))
    for row in rows:
        assert row["digest"] == sha256_text(canonical_json({key: value for key, value in row.items() if key not in ("digest", "logical_time")}))
    parquet = output / "native-trades.parquet"
    normalized = product._native("normalize_parquet", {"feed": feed, "output": str(parquet)})
    parquet_history = product._native("history", {"feed": {**feed, "format": "NORMALIZED_MARKET_EVENT_PARQUET", "path": str(parquet)}, "offset": 0, "limit": 100})
    assert parquet_history["quality"]["status"] == "COMPLETE", parquet_history["quality"]
    assert [row["payload"] for row in parquet_history["rows"]] == [row["payload"] for row in rows[:100]]
    summary["native_history"] = {"rows": len(rows), "status": history["quality"]["status"], "source_digest": history["source_digest"],
                                 "parquet_normalization": normalized, "parquet_status": parquet_history["quality"]["status"]}
    (output / "history-first.json").write_text(canonical_json(history), encoding="utf-8")
    (output / "history-tail.json").write_text(canonical_json(tail), encoding="utf-8")
    (output / "summary.json").write_text(canonical_json(summary), encoding="utf-8")
    return summary


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--native-bin", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    print(json.dumps(verify(args.native_bin.resolve(), args.output.resolve()), ensure_ascii=False, indent=2))
