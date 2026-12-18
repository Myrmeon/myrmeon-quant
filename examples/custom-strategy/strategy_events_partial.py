"""Synthetic first-leg strategy for tools/check_strategy_event_partial.py.

The program is a step/2 external callback (``events: true``). It requests a
single GTC BUY 10 on the first flat decision and never asks for another order,
so a partial fill leaves the original remainder open and no second leg is
written. Observations update only its durable JSON state (no outputs).
"""
import json


def _load(value):
    return json.loads(value) if value else {}


def _save(frame, memory):
    frame["state"] = json.dumps(memory, sort_keys=True, separators=(",", ":"))
    return memory


def on_event(frame):
    memory = _load(frame.get("state"))
    memory.setdefault("schema", "strategy-events-partial/1")
    memory.setdefault("entered", False)
    memory.setdefault("decision_count", 0)
    memory.setdefault("first_decision", None)
    memory.setdefault("last_decision", None)
    memory.setdefault("event_counts", {})
    memory.setdefault("fills", [])
    event = frame.get("event")
    if event is not None:
        # Observations carry no decision inputs and produce no outputs.
        if frame["inputs"]:
            raise ValueError("observation must not carry decision inputs")
        kind = event["kind"]
        memory["event_counts"][kind] = memory["event_counts"].get(kind, 0) + 1
        if kind == "FILL_APPLIED":
            report = event.get("report") or {}
            memory["fills"].append({
                "kind": kind,
                "order_id": event["order_id"],
                "fill_ref": event.get("fill_ref"),
                "qty": report.get("qty"),
                "price": report.get("price"),
                "fee": report.get("fee"),
                "epoch": event["epoch"],
                "sequence": event["sequence"],
                "time_ns": event["time_ns"],
            })
        _save(frame, memory)
        return {}
    inputs = frame["inputs"]
    memory["decision_count"] += 1
    decision = {
        "position": inputs.get("position"),
        "reserved": inputs.get("reserved"),
        "bid": inputs.get("bid"),
    }
    if memory["first_decision"] is None:
        memory["first_decision"] = decision
    memory["last_decision"] = decision
    if not memory["entered"] and inputs.get("position") == "0":
        memory["entered"] = True
        _save(frame, memory)
        return {"target": "10"}
    _save(frame, memory)
    return {"target": "0"}
