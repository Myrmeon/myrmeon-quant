"""First-run and operator commands for the Windows Myrmeon distribution."""
from __future__ import annotations

import argparse
from contextlib import ExitStack
from datetime import datetime, timezone
from hashlib import file_digest, sha256
import ipaddress
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import socket
import subprocess
import sys
from tempfile import TemporaryDirectory
import time
from urllib.parse import urlsplit
from uuid import uuid4

sys.dont_write_bytecode = True
PROGRAM = Path(__file__).resolve().parents[1]
PROFILES = ("paper-spot", "controlled-binance-spot", "live-binance-spot",
            "live-binance-usdm", "live-polymarket")
NATIVE_MODE = ("LIVE", "LIVE_CONTROLLED")
NATIVE_BINS = {
    "journal": "myrmeon-journal", "venue": "myrmeon-sim-venue",
    "service": "myrmeon-trading-service", "reader": "myrmeon-reader",
    "worker": "myrmeon-strategy-worker",
}


def document(path):
    value = json.loads(path.read_text(encoding="utf-8-sig"))
    if not isinstance(value, dict):
        raise ValueError(f"Expected a JSON object in {path}")
    return value


def write(path, value):
    text = json.dumps(value, ensure_ascii=False, indent=2) + "\n"
    with path.open("x", encoding="utf-8", newline="\n") as stream:
        stream.write(text)


def binary(name):
    return PROGRAM / "bin" / (name + (".exe" if os.name == "nt" else ""))


def native(name, *arguments, request=None, timeout=45):
    encoded = None if request is None else json.dumps(request).encode()
    output = subprocess.run([binary(name), *arguments], input=encoded,
                            capture_output=True, timeout=timeout, check=False)
    if output.returncode:
        raise ValueError(output.stderr.decode(errors="replace").strip()
                         or f"{name} exited with code {output.returncode}")
    return json.loads(output.stdout)


def use_external(path):
    path = path.resolve()
    if path.is_relative_to(PROGRAM):
        raise ValueError("Use a directory outside the program installation")
    return path


def loopback(host):
    if not host:
        return False
    try:
        return ipaddress.ip_address(host).is_loopback
    except ValueError:
        return host == "localhost"


def local_addr(value):
    address = urlsplit("//" + value)
    if not loopback(address.hostname) or not address.port or address.username or address.path:
        raise ValueError("Expected a loopback address with an explicit port")
    return value


def ports(count):
    with ExitStack() as stack:
        listeners = [stack.enter_context(socket.socket()) for _ in range(count)]
        for listener in listeners:
            listener.bind(("127.0.0.1", 0))
        return [f"127.0.0.1:{listener.getsockname()[1]}" for listener in listeners]


def binding(market, alias, channel, schema, fields, scope):
    return {"schema": "myrmeon-source-binding/1", "alias": alias, **market, "channel": channel,
            "schema_version": schema, "required_fields": fields, "required_depth": 1,
            "freshness_ns": 0, "authorized_scope": scope}


def compare(left, op, value):
    return {"kind": "COMPARE", "left": left, "op": op, "right": {"kind": "CONST", "value": value}}


def rule(tag, when, amount):
    return {"id": tag, "when": when, "action": {"kind": "TARGET_POSITION_IOC",
            "quantity": {"kind": "CONST", "value": amount}, "price_offset_bps": 0}}


def compose(strategy, market, source, rules):
    return {"strategy_id": strategy, "strategy_version": "v1", "execution_scope": market,
            "component_plan": {"plan_id": "raw-only", "instances": [], "edges": [], "max_nodes": 8, "max_depth": 4},
            "source_bindings": [source], "decision_triggers": [source["channel"]],
            "order_deadline_ns": 2_000_000_000, "program": {"schema": "myrmeon-strategy-ir/1", "rules": rules}}


def research_example(args):
    examples = use_external(args.config_root) / "research-example"
    examples.mkdir()
    market = {"venue": "sim", "product": "SPOT", "instrument": "BTCUSDT"}
    scope = "data:controlled:read"
    source = binding(market, "book", "BOOK_SNAPSHOT", "synthetic-spot/1", ["best_bid", "best_ask"], scope)
    data = examples / "synthetic-book.jsonl"
    with data.open("x", encoding="utf-8", newline="\n") as stream:
        for index, bid in enumerate((99, 111, 109)):
            row = {"ts_ns": 1_700_000_000_000_000_000 + index * 1_000_000_000, "last_price": str(bid),
                   "bids": [{"price": str(bid), "qty": "10"}], "asks": [{"price": str(bid + 1), "qty": "10"}]}
            stream.write(json.dumps(row) + "\n")
    with data.open("rb") as stream:
        digest = file_digest(stream, "sha256").hexdigest()
    target = {"id": "example-spot", "execution_scope": market, "base": "BTC", "quote": "USDT", "fee_bps": 0,
              "domain": {**market, "domain_id": "example-spot", "risk_domain": "example-spot", "account": "simulation"},
              "balances": {"USDT": "500", "BTC": "0"}, "allocation": {"asset": "USDT", "amount": "500"},
              "risk": {"capital": "500", "limits": {"min_order_notional": "1", "max_order_notional": "200",
                       "max_in_flight_notional": "400", "max_open_orders": 4, "price_band_bps": 500}},
              "max_events": 100}
    dataset = {"id": "example-book", "label": "Synthetic book in quote per BTC", "path": data.name,
               "sha256": digest, "binding": source, "feed": {"format": "SYNTHETIC_SPOT_BOOK_JSONL",
               "provenance": "CONTROLLED_SYNTHETIC", "rules_version": "synthetic-spot/1"}}
    catalog = examples / "catalog.json"
    write(catalog, {"schema": "myrmeon-research-catalog/1", "datasets": [dataset], "targets": [target]})
    raw_bid = {"kind": "RAW_FIELD", "alias": "book", "field": "best_bid"}
    open_book = {"kind": "OR", "items": [compare(raw_bid, "EQ", "99"), compare(raw_bid, "EQ", "98")]}
    stop_buy = {"kind": "AND", "items": [open_book, compare({"kind": "RAW_FIELD", "alias": "book",
               "field": "best_ask"}, "LE", "100")]}
    request = compose("example-research", market, source, [rule("buy", stop_buy, "1"),
                      rule("close", compare(raw_bid, "EQ", "111"), "0")])
    submit = {"target_id": target["id"], "datasets": [{"dataset_id": dataset["id"], "alias": "book", "sha256": digest}],
              "initial_capital": "500"}
    write(examples / "compose.json", request)
    write(examples / "submit.json", submit)
    return {"catalog": str(catalog), "compose": request, "submit": submit}


def venue_example(args):
    target = PROGRAM / "config" / (args.profile + ".lane.json")
    symbol = getattr(args, "public_spot_symbol", None)
    if symbol is not None:
        match = re.fullmatch(r"([A-Z0-9]{1,20})USDT", symbol.upper())
        if args.profile != "paper-spot" or not match:
            raise ValueError("--public-spot-symbol requires the paper-spot profile and a Binance Spot USDT symbol")
        base = match.group(1)
        instrument = match.group()
        spec = document(target)
        service = spec["service"]
        reader = spec["reader"]
        reader.pop("fixture")
        reader.update(instrument=instrument, wire_public_ws="OFFICIAL", wire_rest_base="https://api.binance.com",
                      authorized_scope="data:public:binance-spot")
        service["domain"]["instrument"] = instrument
        service["market_sources"][0].update(instrument=instrument, authorized_scope=reader["authorized_scope"])
        service.update(base=base, balances={base: "0", "USDT": "0"}, allocations=[])
        service["capital"]["cap"] = "0"
        service["limits"].update(max_order_notional="0", max_in_flight_notional="0", max_open_orders=0)
        spec["managed_strategies"] = []
        destination = use_external(args.output)
        destination.parent.mkdir(parents=True, exist_ok=True)
        write(destination, spec)
        return {"profile": args.profile, "spec": str(destination), "instrument": instrument, "purpose": "PUBLIC_RESEARCH"}
    args.output.parent.mkdir(parents=True, exist_ok=True)
    with target.open("rb") as source, args.output.open("xb") as output:
        shutil.copyfileobj(source, output)
    return {"profile": args.profile, "spec": str(args.output.resolve())}


def validated_live_request(request, mode="LIVE"):
    request = request.get("request", request)
    manifest = request["manifest"]
    if mode not in NATIVE_MODE or mode not in manifest["mode_compat"]:
        raise ValueError(f"Compose for the intended scope. This manifest does not declare {mode} compatibility")
    if not manifest.get("order_deadline_ns"):
        raise ValueError("Compose with an explicit order_deadline_ns for Live")
    validation = native("examples/validate_strategy_manifest", request=request)
    if not validation.get("ok"):
        raise ValueError("Native validator refused the LIVE manifest")
    return request, validation


def native_request(args):
    request, validation = validated_live_request(document(args.input))
    write(use_external(args.output), request)
    return {"request": str(args.output.resolve()), "validation": validation}


def live_account(market, account_id=None, expected_revision=None):
    candidates = [row for row in native("myrmeon-control", "credentials", "status")["accounts"]
                  if row["environment"] == "LIVE" and row["state"] == "CONFIGURED"
                  and all(row[key] == market[key] for key in ("venue", "product"))
                  and (account_id is None or row["account_id"] == account_id)]
    if len(candidates) != 1:
        raise ValueError("Select one configured Live account matching the lane venue and product")
    account = candidates[0]
    if expected_revision is not None and account["revision"] != expected_revision:
        raise ValueError("The configured account revision changed. Review the current account before preparing")
    return account


def private_pg(path):
    config = document(path)
    config = config.get("pg", config)
    if (set(config) - {"host", "port", "user", "password", "database"}
            or not loopback(config.get("host"))
            or type(config.get("port")) is not int or not 0 < config["port"] <= 65535
            or not config.get("user") or config.get("database") in (None, "", "postgres", "template0", "template1")):
        raise ValueError("Use an approved loopback PostgreSQL role and dedicated database in pg config")
    return config


def repair_paper(args):
    if args.lane:
        if any((args.service, args.journal, args.venue)):
            raise ValueError("Use the existing lane or explicitly identify its Service, Journal and SimVenue")
        lane = use_external(args.lane)
        configs = document(lane / "supervisor.json")["components"]
        args.service, args.journal, args.venue = (
            (lane / configs[key]["config"]).resolve(strict=True) for key in ("service", "journal", "venue"))
    if not all((args.service, args.journal, args.venue)):
        raise ValueError("Select the existing Paper lane or its three existing peer configurations")
    if args.output is None:
        args.output = args.service.with_name(args.service.stem + "-recovery.json")
    service = document(args.service)
    journal = document(args.journal)
    venue = document(args.venue)
    domain = service["domain"]
    if service["mode"] != "PAPER" or domain.get("product", "SPOT") != "SPOT" or "adapter" in service["venue"]:
        raise ValueError("Use the closed local Spot Paper Journal and SimVenue for this repair")
    for field in ("boot_file", "ready_file", "status_file", "stop_file"):
        if not Path(service[field]).is_absolute():
            raise ValueError(f"Resolve the existing service.{field} before changing launch paths")
    for role, peer in (("journal", journal), ("venue", venue)):
        local_addr(peer["bind"])
        if (Path(peer["boot_file"]).resolve() != Path(service["boot_file"]).resolve()
                or service[role]["addr"] != peer["bind"] or service[role]["token"] != peer["token"]):
            raise ValueError(f"Existing {role} peer does not match the Service")
    if (venue.get("product", "SPOT") != "SPOT" or venue["timeline"] != service["timeline"]
            or any(venue[key] != domain[key] for key in ("account", "venue", "instrument"))
            or any(venue[key] != service[key] for key in ("base", "quote"))):
        raise ValueError("Existing simulator identity and settlement assets do not match the Service")
    tape = Path(venue["tape_path"])
    if not tape.is_absolute() or not tape.is_file():
        raise ValueError("Provide the existing absolute SimVenue tape path")
    recovery = service.get("recovery", {}).copy()
    pg = private_pg(args.journal)
    if (recovery.get("pg", pg) != pg or recovery.get("venue_tape", str(tape)) != str(tape)):
        raise ValueError("Existing recovery evidence differs from the running lane configuration")
    service["recovery"] = {**recovery, "pg": pg, "venue_tape": str(tape)}
    output = use_external(args.output)
    if output.parent != args.service.resolve().parent:
        raise ValueError("Write the candidate beside the current Service config to preserve relative paths")
    if output.exists():
        if document(output) != service:
            raise ValueError("Review the existing recovery candidate or choose a new output path")
    else:
        write(output, service)
    return {"mode": "PAPER", "service_config": str(output), "risk_domain": domain["risk_domain"]}


def reader_sources(reader, mode):
    if "wire_public_ws" in reader:
        ws = urlsplit(reader["wire_public_ws"])
        if reader["wire_public_ws"] != "OFFICIAL" and (
                ws.scheme not in ("ws", "wss") or not ws.hostname or ws.username or ws.password
                or (ws.scheme == "ws" and not loopback(ws.hostname))):
            raise ValueError("Reader requires WSS or loopback WS without URL credentials")
        if reader.get("wire_protocol") != "polymarket":
            rest = urlsplit(reader.get("wire_rest_base", ""))
            if (rest.scheme not in ("https", "http") or not rest.hostname or rest.username or rest.password
                    or (rest.scheme == "http" and not loopback(rest.hostname))):
                raise ValueError("Choose wire_rest_base explicitly alongside the Binance WebSocket")
            if loopback(ws.hostname) != loopback(rest.hostname):
                raise ValueError("Use both loopback WS and loopback REST for an offline fixture")
        if mode == "LIVE_CONTROLLED" and not loopback(ws.hostname):
            raise ValueError("The controlled lane requires local market sources")
    for field in ("wire_public_addr", "wire_loopback_addr"):
        if field in reader:
            local_addr(reader[field])
    selected = [key for key in ("dataset", "wire_public_ws", "wire_public_addr", "wire_loopback_addr", "fixture")
                if key in reader]
    if len(selected) != 1:
        raise ValueError("Choose one Reader source: file, explicit fixture, WebSocket, or loopback TCP")


def scope_difference(requested, allowed):
    mismatch = []
    for source in requested:
        identity = {key: source[key] for key in ("venue", "product", "instrument")}
        grant = next((row for row in allowed if all(row[key] == val for key, val in identity.items())), None)
        reason = None
        if not grant:
            reason = "UNAUTHORIZED_SOURCE"
        elif source["authorized_scope"] != grant["authorized_scope"]:
            reason = "UNAUTHORIZED_DATA_SCOPE"
        elif source["channel"] not in grant["channels"]:
            reason = "UNAUTHORIZED_CHANNEL"
        if reason:
            mismatch.append({"reason": reason, "requested": {**identity, "channel": source["channel"],
                             "authorized_scope": source["authorized_scope"]}, "authorized": grant})
    if mismatch:
        raise ValueError(json.dumps({"market_source_difference": mismatch}))


def fixture_book(path, symbol):
    """Generate an offline snapshot followed by continuously changing top sizes."""
    with path.open("x", encoding="utf-8", newline="\n") as stream:
        snapshot = {"lastUpdateId": 100, "bids": [["100", "50"], ["99", "30"]], "asks": [["101", "50"], ["102", "50"]]}
        stream.write(json.dumps(snapshot) + "\n")
        start_ms = time.time_ns() // 1_000_000
        for offset in range(1, 5400):
            row = {"e": "depthUpdate", "E": start_ms + offset * 100, "s": symbol,
                   "U": 100 + offset, "u": 100 + offset, "b": [["100", str(50 + offset % 2)]], "a": [["101", "50"]]}
            stream.write(json.dumps(row) + "\n")


def checked_path(raw, base):
    path = base / Path(raw)
    return str(path.resolve(strict=True))


def authorization_expiry_ns(value):
    """Parse an explicit offset without consulting the host's time zone."""
    eastern = re.fullmatch(r"(\d{4}-\d{2}-\d{2}) (\d{1,2}):([0-5]\d) (AM|PM) (EST|EDT)", value)
    if eastern:
        day, hour, minute, meridiem, zone = eastern.groups()
        if not 1 <= int(hour) <= 12:
            raise argparse.ArgumentTypeError("12-hour authorization time must use an hour from 1 to 12")
        hour24 = int(hour) % 12 + (12 if meridiem == "PM" else 0)
        offset = "-05:00" if zone == "EST" else "-04:00"
        value = f"{day}T{hour24:02d}:{minute}:00{offset}"
    if (not re.fullmatch(r"\d{4}-\d{2}-\d{2}T\d{2}:[0-5]\d:[0-5]\d(?:Z|[+-]\d{2}:[0-5]\d)", value)
            or value.endswith("-00:00")):
        raise argparse.ArgumentTypeError("Specify a numeric UTC offset or Z, or use YYYY-MM-DD h:mm AM/PM EST/EDT")
    try:
        elapsed = datetime.fromisoformat(value) - datetime(1970, 1, 1, tzinfo=timezone.utc)
    except ValueError as error:
        raise argparse.ArgumentTypeError("Invalid authorization date, time or UTC offset") from error
    expiry = (elapsed.days * 86400 + elapsed.seconds) * 1_000_000_000
    if not 0 < expiry <= 2**63 - 1:
        raise argparse.ArgumentTypeError("Authorization expiry must fit a positive UTC Unix nanosecond timestamp")
    return expiry


def prepare(args):
    lane = use_external(args.lane)
    if lane.exists():
        raise ValueError("Lane already exists. Use start with the existing folder and economic identity")
    spec = document(args.spec)
    if spec["schema"] != "myrmeon-lane/1":
        raise ValueError("Expected schema myrmeon-lane/1")
    mode = spec["mode"]
    if mode not in ("PAPER", *NATIVE_MODE):
        raise ValueError("Select PAPER, LIVE_CONTROLLED or LIVE explicitly")
    grant = spec.get("live_grant", {})
    single_id = getattr(args, "single_execution_id", None)
    if single_id is not None and (mode not in NATIVE_MODE or not re.fullmatch(r"[A-Za-z0-9_.-]{1,96}", single_id)):
        raise ValueError("--single-execution-id requires a native lane and a stable ID of 1–96 letters, digits, dots, underscores or hyphens")
    expiry_override = getattr(args, "strategy_authorization_expires_at_ns", None)
    if expiry_override is not None:
        grant = {**grant, "expires_at_ns": expiry_override}
    if "expires_at_ns" in grant:
        expiry = grant["expires_at_ns"]
        if mode != "LIVE" or type(expiry) is not int or not 0 < expiry <= 2**63 - 1:
            raise ValueError("Strategy authorization expiry requires Live and a positive signed 64-bit UTC Unix nanosecond timestamp")
    delegation_hours = getattr(args, "delegate_paper_hours", None)
    if delegation_hours is not None and (mode != "PAPER" or delegation_hours <= 0):
        raise ValueError("Paper delegation requires a new PAPER lane and positive hours")
    pg = private_pg(args.pg_config)
    service = spec["service"].copy()
    capital_management = getattr(args, "capital_management", False) or service.get("capital_management") is True
    if capital_management:
        if (mode != "LIVE" or single_id is not None or grant or service.get("execution_authorizations")
                or service.get("allocations") or service.get("inventory")):
            raise ValueError("Capital management requires a new LIVE lane with empty allocations and inventory, and no static strategy grant")
        service["capital_management"] = True
    band = getattr(args, "price_band_bps", None)
    if band is not None:
        if not 0 <= band <= 10_000:
            raise ValueError("--price-band-bps must be between 0 and 10000")
        service["limits"] = {**service["limits"], "price_band_bps": band}
    for key in ("rate_capacity", "rate_refill_per_second"):
        value = getattr(args, key, None)
        if value is not None:
            if not 0 <= value <= (1 << 63) - 1:
                raise ValueError(f"{key} must be a nonnegative signed 64-bit integer")
            service[key] = value
    if service.get("rate_capacity", 50) > 0 and service.get("rate_refill_per_second", 50) == 0:
        raise ValueError("A positive rate capacity requires a positive refill rate")
    domain = service["domain"].copy()
    market = {key: domain[key] for key in ("venue", "product", "instrument")}
    source_dir = args.spec.resolve().parent
    uid = "lane-" + uuid4().hex[:20]
    domain["domain_id"] = domain.get("domain_id") or uid
    domain["risk_domain"] = domain.get("risk_domain") or uid
    if mode == "PAPER":
        domain["account"] = domain.get("account") or uid
    if mode == "LIVE":
        venue = service["venue"].copy()
        configured = {value for value in (domain.get("account"), venue.get("credential_ref"))
                      if value and value != "replace-with-vault-account"}
        if len(configured) > 1 or (args.account and configured and args.account not in configured):
            raise ValueError("Account selection must agree with the prepared lane specification")
        account = live_account(market, args.account or next(iter(configured), None),
                               venue.get("credential_revision") if configured else None)
        domain["account"] = account["account_id"]
        service["venue"] = {**venue, "credential_ref": account["account_id"], "credential_revision": account["revision"]}
    if not re.fullmatch(r"[a-z0-9_-]{1,64}", domain.get("account", "")):
        raise ValueError("Set service.domain.account to the exact local credential account ID")
    principal = spec["principal"]
    worker_request = args.strategy_request or spec.get("worker_request")
    if capital_management and worker_request:
        raise ValueError("Remove worker_request when preparing a capital-managed lane")
    if single_id is not None and not worker_request:
        raise ValueError("Single execution requires a composed native contract")
    if mode == "PAPER" and worker_request:
        raise ValueError("Paper workers require a scoped installation through submit_strategy_plan")
    if mode == "LIVE" and not capital_management and not worker_request:
        raise ValueError("Set worker_request to a composed, reviewed native manifest and program JSON")
    journal_addr, service_addr, sim_addr = ports(3)
    token, control_token = secrets.token_urlsafe(32), secrets.token_urlsafe(32)
    scope = f"{domain['venue']}-{domain['instrument']}"
    common = {"boot_file": str(lane / "boot"), "token": token, "timeline": uid}
    reader = spec["reader"].copy()
    reader_market = {key: reader[key] for key in market}
    declared_channels = reader.pop("channels", [])
    reader_sources(reader, mode)
    allowed_sources = service["market_sources"]
    scope_difference([{**reader_market, "channel": channel, "authorized_scope": reader["authorized_scope"]}
                      for channel in declared_channels], allowed_sources)
    service.update(common, domain=domain, mode=mode, bind=service_addr, control_token=control_token,
                   ready_file=str(lane / "service-ready.json"), status_file=str(lane / "service-status.json"),
                   stop_file=str(lane / "service-stop.json"), logical_run=uid, client_namespace=uid,
                   journal={"addr": journal_addr, "token": token})
    recovery = service.get("recovery", {}).copy()
    for key in ("account_witness", "approval_file"):
        if key in recovery:
            recovery[key] = checked_path(recovery[key], source_dir)
    if "account_witness" in recovery:
        with Path(recovery["account_witness"]).open("rb") as stream:
            witness_sha = file_digest(stream, "sha256").hexdigest()
        if recovery.get("account_witness_sha256", witness_sha) != witness_sha:
            raise ValueError("The configured recovery account witness digest changed")
        recovery["account_witness_sha256"] = witness_sha
    recovery["pg"] = pg
    service["recovery"] = recovery
    if service.get("allow_auto_recovery") and "approval_file" not in recovery:
        raise ValueError("Configure an external recovery.approval_file for approved economic recovery")
    journal = {"bind": journal_addr, "token": token, "boot_file": common["boot_file"], "pg": pg,
               "state_dir": str(lane / "journal"), "ready_file": str(lane / "journal-ready.json")}
    journal_options = spec.get("journal", {})
    if not isinstance(journal_options, dict) or journal_options.keys() - {"identity_index", "rolling_prefix"}:
        raise ValueError("Lane journal options are identity_index and rolling_prefix")
    journal.update(journal_options)
    configs = {"journal": journal, "service": service, "reader": reader}
    reader.update(common, service_addr=service_addr, ready_file=str(lane / "reader-ready.json"), raw_dir=str(lane / "raw"))
    if "dataset" in reader:
        reader["dataset"] = checked_path(reader["dataset"], source_dir)
    if mode == "PAPER":
        tape = str(lane / "venue-tape.jsonl")
        recovery["venue_tape"] = tape
        service["venue"] = {"addr": sim_addr, "token": token}
        sim = spec["sim_venue"].copy()
        sim.update(common, **market, bind=sim_addr, account=domain["account"], base=service["base"],
                   quote=service["quote"], fee_bps=service["fee_bps"], tape_path=tape,
                   ready_file=str(lane / "venue-ready.json"))
        configs["venue"] = sim
        service["strategy_management"] = {"principal": principal, "managed_strategies": spec["managed_strategies"],
                                          "approvals_file": str(lane / "approvals.json")}
    else:
        if service["venue"]["credential_ref"] != domain["account"] or int(service["venue"]["credential_revision"]) <= 0:
            raise ValueError("Bind service.venue to the same account and a positive credential revision")
        if mode == "LIVE_CONTROLLED":
            local_addr(service["venue"]["addr"])
            if "ca_der" in service["venue"]:
                service["venue"]["ca_der"] = checked_path(service["venue"]["ca_der"], source_dir)
    control = {**common, "control_addr": service_addr, "control_token": control_token, "scope": scope,
               "mode": mode, "principal": principal}
    lane.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(prefix=".myrmeon-config-", dir=lane.parent) as scratch:
        stage = Path(scratch) / "lane"
        stage.mkdir()
        fixture = reader.pop("fixture", None)
        if fixture is not None and fixture != "spot-depth":
            raise ValueError("Unknown offline Reader fixture")
        if fixture == "spot-depth":
            data = "fixture-depth.jsonl"
            fixture_book(stage / data, reader["instrument"])
            reader["dataset"] = str(lane / data)
        if worker_request:
            request = (json.load(sys.stdin) if worker_request == "-" else
                       document((source_dir / worker_request).resolve(strict=True)))
            if mode == "LIVE":
                request, _ = validated_live_request(request)
            if request["execution_scope"] != market:
                raise ValueError("Worker execution scope must match this lane's venue, product and instrument")
            manifest = request["manifest"]
            strategy = manifest["strategy_id"]
            worker = {**common, **market, "mode": mode, "strategy_id": strategy, "service_addr": service_addr,
                      "logical_run": uid, "manifest": manifest, "program": request["program"],
                      "state_path": str(lane / "worker-state.bin"), "log_path": str(lane / "worker-decisions.jsonl"),
                      "ready_file": str(lane / "worker-ready.json"), "report_path": str(lane / "worker-report.json")}
            configs["worker"] = worker
            scope_difference(manifest["source_bindings"], allowed_sources)
            write(stage / "worker.json", worker)
            result = native("myrmeon-control", "inspect-live-worker" if mode == "LIVE" else "inspect-controlled-worker",
                            str(stage / "worker.json"))
            (stage / "worker.json").unlink()
            if single_id is not None:
                rules = request["program"].get("rules", [])
                if len(rules) != 1 or rules[0].get("when") != {"kind": "ALWAYS"}:
                    raise ValueError("The single-execution contract requires one fixed order action")
                action = rules[0].get("action", {})
                if (action.get("kind") != "PLACE_NATIVE" or action.get("native_order", {}).get("order_type") in ("OCO", "OTO", "OTOCO")
                        or any(action[key].get("kind") != "CONST"
                        for key in ("price", "quantity", "total_pusd") if key in action)
                        or not manifest.get("order_deadline_ns")):
                    raise ValueError("The single-execution contract requires fixed native terms and an order deadline")
            if mode == "LIVE" or manifest.get("order_deadline_ns"):
                max_deadline = grant.get("max_order_deadline_ns", service["order_deadline_ns"])
                reference = grant.get("authorization_ref")
                if (mode == "LIVE" or single_id is not None) and reference in (None, "", "replace-with-approved-reference"):
                    reference = "live-preparation-" + uuid4().hex
                service["execution_authorizations"] = [{"schema": "myrmeon-strategy-execution-authorization/1",
                    "strategy_id": result["strategy_id"], "strategy_version": result["strategy_version"],
                    "manifest_digest": result["manifest_digest"], "program_digest": result["program_digest"],
                    "authorization_ref": reference, "auth_generation": grant.get("auth_generation", 1),
                    "max_order_deadline_ns": max_deadline}]
                if "expires_at_ns" in grant:
                    service["execution_authorizations"][0]["expires_at_ns"] = grant["expires_at_ns"]
                if single_id is not None:
                    service["execution_authorizations"][0]["single_execution"] = {"id": single_id, "principal": principal}
                if (max_deadline < result["order_deadline_ns"]
                        or (mode == "LIVE" and max_deadline > service["order_deadline_ns"])):
                    raise ValueError("The Worker validity window and reviewed grant must fit the configured lane maximum")
        for name, config in configs.items():
            write(stage / f"{name}.json", config)
        reader_check = stage / "reader.json"
        if spec["reader"].get("fixture") == "spot-depth":
            reader_check = stage / "reader-check.json"
            write(reader_check, {**reader, "dataset": str(stage / "fixture-depth.jsonl")})
        parsed = native("myrmeon-control", "validate-lane", str(stage / "service.json"), str(reader_check))
        if reader_check.name == "reader-check.json":
            reader_check.unlink()
        scope_difference(parsed["reader_bindings"], parsed["market_sources"])
        write(stage / "control.json", control)
        if delegation_hours is not None:
            write(stage / "paper-delegation.json", delegation_binding(
                stage, 1, time.time_ns() + delegation_hours * 3_600_000_000_000))
        write(stage / "approvals.json", {"schema": "myrmeon-mcp-approvals/1", "approvals": []})
        supervision = {}
        if "auto_restart" in spec:
            policy = spec["auto_restart"]
            if (not isinstance(policy, dict) or set(policy) - {"components", "max_restarts", "backoff_ms"}
                    or not isinstance(policy.get("components"), list) or not policy["components"]
                    or any(not isinstance(k, str) or k not in configs or k not in ("service", "worker", "reader")
                           for k in policy["components"])
                    or len(set(policy["components"])) != len(policy["components"])
                    or any(type(policy[k]) is not int or not lo <= policy[k] <= hi
                           for k, lo, hi in (("max_restarts", 1, 16), ("backoff_ms", 200, 60000)) if k in policy)):
                raise ValueError("Invalid auto_restart policy or unavailable component")
            supervision["auto_restart"] = policy
        write(stage / "supervisor.json", {**control, **supervision, "schema": "myrmeon-supervised-lane/1", "work_dir": str(lane),
              "scenario": [], "product_lane": True, "report_path": str(lane / "supervisor-report.json"),
              "components": {name: {"program": str(binary(NATIVE_BINS[name])), "config": str(lane / f"{name}.json"),
                                    "log": str(lane / f"{name}.log")} for name in configs}})
        stage.rename(lane)
    output = {"mode": mode, "scope": parsed["scope"], "risk_domain": domain["risk_domain"], "lane": str(lane),
              "control_config": str(lane / "control.json"), "status_file": service["status_file"],
              "ready_file": service["ready_file"], "approvals_file": str(lane / "approvals.json"),
              "market_sources": parsed["market_sources"], "reader_bindings": parsed["reader_bindings"],
              "sending_limits": {"price_band_bps": service["limits"]["price_band_bps"],
                                 "rate_capacity": service.get("rate_capacity", 50),
                                 "rate_refill_per_second": service.get("rate_refill_per_second", 50),
                                 "lane_order_deadline_ns": service["order_deadline_ns"]}}
    if mode == "LIVE":
        output["account_id"] = domain["account"]
        output["credential_revision"] = service["venue"]["credential_revision"]
        output["capital_management"] = capital_management
        output["timeline"] = uid
    if mode == "LIVE" and not capital_management:
        output["strategy_version"] = result["strategy_version"]
        output["sending_limits"]["strategy_order_deadline_ns"] = result["order_deadline_ns"]
        grant_expiry = service["execution_authorizations"][0].get("expires_at_ns")
        if grant_expiry is not None:
            output["sending_limits"]["strategy_authorization_expires_at_ns"] = grant_expiry
    if single_id is not None:
        output["single_contract"] = {"execution_id": single_id, "manifest_digest": result["manifest_digest"],
                                     "program_digest": result["program_digest"]}
        output["single_contract_grant"] = {**output["single_contract"], "lane": control["timeline"]}
    if mode == "PAPER" and "spot-depth" == spec["reader"].get("fixture"):
        source = next(binding for binding in parsed["reader_bindings"] if binding["channel"] == "BOOK_DELTA")
        output["paper_compose"] = compose(spec["managed_strategies"][0], market, source,
                [rule("target-one", compare({"kind": "BASE_FREE"}, "EQ", "0"), "1")])
    return output


def delegation_binding(lane, generation, expiry):
    hashes = {}
    for name in ("service.json", "control.json", "venue.json"):
        with (lane / name).open("rb") as stream:
            hashes[name] = file_digest(stream, "sha256").hexdigest()
    return {"schema": "myrmeon-paper-install-delegation/1", "configuration": hashes,
            "auth_generation": generation, "expires_at_ns": expiry}


def delegated_expiry(lane, service, generation, deadline, now):
    path = lane / "paper-delegation.json"
    if not path.exists():
        return None
    delegation = document(path)
    expiry = delegation.get("expires_at_ns")
    if (service["mode"] != "PAPER" or "adapter" in service["venue"]
            or type(expiry) is not int or expiry <= now
            or type(deadline) is not int or not 0 < deadline <= service["order_deadline_ns"]
            or delegation != delegation_binding(lane, generation, expiry)):
        raise ValueError("Paper delegation expired or outside its original configuration, generation or deadline")
    return expiry


def approve_paper(args):
    """Issue the exact Paper receipt under delegation or local operator confirmation."""
    import ctypes
    import msvcrt
    from ctypes import wintypes

    lane = args.lane.resolve(strict=True)
    service = document(lane / "service.json")
    control = document(lane / "control.json")
    if service["mode"] != "PAPER" or control["mode"] != "PAPER":
        raise ValueError("Paper installation requires a Paper lane")
    management = service["strategy_management"]
    store = lane / "approvals.json"
    if Path(management["approvals_file"]).resolve() != store or management["principal"] != control["principal"]:
        raise ValueError("Paper management configuration mismatch")
    supplied = json.load(sys.stdin) if args.input == "-" else document(Path(args.input))
    request = supplied.get("request", supplied)
    result = native("examples/validate_strategy_manifest", request=request)
    if not result.get("ok"):
        raise ValueError("Native validator rejected the Paper request")
    manifest = request["manifest"]
    sid, version = manifest["strategy_id"], manifest["strategy_version"]
    domain = service["domain"]
    if (sid not in management["managed_strategies"] or "PAPER" not in manifest["mode_compat"]
            or any(request["execution_scope"][key] != domain[key] for key in ("venue","product","instrument"))):
        raise ValueError("Strategy outside the configured Paper scope")
    digest = result["validation_digest"]
    manifest_sha = next(row["sha256"] for row in result["digests"]["values"] if row["name"] == "manifest")
    status_args = ("myrmeon-control", "--config", str(lane / "control.json"), "--action", "status")
    if args.delegated_only and (args.principal != management["principal"] or not (lane / "paper-delegation.json").is_file()):
        raise ValueError("No Paper delegation for the connected principal")
    status = native(*status_args)
    if status.get("stopped") or status.get("gateway_stopped") or not status.get("economic_restore_complete"):
        raise ValueError("Paper lane is stopped or recovery is incomplete")
    generation = status["auth_generation"]
    strategy_args = (*status_args[:-1], "strategy-status", "--strategy", sid)
    current = native(*strategy_args)
    if current.get("protocol") != "myrmeon-strategy-control/1" or current.get("status") != "OK":
        raise ValueError("Trusted Paper strategy status unavailable")
    prior = current["strategies"][0] if current["strategies"] else None
    def replacement_identity(entry):
        return tuple(entry.get(key) for key in ("strategy_version", "validation_digest", "install_id",
                                               "scoped_stop_command_id")) if entry else None
    identity = replacement_identity(prior)
    if prior and (args.delegated_only or not args.release_strategy_stop):
        raise ValueError("Replacement requires local approval to release the current scoped STOP")
    if prior and (prior["strategy_version"] == version or not prior.get("scoped_stop_command_id")
                  or not prior.get("stopped")):
        raise ValueError("Replacement requires a new version and a confirmed scoped STOP")
    if not prior and args.release_strategy_stop:
        raise ValueError("The scoped STOP release requires an installed strategy")
    now = time.time_ns()
    try:
        expiry = None if prior else delegated_expiry(lane, service, generation, manifest["order_deadline_ns"], now)
    except ValueError:
        if args.delegated_only:
            raise
        expiry = None
    if args.delegated_only and expiry is None:
        raise ValueError("A valid first-install Paper delegation is required")
    approver = "delegated-paper-lane"
    if expiry is None:
        username = ctypes.create_unicode_buffer(257)
        length = wintypes.DWORD(len(username))
        if not ctypes.windll.advapi32.GetUserNameW(username, ctypes.byref(length)):
            raise ValueError("Unable to identify the local Windows operator")
        approver = username.value
    ref = "paper-" + uuid4().hex
    row = dict(approval_ref=ref, scope="deploy", action="submit_strategy_plan", mode="PAPER",
               approved_by=approver, principal=management["principal"], risk_domain=domain["risk_domain"],
               lane_scope=control["scope"], digest=digest, deadline_authorization=dict(
                   schema="myrmeon-strategy-execution-authorization/1", authorization_ref=ref+"-deadline",
                   strategy_id=sid, strategy_version=version, manifest_digest=manifest_sha,
                   max_order_deadline_ns=manifest["order_deadline_ns"], auth_generation=generation))
    allocation = [a for a in service["allocations"] if a["strategy"] == sid]
    authorization = "Authorize installation and activation in PAPER simulation?"
    if prior:
        row.update(replaces_validation_digest=prior["validation_digest"],
                   releases_stop_command_id=prior["scoped_stop_command_id"])
        authorization = ("Authorize replacement and release of this strategy's scoped STOP in PAPER simulation?\n\n"
                         + json.dumps(dict(previous_version=prior["strategy_version"],
                                           previous_validation_digest=row["replaces_validation_digest"],
                                           scoped_stop_command_id=row["releases_stop_command_id"]), indent=2))
    message = (authorization + "\n\n" +
               json.dumps(dict(strategy=sid, version=version, account=domain["account"], scope=control["scope"],
                               principal=row["principal"], allocation=allocation, deadline_ns=manifest["order_deadline_ns"],
                               generation=generation, validation_digest=digest), indent=2, ensure_ascii=True))
    # MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2. No stdin or unattended confirmation option.
    configuration = delegation_binding(lane, generation, 0)["configuration"]
    hours = args.delegate_paper_hours
    if hours is not None:
        if hours <= 0 or prior or (lane / "paper-delegation.json").exists() or "adapter" in service["venue"]:
            raise ValueError("Delegation setup requires positive hours and an undelegated SimVenue lane")
        message += ("\n\nAlso delegate subsequent first installs to this principal for " + str(hours)
                    + " hours, for these strategies and existing allocations only:\n"
                    + json.dumps(management["managed_strategies"], ensure_ascii=True)
                    + "\nMaximum order lifetime (ns): " + str(service["order_deadline_ns"])
                    + "\nAllocations: " + json.dumps(service["allocations"], ensure_ascii=True))
    if expiry is None and ctypes.windll.user32.MessageBoxW(None, message, "Myrmeon | Paper strategy", 0x124) != 6:
        return {"status": "CANCELLED"}
    with (lane / ".paper-approval.lock").open("a+b") as lock:
        lock.seek(0)
        msvcrt.locking(lock.fileno(), msvcrt.LK_NBLCK, 1)
        updated = native(*status_args)
        entries = native(*strategy_args).get("strategies")
        if (updated["auth_generation"] != generation or updated.get("stopped") or updated.get("gateway_stopped")
                or not updated.get("economic_restore_complete") or not isinstance(entries, list)
                or replacement_identity(entries[0] if entries else None) != identity
                or delegation_binding(lane, generation, 0)["configuration"] != configuration):
            raise ValueError("The lane, installed version or scoped STOP changed during Paper approval")
        approvals = document(store)
        if approvals["schema"] != "myrmeon-mcp-approvals/1" or not isinstance(approvals["approvals"], list):
            raise ValueError("Invalid Paper approvals store")
        row["expires_at_ns"] = time.time_ns() + 300_000_000_000
        if expiry is not None:
            if delegated_expiry(lane, service, generation, manifest["order_deadline_ns"], time.time_ns()) != expiry:
                raise ValueError("Paper delegation changed")
            row["approved_by"] = "delegated-paper-lane"
            row["expires_at_ns"] = min(row["expires_at_ns"], expiry)
        if hours is not None:
            write(lane / "paper-delegation.json", delegation_binding(
                lane, generation, time.time_ns() + hours * 3_600_000_000_000))
        approvals["approvals"].append(row)
        with TemporaryDirectory(dir=lane) as tmp:
            staged = Path(tmp) / "approvals.json"
            write(staged, approvals)
            os.replace(staged, store)
    return {"status": "APPROVED", "approval_ref": ref, "expires_at_ns": row["expires_at_ns"]}


def stop_lane(lane, config, command_id, reason):
    sys.dont_write_bytecode = True
    sys.path.insert(0, str(PROGRAM / "mcp"))
    from myrmeon_mcp_ledger import atomic_write_text, file_lock

    explicit = command_id is not None
    key = sha256((("explicit:" + command_id) if explicit else ("reason:" + reason)).encode("utf-8")).hexdigest()
    folder = lane / "stop-commands"
    folder.mkdir(exist_ok=True)
    path = folder / (key + ".json")
    with file_lock(folder / ".lock"):
        prior = document(path) if path.is_file() else {}
        command_id = command_id or prior.get("command_id")
        if prior and prior["reason"] != reason:
            raise ValueError("STOP command ID was issued with a different reason")
        if prior.get("reply", {}).get("durable_ack"):
            try:
                status = native("myrmeon-control", "--config", config, "--action", "status")
            except ValueError:
                status = {}
            if explicit or "stopped" not in status or status["stopped"] or status.get("gateway_stopped"):
                return {**prior["reply"], "idempotent_replay": True}
            command_id = None
        command_id = command_id or "stop-" + uuid4().hex
        record = {"command_id": command_id, "reason": reason}
        atomic_write_text(path, json.dumps(record))
        reply = native("myrmeon-control", "--config", config, "--action", "stop",
                       "--command-id", command_id, "--reason", reason)
        atomic_write_text(path, json.dumps({**record, "reply": reply}))
        return reply


def lane_command(args):
    lane = args.lane.resolve(strict=True)
    config = str(lane / "control.json")
    name = args.command
    if name == "start":
        return subprocess.call([binary("myrmeon-supervisor"), "--config", str(lane / "supervisor.json")])
    if name == "stop":
        reply = stop_lane(lane, config, args.command_id, args.reason)
        print(json.dumps(reply))
        return 0 if reply.get("durable_ack") and reply.get("memory_gate_closed") else 2
    if name == "recover":
        options = ("--approval", args.approval) if args.approval else ()
        reply = native("myrmeon-control", "--config", config, "--action", "recover", *options)
        print(json.dumps(reply))
        return 0 if reply.get("status") == "RECOVERED" else 2
    if name == "status":
        report_path = lane / "supervisor-report.json"
        report = document(report_path) if report_path.exists() else {"state": "PREPARED"}
        try:
            report["control"] = native("myrmeon-control", "--config", config, "--action", "status")
        except ValueError as error:
            report["control_unavailable"] = str(error)
        return report
    if name == "shutdown":
        report_path = lane / "supervisor-report.json"
        report = document(report_path)
        if report.get("state") == "EXITED":
            return report
        request = {"launch_id": report["launch_id"], "command_id": uuid4().hex}
        temporary = lane / (".shutdown-" + request["command_id"])
        write(temporary, request)
        os.replace(temporary, lane / "supervisor-shutdown.json")
        deadline = time.monotonic() + 35
        while time.monotonic() < deadline:
            report = document(report_path)
            if report.get("shutdown_command_id") == request["command_id"]:
                if report["state"] == "EXITED":
                    return report
                raise ValueError(report.get("shutdown_reason", report["state"]))
            time.sleep(.2)
        raise ValueError("Shutdown unconfirmed. Check the Supervisor and retain the lane's economic files")
    service_path = lane / "service.json"
    service = document(service_path)
    if service["mode"] != "LIVE":
        raise ValueError("This credential action requires a LIVE lane")
    lane_request = {"service_config": str(service_path)}
    account = {"account_id": service["domain"]["account"], "expected_revision": service["venue"]["credential_revision"]}
    if name == "live-verify":
        return native("myrmeon-control", "credentials", "verify", request=account)
    inspection = native("myrmeon-control", "credentials", "inspect-live", request=lane_request)
    capital_management = service.get("capital_management") is True

    def inspect_worker():
        if capital_management:
            if (lane / "worker.json").exists() or inspection["strategy_grants"]:
                raise ValueError("A capital-managed lane requires an empty static Worker and grant baseline")
            return None
        return native("myrmeon-control", "inspect-live-worker", str(lane / "worker.json"))

    worker = inspect_worker()
    if worker is not None:
        grants = inspection["strategy_grants"]
        exact = ("strategy_id", "strategy_version", "manifest_digest", "program_digest")
        if not any(all(grant[key] == worker[key] for key in exact)
                   and grant["max_order_deadline_ns"] >= worker["order_deadline_ns"] for grant in grants):
            raise ValueError("Worker manifest or program no longer matches the reviewed grant")
        scope_difference(worker["source_bindings"], service["market_sources"])
    recovery = service.get("recovery", {})
    summary = {"lane": inspection, "worker": worker, "credential_revision": account["expected_revision"],
               "domain": service["domain"], "capital": service["capital"], "limits": service["limits"],
               "opening_balances": service["balances"], "allocations": service["allocations"],
               "market_sources": service["market_sources"], "recovery": {
                   "journal_configured": "pg" in recovery, "account_witness": recovery.get("account_witness"),
                   "account_witness_sha256": recovery.get("account_witness_sha256"),
                   "approval_file": recovery.get("approval_file")}}
    review_file = lane / "live-review.json"
    if name == "live-inspect":
        with TemporaryDirectory(prefix=".live-review-", dir=lane) as scratch:
            staged = Path(scratch) / review_file.name
            write(staged, summary)
            os.replace(staged, review_file)
        return summary
    if args.reviewed_sha256 is None:
        if not review_file.is_file() or document(review_file) != summary:
            raise ValueError("The stored Live review is missing or changed. Run live-inspect to review the current lane")
        import ctypes
        message = ("Authorize this exact Live capital management baseline? Capital grants are issued separately.\n\n"
                   if capital_management else "Authorize real Live order sending for this exact reviewed configuration?\n\n")
        selections = {key: summary[key] for key in ("lane", "credential_revision", "capital", "limits", "allocations")}
        if ctypes.windll.user32.MessageBoxW(None, message + json.dumps(selections, indent=2),
                                           "Myrmeon | Live sending authorization", 0x124) != 6:
            return {"status": "CANCELLED"}
    elif args.reviewed_sha256 != inspection["lane_sha256"]:
        raise ValueError("Live lane changed between inspection and authorization")
    with TemporaryDirectory(prefix=".live-review-", dir=lane) as scratch:
        snapshot = Path(scratch) / "service.json"
        write(snapshot, service)
        frozen = {"service_config": str(snapshot)}
        reviewed = native("myrmeon-control", "credentials", "inspect-live", request=frozen)
        if (reviewed != inspection or native("myrmeon-control", "credentials", "inspect-live", request=lane_request) != inspection
                or inspect_worker() != worker):
            raise ValueError("Live lane changed between inspection and authorization")
        return native("myrmeon-control", "credentials", "authorize-live", request={**frozen, **account})


CAPITAL_ACTIONS = {"allocate": "ALLOCATE", "split": "SPLIT", "topup": "ADD_PRINCIPAL", "set-profit-policy": "SET_PROFIT_POLICY",
                   "settle": "SETTLE_PROFIT", "activate": "ACTIVATE_CONTRACT", "submit-single-contract": "ACTIVATE_CONTRACT"}


def capital_member(raw):
    if not isinstance(raw, dict) or not isinstance(raw.get("request"), dict):
        raise ValueError("Capital review requires a lane object and a request object")
    member = raw.copy()
    lane = Path(member.pop("lane")).resolve(strict=True)
    return {**member, "service_config": str(lane / "service.json"), "control_config": str(lane / "control.json")}


def capital_contract(request, mode):
    identity = {"grant_id", "grant_generation", "command_id", "allocation_id", "contract_id", "generation", "expires_at_ms", "kind"}
    if set(request) - identity - {"strategy_request", "execution_id"} or not identity <= set(request):
        raise ValueError("Provide the grant, command, allocation and contract identity, expiry and composed strategy request")
    kind = request["kind"]
    execution_id = request.get("execution_id")
    if kind not in ("CONTINUOUS", "SINGLE_EXECUTION") or (kind == "SINGLE_EXECUTION") != (execution_id is not None):
        raise ValueError("Supply execution_id for a SINGLE_EXECUTION contract")
    strategy, validation = validated_live_request(request["strategy_request"], mode)
    digests = {entry["name"]: entry["sha256"] for entry in validation["digests"]["values"]}
    manifest = strategy["manifest"]
    definition = {"instrument": strategy["execution_scope"]["instrument"], "manifest": manifest, "program": strategy["program"]}
    canonical = json.dumps(definition, sort_keys=True, separators=(",", ":"), ensure_ascii=False)
    context = ("grant_id", "grant_generation", "command_id")
    return {**{key: request[key] for key in context}, "contract": {
        **{key: request[key] for key in sorted(identity - set(context))},
        "strategy_id": manifest["strategy_id"], "execution_id": execution_id, "definition": definition,
        "manifest_digest": digests["manifest"], "program_digest": digests["program"],
        "config_digest": sha256(canonical.encode("utf-8")).hexdigest(),
    }}


def capital_command(args):
    action = args.capital_action
    if args.input == "-":
        request = json.load(sys.stdin)
    else:
        request = document(Path(args.input)) if args.input else {}
    if not isinstance(request, dict):
        raise ValueError("Expected a JSON object for capital management")
    if action == "grant":
        if set(request) != {"batch_id", "asset_limits", "lanes"} or not isinstance(request["lanes"], list) or not 1 <= len(request["lanes"]) <= 32:
            raise ValueError("Provide a batch_id, asset_limits and 1 to 32 explicit lane shares")
        members = []
        for raw in request["lanes"]:
            member = capital_member(raw)
            command = member["request"].copy()
            if "expires_at_ms" in command or "action" in command or "grant_id" in command:
                raise ValueError("Specify expires_at with a time zone. The batch determines action and grant ID")
            try:
                expiry = authorization_expiry_ns(command.pop("expires_at")) // 1_000_000
            except argparse.ArgumentTypeError as error:
                raise ValueError(str(error)) from error
            members.append({**member, "request": {**command, "action": "AUTHORIZE", "grant_id": request["batch_id"],
                                                    "expires_at_ms": expiry}})
        return native("myrmeon-control", "capital", "grant", request={**request, "lanes": members},
                      timeout=15 + 11 * len(members))
    if action == "revoke":
        member = capital_member(request)
        if "action" in member["request"]:
            raise ValueError("The command determines the revocation action")
        return native("myrmeon-control", "capital", "revoke", request={**member, "request": {**member["request"], "action": "REVOKE"}})
    if action == "delegate":
        output = use_external(args.output)
        if output.exists():
            raise ValueError("Choose a new private capability output path")
        if "expires_at_ms" in request:
            raise ValueError("Specify expires_at with an explicit time zone")
        try:
            expiry_ms = authorization_expiry_ns(request.pop("expires_at")) // 1_000_000
        except argparse.ArgumentTypeError as error:
            raise ValueError(str(error)) from error
        capability = {"allocation_ids": [], "instruments": [], **request, "expires_at_ms": expiry_ms}
        lane = args.lane.resolve(strict=True)
        issued = native("myrmeon-control", "capital", "delegate", request={"service_config": str(lane / "service.json"),
                                                                             "capability": capability})
        write(output, issued)
        return {"status": "OK", "capability_file": str(output), "task_id": issued["task_id"], "timeline": issued["timeline"],
                "grant_id": issued["grant_id"], "grant_generation": issued["grant_generation"]}
    scoped = args.capability is not None
    if scoped and args.principal is not None:
        raise ValueError("The capability carries the trusted principal")
    if not scoped and not args.principal:
        raise ValueError("Use a private capability or specify the local operator's approved principal")
    if scoped:
        path_capability = args.capability.resolve(strict=True)
        endpoint = ("--action", "capital-scoped", "--capability", str(path_capability))
        native_mode = document(path_capability)["mode"]
        scratch_root = None
    else:
        lane = args.lane.resolve(strict=True)
        endpoint = ("--config", str(lane / "control.json"), "--action", "capital", "--principal", args.principal)
        native_mode = document(lane / "control.json")["mode"]
        scratch_root = lane
    activation = None
    if action == "status":
        request = {"action": "STATUS", "grant_id": args.grant_id, "grant_generation": args.grant_generation}
        if args.execution_id:
            request["execution_id"] = args.execution_id
    else:
        if "action" in request:
            raise ValueError("The capital subcommand determines the native action")
        if action in ("activate", "submit-single-contract"):
            kind = "SINGLE_EXECUTION" if action == "submit-single-contract" else "CONTINUOUS"
            if request["contract"]["kind"] != kind:
                raise ValueError(f"{action} requires a {kind} contract")
        if action == "preflight":
            activation = capital_contract(request, native_mode)
            request = {"action": "PREFLIGHT", "command": {**activation, "action": "ACTIVATE_CONTRACT"}}
        else:
            request = {**request, "action": CAPITAL_ACTIONS[action]}
    with TemporaryDirectory(prefix=".capital-", dir=scratch_root) as folder:
        path = Path(folder) / "request.json"
        write(path, request)
        reply = native("myrmeon-control", *endpoint, "--request", str(path))
    if activation is not None and reply.get("status") == "PREFLIGHTED":
        reply["activation_arguments"] = activation
    return reply


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    approval = commands.add_parser("approve-paper")
    approval.add_argument("--lane", required=True, type=Path)
    approval.add_argument("--input", required=True, help="Composed request file, or - for JSON on stdin")
    approval.add_argument("--release-strategy-stop", action="store_true",
                          help="Review replacement and release of the existing scoped STOP")
    approval.add_argument("--delegate-paper-hours", type=int, metavar="HOURS")
    approval.add_argument("--delegated-only", action="store_true", help=argparse.SUPPRESS)
    approval.add_argument("--principal", help=argparse.SUPPRESS)
    approval.set_defaults(run=approve_paper)
    research = commands.add_parser("research-example")
    research.add_argument("--config-root", required=True, type=Path)
    research.set_defaults(run=research_example)
    example = commands.add_parser("lane-example")
    example.add_argument("--profile", choices=PROFILES, required=True)
    example.add_argument("--public-spot-symbol", help="Prepare a non-trading Paper profile for public Binance Spot research")
    example.add_argument("--output", required=True, type=Path)
    example.set_defaults(run=venue_example)
    request = commands.add_parser("live-request")
    request.add_argument("--input", required=True, type=Path)
    request.add_argument("--output", required=True, type=Path)
    request.set_defaults(run=native_request)
    lane = commands.add_parser("prepare")
    for key in ("spec", "pg-config", "lane"):
        lane.add_argument("--" + key, required=True, type=Path)
    lane.add_argument("--account", help="Select the configured account if multiple Live accounts match")
    lane.add_argument("--strategy-request", help="Composed strategy file, or - to read JSON on stdin")
    lane.add_argument("--single-execution-id", help="Bind the prepared native strategy to one explicitly submitted execution")
    lane.add_argument("--price-band-bps", type=int, help="Price-band width in basis points (0–10000)")
    lane.add_argument("--rate-capacity", type=int, help="Maximum burst tokens for this Gateway writer")
    lane.add_argument("--rate-refill-per-second", type=int, help="Token refill per second for this Gateway writer")
    expiry = lane.add_mutually_exclusive_group()
    expiry.add_argument("--strategy-authorization-expires-at-ns", type=int,
                        help="UTC Unix nanosecond expiry for the reviewed Live strategy")
    expiry.add_argument("--strategy-authorization-expires-at", type=authorization_expiry_ns,
                        dest="strategy_authorization_expires_at_ns",
                        help="Explicit offset, e.g. 2026-12-27T12:00:00-05:00 or 2026-12-27 12:00 PM EST")
    lane.add_argument("--delegate-paper-hours", type=int, metavar="HOURS",
                      help="Explicitly delegate first Paper installs for this new simulated lane for HOURS")
    lane.add_argument("--capital-management", action="store_true", help="Prepare a Live capital management baseline without static strategies")
    lane.set_defaults(run=prepare)
    capital = commands.add_parser("capital", help="Review and operate a native Live capital grant")
    capital_actions = capital.add_subparsers(dest="capital_action", required=True)
    for operation in ("grant", "revoke", "delegate", "status", "preflight", *CAPITAL_ACTIONS):
        command = capital_actions.add_parser(operation)
        if operation == "delegate":
            command.add_argument("--lane", required=True, type=Path)
            command.add_argument("--output", required=True, type=Path, help="New private host capability file")
        elif operation not in ("grant", "revoke"):
            endpoint = command.add_mutually_exclusive_group(required=True)
            endpoint.add_argument("--lane", type=Path, help="Operator-owned lane directory")
            endpoint.add_argument("--capability", type=Path, help="Owner-issued private scoped capability")
            command.add_argument("--principal", help="Approved principal for local operator access")
        if operation == "status":
            command.add_argument("--grant-id", required=True)
            command.add_argument("--grant-generation", required=True, type=int)
            command.add_argument("--execution-id", help="Inspect the original single execution and receipt")
            command.set_defaults(input=None)
        else:
            command.add_argument("--input", required=True, help="Reviewed JSON file, or - for standard input")
        command.set_defaults(run=capital_command)
    repair = commands.add_parser("repair-paper")
    for key in ("lane", "service", "journal", "venue", "output"):
        repair.add_argument("--" + key, type=Path)
    repair.set_defaults(run=repair_paper)
    for key in ("start", "status", "stop", "recover", "shutdown", "live-inspect", "live-verify", "live-authorize"):
        command = commands.add_parser(key)
        command.add_argument("--lane", required=True, type=Path)
        command.set_defaults(run=lane_command)
        if key == "stop":
            command.add_argument("--command-id")
            command.add_argument("--reason", default="operator stop")
        if key == "recover":
            command.add_argument("--approval")
        if key == "live-authorize":
            command.add_argument("--reviewed-sha256", help="Explicit digest for an existing local operator review")
    from myrmeon_upgrade import upgrade
    update = commands.add_parser("upgrade")
    update.add_argument("--program", type=Path, default=PROGRAM)
    update.add_argument("--package", type=Path, required=True)
    update.add_argument("--sha256", help="Published ZIP SHA-256")
    update.add_argument("--apply", action="store_true")
    update.add_argument("--parent-skill", type=Path, help="Optional separately installed Parent SKILL.md")
    update.set_defaults(run=upgrade)
    background = commands.add_parser("backtest-service")
    background.add_argument("--python", type=Path, default=Path(sys.executable))
    background.set_defaults(run=lambda args: subprocess.call([binary("myrmeon-supervisor"), "--backtest-service",
                            str(args.python.resolve()), str(PROGRAM / "src/myrmeon/runtime/mcp_server.py")]))
    args = parser.parse_args()
    try:
        result = args.run(args)
    except (ValueError, OSError, KeyError, TypeError, subprocess.SubprocessError) as error:
        print(error, file=sys.stderr)
        return 2
    if isinstance(result, int):
        return result
    print(json.dumps(result, ensure_ascii=True))
    if args.command == "capital" and result.get("status") not in ("OK", "PREFLIGHTED", "DURABLE", "UNBOUND", "NOT_FOUND"):
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
