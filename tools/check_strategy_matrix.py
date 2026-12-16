"""Run the native three-language, three-market test matrix with disposable PostgreSQL clusters.

Requires the test Python environment (pg8000, MCP, eth-account, etc.), the runtime
binaries, and examples/{list_components,validate_strategy_manifest}. On Windows
set MYRMEON_TEST_ISOLATED_PYTHON to a direct interpreter for the restricted
worker. No existing installation, database, or exchange credentials are used.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

HERE = Path(__file__).resolve().parent
EXE = ".exe" if os.name == "nt" else ""
PROGRAMS = (
    "myrmeon-control", "myrmeon-replay", "myrmeon-journal", "myrmeon-sim-venue",
    "myrmeon-trading-service", "myrmeon-strategy-worker", "myrmeon-reader",
    "myrmeon-supervisor", "examples/list_components", "examples/validate_strategy_manifest",
)
SUITES = ("check_strategy_paper", "check_supervised_execution", "check_prediction_recovery")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, required=True)
    parser.add_argument("--pg-bin", type=Path, required=True)
    parser.add_argument("--rust-process", type=Path, help="Also run the standalone synthetic inventory_target v1 executable")
    parser.add_argument("--report", type=Path, help="New JSON file, contains no raw process logs")
    args = parser.parse_args()
    if args.report and args.report.exists():
        parser.error("Use a new --report path to avoid overwriting evidence")
    env = {k: v for k, v in os.environ.items()
           if not k.upper().startswith(("PG", "MYRMEON_", "PYTHON"))}
    env.update(PYTHONDONTWRITEBYTECODE="1", PYTHONUNBUFFERED="1")
    python = Path(os.getenv("MYRMEON_TEST_ISOLATED_PYTHON") or sys._base_executable)
    if not python.is_file():
        parser.error("Set MYRMEON_TEST_ISOLATED_PYTHON to a direct interpreter")
    env["MYRMEON_TEST_ISOLATED_PYTHON"] = str(python.resolve())
    report = {"binary_sha256": {}, "suites": {}, "passed": False}
    with tempfile.TemporaryDirectory(prefix="matrix-") as tmp:
        binaries = Path(tmp) / "bin"
        (binaries/"examples").mkdir(parents=True)
        for name in PROGRAMS:
            dest = binaries/(name+EXE)
            shutil.copy2(args.bin_dir/(name+EXE), dest)
            report["binary_sha256"][name] = hashlib.sha256(dest.read_bytes()).hexdigest()
        extra = []
        if args.rust_process:
            strategy = binaries/("inventory_target"+EXE)
            shutil.copy2(args.rust_process, strategy)
            report["binary_sha256"]["inventory_target"] = hashlib.sha256(strategy.read_bytes()).hexdigest()
            extra = ["--rust-process", strategy]
        for suite in SUITES:
            print("Running", suite, flush=True)
            started = time.monotonic()
            result = subprocess.run(
                [sys.executable, "-B", HERE/(suite+".py"), "--bin-dir", binaries,
                 "--pg-bin", args.pg_bin.resolve(), *extra],
                env=env, stdout=subprocess.PIPE, text=True, errors="replace",
            )
            print(result.stdout, end="", flush=True)
            summary = dict(status=result.returncode, seconds=round(time.monotonic()-started, 3))
            if result.returncode == 0:
                summary["checks"] = result.stdout.splitlines()
            report["suites"][suite] = summary
            if result.returncode:
                break
        else:
            report["passed"] = True
    if args.report:
        with args.report.open("x", encoding="utf-8") as f:
            json.dump(report, f, indent=2)
    if not report["passed"]:
        raise SystemExit("Failed: " + suite)
    print("PASS: Replay vs Paper, Binance TLS loopback, Polymarket CLOB and chain loopback")


if __name__ == "__main__":
    main()
