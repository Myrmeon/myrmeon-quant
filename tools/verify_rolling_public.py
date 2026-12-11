"""Independent checksum, public trade, and point-in-time outcome oracle."""

from argparse import ArgumentParser
from array import array
from bisect import bisect_right
from datetime import datetime, timezone
from decimal import Decimal
from hashlib import file_digest
from math import sqrt
from pathlib import Path
from zipfile import ZipFile
import json
import subprocess
import sys
import time


SECOND = 1_000_000_000
SCALE = 100_000_000
HORIZONS = (5, 30, 120)
DAY_START = int(datetime(2025, 2, 15, tzinfo=timezone.utc).timestamp()) * SECOND
ARCHIVE_ROOT = "https://data.binance.vision/data"


def fixed(raw):
    return int(Decimal(raw.decode()) * SCALE)


def half_even(numerator, denominator):
    quotient, remainder = divmod(numerator, denominator)
    return quotient + (2 * remainder > denominator or (2 * remainder == denominator and quotient % 2))


def read_trades(path, market, aggregate):
    times, prices, flows = (array("q") for _ in range(3))
    first_rows = []
    previous_id = None
    id_jumps = 0
    with ZipFile(path) as archive, archive.open(archive.namelist()[0]) as csv:
        for line in csv:
            fields = line.rstrip().split(b",")
            if not fields[0].isdigit():
                assert fields[0] in (b"agg_trade_id", b"id") and previous_id is None
                continue
            trade_id = int(fields[0])
            if previous_id is not None:
                assert trade_id > previous_id
                id_jumps += trade_id > previous_id + 1
            previous_id = trade_id
            clock_index = 5 if aggregate else 4
            occurred = int(fields[clock_index]) * (1000 if market == "spot" else 1_000_000)
            maker = fields[clock_index + 1].lower()
            assert maker in (b"true", b"false")
            price, qty = map(fixed, fields[1:3])
            notional = half_even(price * qty, SCALE)
            assert not times or occurred >= times[-1]
            times.append(occurred)
            prices.append(price)
            flows.append(-notional if maker == b"true" else notional)
            if len(first_rows) < 50:
                first_rows.append((trade_id, occurred, price, qty, "SELL" if maker == b"true" else "BUY"))
    return times, prices, flows, first_rows, id_jumps


def pearson(x, y):
    mean_x, mean_y = sum(x) / len(x), sum(y) / len(y)
    covariance = sum((a - mean_x) * (b - mean_y) for a, b in zip(x, y))
    variance_product = sum((a - mean_x) ** 2 for a in x) * sum((b - mean_y) ** 2 for b in y)
    return covariance / sqrt(variance_product) if variance_product else None


def describe_outcomes(times, prices, signed_flows):
    lo = hi = 0
    buy = sell = 0
    nets, imbalances = [], []
    labels = {h: [] for h in HORIZONS}
    for decision in range(DAY_START + 10 * SECOND, DAY_START + (86_400 - max(HORIZONS)) * SECOND, SECOND):
        while hi < len(times) and times[hi] <= decision:
            amount = signed_flows[hi]
            if amount > 0:
                buy += amount
            else:
                sell -= amount
            hi += 1
        while lo < hi and times[lo] <= decision - 10 * SECOND:
            amount = signed_flows[lo]
            if amount > 0:
                buy -= amount
            else:
                sell += amount
            lo += 1
        if not buy + sell or not hi:
            continue
        baseline = prices[hi - 1]
        futures = {h: bisect_right(times, decision + h * SECOND) - 1 for h in HORIZONS}
        if any(index < hi for index in futures.values()):
            continue
        nets.append((buy - sell) / SCALE)
        imbalances.append((buy - sell) / (buy + sell))
        for horizon, index in futures.items():
            labels[horizon].append(10_000 * (prices[index] / baseline - 1))
    direction = sorted(range(len(nets)), key=nets.__getitem__)
    tenth = len(direction) // 10
    split = len(nets) // 2
    return {
        "points": len(nets),
        "by_horizon_seconds": {
            str(h): {
                "net_flow_pearson": pearson(nets, returns),
                "imbalance_pearson": pearson(imbalances, returns),
                "net_flow_pearson_first_half": pearson(nets[:split], returns[:split]),
                "net_flow_pearson_second_half": pearson(nets[split:], returns[split:]),
                "low_flow_decile_mean_change_bps": sum(returns[i] for i in direction[:tenth]) / tenth,
                "high_flow_decile_mean_change_bps": sum(returns[i] for i in direction[-tenth:]) / tenth,
            }
            for h, returns in labels.items()
        },
    }


def compare_native(native, dataset, rows):
    completed = subprocess.run(
        [str(native), "--research"],
        input=json.dumps({
            "action": "history",
            "feed": {**dataset["feed"], "path": dataset["path"], "binding": dataset["binding"]},
            "archive_visibility_delay_ns": 0, "start_ns": rows[0][1], "end_ns": rows[-1][1],
            "limit": len(rows), "offset": 0,
        }),
        capture_output=True, text=True, encoding="utf-8", check=True,
    )
    history = json.loads(completed.stdout)
    assert len(history["rows"]) == len(rows)
    assert history["quality"]["input_sha256"] == dataset["sha256"]
    for row, (trade_id, occurred, price, qty, side) in zip(history["rows"], rows):
        assert int(row["occurrence"].rsplit(":", 1)[1]) == trade_id
        assert row["occurred_at_ns"] == row["received_at_ns"] == row["available_at_ns"] == occurred
        assert fixed(row["payload"]["price"].encode()) == price
        assert fixed(row["payload"]["qty"].encode()) == qty
        assert row["payload"]["side"] == side
        assert row["payload"]["kind"] == ("AGG_TRADE" if dataset["binding"]["channel"] == "TRADE" else "INDIVIDUAL_TRADE")
    return len(history["rows"])


def run_measured(native, config_path, report_path):
    started = time.perf_counter()
    with subprocess.Popen(
        [str(native), "--config", str(config_path), "--out", str(report_path)], stdout=subprocess.DEVNULL,
    ) as process:
        peak = cpu = None
        if sys.platform == "win32":
            import ctypes

            class Counters(ctypes.Structure):
                _fields_ = [("size", ctypes.c_ulong), ("faults", ctypes.c_ulong)] + [
                    (name, ctypes.c_size_t) for name in (
                        "peak", "working_set", "peak_paged", "paged", "peak_nonpaged",
                        "nonpaged", "pagefile", "peak_pagefile",
                    )
                ]

            counters = Counters()
            counters.size = ctypes.sizeof(counters)
            handle = ctypes.c_void_p(int(process._handle))
            while process.poll() is None:
                if ctypes.windll.psapi.GetProcessMemoryInfo(handle, ctypes.byref(counters), counters.size):
                    peak = max(peak or 0, counters.peak)
                time.sleep(0.01)
            stamps = [ctypes.c_ulonglong() for _ in range(4)]
            if ctypes.windll.kernel32.GetProcessTimes(handle, *[ctypes.byref(stamp) for stamp in stamps]):
                cpu = (stamps[2].value + stamps[3].value) / 10_000_000
        code = process.wait()
        if code:
            raise subprocess.CalledProcessError(code, process.args)
    return {"wall_seconds": time.perf_counter() - started, "cpu_seconds": cpu, "peak_working_set_bytes": peak}


def compare_native_rolling(native, dataset, times, amounts, seconds):
    output = Path(dataset["path"]).parent
    source = dataset["binding"]
    instances = [
        {
            "instance_id": name, "component_id": "rolling", "semantic_version": "1",
            "parameters": {"window_ns": 10 * SECOND, "operation": operation, "aggressor": side},
            "inputs": [{"port": "in", "source": {
                "kind": "SOURCE_FIELD", "alias": source["alias"], "field": "trade_notional",
            }}],
        }
        for name, operation, side in (("buy", "SUM", "BUY"), ("sell", "SUM", "SELL"), ("count", "COUNT", "ANY"))
    ]
    strategy_id = "btc-public-rolling"
    composed = subprocess.run(
        [str(native), "--research"], capture_output=True, text=True, encoding="utf-8",
        input=json.dumps({
            "action": "compose", "strategy_id": strategy_id, "strategy_version": "1.0.0",
            "execution_scope": {key: source[key] for key in ("venue", "product", "instrument")},
            "source_bindings": [source], "decision_triggers": [source["channel"]],
            "component_plan": {"plan_id": strategy_id, "instances": instances, "max_nodes": 3, "max_depth": 1},
            "program": {"schema": "myrmeon-strategy-ir/1", "rules": [
                {"id": "observe", "when": {"kind": "ALWAYS"}, "action": {"kind": "NO_ORDER"}}
            ]},
        }),
    )
    assert composed.returncode == 0, composed.stderr
    request = json.loads(composed.stdout)
    assert request["ok"], request["validation"]
    manifest = request["request"]["manifest"]
    template = Path(__file__).resolve().parents[1] / "configs" / "backtest-ema.json"
    config = json.loads(template.read_text(encoding="utf-8"))
    config.pop("dataset")
    config["domain"]["venue"] = source["venue"]
    config["allocations"][0]["strategy"] = strategy_id
    config.update(
        strategy={"id": strategy_id, "manifest": manifest, "component_plan": manifest["calculation_plan"],
                  "program": request["request"]["program"], "decision_triggers": [source["channel"]],
                  "authorized_capabilities": ["READ_MARKET"]},
        historical_feeds=[{
            **dataset["feed"], "source": source["alias"], "path": dataset["path"],
            "archive_visibility_delay_ns": 0,
        }],
        source_bindings=[source], research_input=[{"alias": source["alias"], "sha256": dataset["sha256"]}],
        research_window={"warmup_start_ns": times[0], "start_ns": times[0] + 10 * SECOND,
                         "end_ns": times[0] + (10 + seconds) * SECOND},
        runs=1, max_events=100_000, include_semantic_trace=True,
    )
    config_path, report_path = (output / name for name in ("public-rolling-replay.json", "public-rolling-report.json"))
    config_path.write_text(json.dumps(config, indent=2) + "\n", encoding="utf-8")
    measured = run_measured(native, config_path, report_path)
    report = json.loads(report_path.read_text(encoding="utf-8"))
    assert report["outcome"]["status"] == "COMPLETE"
    assert report["orders"] == 0
    steps = report["component_trace"]
    assert len(steps) == bisect_right(times, config["research_window"]["end_ns"])
    lo = buy = sell = 0
    for index, step in enumerate(steps):
        now = step["logical_ns"]
        assert now == times[index]
        buy += max(amounts[index], 0)
        sell += max(-amounts[index], 0)
        while lo < index and times[lo] <= now - 10 * SECOND:
            buy -= max(amounts[lo], 0)
            sell -= max(-amounts[lo], 0)
            lo += 1
        values = {item["instance_id"]: fixed(item["value"]["numeric"].encode()) for item in step["values"]}
        assert values == {"buy": buy, "sell": sell, "count": (index - lo + 1) * SCALE}
    return {"sample_count": len(steps), "whole_replay_process": measured,
            "wall_us_per_sample": measured["wall_seconds"] * 1_000_000 / len(steps),
            "note": "CPU and wall timings include archive decoding, report serialization and process startup"}


def main():
    parser = ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, help="directory with the four native Binance ZIPs and .CHECKSUM files")
    parser.add_argument("--native", type=Path, help="myrmeon-replay binary to compare typed history with Python")
    parser.add_argument("--replay-seconds", type=int, default=0,
                        help="validate Spot raw rolling stats for this many seconds of native Backtest")
    options = parser.parse_args()
    output = options.directory.resolve()
    result = {
        "instrument": "BTCUSDT", "utc_date": "2025-02-15",
        "experiment": "daily 1s grid; exact trade-time (t-10s,t] notionals; trade-time last price at t and t+h; h=5s,30s,120s",
        "visibility": "exchange time with modeled 0 ns receipt/availability delay",
        "interpretation": "descriptive trade-price association; overlapping horizons and a single day",
        "archives": {},
    }
    catalog = {"schema": "myrmeon-research-catalog/1", "datasets": [], "targets": []}
    for market, venue, product, schema in (
        ("spot", "binance-spot", "SPOT", "binance-spot-wire/1"),
        ("futures/um", "binance-usdm", "PERP", "binance-usdm-perp-wire/1"),
    ):
        for stream, channel, adapter in (
            ("trades", "INDIVIDUAL_TRADE", "BINANCE_TRADES_ZIP"),
            ("aggTrades", "TRADE", "BINANCE_AGG_TRADES_ZIP"),
        ):
            relative = f"{market}/daily/{stream}/BTCUSDT/BTCUSDT-{stream}-2025-02-15.zip"
            path = output / relative.replace("/", "_")
            identity = Path(str(path) + ".CHECKSUM").read_text(encoding="utf-8").split()[0]
            with path.open("rb") as data:
                assert file_digest(data, "sha256").hexdigest() == identity
            times, prices, signed_flows, first_rows, id_jumps = read_trades(path, market, stream == "aggTrades")
            identifier = f"{venue}-{stream}-2025-02-15"
            url = f"{ARCHIVE_ROOT}/{relative}"
            dataset = {
                "id": identifier, "path": str(path), "sha256": identity, "archive_visibility_delay_ns": 0,
                "binding": {
                    "schema": "myrmeon-source-binding/1", "venue": venue, "instrument": "BTCUSDT",
                    "channel": channel, "product": product, "schema_version": schema,
                    "required_depth": 0, "freshness_ns": 0, "authorized_scope": "data:controlled:read",
                    "required_fields": ["last_trade_price", "trade_notional", "aggressor_side"],
                    "alias": f"{venue}-{stream}",
                },
                "feed": {"format": adapter, "provenance": url, "rules_version": "binance-wire/1"},
            }
            if stream == "aggTrades":
                dataset["binding"]["required_fields"].append("aggregate_trade_qty")
            catalog["datasets"].append(dataset)
            archive = {
                "url": url, "sha256": identity, "observations": len(times),
                "native_id_jumps": id_jumps, "first_exchange_time_ns": times[0],
                "last_exchange_time_ns": times[-1], "outcomes": describe_outcomes(times, prices, signed_flows),
            }
            if options.native:
                archive["native_rows_cross_checked"] = compare_native(options.native, dataset, first_rows)
                if options.replay_seconds and market == "spot" and stream == "trades":
                    archive["native_rolling_replay"] = compare_native_rolling(
                        options.native, dataset, times, signed_flows, options.replay_seconds
                    )
            result["archives"][identifier] = archive
            print(f"{identifier}: {len(times):,} observations", flush=True)
    (output / "catalog.json").write_text(json.dumps(catalog, indent=2) + "\n", encoding="utf-8")
    (output / "public-trade-oracle.json").write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
