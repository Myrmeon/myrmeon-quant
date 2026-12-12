"""Bounded public Reader jobs and scoped, checksum-pinned selection of recorded books."""
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time

from myrmeon_mcp_experiments import TEXT, obj
from myrmeon_mcp_ledger import atomic_write_text, canonical_json, file_lock, sha256_text
from myrmeon_mcp_rustbridge import BridgeError, sha256_file

JOB = {"type": "string", "pattern": "[A-Za-z0-9][A-Za-z0-9_-]{0,63}"}
MARKET = {"type": "string", "pattern": "[0-9]{1,24}|btc-15m|eth-15m"}
SCHEMAS = {
    "record_prediction_books": obj({"capture_id": JOB, "market": MARKET, "outcome": TEXT,
        "seconds": {"type": "integer", "minimum": 1, "maximum": 86400},
        "depth": {"type": "integer", "minimum": 1, "maximum": 20}},
        ["capture_id", "market", "seconds"]),
    "list_prediction_segments": obj({"capture_id": JOB, "market_id": JOB, "outcome": TEXT,
        "start_ns": {"type": "integer", "minimum": 0}, "end_ns": {"type": "integer", "minimum": 0},
        "offset": {"type": "integer", "minimum": 0}}, []),
    "select_prediction_segment": obj({"capture_id": JOB, "segment_key": JOB}),
}
DESCRIPTIONS = {
    "record_prediction_books": "Start a bounded public Reader capture by Gamma ID or btc-15m / eth-15m. Retry the same capture_id to inspect it.",
    "list_prediction_segments": "Inspect recorded intervals and exclusions by capture, market, outcome and visible window. Omit capture_id to list jobs.",
    "select_prediction_segment": "Verify and register one continuous book segment or independent snapshots for submit_backtest. Returns exact dataset selections and source bindings.",
}
ROOT = Path(__file__).resolve().parents[1]


def folder_for(product):
    return product.state / "prediction-captures"


def start(product, args):
    root = folder_for(product)
    root.mkdir(parents=True, exist_ok=True)
    folder = root / args["capture_id"]
    if not folder.resolve().is_relative_to(root.resolve()) or folder.is_symlink():
        raise BridgeError("INVALID_CAPTURE_ID", args["capture_id"])
    with file_lock(root / ".capture.lock"):
        if folder.exists():
            existing = folder / "request.json"
            if not existing.exists() or json.loads(existing.read_text(encoding="utf-8")) != args:
                raise BridgeError("CAPTURE_ID_CONFLICT", args["capture_id"])
        else:
            active = [path for path in root.iterdir() if path.is_dir() and (path / "request.json").is_file()
                      and status(path)["state"] in ("STARTING", "RUNNING")]
            if len(active) >= 4:
                raise BridgeError("CAPTURE_CAPACITY", "Four active public recordings for this principal")
            folder.mkdir()
            atomic_write_text(folder / "request.json", canonical_json(args))
            command = [sys.executable, str(Path(__file__).resolve()), str(folder),
                       str(product.bridge.replay_bin.parent)]
            try:
                with (folder / "worker.log").open("ab") as log:
                    subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=log, stderr=log,
                                     creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
            except OSError as error:
                atomic_write_text(folder / "status.json", canonical_json({"state": "START_FAILED"}))
                raise BridgeError("CAPTURE_START_FAILED", args["capture_id"]) from error
    return {"capture_id": args["capture_id"], **status(folder)}


def status(folder):
    marker = folder / "status.json"
    if marker.is_file():
        value = json.loads(marker.read_text(encoding="utf-8"))
        if value["state"] == "RUNNING" and time.time_ns() > value["deadline_ns"] + 240_000_000_000:
            value["state"] = "INTERRUPTED"
        return value
    if (folder / "capture-result.json").is_file():
        return {"state": "IMPORTED"}
    request = folder / "request.json"
    if not request.exists() or time.time() - request.stat().st_mtime > 60:
        return {"state": "INTERRUPTED"}
    return {"state": "STARTING"}


def record(folder, binary):
    from myrmeon_mcp_polymarket import GAMMA, read_public

    args = json.loads((folder / "request.json").read_text(encoding="utf-8"))
    end = time.time() + args["seconds"]
    series = args["market"].endswith("-15m")
    progress = {"capture_id": args["capture_id"], "state": "RUNNING", "windows": [],
                "deadline_ns": int(end * 1e9)}
    marker = folder / "status.json"
    atomic_write_text(marker, canonical_json(progress))
    while time.time() < end:
        slot = int(time.time()) // 900 * 900
        until = min(end, slot + 900) if series else end
        item = {"started_ns": time.time_ns(), "state": "FAILED"}
        try:
            market = args["market"]
            if series:
                slug = f"{market[:3]}-updown-15m-{slot}"
                metadata, _ = read_public(GAMMA, "/markets/slug/" + slug, {})
                if metadata.get("slug") != slug:
                    raise ValueError("market binding")
                market = str(metadata["id"])
            if not re.fullmatch("[0-9]+", market):
                raise ValueError("market id")
            item["market_id"] = market
            remaining = int(until - time.time()) if series else args["seconds"]
            if remaining < 1:
                raise ValueError("window elapsed")
            target = folder / f"window-{slot}"
            command = [sys.executable, str(ROOT / "tools/research/polymarket/record_reader.py"),
                       "--program", str(ROOT), "--reader", str(binary / ("myrmeon-reader" + (".exe" if os.name == "nt" else ""))),
                       "--replay", str(binary / ("myrmeon-replay" + (".exe" if os.name == "nt" else ""))),
                       "--seconds", str(remaining), "--depth", str(args.get("depth", 1))]
            if args.get("outcome"):
                command.append("--outcome=" + args["outcome"])
            result = subprocess.run([*command, market, str(target)], stdout=subprocess.DEVNULL,
                                    timeout=remaining + 180, check=False)
            item["state"] = "COMPLETE" if result.returncode == 0 else "INCOMPLETE"
        except (OSError, KeyError, ValueError, BridgeError, subprocess.TimeoutExpired) as error:
            item["reason"] = getattr(error, "code", type(error).__name__)
        item["ended_ns"] = time.time_ns()
        progress["windows"].append(item)
        atomic_write_text(marker, canonical_json(progress))
        if not series:
            break
        time.sleep(max(0, until - time.time()))
    progress["state"] = "COMPLETE" if progress["windows"] and all(
        row["state"] == "COMPLETE" for row in progress["windows"]) else "INCOMPLETE"
    atomic_write_text(marker, canonical_json(progress))


def iterate(folder):
    for directory in [folder, *sorted(folder.glob("window-*"))]:
        path = directory / "capture-result.json"
        if not path.is_file() or not path.resolve().is_relative_to(folder.resolve()):
            continue
        try:
            report = json.loads(path.read_text(encoding="utf-8"))
        except json.JSONDecodeError as error:
            raise BridgeError("CAPTURE_INDEX_UNREADABLE", "Check the capture status and retry") from error
        for capture in report["captures"]:
            market = str(capture.get("market_id", report.get("market_id")))
            common = {"market_id": market, "outcome": capture["outcome"],
                      "clock": "ARCHIVE_COLLECTOR" if "raw_event_types" in capture else "LOCAL_READER",
                      "retrieved_at_ns": report.get("retrieved_at_ns")}
            for row in capture.get("segments", []):
                fields = {k: row[k] for k in ("id", "status", "start_ns", "end_ns", "channels", "reason") if k in row}
                key = sha256_text(canonical_json([directory.name, common, fields,
                                                [d["sha256"] for d in row["datasets"]]]))
                yield directory, {**common, **fields, "segment_key": key}, row["datasets"]
            for exclusion in capture.get("excluded", []):
                yield directory, {**common, **exclusion, "status": "EXCLUDED"}, []
            if not capture.get("segments") and not capture.get("excluded"):
                yield directory, {**common, "status": "EXCLUDED", "reason": "NO_VERIFIED_BOOK"}, []


def select(product, directory, summary, datasets):
    from myrmeon_mcp_workbench import _register, BINDING
    from myrmeon_mcp_schema import validate
    if summary["status"] not in ("REPLAYABLE", "SNAPSHOT_ONLY") or not summary.get("channels", {}).get("BOOK_SNAPSHOT"):
        raise BridgeError("BOOK_EVIDENCE_REQUIRED", "No verified visible book. Prints and minute prices support estimates only.")
    if not datasets or len(datasets) > 16:
        raise BridgeError("BOOK_EVIDENCE_REQUIRED", "Missing or invalid segment datasets")
    selected, bindings, qualities, rows = [], [], [], []
    for item in datasets:
        binding = item["binding"]
        validate(BINDING, binding)
        path = (directory / item["path"]).resolve()
        if (not path.is_relative_to(directory.resolve()) or not path.is_file() or sha256_file(path) != item["sha256"]
                or binding["venue"] != "polymarket" or binding["product"] != "PREDICTION_CLAIM"
                or (bindings and binding["instrument"] != bindings[0]["instrument"])):
            raise BridgeError("DATASET_SEAL_MISMATCH", summary["id"])
        feed = {k: item["feed"][k] for k in ("format", "provenance", "rules_version")}
        if feed["format"] not in ("NORMALIZED_MARKET_EVENT_JSONL", "NORMALIZED_MARKET_EVENT_PARQUET"):
            raise BridgeError("INVALID_SEGMENT_FORMAT", summary["id"])
        history = product._native("history", {"feed": {**feed, "binding": binding, "path": str(path)},
                                               "offset": 0, "limit": 0})
        if history.get("ok") is False:
            raise BridgeError("INVALID_SEGMENT", summary["id"])
        qualities.append(history.get("quality"))
        identity = "pm-" + summary["segment_key"][:24] + "-" + item["sha256"][:24]
        rows.append({"id": identity, "label": summary["id"], "binding": binding,
                  "path": str(path), "feed": feed, "sha256": item["sha256"],
                  "segment_key": summary["segment_key"], "segment_status": summary["status"]})
        bindings.append(binding)
        selected.append({"alias": binding["alias"], "dataset_id": identity, "sha256": item["sha256"]})
    if not any(b["channel"] == "BOOK_SNAPSHOT" for b in bindings):
        raise BridgeError("BOOK_EVIDENCE_REQUIRED", summary["id"])
    if len({binding["alias"] for binding in bindings}) != len(bindings):
        raise BridgeError("SEGMENT_MISMATCH", "Non-unique source aliases")
    for row in rows:
        _register(product, "datasets", row)
    return {"datasets": selected, "source_bindings": bindings, "quality": qualities,
            "window": {k: summary[k] for k in ("start_ns", "end_ns")}, "segment": summary}


def call(product, name, args, ledger):
    root = folder_for(product)
    if name == "record_prediction_books":
        return start(product, args)
    if args.get("start_ns", 0) > args.get("end_ns", 2**63):
        raise BridgeError("INVALID_WINDOW", "Choose an increasing visibility interval")
    if "capture_id" not in args:
        ids = [p.name for p in sorted(root.glob("*")) if p.is_dir() and re.fullmatch(JOB["pattern"], p.name)]
        offset = args.get("offset", 0)
        return {"captures": ids[offset:offset+50], "next_offset": offset+50 if len(ids) > offset+50 else None}
    folder = root / args["capture_id"]
    if not folder.is_dir() or not folder.resolve().is_relative_to(root.resolve()):
        raise BridgeError("CAPTURE_NOT_FOUND", args["capture_id"])
    rows = []
    offset = args.get("offset", 0)
    for directory, summary, datasets in iterate(folder):
        if name == "select_prediction_segment":
            if summary.get("segment_key") == args["segment_key"]:
                return select(product, directory, summary, datasets)
            continue
        if any(args[k] != summary[k] for k in ("market_id", "outcome") if k in args):
            continue
        if summary.get("end_ns", 2**63) < args.get("start_ns", 0) or summary.get("start_ns", 0) > args.get("end_ns", 2**63):
            continue
        if offset:
            offset -= 1
            continue
        rows.append(summary)
        if len(rows) > 50:
            break
    if name == "select_prediction_segment":
        raise BridgeError("SEGMENT_NOT_FOUND", "Refresh the pinned segment list")
    return {**status(folder), "segments": rows[:50],
            "next_offset": args.get("offset", 0) + 50 if len(rows) > 50 else None}


if __name__ == "__main__":
    record(Path(sys.argv[1]), Path(sys.argv[2]))

