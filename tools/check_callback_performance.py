"""Synthetic, serial JSONL round trips with a resident inventory_target process.

Run from a checkout with --rust-process PATH_TO_INVENTORY_TARGET --report NEW.json.
No Service, account, exchange or worker control channel is used. Use trusted binaries.
"""
import argparse
from datetime import datetime, timezone
import hashlib
import json
import math
import os
from pathlib import Path
import platform
from statistics import median
import subprocess
import sys
import threading
from time import perf_counter_ns as clock

ROOT = Path(__file__).resolve().parents[1]
PY = ROOT / "examples/custom-strategy/inventory_events.py"
HOST = ROOT / "tools/research/myrmeon_callback_host.py"
CASES = (("100", "0", "1"), ("103", "1", "1"), ("105", "1", "0"), ("103", "0", "0"))


def stats(samples, elapsed_ns):
    values = sorted(samples)
    n = len(values)
    return {
        "samples": n,
        "elapsed_ms": elapsed_ns / 1e6,
        "validated_per_second": round(n * 1e9 / elapsed_ns, 2),
        "max_us": values[-1] / 1000,
        **{f"p{p}_us": values[math.ceil(p * n / 100) - 1] / 1000 for p in (50, 95, 99)},
    }


def benchmark(source, digest, protocol, event_kind, args):
    python = source == PY
    cmd = ([sys.executable, "-I", "-B", "-u", HOST, "--source", PY, "--sha256", digest,
            "--name", "inventory_target", "--version", "1", "--outputs", "target"]
           if python else [source])
    frame = dict(name="inventory_target", version=1, source_sha256=digest,
                 schema=f"myrmeon-strategy-step/{protocol}")
    if protocol == 2:
        frame.update(state="", event=None)

    def exchange(i):
        bid, position, target = CASES[i % len(CASES)]
        frame.update(id=f"{i:064x}", time_ns=str(1_000_000_000 + i * 100_000_000),
                     inputs=dict(bid=bid, position=position, entry="100", exit="105", size="1"))
        expected = dict(id=frame["id"], outputs={"target": target})
        if protocol == 2:
            expected["state"] = ""
        if event_kind:
            event = dict(kind=event_kind, sequence=i + 1, order_id=f"{i:064x}",
                         side="BUY", price="101", qty="1")
            frame.update(inputs={}, event=event)
            expected["outputs"] = {}
            if event_kind == "FILL_APPLIED":
                event.update(native_trade_id=str(i + 1), fee="0.101", fee_asset="USDT")
                expected["state"] = str(i + 1)
        start = clock()
        child.stdin.write(json.dumps(frame, separators=(",", ":")).encode() + b"\n")
        child.stdin.flush()
        response = child.stdout.readline(16385)
        if len(response) > 16384 or not response.endswith(b"\n"):
            raise RuntimeError("invalid callback framing")
        reply = json.loads(response)
        if reply != expected:
            raise RuntimeError(f"{source.name} protocol {protocol} invalid reply at step {i}")
        if event_kind:
            frame["state"] = reply["state"]
        return clock() - start

    env = {k: os.environ[k] for k in ("SystemRoot", "WINDIR") if k in os.environ}
    cold = clock()
    with subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, env=env,
                          cwd=source.parent) as child:
        timer = threading.Timer(90, child.kill)
        timer.start()
        try:
            exchange(0)
            cold_ms = (clock() - cold) / 1e6
            for i in range(1, args.warmup + 1):
                exchange(i)
            start = clock()
            samples = [exchange(i) for i in range(args.warmup + 1, args.warmup + args.samples + 1)]
            duration = clock() - start
            child.stdin.close()
            if child.wait(timeout=5) or child.stdout.read(1):
                raise RuntimeError("callback did not exit cleanly")
            return cold_ms, samples, duration
        finally:
            timer.cancel()
            if child.poll() is None:
                child.kill()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rust-process", required=True, type=Path)
    parser.add_argument("--report", type=Path)
    parser.add_argument("--samples", type=int, default=10000)
    parser.add_argument("--warmup", type=int, default=500)
    parser.add_argument("--rounds", type=int, default=5)
    parser.add_argument("--protocol", type=int, choices=[1, 2])
    args = parser.parse_args()
    if min(args.samples, args.warmup, args.rounds) <= 0:
        parser.error("positive sample, warmup and round counts required")
    if args.report and args.report.exists():
        parser.error("use a fresh report path")
    report = {
        "started_utc": datetime.now(timezone.utc).isoformat(),
        "platform": platform.platform(), "cpu": platform.processor(), "python": platform.python_version(),
        "warmup_per_round": args.warmup, "rounds": args.rounds,
        "method": ("Serial, one outstanding synchronous step. Fresh process each round. "
                   "Cold includes spawn to first validated reply, excluding driver artifact hashing. "
                   "Latency covers Python driver encoding through validated JSON response. "
                   "Throughput also includes fixture construction. Nearest-rank pooled percentiles. "
                   "No Worker, venue, risk, persistence or production isolation. "
                   "v2 decisions use null event and empty state. v2 order checks empty "
                   "outputs and preserved state for ORDER_INSTALLED. v2 fill uses synthetic "
                   "FILL_APPLIED and carries each returned counter to the next request."),
        "python_host_sha256": hashlib.sha256(HOST.read_bytes()).hexdigest(),
        "python_sdk_sha256": hashlib.sha256(HOST.with_name("myrmeon_strategy.py").read_bytes()).hexdigest(),
        "results": {},
    }
    sources = {"python": PY, "rust_process": args.rust_process.resolve(strict=True)}
    suffix = {None: "", "FILL_APPLIED": "_fill", "ORDER_INSTALLED": "_order"}
    configs = [(k, v, event) for v, event in [(1, None)] + [(2, name) for name in suffix]
               if args.protocol in (None, v) for k in sources]
    pooled = {}
    for r in range(args.rounds):
        for kind, version, event in configs[r % len(configs):] + configs[:r % len(configs)]:
            source = sources[kind]
            digest = hashlib.sha256(source.read_bytes()).hexdigest()
            key = f"{kind}_v{version}" + suffix[event]
            case = report["results"].setdefault(key, {"sha256": digest, "runs": []})
            if case["sha256"] != digest:
                raise RuntimeError("strategy changed across rounds")
            cold, samples, elapsed = benchmark(source, digest, version, event, args)
            case["runs"].append(dict(cold_ms=cold, **stats(samples, elapsed)))
            pooled.setdefault(key, []).extend(samples)
    for key, case in report["results"].items():
        case["summary"] = stats(pooled[key], sum(round(x["elapsed_ms"] * 1e6) for x in case["runs"]))
        case["summary"]["median_cold_ms"] = median(row["cold_ms"] for row in case["runs"])
        print(key, case["summary"])
    if args.report:
        with args.report.open("x", encoding="utf-8") as f:
            json.dump(report, f, indent=2)


if __name__ == "__main__":
    main()
