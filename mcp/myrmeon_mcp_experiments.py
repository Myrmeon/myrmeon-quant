"""Principal-owned external research. Native tasks remain authoritative in the ledger."""
from datetime import datetime, timezone
import hashlib
import heapq
import json
import re
import time

from myrmeon_mcp_ledger import atomic_write_text, canonical_json, file_lock, sha256_text
from myrmeon_mcp_rustbridge import BridgeError


def obj(fields, required=None):
    return {"type": "object", "properties": fields, "additionalProperties": False,
            "required": list(fields if required is None else required)}


def array(items, maximum=32):
    return {"type": "array", "items": items, "maxItems": maximum}


TEXT = {"type": "string", "minLength": 1, "maxLength": 500}
DIGEST = {"type": "string", "pattern": "^[0-9a-f]{64}$"}
KEY = {"type": "string", "pattern": "^exp-[0-9a-f]{64}$"}
REF = obj({"id": TEXT, "sha256": DIGEST})
WINDOW = obj({"start_utc": TEXT, "end_utc": TEXT})
FIELDS = {"hypothesis": TEXT, "market": TEXT, "contract": TEXT, "direction": TEXT,
          "status": {"enum": ["COMPLETE", "FAILED", "SKIPPED", "MISSING_DATA"]},
          "parameter_version": TEXT, "parameters": {"type": "object", "maxProperties": 64},
          "window": WINDOW, "sources": array(REF), "execution": TEXT, "fees": TEXT,
          "slippage": TEXT, "latency": TEXT, "initial_capital": TEXT,
          "metrics": {"type": "object", "maxProperties": 64}, "report": REF, "evidence": array(REF),
          "task_ids": array({"type": "string", "pattern": "^task-[A-Za-z0-9_-]{1,100}$"}),
          "sample_size": {"type": "integer", "minimum": 0}, "result": TEXT}
SCHEMAS = {
    "register_research_experiment": obj({**FIELDS, "parent_id": KEY, "preview": {"type": "boolean"},
                                         "strategy_id": TEXT}, FIELDS),
    "list_research_experiments": obj({
        "source": {"enum": ["ALL", "EXTERNAL", "NATIVE"]},
        "report_id": TEXT, "task_id": TEXT,
        "before": obj({"created_at_ns": {"type": "integer", "minimum": 0}, "id": TEXT}),
        "limit": {"type": "integer", "minimum": 1, "maximum": 100}}, []),
    "read_research_experiment": obj({"experiment_id": KEY}),
}
DESCRIPTIONS = {
    "register_research_experiment": "Preview or register an immutable external simulation. References are relative to research-reports. Use parent_id for revisions, explicit UTC and SHA-256. Never creates a Backtest task.",
    "list_research_experiments": "Page external simulations or a combined ALL timeline with native Backtests by exact principal, report or task.",
    "read_research_experiment": "Read an external simulation and reverify its report and evidence against pinned bytes.",
}


def verified(root, ref, markdown=False):
    name = ref["id"]
    if (not name or any(c in name for c in '\\:\0') or len(name) > 300
            or any(p in ("", ".", "..") or p.endswith((" ", ".")) for p in name.split("/"))
            or (markdown and not name.endswith(".md"))):
        raise BridgeError("INVALID_RESEARCH_REFERENCE", "Use a relative research-reports identifier")
    root = root.resolve()
    target = root / name
    if not target.resolve().is_relative_to(root) or target.is_symlink():
        raise BridgeError("INVALID_RESEARCH_REFERENCE", "Outside research-reports")
    try:
        if not target.is_file():
            return "MISSING"
        if markdown and target.stat().st_size > 262144:
            return "TOO_LARGE"
        with target.open("rb") as stream:
            actual = hashlib.file_digest(stream, "sha256").hexdigest()
        return "VERIFIED" if actual == ref["sha256"] else "HASH_MISMATCH"
    except OSError:
        return "UNREADABLE"


def integrity(product, row):
    root = product.data_root / "research-reports"
    return {"report": verified(root, row["report"], True),
            "evidence": [verified(root, ref) for ref in row["evidence"]]}


def identity(principal, payload):
    return "exp-" + sha256_text(canonical_json([principal, payload]))


def load(product, key):
    if not re.fullmatch(KEY["pattern"], key):
        raise BridgeError("EXPERIMENT_NOT_FOUND", "Invalid experiment identity")
    path = product.state / "experiments" / (key + ".json")
    try:
        row = json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError as error:
        raise BridgeError("EXPERIMENT_NOT_FOUND", key) from error
    payload = {k: row[k] for k in SCHEMAS["register_research_experiment"]["properties"] if k in row}
    if row["principal"] != product.principal or row["experiment_id"] != key or identity(product.principal, payload) != key:
        raise BridgeError("EXPERIMENT_INTEGRITY_FAILED", key)
    return row


def register(product, args, ledger):
    payload = dict(args)
    preview = payload.pop("preview", False)
    try:
        window = [datetime.fromisoformat(payload["window"][key]) for key in ("start_utc", "end_utc")]
        if any(dt.utcoffset() != timezone.utc.utcoffset(dt) for dt in window) or window[0] >= window[1]:
            raise ValueError
        if len(json.dumps(payload, allow_nan=False).encode()) > 65536:
            raise ValueError
    except (ValueError, OverflowError) as error:
        raise BridgeError("INVALID_EXPERIMENT", "Use an increasing UTC window and at most 64 KiB") from error
    key = identity(product.principal, payload)
    folder = product.state / "experiments"
    path = folder / (key + ".json")
    if path.exists():
        row = load(product, key)
        return {"experiment": row, "integrity": integrity(product, row), "existing": True}
    parent = load(product, payload["parent_id"]) if "parent_id" in payload else None
    for task_id in payload["task_ids"]:
        task = ledger.get_task(task_id)
        if not task or task["principal"] != product.principal or task["task_type"] != "BACKTEST":
            raise BridgeError("UNKNOWN_BACKTEST_TASK", task_id)
    if not payload["sources"] and payload["status"] == "COMPLETE":
        raise BridgeError("EXPERIMENT_SOURCE_REQUIRED", "Supply a checksum-pinned source")
    checks = integrity(product, payload)
    row = {**payload, "experiment_id": key, "principal": product.principal, "source": "EXTERNAL",
           "lineage_id": parent["lineage_id"] if parent else key,
           "revision": parent["revision"] + 1 if parent else 1,
           "parameter_sha256": sha256_text(canonical_json(payload["parameters"]))}
    if preview:
        return {"experiment": row, "preview": True, "integrity": checks}
    if any(status != "VERIFIED" for status in [checks["report"], *checks["evidence"]]):
        raise BridgeError("EXPERIMENT_REFERENCE_FAILED", canonical_json(checks))
    folder.mkdir(parents=True, exist_ok=True)
    with file_lock(folder / ".register.lock"):
        if path.exists():
            row = load(product, key)
        else:
            row["created_at_ns"] = time.time_ns()
            atomic_write_text(path, canonical_json(row))
    return {"experiment": row, "integrity": checks}


def timeline(product, args, ledger):
    source = args.get("source", "EXTERNAL")
    limit = args.get("limit", 25)
    cursor = args.get("before")
    before = (cursor["created_at_ns"], cursor["id"]) if cursor else None

    def candidates():
        if source != "NATIVE":
            for path in (product.state / "experiments").glob("exp-*.json"):
                row = load(product, path.stem)
                if "report_id" in args and args["report_id"] != row["report"]["id"]:
                    continue
                if "task_id" in args and args["task_id"] not in row["task_ids"]:
                    continue
                yield {k: row[k] for k in ("source", "created_at_ns", "experiment_id", "status", "market",
                                            "sample_size", "result", "hypothesis", "revision")}
        if source != "EXTERNAL" and "report_id" not in args:
            for task in ledger.iter_tasks():
                if task.get("principal") != product.principal or task.get("task_type") != "BACKTEST":
                    continue
                if "task_id" in args and args["task_id"] != task["task_id"]:
                    continue
                yield {"source": "NATIVE", "task_id": task["task_id"], "created_at_ns": task["created_at_ns"],
                       "market": (task.get("execution_scope") or {}).get("instrument"),
                       "status": task.get("state"),
                       "result": ("INCOMPLETE_COVERAGE" if task.get("outcome_status") == "COMPLETE"
                                  and task.get("result_may_be_presented_as_complete") is False else task.get("outcome_status")),
                       "hypothesis": task.get("strategy_id"), "sample_size": (task.get("result") or {}).get("market_events")}

    def position(row):
        return row["created_at_ns"], row.get("experiment_id") or row["task_id"]

    rows = heapq.nlargest(limit + 1, (r for r in candidates() if not before or position(r) < before), key=position)
    next_page = None
    if len(rows) > limit:
        stamp, key = position(rows[limit - 1])
        next_page = {"created_at_ns": stamp, "id": key}
    return {"experiments": rows[:limit], "before": next_page}


def call(product, name, args, ledger):
    if name == "register_research_experiment":
        return register(product, args, ledger)
    if name == "list_research_experiments":
        return timeline(product, args, ledger)
    row = load(product, args["experiment_id"])
    return {"experiment": row, "integrity": integrity(product, row)}

