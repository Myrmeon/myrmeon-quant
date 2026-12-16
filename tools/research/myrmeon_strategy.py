"""Run a trusted Python callback against a local Myrmeon Replay backtest.

The caller imports the callback. No module, code or command comes from Replay.
The source digest covers the defining file, including its original line endings.
"""
from concurrent.futures import Future
import hashlib
import inspect
import json
import math
import os
from pathlib import Path
import re
import subprocess
from threading import Thread


def source_sha256(on_event):
    """Hash the raw Python source file defining on_event."""
    if not inspect.isfunction(on_event) or inspect.iscoroutinefunction(on_event):
        raise TypeError("on_event must be a synchronous Python function")
    source = inspect.getsourcefile(on_event)
    if not source or not Path(source).is_file():
        raise ValueError("on_event needs a readable source file")
    return hashlib.sha256(Path(source).read_bytes()).hexdigest()


def _decimal(value):
    return isinstance(value, str) and re.fullmatch(r"-?[0-9]+(?:\.[0-9]{1,8})?", value)


def _state(frame):
    value = frame.get("state")
    if type(value) is not str or len(value.encode("utf-8")) > 4096:
        raise ValueError("strategy state must be at most 4096 UTF-8 bytes")
    return value


def _reply(frame, identity, outputs, on_event):
    schema = frame.get("schema") if isinstance(frame, dict) else None
    fields = {"schema", "name", "version", "source_sha256", "id", "time_ns", "inputs"}
    stateful = schema == "myrmeon-strategy-step/2"
    if stateful:
        fields.update(("state", "event"))
        _state(frame)
        event = frame.get("event")
        if event is not None:
            if not isinstance(event, dict) or not isinstance(event.get("kind"), str) or not event["kind"]:
                raise ValueError("invalid strategy event")
            outputs = set()
    if (not stateful and schema != "myrmeon-strategy-step/1") or set(frame) != fields:
        raise ValueError("invalid strategy step schema")
    if type(frame.get("version")) is not int or any(frame.get(k) != v for k, v in identity.items()):
        raise ValueError("strategy name, version or source_sha256 mismatch")
    request_id = frame.get("id")
    time_ns = frame.get("time_ns")
    if not isinstance(request_id, str) or not re.fullmatch(r"[0-9a-fA-F]+", request_id):
        raise ValueError("invalid strategy step id")
    if not isinstance(time_ns, str) or not re.fullmatch(r"-?[0-9]+", time_ns):
        raise ValueError("invalid strategy step time_ns")
    values = frame.get("inputs")
    if not isinstance(values, dict) or not all(_decimal(v) for v in values.values()):
        raise ValueError("strategy inputs must be decimal strings")

    result = on_event(frame)
    if not isinstance(result, dict) or result.keys() != outputs:
        raise ValueError("on_event must return exactly the declared outputs")
    if any(v is not None and not _decimal(v) for v in result.values()):
        raise ValueError("strategy outputs must be decimal strings or None")
    reply = {"id": request_id, "outputs": result}
    if stateful:
        reply["state"] = _state(frame)
    return reply


def run_replay(replay, config, out, *, name, version, on_event, timeout=60):
    """Return Replay's COMPLETE report or raise. timeout covers the whole run.

    on_event(frame) receives decimal strings in frame["inputs"] and returns
    a dict of decimal strings or None. With events enabled, update frame["state"]
    with a UTF-8 string and return {} for a non-null frame["event"].
    Callbacks run serially on a daemon
    thread. Timeout kills Replay, but cannot interrupt arbitrary Python code.
    """
    if not math.isfinite(timeout) or timeout <= 0:
        raise ValueError("timeout must be positive and finite")
    binary = Path(replay).resolve(strict=True)
    if not binary.is_file() or (os.name == "nt" and binary.suffix.lower() != ".exe"):
        raise ValueError("supply the path to the local native Replay executable")
    config = Path(config).resolve(strict=True)
    out = Path(out).resolve()
    if out in (config, binary):
        raise ValueError("report path must differ from config and executable")
    if not isinstance(name, str) or not name or type(version) is not int or version < 1:
        raise ValueError("expected a strategy name and positive integer version")
    identity = {"name": name, "version": version, "source_sha256": source_sha256(on_event)}
    rules = json.loads(config.read_bytes())["strategy"]["program"]["rules"]
    action = rules[0]["action"]
    if action.get("kind") != "CUSTOM_STRATEGY" or action.get("language") != "PYTHON":
        raise ValueError("first rule must declare a Python custom strategy")
    if any(action.get(k) != v for k, v in identity.items()):
        raise ValueError("configured strategy name, version or source_sha256 mismatch")
    outputs = set(action["outputs"])
    if action.get("events"):
        raise ValueError("Use staged --strategy-profile replay for individual order and fill callbacks")

    command = [binary, "--strategy-stdio", "--config", config, "--out", out]
    with subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE) as process:
        done = Future()

        def serve():
            try:
                for line in process.stdout:
                    frame = json.loads(line)
                    if isinstance(frame, dict) and (frame.get("schema") == "myrmeon-strategy-step/2") != bool(action.get("events")):
                        raise ValueError("callback protocol differs from contract")
                    reply = _reply(frame, identity, outputs, on_event)
                    process.stdin.write((json.dumps(reply, separators=(",", ":"), ensure_ascii=False) + "\n").encode())
                    process.stdin.flush()
                done.set_result(process.wait())
            except BaseException as error:
                done.set_exception(error)

        try:
            Thread(target=serve, daemon=True).start()
            code = done.result(timeout)
            if code:
                raise subprocess.CalledProcessError(code, command)
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()
    report = json.loads(out.read_bytes())
    if report["outcome"]["status"] != "COMPLETE":
        raise ValueError("Replay did not produce a COMPLETE report")
    return report


def with_economic_events(rules, *, funding=False):
    """Bind current and previous economic facts. Native SET_STATE owns recovery.

    Works with Python and external Rust. The first frame carries an initial
    snapshot, never a fabricated fill. Later frames may combine several changes.
    """
    from copy import deepcopy
    result = deepcopy(rules)
    first = result[0]["action"]
    if first.get("kind") != "CUSTOM_STRATEGY" or first.get("language") not in ("PYTHON", "RUST_PROCESS"):
        raise ValueError("expected an external strategy as the first action")
    values = first["inputs"]
    extra = []
    def remember(key, operand):
        if key in values or "previous_" + key in values:
            raise ValueError("reserved event input " + key)
        name = "event_" + key
        if any(r["id"] == name or r["action"].get("name") == name for r in result):
            raise ValueError("reserved event register " + name)
        values[key] = operand
        values["previous_" + key] = dict(kind="STATE", name=name, initial="0")
        extra.append(dict(id=name, when=dict(kind="ALWAYS"),
                          action=dict(kind="SET_STATE", name=name, value=operand)))
    remember("initialized", dict(kind="CONST", value="1"))
    remember("settled", dict(kind="POSITION"))
    for key, field in (("working", "OPEN_ORDER_QUANTITY"), ("reserved", "CASH_RESERVED"),
                       ("fees", "QUOTE_FEES_PAID")):
        remember(key, dict(kind="ECONOMIC", field=field))
    if funding:
        remember("funding", dict(kind="ECONOMIC", field="SETTLED_FUNDING"))
    return result[:1] + extra + result[1:]


def economic_events(frame):
    """Return snapshot changes at a decision, never order or fill receipts."""
    from decimal import Decimal
    x = frame["inputs"]
    if Decimal(x["previous_initialized"]) == 0:
        return ["SNAPSHOT"]
    return [event for key, event in (
        ("settled", "POSITION_CHANGED"), ("working", "OPEN_QUANTITY_CHANGED"),
        ("reserved", "RESERVATION_CHANGED"), ("fees", "FEES_CHANGED"),
        ("funding", "FUNDING_CHANGED"))
        if key in x and Decimal(x[key]) != Decimal(x["previous_" + key])]

