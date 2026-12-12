"""Local research, strategy and capital operations. Economic calculations stay in Rust."""
from __future__ import annotations

import heapq
import hashlib
import json
import os
import re
import tempfile
from decimal import Decimal
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit
from urllib.request import HTTPRedirectHandler, Request, build_opener

import myrmeon_mcp_polymarket as polymarket
import myrmeon_mcp_workbench as workbench
import myrmeon_mcp_experiments as experiments
import myrmeon_mcp_segments as segments
import myrmeon_mcp_studies as studies
from myrmeon_mcp_reports import page as report_page
from myrmeon_mcp_ledger import EFFECT_CONTROL, atomic_write_text, canonical_json, sha256_text
from myrmeon_mcp_rustbridge import BridgeError, sha256_file

ID = {"type": "string", "minLength": 1, "maxLength": 128, "pattern": "[A-Za-z0-9][A-Za-z0-9._:-]*"}
DIGEST = {"type": "string", "pattern": "[a-f0-9]{64}"}
INT = {"type": "integer", "minimum": 0, "maximum": 9_223_372_036_854_775_807}
LIMIT = {"type": "integer", "minimum": 1, "maximum": 100}
OBJ = {"type": "object"}
VIEWS = ["assets", "positions", "orders", "fills", "fees", "risk", "performance", "exceptions", "decisions"]
SOURCE_IDENTITY = ("venue", "product", "instrument", "channel", "schema_version", "authorized_scope")
PARQUET_FORMAT = "NORMALIZED_MARKET_EVENT_PARQUET"
SEALED_LOCAL_FORMATS = {PARQUET_FORMAT, "BINANCE_TRADES_ZIP", "BINANCE_AGG_TRADES_ZIP"}


def schema(properties, required=()):
    return {"type": "object", "properties": properties, "required": list(required), "additionalProperties": False}


def array(items, minimum=0, maximum=64):
    return {"type": "array", "items": items, "minItems": minimum, "maxItems": maximum}


SOURCES = array(schema({"dataset_id": ID, "alias": ID, "sha256": DIGEST}, ("dataset_id", "alias")), 1)
WINDOW = schema({"start_ns": INT, "end_ns": INT, "warmup_start_ns": INT}, ("start_ns", "end_ns"))
QUALITY = schema({"allowed_issues": array(ID, 1), "note": {"type": "string", "minLength": 1, "maxLength": 240}}, ("allowed_issues", "note"))
POSITIVE_INT = {**INT, "minimum": 1}
CAPITAL_GRANT = {"grant_id": ID, "grant_generation": POSITIVE_INT}
CAPITAL_COMMAND = {**CAPITAL_GRANT, "command_id": ID}
CAPITAL_AMOUNT = {"type": "string", "pattern": "[0-9]{1,18}(?:\\.[0-9]{1,8})?"}
CAPITAL_SPLIT_ITEM = {"allocation_id": ID, "strategy_id": ID, "amount": CAPITAL_AMOUNT,
                      "allow_additional_principal": {"type": "boolean"}}
CAPITAL_CONTRACT_IDENTITY = {"allocation_id": ID, "contract_id": ID, "generation": POSITIVE_INT,
                             "expires_at_ms": POSITIVE_INT}
CAPITAL_CONTRACT_KINDS = {"enum": ["CONTINUOUS", "SINGLE_EXECUTION"]}
CAPITAL_EXECUTION_SCOPE = schema({"venue": ID, "product": {"enum": ["SPOT", "PERP", "PREDICTION_CLAIM"]},
                                  "instrument": ID}, ("venue", "product", "instrument"))
CAPITAL_PREFLIGHT = {**CAPITAL_COMMAND, **CAPITAL_CONTRACT_IDENTITY, "kind": CAPITAL_CONTRACT_KINDS,
                     "execution_id": ID, "strategy_request": schema({"schema": {"type": "string", "const": "myrmeon-manifest-validation-request/1"},
                         "execution_scope": CAPITAL_EXECUTION_SCOPE, "manifest": OBJ, "program": OBJ},
                         ("schema", "execution_scope", "manifest", "program"))}
PREPARED_SINGLE = {"execution_id": ID, "manifest_digest": DIGEST, "program_digest": DIGEST}


def capital_activation(kind):
    contract = {**CAPITAL_CONTRACT_IDENTITY, "strategy_id": ID, "kind": {"const": kind},
                "execution_id": ID if kind == "SINGLE_EXECUTION" else {"type": "null"},
                "manifest_digest": DIGEST, "program_digest": DIGEST, "config_digest": DIGEST,
                "definition": schema({"instrument": ID, "manifest": OBJ, "program": OBJ},
                                     ("instrument", "manifest", "program"))}
    properties = {**CAPITAL_COMMAND, "contract": schema(contract, contract)}
    return schema(properties, properties)


RISK_TARGET = {**CAPITAL_GRANT, "strategy_id": ID}
RISK_SELECT = {**RISK_TARGET, "command_id": ID, "reason":{"type":"string","minLength":1,"maxLength":512},
               "expected_revision": INT, "delegation_revision": POSITIVE_INT,
               "metric":{"enum":["daily_loss","drawdown_bps"]}, "value":CAPITAL_AMOUNT}
CAPITAL_ACTIONS = {"risk_select":"RISK_SELECT", "risk_status":"RISK_STATUS", "capital_allocate": "ALLOCATE", "capital_split": "SPLIT", "capital_top_up": "ADD_PRINCIPAL",
                   "capital_set_profit_policy": "SET_PROFIT_POLICY",
                   "capital_settle_profit": "SETTLE_PROFIT", "capital_activate_contract": "ACTIVATE_CONTRACT",
                   "capital_preflight_contract": "PREFLIGHT", "capital_status": "STATUS"}
SCHEMAS = {
    "discover_polymarket_markets": schema({"cursor": {"type":"string"}, "limit": LIMIT, "closed": {"type":"boolean"},
                                          "query": {"type":"string", "minLength":1, "maxLength":200}}),
    "read_polymarket_book": schema({"market_id": ID, "outcome": {"type":"string","minLength":1}}, ("market_id","outcome")),
    "read_polymarket_trades": schema({"condition_id": ID, "cursor": {"type":"string"}, "limit": LIMIT}, ("condition_id",)),
    "list_datasets": schema({}),
    "get_dataset_quality": schema({"dataset_id": ID}, ("dataset_id",)),
    "read_market_history": schema({"dataset_id": ID, "expected_sha256": DIGEST, "start_ns": INT, "end_ns": INT, "offset": INT, "limit": LIMIT}, ("dataset_id",)),
    "get_market_snapshot": schema({"alias": ID, "instrument": ID, "venue": ID, "product": ID}),
    "list_market_captures": schema({"instrument": ID, "venue": ID, "limit": LIMIT}),
    "read_market_capture": schema({"key": {"type":"string", "pattern":"^[0-9a-f]{24}$"},
                                    "channel": ID, "start_ns": INT, "end_ns": INT, "limit": LIMIT}, ("key",)),
    "read_recent_market": schema({"key": {"type":"string", "pattern":"^[0-9a-f]{24}$"}, "channel": ID,
        "start_ns": INT, "end_ns": INT, "lookback_ns": {**INT, "minimum":1}, "after_raw_seq": INT,
        "limit": LIMIT, "max_bytes": {"type":"integer", "minimum":1, "maximum":8388608}}, ("key",)),
    "submit_single_contract": {"type": "object", "oneOf": [schema(PREPARED_SINGLE, PREPARED_SINGLE), capital_activation("SINGLE_EXECUTION")]},
    "risk_select":schema(RISK_SELECT,RISK_SELECT),
    "risk_status":schema(RISK_TARGET,RISK_TARGET),
    "capital_status": schema({**CAPITAL_GRANT, "execution_id": ID}, CAPITAL_GRANT),
    "capital_allocate": schema({**CAPITAL_COMMAND, **CAPITAL_SPLIT_ITEM, "task_id": ID},
                               (*CAPITAL_COMMAND, *CAPITAL_SPLIT_ITEM, "task_id")),
    "capital_split": schema({**CAPITAL_COMMAND, "source_allocation_id": ID,
                              "allocations": array(schema(CAPITAL_SPLIT_ITEM, CAPITAL_SPLIT_ITEM), 2, 2)},
                            (*CAPITAL_COMMAND, "source_allocation_id", "allocations")),
    "capital_top_up": schema({**CAPITAL_COMMAND, "allocation_id": ID, "amount": CAPITAL_AMOUNT},
                             (*CAPITAL_COMMAND, "allocation_id", "amount")),
    "capital_set_profit_policy": schema({**CAPITAL_COMMAND, "allocation_id": ID,
                                        "reinvest_bps": {"type": "integer", "minimum": 0, "maximum": 10_000},
                                        "period_ms": POSITIVE_INT}, (*CAPITAL_COMMAND, "allocation_id", "reinvest_bps")),
    "capital_settle_profit": schema({**CAPITAL_COMMAND, "allocation_id": ID}, (*CAPITAL_COMMAND, "allocation_id")),
    "capital_preflight_contract": schema(CAPITAL_PREFLIGHT, (*CAPITAL_COMMAND, *CAPITAL_CONTRACT_IDENTITY, "kind", "strategy_request")),
    "capital_activate_contract": capital_activation("CONTINUOUS"),
    "get_strategy_language": schema({}),
    "compose_strategy": schema({
        "strategy_id": ID, "strategy_version": ID, "execution_scope": schema({"venue": ID, "product": {"enum": ["SPOT", "PERP", "PREDICTION_CLAIM"]}, "instrument": ID}, ("venue", "product", "instrument")),
        "source_bindings": array(OBJ, 1), "component_plan": OBJ, "plan_id": DIGEST, "program": OBJ,
        "decision_triggers": array(ID, 1), "order_deadline_ns": {"type":"integer","minimum":1,"maximum":2**63-1},
        "resource_limits": schema({**{k: {"type":"integer","minimum":1,"maximum":2**63-1} for k in ("max_state_bytes","max_memory_bytes","max_event_work")},
                                   "max_actions":{"type":"integer","minimum":1,"maximum":16}}),
    }, ("strategy_id", "strategy_version", "execution_scope", "source_bindings", "program", "decision_triggers")),
    "get_component_plan": schema({"plan_id": DIGEST}, ("plan_id",)),
    "get_paper_strategy": schema({"strategy_id": ID, "strategy_version": ID, "section": {"type":"string","enum": VIEWS}, "offset": INT, "limit": LIMIT}, ("strategy_id", "section")),
    "request_paper_activation": schema({"task_id":{"type":"string","pattern":"^task-[0-9a-f]{24}$"},
        "command_id":{"type":"string","pattern":"^[A-Za-z0-9][A-Za-z0-9._:-]{7,63}$"},
        "approval_ref":{"type":"string","pattern":"^[A-Za-z0-9][A-Za-z0-9._:/-]{7,127}$"}},("task_id","command_id","approval_ref")),
    "get_strategy_versions": schema({"strategy_id": ID}, ("strategy_id",)),
    "list_backtest_versions": schema({"strategy_id": ID, "strategy_version": ID, "manifest_digest": DIGEST}),
    "list_backtest_runs": schema({"before": schema({"created_at_ns": INT, "task_id": ID}, ("created_at_ns", "task_id")), "strategy_id": ID, "strategy_version": ID, "manifest_digest": DIGEST, "limit": LIMIT}),
    "prepare_backtest_data": schema({"dataset_ids": array(ID, 1)}, ("dataset_ids",)),
    "read_backtest_result": schema({"task_id": {"type":"string","pattern":"task-[0-9a-f]{24}"}, "field": ID, "offset": INT, "limit": {"type":"integer","minimum":1,"maximum":98304}}, ("task_id",)),
}
SCOPES = {
    "discover_polymarket_markets": ("data",), "read_polymarket_book": ("data",), "read_polymarket_trades": ("data",),
    "list_datasets": ("data",), "get_dataset_quality": ("data",), "read_market_history": ("data",), "get_market_snapshot": ("data",),
    "list_market_captures": ("data",), "read_market_capture": ("data",), "read_recent_market": ("data",),
    "submit_single_contract": ("execute_once",),
    "risk_select":("risk_select",), "risk_status":("risk_select",),
    "capital_status": ("capital_use",), "capital_allocate": ("capital_manage",), "capital_split": ("capital_manage",),
    "capital_top_up": ("capital_manage",), "capital_settle_profit": ("capital_manage",), "capital_set_profit_policy": ("capital_manage",),
    "capital_preflight_contract": ("capital_use",), "capital_activate_contract": ("capital_use",),
    "get_strategy_language": ("research",), "compose_strategy": ("research", "data"), "get_component_plan": ("research",),
    "request_paper_activation": ("deploy",), "get_paper_strategy": ("control",), "get_strategy_versions": ("control",), "read_backtest_result": ("research","data"),
    "list_backtest_versions": ("research", "data"), "list_backtest_runs": ("research", "data"), "prepare_backtest_data": ("data",),
}
DESCRIPTIONS = {
    "discover_polymarket_markets": "Browse or search public Polymarket markets and outcome assets. Use query for a market or event name, and keep the same filters when following next_cursor.",
    "read_polymarket_book": "Read the public order book for an exact Gamma market and outcome, including the source identity and receive time.",
    "read_polymarket_trades": "Read a Data API v2 page of reported historical trades for one condition. The origin identifies when the page became observable.",

    "list_datasets": "Discover recorded markets, symbols, typed fields and source bindings, available dataset IDs and simulated backtest execution targets.",
    "get_dataset_quality": "Inspect actual Rust-decoded coverage, sequence and cadence gaps, depth, unknown fields and registered archive integrity for one dataset. research_hints are advisory, never research or execution permissions.",
    "read_market_history": "Read paginated normalized market facts by inclusive available_at_ns interval, including source identity and continuity. BOOK_DELTA payloads retain the original per-price edits, including zero-quantity deletions. Absolute component fields use the pinned book after the same occurrence.",
    "get_market_snapshot": "Read the connected managed Paper Service's actual Reader facts and latest execution books. To read without a strategy alias, filter by instrument, venue or product.",
    "list_market_captures": "List existing Reader captures under the configured local data root, with their current observed status and archive verification.",
    "read_market_capture": "Read a bounded preview from a finalized, verified Reader archive. Filter by channel and inclusive venue occurrence times. For a running capture this does not supply recent history.",
    "read_recent_market": "Read a bounded live Raw window by local event availability time for a capture found with list_market_captures. Inspect freshness, actual time coverage, feed gaps and truncation. Use a fixed window and next_after_raw_seq for paging.",
    "submit_single_contract": "Submit a native single-execution contract. For a capital-managed contract, pass the exact arguments returned by capital_preflight_contract and use your capital_use scope. For a prepared standalone contract, pass the execution ID and two exact digests with execute_once scope. Reuse the same inputs on retry. Verify venue outcomes separately.",
    "risk_select":"[OPERATIONS] Select or tighten a delegated strategy threshold. Use the current revisions from risk_status. Requires independent risk_select authority. Cannot disable or unlock.",
    "risk_status":"[OPERATIONS] Read only the authorized strategy protection, valuation and revisions. Requires risk_select.",
    "capital_status": "Read the authorized task, allocation and account-liability status. Supply execution_id for a scoped single execution and receipt. Requires capital_use or capital_manage.",
    "capital_allocate": "Assign unspent authorized principal to a named, independent task and strategy allocation. Requires capital_manage.",
    "capital_split": "Divide an eligible existing allocation into strategy allocations for the same task. The native Service checks each limit. Requires capital_manage.",
    "capital_top_up": "Add principal from the original grant to an eligible allocation within its task limits. Requires capital_manage.",
    "capital_set_profit_policy": "Set this allocation's reviewed reinvestment ratio in basis points and optional settlement interval. Requires capital_manage.",
    "capital_settle_profit": "Settle eligible realized profit under the existing allocation policy. Requires capital_manage.",
    "capital_preflight_contract": "Check a composed strategy, exact market and existing allocation for a continuous or single execution under capital_use. Returns the exact arguments for activation or submission. Preflight consumes no principal.",
    "capital_activate_contract": "Activate a preflighted continuous contract using its exact arguments and stable command ID under capital_use. Inspect worker and order status separately.",
    "get_strategy_language": "Learn the rule IR, manifest composition, configurable windows, source bindings, restoration and reviewed native component extension workflow.",
    "compose_strategy": "Build and validate a versioned native strategy from typed bindings, rules, optional order deadline and an inline or saved plan. An empty instance array runs zero indicators. Valid plans are saved by digest for reuse.",
    "get_component_plan": "Retrieve your validated, immutable reusable calculation plan by its SHA-256 identifier.",
    "get_paper_strategy": "Read native strategy assets, positions, orders, fills, fees, risk, performance, exceptions or decision traces. Performance reports gross_realized_pnl, realized_fees, funding_cashflow and net_realized_pnl in quote_asset. fees_paid_by_asset includes open inventory. Read unavailable_reasons when a net amount is null. Orders and fills page by row. Decisions accept a byte cursor.",
    "request_paper_activation": "Activate a previously installed Paper task after the actual Worker is ready. The existing external install approval, exact artifact, expected generation and command identity are checked by the native service.",
    "get_strategy_versions": "Query current and superseded strategy installations and live session state from the authenticated Rust service.",
    "list_backtest_versions": "List locally validated or operator-registered strategy artifacts eligible for Backtest, with exact market and input bindings.",
    "list_backtest_runs": "List recent durable Backtest task IDs for the authenticated research principal.",
    "prepare_backtest_data": "Materialize explicitly selected, operator-registered public archives in the verified local cache. Uses dataset IDs and immutable checksum-pinned sources.",
    "read_backtest_result": "Read the complete Rust report or a named top-level field for your backtest. Large reports use byte-offset base64 pages with SHA-256 for exact reassembly.",
}

for module in (experiments, segments, studies):
    SCHEMAS.update(module.SCHEMAS)
    DESCRIPTIONS.update(module.DESCRIPTIONS)
    SCOPES.update({name: ("research", "data") for name in module.SCHEMAS})
SCHEMAS.update(workbench.SCHEMAS)
SCOPES.update(workbench.SCOPES)
DESCRIPTIONS.update(workbench.DESCRIPTIONS)

LANGUAGE = {
    "manifest_schema": "myrmeon-strategy-manifest/2", "program_schema": "myrmeon-strategy-ir/1",
    "expressions": ["ALWAYS", "COMPARE", "AND", "OR", "NOT"], "comparisons": ["LT","LE","EQ","GE","GT"],
    "operands": ["RAW_FIELD", "COMPONENT", "LAST_PRICE", "BEST_BID", "BEST_ASK", "POSITION", "CASH_FREE", "BASE_FREE", "CONST", "STATE", "CALC"],
    "actions": ["NO_ORDER","BUY_IOC","SELL_ALL_IOC","SET_STATE","TARGET_POSITION_IOC","BUY_FAK_BUDGET","PLACE_NATIVE"],
    "expression_shapes": {
        "ALWAYS": {}, "COMPARE": {"left":"operand", "op":"comparison", "right":"operand"},
        "AND": {"items":"array of expressions"}, "OR": {"items":"array of expressions"},
        "NOT": {"item":"expression"},
    },
    "operand_shapes": {
        "RAW_FIELD": {"alias":"source binding alias", "field":"field named in that binding's required_fields"},
        "COMPONENT": {"instance_id":"component plan instance ID"},
        "CONST": {"value":"fixed-point decimal string"},
        "STATE": {"name":"register name", "initial":"fixed-point decimal string"},
        "CALC": {"op":"arithmetic operator", "left":"operand", "right":"operand"},
    },
    "action_shapes": {
        "NO_ORDER": {}, "BUY_IOC": {"cash_bps":"integer", "price_offset_bps":"integer"},
        "SELL_ALL_IOC": {"price_offset_bps":"integer"},
        "SET_STATE": {"name":"register name", "value":"operand"},
        "TARGET_POSITION_IOC": {"quantity":"operand", "price_offset_bps":"integer"},
        "BUY_FAK_BUDGET": {"total_pusd":"operand", "price_offset_bps":"integer"},
        "PLACE_NATIVE": {"side":"BUY or SELL", "price":"operand for orders with a fixed limit price", "quantity":"base units or shares operand", "total_pusd":"alternative pUSD budget operand for Polymarket FAK/FOK buys", "reduce_only":"optional boolean for Binance USD-M", "native_order":{"order_type":"venue order type", "trigger_price":"optional positive decimal string", "time_in_force":"optional venue value", "quote_order_qty":"optional decimal quote principal replacing quantity on Binance Spot MARKET buys", "quote_notional_limit":"optional decimal hard quote cap on eligible Binance Spot orders"}},
    },
    "shape_usage": "Each expression, operand and action is an object with a kind and the keys listed for that kind. Other listed operands take only kind.",
    "source_binding": {
        "schema":"myrmeon-source-binding/1",
        "identity_fields":["venue", "product", "instrument", "channel", "schema_version", "authorized_scope"],
        "alias":"Reference this exact alias in RAW_FIELD, SOURCE_FIELD and submit_backtest.datasets.",
        "required_fields":"List the raw fields the strategy reads from this source. Consult list_market_sources for compiled fields, units and channels, then list_datasets for the exact available binding.",
        "required_depth":"Minimum book levels needed by the strategy.",
        "freshness_ns":"Maximum usable age in logical nanoseconds. Zero requires the current cut.",
    },
    "component_source_field": {"kind":"SOURCE_FIELD", "alias":"spot-book", "field":"best_bid"},
    "decision_triggers": "List channel kinds, such as BOOK_SNAPSHOT or BOOK_DELTA, from the bound sources. A trigger determines when the program evaluates. RAW_FIELD operands select data by alias and field.",
    "rolling_components": "Use rolling@1 with one declared SOURCE_FIELD port plus window_ns (EVENT or AVAILABLE time) or window_events. COUNT uses visible source observations after the aggressor filter. Combine named rolling outputs with CALC and AND/OR. Use list_components for operations, resource limits and source fields. Time-based outputs advance at subsequent evaluation times even on another source's trigger.",
    "prediction_budget": "BUY_FAK_BUDGET(total_pusd, price_offset_bps) explicitly caps quote spend including fees. For 5% of available cash use CALC MUL(CASH_FREE, CONST 0.05), not CONST 5 (fixed pUSD) or TARGET_POSITION_IOC (shares). Replay rounds the total down to micro-pUSD. A declared min_notional applies to funded principal, min_qty at the limit; qty_step and max_qty are unsupported for budget Replay. On improved prices a larger number of outcome shares may be filled. Requires a funded prediction-claim manifest.",
    "native_execution": "PLACE_NATIVE requires an order_deadline_ns, a native adapter and independent strategy execution authorization. The deadline governs dispatch. An accepted resting or conditional order remains at the venue. Backtest and simulated Paper have no native order model. Use state or an occurrence-specific condition to avoid submitting a new order at each trigger.",
    "native_order_eligibility": {
        "binance-spot": {
            "order_types": ["LIMIT", "LIMIT_MAKER", "MARKET", "STOP_LOSS", "STOP_LOSS_LIMIT", "TAKE_PROFIT", "TAKE_PROFIT_LIMIT", "OCO", "OTO", "OTOCO"],
            "time_in_force": ["GTC", "IOC", "FOK"],
            "optional_fields": {"trailing_delta":"integer basis points", "iceberg_qty":"decimal base units", "self_trade_prevention_mode":"venue enum", "peg_price_type":"PRIMARY_PEG or MARKET_PEG", "peg_offset_type":"PRICE_LEVEL", "peg_offset_value":"integer level", "sor":"boolean", "strategy_id":"integer", "strategy_type":"integer"},
            "order_lists": {"leg":{"order_type":"venue enum", "price":"optional decimal limit", "time_in_force":"optional venue enum", "trigger_price":"optional decimal stop", "trailing_delta":"optional integer basis points", "iceberg_qty":"optional decimal base units"}, "OCO":["above", "below"], "OTO":["working", "working_qty", "pending", "pending_qty"], "OTOCO":["working", "working_qty", "above", "below", "pending_qty"], "size":"OCO uses one base quantity for both legs. OTO and OTOCO share the parent's side and use the summed working and pending quantities."},
            "unsupported": ["mixed-side OTO/OTOCO", "OPO/OPOCO", "quote-target market sells", "unbounded buy debit"],
        },
        "binance-usdm": {
            "order_types": ["LIMIT", "MARKET", "STOP", "STOP_MARKET", "TAKE_PROFIT", "TAKE_PROFIT_MARKET", "TRAILING_STOP_MARKET"],
            "time_in_force": ["GTC", "IOC", "FOK", "GTX", "GTD", "RPI"],
            "optional_fields": {"working_type":"MARK_PRICE or CONTRACT_PRICE", "price_protect":"boolean", "activation_price":"decimal", "callback_rate":"decimal percent", "price_match":"venue enum for a reduction", "good_till_date":"UTC milliseconds", "position_side":"BOTH or explicit LONG/SHORT in Hedge Mode", "self_trade_prevention_mode":"venue enum"},
            "estimated_opening": "MARKET and price_match openings require the operator-selected VISIBLE_BOOK_ESTIMATE policy for the exact instrument and strategy. Real fills may exceed the estimate.",
            "close_position": "For reducing STOP_MARKET or TAKE_PROFIT_MARKET, set close_position to true and omit quantity. The operator must approve the complete LONG or SHORT account side at trigger time.",
            "scope": "These order routes use the native venue. Simulated Paper and Backtest do not reproduce venue queueing or whole-side triggers.",
        },
        "polymarket": {
            "order_types": ["GTC", "GTD", "FAK", "FOK"],
            "optional_fields": {"expiration":"Unix seconds for GTD", "post_only":"boolean for GTC/GTD"},
            "size": "FAK/FOK buys use pUSD budgets. Other orders use outcome shares.",
        },
    },
    "state_transitions": "A STATE register has a name and fixed-point initial value. SET_STATE(name,value) advances it at the end of a trigger. All expressions on the same trigger see the previous register values; UNKNOWN inputs cannot create a target.",
    "arithmetic": {"kind":"CALC","op":["ADD","SUB","MUL","DIV","MIN","MAX"],"operands":["left","right"]},
    "target_position": "TARGET_POSITION_IOC(quantity,price_offset_bps) uses the signed difference from projected position for the execution instrument, including unsettled exposure. Native portfolio, risk, send authorization and STOP gates apply.",
    "state_example":{"id":"count","when":{"kind":"ALWAYS"},"action":{"kind":"SET_STATE","name":"ticks","value":{"kind":"CALC","op":"ADD","left":{"kind":"STATE","name":"ticks","initial":"0"},"right":{"kind":"CONST","value":"1"}}}},
    "example_rule": {"id":"observe-positive-bid","when":{"kind":"COMPARE","left":{"kind":"RAW_FIELD","alias":"spot-book","field":"best_bid"},"op":"GT","right":{"kind":"CONST","value":"0"}},"action":{"kind":"NO_ORDER"}},
    "example_compound_rule": {"id":"observe-either-side", "when":{"kind":"AND", "items":[
        {"kind":"OR", "items":[
            {"kind":"COMPARE", "left":{"kind":"RAW_FIELD", "alias":"spot-book", "field":"best_bid"}, "op":"GT", "right":{"kind":"CONST", "value":"0"}},
            {"kind":"COMPARE", "left":{"kind":"RAW_FIELD", "alias":"spot-book", "field":"best_ask"}, "op":"GT", "right":{"kind":"CONST", "value":"0"}},
        ]},
        {"kind":"NOT", "item":{"kind":"COMPARE", "left":{"kind":"CONST", "value":"1"}, "op":"EQ", "right":{"kind":"CONST", "value":"0"}}},
    ]}, "action":{"kind":"NO_ORDER"}},
    "empty_plan": {"plan_id":"raw-only","instances":[],"edges":[],"max_nodes":8,"max_depth":4},
    "indicator_windows":"Set the registered component parameters, such as ema.standard.period, on each instance. Set source freshness_ns on each binding and order_deadline_ns on each strategy.",
    "visibility":"Only inputs visible by available_at_ns may inform decisions. Missing, stale and invalid operands evaluate to UNKNOWN. A comparison can create an action only when it is TRUE on a declared decision trigger.",
    "restoration":"Bind the exact manifest, plan, versioned component descriptors/state schema and accepted decision cursor. A new reviewed version requires explicit restore or approved rewarm and a fresh Paper approval.",
    "extensions":"Compose registered components into a validated DAG and reuse its plan_id. For a new primitive implement the Rust ComponentFactory/CalculationComponent traits supported by the pinned source, register the factory in strategy/builtins.rs and rebuild the reviewed binary. The registry descriptor publishes inputs, output, precision, warmup and recovery. Run the same artifact in replay and Paper.",
    "numeric_context":"exact-fixed-1e-8",
}
FIELD_MEANINGS = {"best_bid":"Highest visible bid price","best_ask":"Lowest visible ask price","mid":"Midpoint of visible best bid and ask","spread":"Best ask minus best bid","bid_depth":"Sum of displayed bid quantities to the configured depth","ask_depth":"Sum of displayed ask quantities to the configured depth","imbalance":"(bid depth - ask depth) / (bid depth + ask depth)","last_trade_price":"Price on the selected trade stream","trade_qty":"Quantity of this individual or aggregate print on the selected stream","aggregate_trade_qty":"Quantity of a confirmed aggregate print. Legacy prints with unspecified granularity do not supply this field.","close":"Close price of the recorded observation","volume":"Quantity for that observation, if provided","mark_price":"Reported perpetual mark price","index_price":"Reported underlying index price","funding_rate":"Reported funding rate, visible when the event is available","open_interest":"Reported outstanding contract quantity"}

class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, request, fp, code, msg, headers, newurl):
        return None


class Product:
    def __init__(self, catalog_path: Path, state: Path, bridge, principal: str, control_path: Path):
        self.catalog_path = catalog_path
        self.state = state
        self.bridge = bridge
        self.principal = principal
        self.control_path = control_path

    def _catalog(self):
        try:
            doc = json.loads(self.catalog_path.read_text(encoding="utf-8-sig"))
        except (OSError, ValueError) as error:
            raise BridgeError("CATALOG_UNAVAILABLE", "Configured research catalog cannot be read") from error
        if doc.get("schema") != "myrmeon-research-catalog/1":
            raise BridgeError("CATALOG_INVALID", "Research catalog schema is invalid")
        return workbench.merge_catalog(self, doc)

    def _find(self, group, identity):
        rows = [v for v in self._catalog().get(group, []) if v.get("id") == identity]
        if len(rows) != 1:
            raise BridgeError("UNKNOWN_CATALOG_ID", identity)
        return rows[0]

    def _path(self, name):
        path = Path(name)
        return path if path.is_absolute() else self.catalog_path.parent / path

    def _native(self, action, args):
        return self.bridge.run_json(self.bridge.replay_bin, ["--research"], canonical_json({**args,"action":action}), label="myrmeon-replay research")["json"]

    def _history(self, args):
        item = self._find("datasets", args["dataset_id"])
        if "sha256" in item:
            path, _ = self._snapshot(item)
        else:
            path = self._available_source(item)
        expected = args.get("expected_sha256")
        if expected:
            # The registered input must still match the run. Decode the immutable
            # snapshot originally pinned by the replay, never a caller-supplied path.
            pinned = self._input_path(expected)
            if item["feed"]["format"] == PARQUET_FORMAT:
                pinned = pinned.with_suffix(".parquet")
            if not pinned.is_file() or sha256_file(path) != expected or sha256_file(pinned) != expected:
                raise BridgeError("DATASET_SEAL_MISMATCH", item["id"])
            path = pinned
        feed = {**item["feed"], "binding": item["binding"], "path": str(path)}
        timing = {key: item[key] for key in ("expected_interval_ns", "archive_visibility_delay_ns") if key in item}
        data = self._native("history", {**args, "feed":feed, **timing, "offset":args.get("offset",0), "limit":args.get("limit",25)})
        data["dataset_id"] = item["id"]
        data["archive_quality"] = self._archive(item, path)
        return data

    def _archive(self, item, source):
        path = item.get("archive_quality_file")
        if not path:
            return {"status":"NO_ARCHIVE_ATTESTATION", "provenance":item["feed"]["provenance"]}
        try:
            attestation = json.loads(self._path(path).read_text(encoding="utf-8-sig"))
            if attestation["schema"] != "myrmeon-dataset-archive-quality/1" or attestation["dataset_sha256"] != sha256_file(source):
                raise ValueError("source identity mismatch")
            quality=attestation["archive"]
            if not isinstance(quality,dict) or quality.get("integrity") not in ("COMPLETE","INCOMPLETE","UNVERIFIED","DEGRADED","GAP"):
                raise ValueError("unknown archive integrity")
        except (KeyError, ValueError, OSError) as error:
            raise BridgeError("ARCHIVE_IDENTITY_UNVERIFIED", item["id"]) from error
        return {key:quality[key] for key in ("schema","integrity","complete","session","expected_range","unwritten_ranges","residual_range","close_error","readback") if key in quality}

    def _input_path(self, digest):
        return self.state / "inputs" / (digest + ".data")

    def _download_spec(self, item):
        spec = item.get("download")
        if spec is None:
            return None
        try:
            url, digest, size = spec["url"], spec["sha256"], spec["size_bytes"]
            parsed = urlsplit(url)
            if (parsed.scheme != "https" or not parsed.hostname or parsed.username or parsed.password
                    or parsed.fragment or not re.fullmatch("[a-f0-9]{64}", digest)
                    or type(size) is not int or size <= 0):
                raise ValueError
            return url, digest, size
        except (KeyError, TypeError, ValueError):
            raise BridgeError("INVALID_DATASET_DOWNLOAD", item["id"])

    def _source_status(self, item):
        spec = self._download_spec(item)
        if spec is not None:
            _, digest, _ = spec
            return "CACHE_PRESENT" if self._input_path(digest).is_file() else "DOWNLOAD_AVAILABLE"
        path = item.get("path")
        return "LOCAL_AVAILABLE" if path and self._path(path).is_file() else "MISSING"

    def _available_source(self, item):
        spec = self._download_spec(item)
        if spec is None:
            if self._source_status(item) != "LOCAL_AVAILABLE":
                raise BridgeError("DATASET_UNREADABLE", item["id"])
            path = self._path(item["path"])
            if "sha256" in item:
                expected = item["sha256"]
                try:
                    if not isinstance(expected, str) or not re.fullmatch(r"[a-f0-9]{64}", expected) or sha256_file(path) != expected:
                        raise BridgeError("DATASET_SEAL_MISMATCH", item["id"])
                except OSError as error:
                    raise BridgeError("DATASET_UNREADABLE", item["id"]) from error
            return path
        _, digest, _ = spec
        path = self._input_path(digest)
        try:
            if path.is_file() and sha256_file(path) == digest:
                return path
        except OSError:
            pass
        raise BridgeError("DATASET_NOT_CACHED", item["id"])

    def _materialize(self, item):
        spec = self._download_spec(item)
        if spec is None:
            _, digest = self._snapshot(item)
            return {"dataset_id": item["id"], "availability": "LOCAL_SNAPSHOT", "sha256": digest}
        url, digest, size = spec
        try:
            self._available_source(item)
            return {"dataset_id": item["id"], "availability": "VERIFIED_CACHE", "sha256": digest}
        except BridgeError as error:
            if error.code != "DATASET_NOT_CACHED":
                raise
        target = self._input_path(digest)
        target.parent.mkdir(parents=True, exist_ok=True)
        name = None
        try:
            with tempfile.NamedTemporaryFile(dir=target.parent, delete=False) as out:
                name = out.name
                received, observed = 0, hashlib.sha256()
                request = Request(url, headers={"Accept": "application/octet-stream"})
                with build_opener(NoRedirect()).open(request, timeout=20) as response:
                    for chunk in iter(lambda: response.read(1 << 20), b""):
                        received += len(chunk)
                        if received > size:
                            raise BridgeError("DATASET_DOWNLOAD_SIZE_MISMATCH", item["id"])
                        observed.update(chunk)
                        out.write(chunk)
                out.flush()
                os.fsync(out.fileno())
            if received != size or observed.hexdigest() != digest:
                raise BridgeError("DATASET_DOWNLOAD_IDENTITY_MISMATCH", item["id"])
            os.replace(name, target)
        except OSError as error:
            raise BridgeError("DATASET_DOWNLOAD_UNAVAILABLE", item["id"]) from error
        finally:
            if name:
                Path(name).unlink(missing_ok=True)
        return {"dataset_id": item["id"], "availability": "DOWNLOADED_AND_VERIFIED", "sha256": digest}

    def _backtest_artifacts(self, ledger):
        rows = {}
        def add(request, provenance, manifest_digest=None):
            if not isinstance(request, dict):
                return
            manifest = request.get("manifest") or {}
            if (not isinstance(manifest, dict) or "BACKTEST" not in (manifest.get("mode_compat") or [])
                    or not isinstance(request.get("execution_scope"), dict)
                    or not isinstance(manifest.get("source_bindings"), list)
                    or not isinstance(manifest.get("strategy_id"), str)
                    or not isinstance(manifest.get("strategy_version"), str)):
                return
            reference = sha256_text(canonical_json(request))
            if manifest_digest is None and reference in rows:
                return
            if manifest_digest is None:
                validated = self.bridge.validate_manifest(request)
                if not validated.get("ok") or not validated.get("deterministic"):
                    return
                manifest_digest = next(value["sha256"] for value in validated["digests"]["values"]
                                       if value["name"] == "manifest")
            rows[reference] = (request, provenance, manifest_digest)
        for row in self._catalog().get("strategies", []):
            try:
                add(json.loads(self._path(row["path"]).read_text(encoding="utf-8-sig")), "OPERATOR_CATALOG")
            except (KeyError, OSError, TypeError, ValueError):
                continue
        for path in (self.state / "backtest-versions").glob("*.json"):
            try:
                stored = json.loads(path.read_text(encoding="utf-8"))
                request = stored.get("request", stored)
                if path.stem == sha256_text(canonical_json(request)):
                    add(request, "VALIDATED_COMPOSITION", stored.get("manifest_digest"))
            except (OSError, ValueError):
                continue
        for task in ledger.iter_tasks():
            if task.get("principal") == self.principal and task.get("task_type") == "STRATEGY_PLAN" and task.get("manifest_digest"):
                add(task.get("request"), "VALIDATED_SUBMISSION", task["manifest_digest"])
        return rows

    @staticmethod
    def _backtest_identity_matches(row, args):
        return all(key not in args or row.get(key) == args[key]
                   for key in ("strategy_id", "strategy_version", "manifest_digest"))

    def _view(self, args):
        content=canonical_json(args)
        path=self.state/"views"/(sha256_text(content)+".json")
        atomic_write_text(path,content)
        raw=self.bridge.control(self.control_path,"strategy-view",request_path=path)
        reply=raw.get("reply") or {}
        if reply.get("status")!="OK":
            raise BridgeError("VIEW_UNAVAILABLE",reply.get("reason") or "Paper management service unavailable")
        return reply

    def _paper_activation(self, args, ledger):
        tool = "request_paper_activation"
        task_id = args["task_id"]
        command_id = args["command_id"]
        task = ledger.get_task(task_id)
        if (not task or task.get("principal") != self.principal
                or task.get("task_type") != "STRATEGY_PLAN" or not task.get("install_id")):
            raise BridgeError("INSTALL_TASK_REQUIRED", "An installed Paper task owned by this principal is required")
        expected = {key: task[key] for key in ("strategy_id", "strategy_version", "manifest_digest", "install_id")}
        approval_hash = sha256_text(args["approval_ref"])
        digest = ledger.payload_digest({
            "principal": self.principal, "task_id": task_id, "approval_ref_sha256": approval_hash,
        })
        # The installation already consumed its approval. The activation intent
        # binds the supplied reference by digest without consuming it again.
        begin = ledger.begin(tool, command_id, digest, EFFECT_CONTROL, task_id)
        if begin.status in ("REPLAY", "UNCERTAIN"):
            receipt = begin.receipt
            if not receipt.get("ok"):
                raise BridgeError(receipt["error"], receipt["detail"])
            reply = receipt.get("control_reply")
            result = {"task_id": task_id, "command_id": command_id, "current": reply}
            if not isinstance(reply, dict) or receipt.get("result_digest") != ledger.payload_digest(result):
                raise BridgeError("ACTIVATION_RECEIPT_INVALID", "Saved activation response does not verify")
            return result
        if begin.status == "CONFLICT":
            raise BridgeError("IDEMPOTENCY_CONFLICT", "this command_id was already accepted with a different payload")
        if begin.status == "IN_FLIGHT":
            raise BridgeError("COMMAND_IN_FLIGHT", "another server process holds this activation command")
        if begin.status != "PROCEED":
            raise BridgeError("ACTIVATION_LEDGER_ERROR", f"Unexpected activation intent status: {begin.status}")

        try:
            query = self.call("get_strategy_versions", {"strategy_id": task["strategy_id"]}, ledger)
            current = next((row for row in query["strategies"] if all(row.get(k) == v for k, v in expected.items())), None)
            if not current or current["stage"] not in ("WORKER_READY", "ACTIVE") or not current["worker_ready"]:
                raise BridgeError("STRATEGY_NOT_READY", "Current Worker does not hold this installation")
            if approval_hash != current.get("approval_hash"):
                raise BridgeError("APPROVAL_MISMATCH", "Supply the external grant that approved this installation")
        except BridgeError as error:
            ledger.commit(tool, command_id, digest, effect_kind=EFFECT_CONTROL,
                          effect_state="REJECTED", ok=False, task_id=task_id,
                          error=error.code, detail=error.detail)
            raise

        command = "resume-" + sha256_text(canonical_json([self.principal, command_id]))
        document = {"schema": "myrmeon-strategy-activate-request/1", "control_protocol": "myrmeon-strategy-control/1",
                    "lifecycle_command_id": command, "expected_auth_generation": current["generation"],
                    "strategy_id": task["strategy_id"], "strategy_version": task["strategy_version"],
                    "manifest_digest": task["manifest_digest"], "no_inherited_positions": True,
                    "production_execution": False}
        path = self.state / "lifecycle" / (sha256_text(canonical_json(document)) + ".activate.json")
        atomic_write_text(path, canonical_json(document))
        dispatch = self.bridge.control(self.control_path, "activate-strategy", args["approval_ref"],
                                       strategy=task["strategy_id"], request_path=path,
                                       expected_generation=current["generation"], command_id=command)
        reply = dispatch.get("reply")
        if not isinstance(reply, dict):
            ledger.commit(tool, command_id, digest, effect_kind=EFFECT_CONTROL,
                          effect_state="UNCERTAIN_EFFECT", ok=False, task_id=task_id,
                          error="UNSAFE_RETRY_REFUSED",
                          detail="Activation returned no trusted reply; verify the current strategy status")
            raise BridgeError("ACTIVATION_REFUSED", "Service did not acknowledge an active session")
        if not dispatch.get("ok") or reply.get("status") != "ACTIVE" or reply.get("active") is not True:
            error = BridgeError("ACTIVATION_REFUSED", reply.get("reason") or "Service did not acknowledge an active session")
            ledger.commit(tool, command_id, digest, effect_kind=EFFECT_CONTROL,
                          effect_state="DISPATCHED", ok=False, task_id=task_id,
                          error=error.code, detail=error.detail)
            raise error
        result = {"task_id": task_id, "command_id": command_id, "current": reply}
        ledger.commit(tool, command_id, digest, effect_kind=EFFECT_CONTROL, effect_state="DISPATCHED",
                      ok=True, task_id=task_id, result_digest=ledger.payload_digest(result),
                      extra={"control_reply": reply})
        return result

    def call(self, name, args, ledger):
        for module in (experiments, segments, studies):
            if name in module.SCHEMAS:
                return module.call(self, name, args, ledger)
        if name in workbench.SCHEMAS:
            return workbench.call(self, name, args, ledger)
        if name in ("discover_polymarket_markets", "read_polymarket_book", "read_polymarket_trades"):
            return polymarket.call(name, args, self.bridge)
        if name=="list_datasets":
            cat=self._catalog()
            return {"datasets":[{"dataset_id":i["id"],"label":i.get("label",i["id"]),"binding":i["binding"],"format":i["feed"]["format"],"provenance":i["feed"]["provenance"],"availability":self._source_status(i)} for i in cat["datasets"]],
                    "targets":[{"target_id":t["id"],"execution_scope":t["execution_scope"],"mode":"BACKTEST","base":t["base"],
                                "quote":t["quote"],"default_capital":t["allocation"]["amount"],"capital_cap":t["allocation"]["amount"]} for t in cat["targets"]]}
        if name=="list_backtest_versions":
            versions=[]
            for ref,(request,provenance,digest) in self._backtest_artifacts(ledger).items():
                manifest=request["manifest"]
                row = {"strategy_ref":ref,"strategy_id":manifest["strategy_id"],"manifest_digest":digest,
                        "strategy_version":manifest["strategy_version"],"execution_scope":request["execution_scope"],
                        "source_bindings":manifest["source_bindings"],"origin":provenance}
                if self._backtest_identity_matches(row, args):
                    versions.append(row)
            return {"versions":sorted(versions,key=lambda row:(row["strategy_id"],row["strategy_version"],row["strategy_ref"]))}
        if name=="list_backtest_runs":
            keys=("task_id","strategy_id","strategy_version","manifest_digest","execution_scope","state",
                  "outcome_status","result_may_be_presented_as_complete","created_at_ns","research_window","initial_capital","quote_asset")
            def position(row):
                return (row.get("created_at_ns") or 0, row["task_id"])
            before = position(args["before"]) if "before" in args else None
            limit = args.get("limit", 25)
            tasks = (row for row in ledger.iter_tasks() if row.get("principal") == self.principal
                     and row.get("task_type") == "BACKTEST" and self._backtest_identity_matches(row, args)
                     and (before is None or position(row) < before))
            page = heapq.nlargest(limit + 1, tasks, key=position)
            next_page = None
            if len(page) > limit:
                created, task_id = position(page[limit - 1])
                next_page = {"created_at_ns": created, "task_id": task_id}
            return {"runs": [{key: row.get(key) for key in keys} for row in page[:limit]], "before": next_page}
        if name=="prepare_backtest_data":
            return {"inputs":[self._materialize(self._find("datasets",dataset_id))
                               for dataset_id in dict.fromkeys(args["dataset_ids"])]}
        if name=="get_dataset_quality":
            page=self._history({**args,"limit":0})
            return {**page, "research_hints":workbench.research_hints(page)}
        if name=="read_market_history":
            return self._history(args)
        if name=="get_strategy_language":
            return LANGUAGE
        if name=="get_market_snapshot":
            return self._view({"section":"market",**args})
        if name=="get_paper_strategy" and args["section"]=="decisions":
            meta=self._view(args)
            # The authenticated local Service, not the caller, resolved this version's
            # concrete trace. File I/O stays outside the economic Service event loop.
            path=Path(meta.pop("trace_file"))
            limit=args.get("limit",25)
            end_page="offset" not in args
            try:
                with path.open("rb") as trace:
                    size=trace.seek(0,os.SEEK_END)
                    start=max(0,size-512_000) if end_page else min(args["offset"],size)
                    trace.seek(start)
                    if end_page and start:trace.readline()
                    rows=[]
                    while len(rows)<limit or end_page:
                        pos=trace.tell()
                        line=trace.readline(2_000_001)
                        if not line or not line.endswith(b"\n"):
                            break
                        row=json.loads(line)
                        if row.get("schema")!="myrmeon-worker-trace/1" or row.get("strategy",args["strategy_id"])!=args["strategy_id"]:
                            raise ValueError("strategy trace identity mismatch")
                        rows.append(row)
                        if end_page and len(rows)>limit:rows.pop(0)
                        if trace.tell()>=size:pos=trace.tell();break
                    else:pos=trace.tell()
            except FileNotFoundError:
                return {**meta,"data":[],"trace_status":"WAITING_FOR_WORKER_TRACE","next_offset":None}
            except (ValueError,OSError) as exc:
                raise BridgeError("WORKER_TRACE_UNAVAILABLE",str(exc)) from exc
            return {**meta,"data":rows,"trace_status":"OBSERVED","next_offset":pos if pos<size else None,"end_offset":pos}
        if name=="get_paper_strategy":
            if "strategy_version" in args:raise BridgeError("INVALID_VERSION_FILTER","Version selection is available for decision traces")
            return self._view({"offset":0,"limit":25,**args})
        if name=="request_paper_activation":
            return self._paper_activation(args, ledger)
        if name=="get_strategy_versions":
            query=self.bridge.control(self.control_path,"strategy-status",strategy=args["strategy_id"])
            reply=query.get("reply") or {}
            if reply.get("status")!="OK":
                raise BridgeError("VERSION_QUERY_FAILED",reply.get("reason","service unavailable"))
            return reply
        if name=="get_component_plan":
            path=self.state/"plans"/(args["plan_id"]+".json")
            try:
                return {"plan_id":args["plan_id"],"component_plan":json.loads(path.read_text(encoding="utf-8"))}
            except FileNotFoundError as error:
                raise BridgeError("PLAN_NOT_FOUND",args["plan_id"]) from error
        if name=="compose_strategy":
            if ("plan_id" in args)==("component_plan" in args):
                raise BridgeError("INVALID_PLAN_SELECTION","Supply one component_plan or plan_id")
            if "plan_id" in args:
                args={**args, "component_plan":self.call("get_component_plan",{"plan_id":args["plan_id"]},ledger)["component_plan"]}
            data=self._native("compose",args)
            if data.get("ok"):
                plan=data["request"]["manifest"]["calculation_plan"]
                plan_id=data["request"]["manifest"]["artifact_digest"]
                atomic_write_text(self.state/"plans"/(plan_id+".json"),canonical_json(plan))
                request=data["request"]
                digest=next(value["sha256"] for value in data["validation"]["digests"]["values"]
                            if value["name"]=="manifest")
                ref=sha256_text(canonical_json(request))
                atomic_write_text(self.state/"backtest-versions"/(ref+".json"),
                                  canonical_json({"request":request,"manifest_digest":digest}))
                data["plan_id"]=plan_id
            return data
        if name=="read_backtest_result":
            task=ledger.get_task(args["task_id"])
            if not task or task.get("principal")!=self.principal or task.get("task_type")!="BACKTEST":
                raise BridgeError("TASK_NOT_FOUND",args["task_id"])
            path=Path(task["result_path"])
            if task.get("state") not in ("SUCCEEDED","ABORTED","REFUSED") or not path.is_file():
                raise BridgeError("RESULT_NOT_READY",str(task.get("state")))
            cache = self.state / "report-index" / (task["task_id"] + ".json")
            return report_page(path, cache, task, args)
        raise BridgeError("UNKNOWN_TOOL",name)

    def _snapshot(self,item):
        src=self._available_source(item)
        spec=self._download_spec(item)
        if spec is not None:
            return src,spec[1]
        parquet = item["feed"]["format"] == PARQUET_FORMAT
        expected = item.get("sha256")
        folder=self.state/"inputs"
        folder.mkdir(parents=True,exist_ok=True)
        digest=hashlib.sha256()
        name=None
        try:
            if expected:
                sealed = folder / (expected + (".parquet" if parquet else ".data"))
                if sealed.is_file() and sha256_file(sealed) == expected:
                    return sealed, expected
            with src.open("rb") as source, tempfile.NamedTemporaryFile(dir=folder,delete=False) as out:
                name=out.name
                for chunk in iter(lambda:source.read(1<<20),b""):
                    digest.update(chunk)
                    out.write(chunk)
                out.flush()
                os.fsync(out.fileno())
            checksum = digest.hexdigest()
            if expected and checksum != expected:
                raise BridgeError("DATASET_SEAL_MISMATCH", item["id"])
            target=folder/(checksum+(".parquet" if parquet else ".data"))
            # A running Replay may hold the sealed Windows file open while a second
            # submission selects the very same data. Reuse its verified bytes.
            if not target.is_file() or sha256_file(target) != checksum:
                try:
                    os.replace(name, target)
                except PermissionError:
                    if not target.is_file() or sha256_file(target) != checksum:
                        raise
            return target,checksum
        except OSError as error:
            raise BridgeError("DATASET_UNREADABLE",item["id"]) from error
        finally:
            if name:
                Path(name).unlink(missing_ok=True)

    def experiment(self,args,ledger=None):
        request=args.get("request")
        if request is None:
            item=self._backtest_artifacts(ledger).get(args["strategy_ref"])
            if item is None:
                raise BridgeError("UNKNOWN_BACKTEST_STRATEGY",args["strategy_ref"])
            request=item[0]
        validation=self.bridge.validate_manifest(request)
        if not validation.get("ok"):
            raise BridgeError("VALIDATION_FAILED",canonical_json(validation.get("errors",[])))
        manifest=request["manifest"]
        target=self._find("targets",args["target_id"])
        if request.get("execution_scope")!=target["execution_scope"] or "BACKTEST" not in manifest.get("mode_compat",[]):
            raise BridgeError("RESEARCH_TARGET_MISMATCH",args["target_id"])
        if target["execution_scope"].get("product") == "PREDICTION_CLAIM":
            actions = {rule["action"]["kind"] for rule in request.get("program", {}).get("rules", [])}
            if "PLACE_NATIVE" in actions:
                raise BridgeError("REPLAY_ORDER_UNSUPPORTED", "Prediction Replay accepts IOC or BUY_FAK_BUDGET, not PLACE_NATIVE")
            if "BUY_FAK_BUDGET" in actions and any(k in target for k in ("qty_step", "max_qty")):
                raise BridgeError("REPLAY_BUDGET_FILTER_UNSUPPORTED", "BUY_FAK_BUDGET cannot apply qty_step or max_qty")
        bindings=manifest["source_bindings"]
        provided = args.get("datasets", [])
        selections = {item["alias"]: item for item in provided}
        aliases = {binding["alias"] for binding in bindings}
        if len(selections) != len(provided) or not set(selections) <= aliases:
            raise BridgeError("DATASET_BINDINGS_MISMATCH", "Dataset selections must use unique declared aliases")
        registered = self._catalog().get("datasets", [])
        accepted=args.get("quality",{}).get("allowed_issues",[])
        feeds=[]
        identities=[]
        segment_inputs = []
        for binding in bindings:
            alias = binding["alias"]
            selected = selections.get(alias)
            if selected is None:
                matches = [row for row in registered if all(row["binding"].get(key) == binding.get(key)
                                                           for key in SOURCE_IDENTITY)]
                if len(matches) != 1:
                    raise BridgeError("DATASET_SELECTION_REQUIRED", f"Select one registered dataset for alias {alias}")
                item = matches[0]
            else:
                item = self._find("datasets", selected["dataset_id"])
            if any(item["binding"].get(key) != binding.get(key) for key in SOURCE_IDENTITY):
                raise BridgeError("DATASET_SOURCE_MISMATCH", item["id"])
            if item.get("segment_key"):
                segment_inputs.append(item)
            expected = selected.get("sha256") if selected else None
            download = self._download_spec(item)
            if download:
                if expected is not None and expected != download[1]:
                    raise BridgeError("BACKTEST_INPUT_CHANGED", item["id"])
                self._materialize(item)
            archive=self._archive(item,self._available_source(item))
            snap,sha=self._snapshot(item)
            if expected is not None and expected != sha:
                raise BridgeError("BACKTEST_INPUT_CHANGED",item["id"])
            if item.get("archive_quality_file"):
                attestation=json.loads(self._path(item["archive_quality_file"]).read_text(encoding="utf-8-sig"))
                if attestation.get("dataset_sha256")!=sha:
                    raise BridgeError("ARCHIVE_IDENTITY_UNVERIFIED",item["id"])
            feed={**item["feed"],"source":binding["alias"],"path":str(snap)}
            for key in ("expected_interval_ns", "archive_visibility_delay_ns"):
                if key in item:
                    feed[key] = item[key]
            feeds.append(feed)
            identities.append({"dataset_id":item["id"],"alias":binding["alias"],"sha256":sha, **({"archive_quality":archive} if item.get("archive_quality_file") else {}), **({"dataset_quality":item["dataset_quality"]} if "dataset_quality" in item else {})})
        strategy=manifest["strategy_id"]
        config={k:target[k] for k in ("base","quote","fee_bps","domain","balances","max_events")}
        config.update({k:target[k] for k in ("spot_fees","risk","perp","inventory","send_delay_ns","fill_visibility_ns","price_tick","qty_step","min_qty","max_qty","min_notional","market_policy","cut_deadline_ns","prediction_settlement") if k in target})
        if segment_inputs:
            if len(segment_inputs) != len(feeds) or len({item["segment_key"] for item in segment_inputs}) != 1:
                raise BridgeError("SEGMENT_MISMATCH", "Select one verified interval without crossing gaps")
            if segment_inputs[0]["segment_status"] == "SNAPSHOT_ONLY":
                config["independent_prediction_snapshots"] = True
        allocation=dict(target["allocation"])
        if "initial_capital" in args:
            entered=args["initial_capital"]
            if (not isinstance(entered,str) or not re.fullmatch(r"[0-9]{1,18}(?:\.[0-9]{1,8})?",entered)
                    or not 0 < Decimal(entered) <= Decimal(allocation["amount"])
                    or allocation["asset"]!=target["quote"]):
                raise BridgeError("INVALID_BACKTEST_CAPITAL","Choose a positive amount within the target's quote allocation")
            allocation["amount"]=entered
            config["balances"]={**config["balances"],target["quote"]:entered}
        config.update({"mode":"BACKTEST","logical_run":"r"+validation["validation_digest"][:14],"timeline":"mcp-historical",
            "product":target["execution_scope"]["product"],"inventory":target.get("inventory",[]),
            "allocations":[{**allocation,"strategy":strategy}],"runs":1,"include_semantic_trace":True,
            "strategy":{"id":strategy,"version":manifest["strategy_version"],"manifest":manifest,"component_plan":manifest["calculation_plan"],
                        "program":request.get("program",{"schema":"myrmeon-strategy-ir/1","rules":[]}),"decision_triggers":manifest["decision_triggers"],
                        "authorized_capabilities":manifest["authorized_capabilities"]},
            "historical_feeds":feeds, "source_bindings":bindings,"research_input":identities})
        if manifest.get("order_deadline_ns"):
            config["execution_authorization"]={"schema":"myrmeon-strategy-execution-authorization/1",
                "authorization_ref":"isolated-backtest-only","strategy_id":strategy,"strategy_version":manifest["strategy_version"],
                "manifest_digest": next(v["sha256"] for v in validation["digests"]["values"] if v["name"]=="manifest"),
                "auth_generation":1,"max_order_deadline_ns":manifest["order_deadline_ns"]}
        if "window" in args:
            window=args["window"]
            if window.get("warmup_start_ns", window["start_ns"]) > window["start_ns"] or window["start_ns"] > window["end_ns"]:
                raise BridgeError("INVALID_WINDOW","Expected warmup_start_ns <= start_ns <= end_ns")
            config["research_window"]=args["window"]
        for key in ("event_limit","decision_limit","fill_limit","send_delay_ns","fill_visibility_ns","fee_bps","spot_fees","perp","market_policy"):
            if key in args:
                config[key]=args[key]
        if accepted:
            config["data_quality"]={"accept_incomplete":True,"allowed_issues":accepted,"accepted_by":self.principal,"note":args["quality"]["note"]}
        content=canonical_json(config)
        digest=sha256_text(content)
        path=self.state/"experiments"/(digest+".json")
        if not path.is_file() or sha256_file(path) != digest:
            atomic_write_text(path,content)
        return path,validation

