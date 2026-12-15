"""Explicit, scoped Backtest setup; never edits operator catalogs or grants.

Uploads are bounded bytes, not server-side paths or URLs. Immutable registrations
live under the authenticated principal's state and are shared with its Supervisor.
All entry points require the existing research/data authorization in the facade.
"""
from __future__ import annotations

import base64
import binascii
from decimal import Decimal
import hashlib
import json
from pathlib import Path

from myrmeon_mcp_ledger import canonical_json, sha256_text
from myrmeon_mcp_rustbridge import BridgeError

MAX_UPLOAD = 512 * 1024
FORMATS = ("SYNTHETIC_SPOT_BOOK_JSONL", "SYNTHETIC_SPOT_OBSERVATION_JSONL",
           "NORMALIZED_MARKET_EVENT_JSONL", "NORMALIZED_MARKET_EVENT_PARQUET",
           "BINANCE_TRADES_ZIP", "BINANCE_AGG_TRADES_ZIP")
ID = {"type": "string", "pattern": "^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}$"}
TEXT = {"type": "string", "minLength": 1, "maxLength": 240}
AMOUNT = {"type": "string", "pattern": "^[0-9]{1,18}(?:\\.[0-9]{1,8})?$"}
INT = {"type": "integer", "minimum": 0, "maximum": 2**63 - 1}


def schema(properties, required=()):
    return {"type": "object", "properties": properties, "required": list(required), "additionalProperties": False}


SCOPE = schema({"venue": ID, "product": {"enum": ["SPOT", "PERP", "PREDICTION_CLAIM"]}, "instrument": ID},
               ("venue", "product", "instrument"))
BINDING = schema({"schema": {"const": "myrmeon-source-binding/1"}, "alias": ID,
    **SCOPE["properties"], "channel": ID, "schema_version": TEXT,
    "required_fields": {"type": "array", "items": ID, "minItems": 1, "maxItems": 64},
    "required_depth": {"type": "integer", "minimum": 0, "maximum": 10000},
    "freshness_ns": INT, "authorized_scope": ID},
    ("schema", "alias", "venue", "product", "instrument", "channel", "schema_version",
     "required_fields", "required_depth", "freshness_ns", "authorized_scope"))
SCHEMAS = {
    "prepare_backtest_example": schema({}),
    "register_backtest_dataset": schema({"dataset_id": ID, "label": TEXT, "binding": BINDING,
        "format": {"enum": list(FORMATS)}, "provenance": TEXT, "rules_version": TEXT,
        "content_base64": {"type": "string", "minLength": 1, "maxLength": (MAX_UPLOAD + 2) // 3 * 4}},
        ("dataset_id", "binding", "format", "provenance", "rules_version", "content_base64")),
    "register_backtest_target": schema({"target_id": ID, "execution_scope": SCOPE, "base": ID, "quote": ID,
        "capital": AMOUNT, "fee_bps": {"type": "integer", "minimum": 0, "maximum": 10000},
        "send_delay_ns": INT, "fill_visibility_ns": INT,
        "price_tick": AMOUNT, "min_qty": AMOUNT, "min_notional": AMOUNT,
        "prediction_settlement": schema({"available_at_ns": INT, "payout_per_share": AMOUNT,
                                         "evidence": TEXT}, ("available_at_ns", "payout_per_share", "evidence"))},
        ("target_id", "execution_scope", "base", "quote", "capital", "fee_bps")),
}
SCOPES = {name: ("research", "data") for name in SCHEMAS}
DESCRIPTIONS = {
    "prepare_backtest_example": "Explicitly prepare the v2 controlled synthetic book plus independent normalized individual-trade example using native decoding, composition and validation. Returns exact submit_backtest arguments; does not submit or grant authority. Existing v1 registrations are immutable.",
    "register_backtest_dataset": "Register up to 512 KiB of explicitly uploaded historical bytes in this principal's immutable Backtest catalog. Native decoding verifies the binding. research_hints describe chart candidates only. No filesystem paths or URLs are accepted.",
    "register_backtest_target": "Register an isolated Spot or Polymarket prediction-claim simulation target with explicit capital and fees. For Polymarket, bind base to the exact outcome instrument, use pUSD collateral, and pass the historical taker rate coefficient in fee_bps. Supply price_tick for native immediate replay. Optional min_qty and min_notional apply before matching. No accounts or sending authority are created.",
}


# A description of current readers, never a list of permitted research methods.
EVENT_LAYERS = {
    "INDIVIDUAL_TRADE": "TRADE", "TRADE": "TRADE", "AGG_TRADE": "TRADE",
    "QUOTE": "BOOK", "BOOK_SNAPSHOT": "BOOK", "PERP_MARK": "PRICE", "PERP_INDEX": "PRICE",
}


def research_hints(history):
    """Project facts already decoded. No additional I/O or decisions on admission."""
    def fields(value):
        return value if isinstance(value, dict) else {}

    quality = fields(history.get("quality"))
    channel = quality.get("channel") if isinstance(quality.get("channel"), str) else None
    depth = fields(quality.get("depth"))
    archive = fields(history.get("archive_quality"))
    cadence = fields(quality.get("cadence"))
    notes = []
    if quality.get("status") != "COMPLETE":
        notes.append("REVIEW_QUALITY")
    if archive.get("integrity") not in (None, "COMPLETE"):
        notes.append("REVIEW_ARCHIVE")
    if cadence.get("gap_count") or fields(quality.get("continuity")).get("gap"):
        notes.append("GAPS")
    if not cadence.get("cadence_claimed"):
        notes.append("NO_DECLARED_CADENCE")
    if quality.get("unknown_field_rows"):
        notes.append("EXTRA_FIELDS")
    if depth.get("shortfall_events") or depth.get("unknown_depth_events"):
        notes.append("REVIEW_DEPTH")
    if depth.get("producer_continuity_unconfirmed") or depth.get("sequence_break_events"):
        notes.append("REVIEW_SEQUENCE")
    if quality.get("archive_visibility"):
        notes.append("MODELED_AVAILABILITY")
    layer = EVENT_LAYERS.get(channel)
    if channel == "BOOK_DELTA":
        notes.append("DELTA_NEEDS_BOOK_STATE")
    elif channel == "BOOK_SNAPSHOT":
        notes.append("BETWEEN_SNAPSHOTS_UNKNOWN")
    elif layer == "TRADE":
        notes.append("TRADES_DO_NOT_PROVE_EXECUTABLE_DEPTH")
    elif channel == "QUOTE":
        notes.append("TOP_OF_BOOK_ONLY")
    if type(quality.get("consumed_events")) is not int or quality["consumed_events"] <= 0:
        notes.append("NO_OBSERVATIONS_CONFIRMED")
        layer = None
    return {
        "advisory_only": True, "channel": channel, "event_layer_candidate": layer,
        "candle_candidate": bool(layer and channel in ("INDIVIDUAL_TRADE", "TRADE")),
        "native_replay": "CHECK_BOUND_WINDOW_AND_EXECUTION_MODEL",
        "notes": notes,
    }


def _immutable(path, content):
    path.parent.mkdir(parents=True, exist_ok=True)
    try:
        with path.open("xb") as handle:
            handle.write(content)
    except FileExistsError:
        if path.read_bytes() != content:
            raise BridgeError("REGISTRATION_CONFLICT", "This immutable registration already has different contents")


def merge_catalog(product, document):
    result = {**document, **{group: list(document.get(group, [])) for group in ("datasets", "targets")}}
    for group in ("datasets", "targets"):
        for path in sorted((product.state / "workbench-catalog" / group).glob("*.json")):
            try:
                row = json.loads(path.read_text(encoding="utf-8"))
                if path.stem != sha256_text(row["id"]):
                    raise ValueError("registration identity mismatch")
                matches = [item for item in result[group] if item.get("id") == row["id"]]
                if matches and matches != [row]:
                    raise BridgeError("REGISTRATION_CONFLICT", row["id"])
                if not matches:
                    result[group].append(row)
            except (OSError, ValueError, KeyError, TypeError) as error:
                raise BridgeError("REGISTRATION_UNREADABLE", "A principal-scoped registration cannot be read") from error
    return result


def _register(product, group, row):
    matches = [item for item in product._catalog().get(group, []) if item.get("id") == row["id"]]
    if matches:
        if matches == [row]:
            return
        raise BridgeError("REGISTRATION_CONFLICT", "Choose a new ID; existing registrations are never replaced")
    path = product.state / "workbench-catalog" / group / (sha256_text(row["id"]) + ".json")
    _immutable(path, canonical_json(row).encode("utf-8"))


def register_dataset(product, args):
    try:
        content = base64.b64decode(args["content_base64"], validate=True)
    except (ValueError, binascii.Error) as error:
        raise BridgeError("DATASET_UPLOAD_INVALID", "Expected base64 bytes") from error
    if not content or len(content) > MAX_UPLOAD:
        raise BridgeError("DATASET_UPLOAD_INVALID", "Upload must contain 1 to 524288 bytes")
    digest = hashlib.sha256(content).hexdigest()
    suffix = ".parquet" if args["format"] == "NORMALIZED_MARKET_EVENT_PARQUET" else ".data"
    path = (product.state / "workbench-inputs" / (digest + suffix)).resolve()
    _immutable(path, content)
    feed = {"format": args["format"], "provenance": args["provenance"], "rules_version": args["rules_version"]}
    # Decode before making the input discoverable. A failed upload is never a dataset.
    history = product._native("history", {"feed": {**feed, "path": str(path), "binding": args["binding"]},
                                          "offset": 0, "limit": 0})
    if history.get("ok") is False:
        raise BridgeError("DATASET_UPLOAD_INVALID", canonical_json(history.get("errors", history)))
    row = {"id": args["dataset_id"], "label": args.get("label", args["dataset_id"]),
           "binding": args["binding"], "feed": feed, "path": str(path), "sha256": digest}
    _register(product, "datasets", row)
    return {"dataset_id": row["id"], "sha256": digest, "quality": history.get("quality", {}),
            "research_hints": research_hints(history)}


def register_target(product, args):
    scope = args["execution_scope"]
    if scope["product"] not in ("SPOT", "PREDICTION_CLAIM"):
        raise BridgeError("TARGET_REGISTRATION_UNSUPPORTED", "Select an operator-registered target for this product")
    if scope["product"] == "PREDICTION_CLAIM" and (scope["venue"], args["base"], args["quote"]) != (
        "polymarket", scope["instrument"], "pUSD"
    ):
        raise BridgeError("INVALID_BACKTEST_ASSETS", "Use the exact Polymarket outcome instrument and pUSD collateral")
    if "prediction_settlement" in args and scope["product"] != "PREDICTION_CLAIM":
        raise BridgeError("INVALID_BACKTEST_ASSETS", "Prediction settlement requires an outcome instrument")
    if "prediction_settlement" in args:
        settlement = args["prediction_settlement"]
        if (not settlement["evidence"].strip() or settlement["available_at_ns"] <= 0
                or not 0 <= Decimal(settlement["payout_per_share"]) <= 1):
            raise BridgeError("INVALID_PREDICTION_SETTLEMENT", "Supply the evidence, availability time and payout in [0, 1]")
    amount = Decimal(args["capital"])
    if amount <= 0 or args["base"] == args["quote"]:
        raise BridgeError("INVALID_BACKTEST_CAPITAL", "Use positive simulated capital and distinct base/quote assets")
    row = {"id": args["target_id"], "execution_scope": scope, "base": args["base"], "quote": args["quote"],
           "fee_bps": args["fee_bps"], "balances": {args["quote"]: args["capital"], args["base"]: "0"},
           "allocation": {"asset": args["quote"], "amount": args["capital"]}, "max_events": 100000,
           "domain": {"domain_id": args["target_id"], "risk_domain": args["target_id"],
                      "venue": scope["venue"], "instrument": scope["instrument"], "account": "isolated-research"},
           "send_delay_ns": args.get("send_delay_ns", 0), "fill_visibility_ns": args.get("fill_visibility_ns", 0)}
    for key in ("price_tick", "min_qty", "min_notional"):
        if key in args:
            value = Decimal(args[key])
            if value <= 0 or (scope["product"] == "PREDICTION_CLAIM" and key == "price_tick" and value > Decimal("0.5")):
                raise BridgeError("INVALID_BACKTEST_FILTER", key)
            row[key] = args[key]
    if "prediction_settlement" in args:
        row["prediction_settlement"] = args["prediction_settlement"]
    _register(product, "targets", row)
    return {"target_id": row["id"], "mode": "BACKTEST"}


def prepare_example_v1(product, ledger):
    # Immutable compatibility fixture. Never change v1 bytes, IDs or target.
    market = {"venue": "sim", "product": "SPOT", "instrument": "BTCUSDT"}
    source = {"schema": "myrmeon-source-binding/1", "alias": "book", **market, "channel": "BOOK_SNAPSHOT",
              "schema_version": "synthetic-spot/1", "required_fields": ["best_bid", "best_ask"],
              "required_depth": 1, "freshness_ns": 0, "authorized_scope": "data:controlled:read"}
    start = 1_700_000_000_000_000_000
    content = "".join(canonical_json({"ts_ns": start + index * 1_000_000_000, "last_price": str(bid),
        "bids": [{"price": str(bid), "qty": "10"}], "asks": [{"price": str(bid + 1), "qty": "10"}]}) + "\n"
        for index, bid in enumerate((99, 111, 109)))
    data = register_dataset(product, {"dataset_id": "workbench-example-book-v1", "label": "Synthetic BTC/USDT book (not market history)",
        "binding": source, "format": "SYNTHETIC_SPOT_BOOK_JSONL", "provenance": "CONTROLLED_SYNTHETIC",
        "rules_version": "synthetic-spot/1", "content_base64": base64.b64encode(content.encode()).decode()})
    target = register_target(product, {"target_id": "workbench-example-spot-v1", "execution_scope": market,
        "base": "BTC", "quote": "USDT", "capital": "500", "fee_bps": 0})
    def rule(tag, price, quantity):
        return {"id": tag, "when": {"kind": "COMPARE", "left": {"kind": "RAW_FIELD", "alias": "book", "field": "best_bid"},
                "op": "EQ", "right": {"kind": "CONST", "value": price}}, "action": {"kind": "TARGET_POSITION_IOC",
                "quantity": {"kind": "CONST", "value": quantity}, "price_offset_bps": 0}}
    composed = product.call("compose_strategy", {"strategy_id": "workbench-example", "strategy_version": "v1",
        "execution_scope": market, "component_plan": {"plan_id": "raw-only", "instances": [], "edges": [], "max_nodes": 8, "max_depth": 4},
        "source_bindings": [source], "decision_triggers": ["BOOK_SNAPSHOT"], "order_deadline_ns": 2_000_000_000,
        "program": {"schema": "myrmeon-strategy-ir/1", "rules": [rule("buy", "99", "1"), rule("close", "111", "0")]}}, ledger)
    if not composed.get("ok"):
        raise BridgeError("VALIDATION_FAILED", canonical_json(composed.get("errors", composed)))
    reference = sha256_text(canonical_json(composed["request"]))
    return {"strategy_ref": reference, "submit": {"strategy_ref": reference, "target_id": target["target_id"],
        "datasets": [{"dataset_id": data["dataset_id"], "alias": "book", "sha256": data["sha256"]}],
        "initial_capital": "500", "window": {"start_ns": start, "end_ns": start + 2_000_000_000}},
        "provenance": "CONTROLLED_SYNTHETIC"}


def prepare_example(product, ledger):
    """v2: independent normalized trade history, not candles invented from fills.

    144 observations every 5 s occupy 12 UTC minute buckets; the exact native
    observable window is 11 min 55 s. BOOK alone triggers/matches the two orders.
    All subsequent bids are 109, so trade updates cannot reopen the flat position.
    """
    market = {"venue": "sim", "product": "SPOT", "instrument": "BTCUSDT"}
    book = {"schema": "myrmeon-source-binding/1", "alias": "book", **market, "channel": "BOOK_SNAPSHOT",
            "schema_version": "synthetic-spot/1", "required_fields": ["best_bid", "best_ask"],
            "required_depth": 1, "freshness_ns": 0, "authorized_scope": "data:controlled:read"}
    trades = {**book, "alias": "trades", "channel": "INDIVIDUAL_TRADE", "schema_version": "workbench-synthetic-trades/2",
              "required_fields": ["last_trade_price", "trade_qty"], "required_depth": 0}
    start, cadence, count = 1_700_000_040_000_000_000, 5_000_000_000, 144
    # Independent producers must NOT claim a trustworthy same-nanosecond tie.
    # A real book context row brackets the window; decision books arrive 1 ns
    # after each trade. The final book observation also brackets the end bound.
    book_rows = [canonical_json({"ts_ns": start - 1, "last_price": "109",
        "bids": [{"price": "109", "qty": "10"}], "asks": [{"price": "110", "qty": "10"}]})]
    trade_rows = []
    for index in range(count):
        at = start + index * cadence
        bid = (99, 111)[index] if index < 2 else 109
        book_rows.append(canonical_json({"ts_ns": at + 1, "last_price": str(bid),
            "bids": [{"price": str(bid), "qty": "10"}], "asks": [{"price": str(bid + 1), "qty": "10"}]}))
        # ASCII/integer-only JSON is the existing native canonical encoding. The
        # registered history decoder verifies EVERY event digest before discovery.
        # Prices/quantities are fixed-point decimal strings; no float serialization.
        cents = 10_000 + index // 12 * 90 + (index % 12 * 17) % 83
        price = format(Decimal(cents) / Decimal(100), "f").rstrip("0").rstrip(".") if cents % 100 else str(cents // 100)
        qty = format(Decimal((index % 7) + 1) / Decimal(10), "f")
        event = {"schema": "myrmeon-normalized-market-event/1", "binding": trades,
            "channel": "INDIVIDUAL_TRADE", "schema_version": trades["schema_version"],
            "occurrence": f"individual-trade:{index + 1}", "source_sequence": index + 1, "source_generation": 1,
            "occurred_at_ns": at, "received_at_ns": at, "available_at_ns": at,
            "provenance": "CONTROLLED_SYNTHETIC", "rules_version": "workbench-synthetic-trades/2",
            "continuity": "COMPLETE", "continuity_reason": "",
            "payload": {"kind": "INDIVIDUAL_TRADE", "price": price, "qty": qty,
                        "side": "BUY" if index % 2 == 0 else "SELL"}}
        event["digest"] = sha256_text(canonical_json(event))
        event["logical_time"] = {"timeline": "workbench-example-v2", "ticks_ns": at}
        trade_rows.append(canonical_json(event))
    selected = []
    for identity, label, source, format_name, rules, rows in (
        ("workbench-example-book-v2", "Controlled synthetic BTC/USDT book v2 (not exchange history)", book,
         "SYNTHETIC_SPOT_BOOK_JSONL", "synthetic-spot/1", book_rows),
        ("workbench-example-trades-v2", "Controlled synthetic individual trades v2 (not exchange history)", trades,
         "NORMALIZED_MARKET_EVENT_JSONL", "workbench-synthetic-trades/2", trade_rows),
    ):
        registered = register_dataset(product, {"dataset_id": identity, "label": label, "binding": source,
            "format": format_name, "provenance": "CONTROLLED_SYNTHETIC", "rules_version": rules,
            "content_base64": base64.b64encode(("\n".join(rows) + "\n").encode("utf-8")).decode("ascii")})
        selected.append({"dataset_id": registered["dataset_id"], "alias": source["alias"], "sha256": registered["sha256"]})
    # The v1 target is byte-for-byte identical and is reused, never mutated.
    target = register_target(product, {"target_id": "workbench-example-spot-v1", "execution_scope": market,
        "base": "BTC", "quote": "USDT", "capital": "500", "fee_bps": 0})
    def rule(tag, price, quantity):
        return {"id": tag, "when": {"kind": "COMPARE", "left": {"kind": "RAW_FIELD", "alias": "book", "field": "best_bid"},
                "op": "EQ", "right": {"kind": "CONST", "value": price}}, "action": {"kind": "TARGET_POSITION_IOC",
                "quantity": {"kind": "CONST", "value": quantity}, "price_offset_bps": 0}}
    composed = product.call("compose_strategy", {"strategy_id": "workbench-example", "strategy_version": "v2",
        "execution_scope": market, "component_plan": {"plan_id": "raw-only", "instances": [], "edges": [], "max_nodes": 8, "max_depth": 4},
        "source_bindings": [book, trades], "decision_triggers": ["BOOK_SNAPSHOT"], "order_deadline_ns": 2_000_000_000,
        "program": {"schema": "myrmeon-strategy-ir/1", "rules": [rule("buy", "99", "1"), rule("close", "111", "0")]}}, ledger)
    if not composed.get("ok"):
        raise BridgeError("VALIDATION_FAILED", canonical_json(composed.get("errors", composed)))
    reference = sha256_text(canonical_json(composed["request"]))
    return {"strategy_ref": reference, "submit": {"strategy_ref": reference, "target_id": target["target_id"],
        "datasets": selected, "initial_capital": "500",
        "window": {"start_ns": start, "end_ns": start + (count - 1) * cadence}},
        "provenance": "CONTROLLED_SYNTHETIC"}


def call(product, name, args, ledger):
    if name == "register_backtest_dataset":
        return register_dataset(product, args)
    if name == "register_backtest_target":
        return register_target(product, args)
    if name == "prepare_backtest_example":
        return prepare_example(product, ledger)
    raise BridgeError("UNKNOWN_TOOL", name)
