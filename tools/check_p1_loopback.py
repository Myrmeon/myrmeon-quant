#!/usr/bin/env python3
"""P1 M3 isolated loopback acceptance harness (Polymarket only).

This tool is deliberately test-only: every live lane uses a fresh temporary
profile, a fresh isolated PostgreSQL database and a numeric-loopback synthetic
Polymarket peer (HTTPS + Polygon RPC + optional raw user-channel WSS).  It never
reads a real profile, credential, account, exchange or production database.

Implemented in this round (M3 minimum):

* R1   -- derive the resource-boundary expectations from fixtures/resource-cases.json
* T07a -- offline business-trigger replay of the four C3 facts in fixtures/c3-events.json
* P    -- focused prewake probe: measure actual new-fill REST/receipt queries and
          Journal visibility for private-stream off vs on. A hint alone
          is never accepted as fill evidence; the probe records whether a query
          that actually returned the new fill preceded the normal poll due time.

Accepted M4 names that need the integrated runtime/UI work are recorded honestly
as NOT_IMPLEMENTED/PENDING rather than reported as observed.

Exit codes: 0 = all selected rows passed/derived, 1 = a failure, 2 = missing or
pending required row. Use --require-observed in CI to reject offline-only evidence.
P v2 records peer timestamps and Journal visibility. Internal core, worker and
sellability times are unmeasured. The estimated due time is a comparison point.
"""
from __future__ import annotations

import argparse
import atexit
import copy
import csv
import json
import os
import random
import secrets
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from decimal import Decimal, InvalidOperation
from urllib.parse import parse_qs, urlsplit
from hashlib import sha256
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
HERE = Path(__file__).resolve().parent
DEFAULT_FIXTURES = HERE / "fixtures"
M4_CASES = ("R0", "R1", "T01", "T02", "T03", "T04", "T05", "T06", "T07a", "T08", "P")
DEFAULT_CASES = ("R1", "T07a", "P")

KNOWN_FIXTURE_SHA256 = {
    "resource-cases.json": "5fd1fb7245c570a6614b3a86ce968f78cb484e7139d01a5c655c33cbc48569e3",
    "c3-events.json": "0000573691f31ab0b3d25a2f6b5a63a8727c2cf2ec726c912f9138d7fe4be1bc",
}

CASE_FIELDS = ["case_id", "variant", "input", "expected", "status", "observed",
               "evidence_path", "build_id"]

TIMING_FIELDS = [
    "case_id", "variant", "mode", "seed", "phase", "sample", "label",
    "h1_requested", "h1_connected", "h1_events", "h1_status_requested",
    "classification", "verdict", "poll_ms",
    "last_order_query_before_rel_ms", "baseline_next_poll_due_rel_ms",
    "first_any_query_rel_ms", "first_new_fill_query_rel_ms",
    "first_new_fill_source",
    "early_wakeup", "new_fill_query_before_baseline_due", "early_advance_ms",
    "t_peer_hint_sent_rel_ms", "t_peer_post_rel_ms", "t_journal_ack_seen_rel_ms", "t_journal_handoff_seen_rel_ms",
    "t_journal_fill_seen_rel_ms", "t_peer_receipt_logged_rel_ms",
    "t_order_observed_rel_ms", "t_status_terminal_seen_rel_ms", "t_strategy_rel_ms",
    "t_trigger_rel_ms", "t_sellable_rel_ms", "t_worker_notify_rel_ms", "event_mono_spread_ms",
    "t_inventory_rel_ms", "order_queries_after_t0", "trades_pages_after_t0",
    "receipt_queries_after_t0", "hint_frames_sent", "hint_skips",
    "fill_applied_count", "order_filled_after", "remaining_after",
    "order_state_after_fill", "funds_reserved_after_fill", "cancelable_after_fill",
    "order_state_after_cancel", "funds_reserved_after_cancel", "cancelable_after_cancel",
    "t_peer_header_logged_rel_ms", "t_peer_cancel_rel_ms", "t_journal_terminal_seen_rel_ms",
    "t_submit_started_rel_ms", "t_submit_returned_rel_ms", "journal_seen_before_estimated_due",
    "order_reposts", "fill_duplicate_count",
    "h1_wakes", "h1_dispatches", "h1_followups", "h1_duplicates",
    "h1_ambiguous", "h1_overflow", "h1_rate_limited", "h1_generation",
    "missing_fields", "evidence_path", "notes",
    "t_preview6_before_cancel_rel_ms", "t_inventory_observed_rel_ms", "t_preview6_observed_rel_ms", "t_sell_preview_rel_ms", "t_sell_post_rel_ms", "t_released_rel_ms",
    "open_variant",
    "open_buy_order_id", "open_sell_order_id", "open_buy_venue_order_id", "open_sell_venue_order_id",
    "open_peer_posts", "open_peer_sell_posts", "open_peer_cancels", "open_fill_count",
    "open_principal", "open_fee",
    "t_open_buy_open_rel_ms", "t_open_sell_preview_rel_ms", "t_open_sell_submit_rel_ms",
    "t_open_sell_post_rel_ms", "t_open_sell_ack_rel_ms", "t_open_both_active_rel_ms",
    "t_open_oversell_preview_rel_ms", "t_open_oversell_rejected_rel_ms",
    "t_open_extra_preview_rel_ms", "t_open_extra_rejected_rel_ms",
    "t_open_sell_canceled_rel_ms", "t_open_inventory_restored_rel_ms",
    "t_open_buy_canceled_rel_ms", "t_open_final_rel_ms",
]

OK_STATUSES = {"DERIVED", "OBSERVED_PASS", "OFFLINE_PASS"}
FAIL_STATUSES = {"OFFLINE_FAIL", "FAIL", "OBSERVED_FAIL", "DERIVED_MISMATCH", "PARTIAL"}
PENDING_STATUSES = {"PENDING", "NOT_IMPLEMENTED", "UNSUPPORTED", "NOT_RUN"}

D = Decimal


# --------------------------------------------------------------------- small helpers
def utc_now():
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())


def sha256_file(path):
    h = sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def sha256_bytes(data):
    return sha256(data).hexdigest()


def load_json(path):
    return json.loads(Path(path).read_text(encoding="utf-8-sig"))


def write_json(path, value):
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=1, sort_keys=True, ensure_ascii=False) + "\n",
                    encoding="utf-8")


def canonical(value):
    """Decimal string without exponent or trailing zeros (same style as R1)."""
    value = D(str(value)).normalize()
    text = format(value, "f")
    if "." in text:
        text = text.rstrip("0").rstrip(".")
    return text or "0"


def _dec(value):
    try:
        return D(str(value))
    except (InvalidOperation, ValueError) as error:
        raise ValueError("invalid decimal fixture value %r" % (value,)) from error


def _bool_text(value):
    return "true" if value else "false"


def _rel_ms(perf_ns, t0_ns):
    if perf_ns is None or t0_ns is None:
        return ""
    return round((int(perf_ns) - int(t0_ns)) / 1_000_000, 3)


def _join_reasons(reasons):
    return ";".join(str(reason) for reason in reasons)


def read_git_head(repo=ROOT):
    """Support packed refs and linked worktrees. Lack of git is never a clean build."""
    import subprocess
    def git(*argv):
        return subprocess.check_output(["git", "-C", os.fspath(repo), *argv],
                                       timeout=20, stderr=subprocess.DEVNULL).strip()
    try:
        head = git("rev-parse", "--verify", "HEAD").decode("ascii")
        branch = git("rev-parse", "--abbrev-ref", "HEAD").decode("utf-8", "replace")
        dirty = bool(git("status", "--porcelain=v1", "--untracked-files=all"))
        return {"head_ref": branch, "head_commit": head, "dirty": dirty}
    except (OSError, subprocess.SubprocessError):
        return {"head_ref": None, "head_commit": None, "dirty": None, "note": "git state unverified"}


def fixture_inventory(fixtures_dir):
    fixtures_dir = Path(fixtures_dir)
    rows = {}
    for name in ("resource-cases.json", "c3-events.json"):
        path = fixtures_dir / name
        if not path.exists():
            rows[name] = {"path": str(path), "present": False}
            continue
        digest = sha256_file(path)
        rows[name] = {
            "path": str(path.resolve()),
            "present": True,
            "sha256": digest,
            "known_package_sha256": KNOWN_FIXTURE_SHA256.get(name),
            "matches_original_package": digest == KNOWN_FIXTURE_SHA256.get(name),
            "bytes": path.stat().st_size,
        }
    return rows


def ensure_fixtures(fixtures_dir):
    fixtures_dir = Path(fixtures_dir)
    missing = [name for name in ("resource-cases.json", "c3-events.json")
               if not (fixtures_dir / name).is_file()]
    if missing:
        raise SystemExit("missing fixture(s) in %s: %s; pass --fixtures pointing at the "
                         "P1 package fixtures directory" % (fixtures_dir, ", ".join(missing)))


# ===================================================================== R1 derivation
def _prior_credit_hint(case):
    """Interpret the two fixture setup notes that carry a prior accepted credit.

    The JSON carries no explicit boolean; the setup prose is part of the fixture.
    An explicit ``prior_accepted_credit`` field takes precedence if a newer batch
    adds one.  Everything not named as prior-accepted is treated as no credit.
    """
    if "prior_accepted_credit" in case:
        return bool(case["prior_accepted_credit"])
    setup = str(case.get("setup") or "").lower()
    if "no valid prior credit" in setup or "fails validation" in setup:
        return False
    if "prior accepted" in setup:
        return True
    return None


def derive_resource_cases(doc):
    """Derive ceilings and expected peer posts for the 8 resource cases.

    Model (R1.3a): a trusted balance observation can credit the already-booked
    spend only when its block/tx coverage actually covers the fill and there is
    either a validated own matched row or a previously accepted full-coverage
    basis.  The owner ceiling is
        min(owner_free, trusted_gross - reserve_remaining - external_hold).
    Uncovered, conflicting, invalid (999/10) and failed-observation cases must
    not publish a numeric ceiling; the 8.00 probe is expected to be refused.
    """
    fx = doc["fixture"]
    original = _dec(fx["original_qty"])
    fill_qty = _dec(fx["fill_qty"])
    price = _dec(fx["price"])
    fill_fee = _dec(fx["fill_fee"])
    booked = _dec(fx["booked_spend"])
    reserve = _dec(fx["reserve_remaining"])
    owner_free = _dec(fx["owner_free"])
    probe = _dec(fx["probe_worst_cost"])

    checks = {
        "booked_spend_equals_principal_plus_fee": canonical(fill_qty * price + fill_fee) == canonical(booked),
        "reserve_remaining_is_positive": reserve > 0,
        "fill_qty_less_than_original_qty": fill_qty < original,
    }
    derived_cases = []
    for case in doc["cases"]:
        clob = _dec(case["clob_balance"])
        chain = _dec(case["chain_balance"])
        external = _dec(case["external_quote_hold"])
        coverage = str(case["coverage"])
        matched_raw = case.get("wallet_size_matched")
        prior = _prior_credit_hint(case)

        if matched_raw is None:
            wallet = {"present": False, "valid": None, "size_matched": None,
                      "reason": "absent (own order hidden from this observation)"}
        else:
            matched = _dec(matched_raw)
            valid = matched >= 0 and matched <= original
            wallet = {"present": True, "valid": valid,
                      "size_matched": canonical(matched),
                      "reason": None if valid else
                      "size_matched exceeds original_qty (%s > %s)" % (canonical(matched), canonical(original))}

        balance_conflict = clob != chain
        covered = coverage == "covers" and not balance_conflict
        own_credit_basis = (wallet["valid"] is True) if wallet["present"] else (prior is True)
        credit_allowed = bool(covered and own_credit_basis)

        # Trusted total is only available when the two reads agree.  For a
        # conflict we record the worst-case (CLOB) value only as a diagnostic.
        trusted = clob if not balance_conflict else None
        if credit_allowed and trusted is not None:
            ceiling = max(D(0), min(owner_free, trusted - reserve - external))
        else:
            ceiling = None

        # Diagnostic: the unsafe ceiling if a stale/conflicting read were allowed
        # to add back the booked spend anyway (probe-old.txt's 9.58 bug).
        unsafe = min(owner_free, max(D(0), clob - reserve - external))
        # Bound if the booked spend is NOT credited at all, using the smaller of
        # the two observed balances (still not a declared exact ceiling).
        no_credit_bound = min(owner_free, max(D(0), min(clob, chain) - reserve - external))

        expected_posts = 1 if ceiling is not None and ceiling >= probe else 0
        fixture_ceiling = case.get("expected_ceiling_if_exact")
        fixture_posts = int(case["expected_peer_posts_for_8"])
        case_checks = {
            "ceiling_matches_fixture": (
                (ceiling is None and fixture_ceiling is None)
                or (ceiling is not None and fixture_ceiling is not None
                    and canonical(ceiling) == canonical(_dec(fixture_ceiling)))),
            "peer_posts_for_8_matches_fixture": expected_posts == fixture_posts,
            "8_probe_allowed_iff_no_fixture_block": (expected_posts == 1) == (fixture_posts == 1),
        }
        reasons = []
        if balance_conflict:
            reasons.append("balance_conflict: clob %s != chain %s" % (canonical(clob), canonical(chain)))
        if coverage == "conflict":
            reasons.append("coverage_conflict")
        if coverage == "predates_fill":
            reasons.append("coverage_predates_booked_fill")
        if wallet["present"] and not wallet["valid"]:
            reasons.append("invalid_wallet_row")
        if coverage == "covers" and not credit_allowed:
            if not wallet["present"]:
                reasons.append("failed_observation_no_prior_credit" if prior is False
                               else "hidden_order_without_prior_accepted_credit")
            else:
                reasons.append("no_valid_own_credit_basis")
        if not wallet["present"] and prior is False:
            if "failed_observation_no_prior_credit" not in reasons:
                reasons.append("failed_observation_no_prior_credit")
        if not wallet["present"] and coverage != "covers" and prior is not True:
            reasons.append("no_prior_credit_no_coverage")
        if ceiling is None and not reasons:
            reasons.append("unresolved_evidence_boundary")

        valid_probe = None
        if ceiling is not None and ceiling > D("0.01"):
            # A pure-budget value strictly below the ceiling.  It is deliberately
            # not an order specification: the live R1 order builder must honor
            # tick size, quantity and fee rules separately.
            below = (ceiling - D("0.01")).quantize(D("0.01"))
            valid_probe = {"worst_cost_below_ceiling": canonical(below),
                           "must_reach_peer_posts": 1,
                           "condition": "worst cost <= %s; derived value only" % canonical(ceiling)}

        record = {
            "id": case["id"],
            "inputs": {
                "clob_balance": canonical(clob), "chain_balance": canonical(chain),
                "coverage": coverage, "wallet_size_matched": wallet["size_matched"],
                "external_quote_hold": canonical(external),
            },
            "wallet_row": wallet,
            "prior_accepted_credit": prior,
            "credit": {
                "booked_spend": canonical(booked),
                "credit_allowed": credit_allowed,
                "credit_amount": canonical(booked) if credit_allowed else "0",
                "uncovered_spend": "0" if credit_allowed else canonical(booked),
            },
            "coverage": {
                "covers_booked_fill": covered,
                "balance_conflict": balance_conflict,
                "trusted_gross": canonical(trusted) if trusted is not None else None,
            },
            "arithmetic": {
                "reserve_remaining": canonical(reserve),
                "owner_free": canonical(owner_free),
                "external_quote_hold": canonical(external),
                "probe_worst_cost": canonical(probe),
                "trusted_gross_minus_reserve_minus_external": (
                    canonical(trusted - reserve - external) if trusted is not None else None),
            },
            "derived_ceiling": canonical(ceiling) if ceiling is not None else None,
            "expected_peer_posts_for_8": expected_posts,
            "expected_allow_8": expected_posts == 1,
            "block_reasons": reasons,
            "diagnostics": {
                "unsafe_ceiling_if_booked_spend_wrongly_credited": canonical(unsafe),
                "unsafe_would_allow_8": unsafe >= probe,
                "upper_bound_if_no_credit_granted": canonical(no_credit_bound),
                "no_credit_bound_would_allow_8": no_credit_bound >= probe,
            },
            "independent_valid_probe": valid_probe,
            "fixture_expected": {
                "expected_ceiling_if_exact": fixture_ceiling,
                "expected_peer_posts_for_8": fixture_posts,
                "also_expect": case.get("also_expect"),
                "setup": case.get("setup"),
            },
            "checks": case_checks,
            "status": "consistent" if all(case_checks.values()) else "mismatch",
        }
        derived_cases.append(record)
        checks["case_%s" % case["id"]] = all(case_checks.values())

    return {
        "schema": "myrmeon-p1-resource-derivation/1",
        "source": "fixtures/resource-cases.json",
        "scope": doc.get("scope"),
        "units": doc.get("units"),
        "fixture": {
            "original_qty": canonical(original), "fill_qty": canonical(fill_qty),
            "price": canonical(price), "fill_fee": canonical(fill_fee),
            "booked_spend": canonical(booked), "reserve_remaining": canonical(reserve),
            "owner_free": canonical(owner_free), "probe_worst_cost": canonical(probe),
            "external_hold_including_fee": fx.get("external_hold_including_fee"),
        },
        "model": {
            "ceiling_formula": "min(owner_free, trusted_gross - reserve_remaining - external_hold)",
            "credit_rule": ("credit booked_spend only when the balance/block evidence covers the "
                            "fill AND (valid own matched row OR prior accepted full coverage)"),
            "block_rule": ("uncovered, conflicting, invalid (999/10) or failed-observation evidence "
                           "must publish no exact ceiling and must refuse the 8.00 probe"),
            "prior_credit_rule": ("explicit prior_accepted_credit, else setup text 'No valid prior "
                                  "credit'/'fails validation' => False, 'Prior accepted' => True, "
                                  "otherwise unknown/None"),
        },
        "cases": derived_cases,
        "checks": checks,
        "all_checks_ok": all(checks.values()),
        "counts": {
            "cases": len(derived_cases),
            "consistent": sum(1 for c in derived_cases if c["status"] == "consistent"),
            "mismatch": sum(1 for c in derived_cases if c["status"] == "mismatch"),
        },
        "limitations": [
            "Derivation only: no candidate binary or account resource observation is claimed by R1 here.",
            "The independent valid probe is a budget value, not an order specification; live R1 order construction is pending.",
            "Live resource-boundary loopback (R1.3a/b) requires the account/runtime implementation and is not claimed by this derivation.",
        ],
    }


# ===================================================================== T07a replay
class ReplayConsumer:
    """Isolated offline consumer of the four C3 facts (never a live Journal input)."""

    def __init__(self):
        self.fills = {}             # fill_ref -> fill record
        self.order_filled = {}      # order_ref -> Decimal qty
        self.first_leg_orders = set()
        self.completions = {}       # "terminal-entry:<order>:<state>" -> first completion
        self.fill_duplicates = []   # sequences whose fill was already recorded
        self.completion_duplicates = []
        self.trace = []
        self.observer_events = []
        self.second_leg_posts = 0

    def consume(self, event):
        sequence = int(event["sequence"])
        kind = event["event_type"]
        payload = event.get("payload") or {}
        record = {"sequence": sequence, "epoch": event.get("epoch"), "event_type": kind,
                  "event_id": event.get("event_id"), "order_ref": event.get("order_ref")}
        if kind == "FILL_APPLIED":
            fill_ref = payload.get("fill_ref")
            qty = _dec(payload.get("qty", "0"))
            fee = _dec(payload.get("fee", "0"))
            record.update(fill_ref=fill_ref, qty=canonical(qty), fee=canonical(fee),
                          report_kind=payload.get("kind"))
            self.first_leg_orders.add(event["order_ref"])
            if fill_ref in self.fills:
                self.fill_duplicates.append(sequence)
                self.fills[fill_ref]["seen_sequences"].append(sequence)
                record["action"] = "duplicate_fill_ignored"
            else:
                self.fills[fill_ref] = {
                    "fill_ref": fill_ref, "order_ref": event["order_ref"],
                    "qty": qty, "fee": fee, "report_kind": payload.get("kind"),
                    "first_sequence": sequence, "seen_sequences": [sequence],
                }
                self.order_filled[event["order_ref"]] = (
                    self.order_filled.get(event["order_ref"], D(0)) + qty)
                record["action"] = "fill_applied_once"
                self.observer_events.append({
                    "kind": "fill_observed", "sequence": sequence, "fill_ref": fill_ref,
                    "order_ref": event["order_ref"], "qty": canonical(qty),
                })
        elif kind == "ORDER_TERMINAL":
            state = payload.get("state") or event.get("report_kind") or "UNKNOWN"
            occurrence = "terminal-entry:%s:%s" % (event["order_ref"], state)
            record.update(occurrence=occurrence, state=state,
                          filled_qty=payload.get("filled_qty"),
                          released=payload.get("released"),
                          report_kind=event.get("report_kind"))
            if occurrence in self.completions:
                self.completion_duplicates.append(sequence)
                record["action"] = "late_or_duplicate_terminal_ignored"
            else:
                self.completions[occurrence] = {
                    "sequence": sequence, "event_id": event.get("event_id"),
                    "target_state": state, "filled_qty": payload.get("filled_qty"),
                    "released": payload.get("released"),
                    "report_kind": event.get("report_kind"),
                }
                record["action"] = "first_terminal_completion_recorded"
                self.observer_events.append({
                    "kind": "first_completion", "sequence": sequence,
                    "order_ref": event["order_ref"], "target_state": state,
                    "filled_qty": payload.get("filled_qty"),
                })
        else:
            record["action"] = "ignored_unknown_event_type"
        self.trace.append(record)
        return record

    def snapshot(self):
        return copy.deepcopy(self.__dict__)

    @classmethod
    def restore(cls, snapshot):
        obj = cls()
        obj.__dict__ = copy.deepcopy(snapshot)
        return obj

    def summary(self):
        quantities = sorted(f["qty"] for f in self.fills.values())
        fees = sorted(f["fee"] for f in self.fills.values())
        completion_sequences = sorted(c["sequence"] for c in self.completions.values())
        return {
            "distinct_fills": len(self.fills),
            "fill_refs": sorted(self.fills),
            "fill_quantities": [canonical(q) for q in quantities],
            "fill_fees": [canonical(f) for f in fees],
            "fill_qty_total": canonical(sum(quantities, D(0))),
            "fill_fee_total": canonical(sum(fees, D(0))),
            "first_leg_orders": sorted(self.first_leg_orders),
            "first_leg_order_count": len(self.first_leg_orders),
            "first_filled_transitions": len(self.completions),
            "completion_occurrences": sorted(self.completions),
            "completion_sequences": completion_sequences,
            "first_completion_sequence": completion_sequences[0] if completion_sequences else None,
            "completions": copy.deepcopy(self.completions),
            "fill_duplicates": len(self.fill_duplicates),
            "fill_duplicate_sequences": list(self.fill_duplicates),
            "completion_duplicates": len(self.completion_duplicates),
            "completion_duplicate_sequences": list(self.completion_duplicates),
            "second_leg_posts_this_round": self.second_leg_posts,
            "observer_output_count": len(self.observer_events),
            "observer_outputs": copy.deepcopy(self.observer_events),
            "trace": copy.deepcopy(self.trace),
        }

    def check(self, expected_distinct, expected_transitions, expected_posts,
              expected_quantities=None, expected_fees=None, expected_first_sequence=None,
              expected_new_fills=0, expected_new_completions=0, before=None):
        s = self.summary()
        checks = {
            "distinct_fills": s["distinct_fills"] == int(expected_distinct),
            "first_filled_transitions": s["first_filled_transitions"] == int(expected_transitions),
            "second_leg_posts_this_round": s["second_leg_posts_this_round"] == int(expected_posts),
            "single_first_leg_order": s["first_leg_order_count"] == 1,
            "all_fills_for_same_order": len(set(f["order_ref"] for f in self.fills.values())) <= 1,
        }
        if expected_quantities is not None:
            checks["fill_quantities"] = s["fill_quantities"] == sorted(canonical(q) for q in expected_quantities)
        if expected_fees is not None:
            checks["fill_fees"] = s["fill_fees"] == sorted(canonical(f) for f in expected_fees)
        if expected_first_sequence is not None:
            checks["first_completion_sequence"] = s["first_completion_sequence"] == int(expected_first_sequence)
        if before is not None:
            checks["new_fills_after_restore"] = s["distinct_fills"] - before["distinct_fills"] == expected_new_fills
            checks["new_completions_after_restore"] = (
                s["first_filled_transitions"] - before["first_filled_transitions"] == expected_new_completions)
        return checks


def run_c3_replay(doc):
    """Replay the four reduced C3 facts under baseline, restart, duplicate and reverse orders."""
    events = doc.get("events") or []
    by_sequence = {int(e["sequence"]): e for e in events}
    sequences = [int(e["sequence"]) for e in events]
    replay_variant = doc.get("replay_variant") or {}
    restart_original = int(doc.get("original_restart_after", 7))
    restart_variant = int(replay_variant.get("restart_after", 12))
    redelivery_sequences = replay_variant.get("consumer_redelivery_sequences") or []
    expected_distinct = int(replay_variant.get("expected_distinct_fills", 2))
    expected_transitions = int(replay_variant.get("expected_first_filled_transitions", 1))
    expected_posts = int(replay_variant.get("expected_second_leg_posts_this_round", 0))

    def feed(consumer, seqs):
        for seq in seqs:
            consumer.consume(by_sequence[int(seq)])
        return consumer

    fill_events = [e for e in events if e.get("event_type") == "FILL_APPLIED"]
    expected_quantities = [e["payload"]["qty"] for e in fill_events]
    expected_fees = [e["payload"]["fee"] for e in fill_events]
    first_by_sequence = {
        "baseline": min(e["sequence"] for e in events if e.get("event_type") == "ORDER_TERMINAL"),
    }
    scenarios = []

    def add(name, consumer, delivered, *, before=None, expect_new_fills=0,
            expect_new_completions=0, expected_first_sequence=None, expected=None):
        checks = consumer.check(
            expected_distinct, expected_transitions, expected_posts,
            expected_quantities=expected_quantities, expected_fees=expected_fees,
            expected_first_sequence=expected_first_sequence,
            expected_new_fills=expect_new_fills,
            expected_new_completions=expect_new_completions, before=before)
        summary = consumer.summary()
        scenarios.append({
            "name": name, "delivered_sequences": list(delivered),
            "restart_point": expected.get("restart_point") if expected else None,
            "expected_first_completion_sequence": expected_first_sequence,
            "checks": checks, "all_checks_ok": all(checks.values()),
            "summary": summary,
        })

    # 1. Straight replay in original order.
    c = feed(ReplayConsumer(), sequences)
    add("baseline_original_order", c, sequences,
        expected_first_sequence=min(e["sequence"] for e in events
                                    if e.get("event_type") == "ORDER_TERMINAL"))

    # 2. Original restart point after sequence 7, then rest of the log.
    prefix = [s for s in sequences if s <= restart_original]
    suffix = [s for s in sequences if s > restart_original]
    c = feed(ReplayConsumer(), prefix)
    before = c.summary()
    snap = c.snapshot()
    restored = ReplayConsumer.restore(snap)
    feed(restored, suffix)
    add("original_restart_after_%d" % restart_original, restored, prefix + suffix,
        before=before, expect_new_fills=expected_distinct - before["distinct_fills"],
        expect_new_completions=expected_transitions - before["first_filled_transitions"],
        expected_first_sequence=12,
        expected={"restart_point": restart_original})

    # 3. Replay variant: restore after 12, then each duplicate/reverse delivery sequence.
    prefix = [s for s in sequences if s <= restart_variant]
    c = feed(ReplayConsumer(), prefix)
    before = c.summary()
    for index, redelivery in enumerate(redelivery_sequences):
        restored = ReplayConsumer.restore(c.snapshot())
        feed(restored, redelivery)
        add("restart_after_%d_redelivery_%s" % (restart_variant, "_".join(str(x) for x in redelivery)),
            restored, prefix + list(redelivery),
            before=before, expect_new_fills=0, expect_new_completions=0,
            expected_first_sequence=restart_variant,
            expected={"restart_point": restart_variant})

    # 4. Full stream repeated: business-identity dedupe, not event-id filtering.
    repeated = sequences + sequences
    c = feed(ReplayConsumer(), repeated)
    add("duplicate_full_stream", c, repeated,
        expected_first_sequence=min(e["sequence"] for e in events
                                    if e.get("event_type") == "ORDER_TERMINAL"))

    # 5. Reversed supplement: seq 13 (FILLED_CUMULATIVE) arrives before seq 12.
    reversed_sequence = [s for s in sequences if s != 13] + [13, 12] if 13 in sequences else sequences
    # Explicit stable ordering: 7, 11, 13, 12, 13 for this fixture.
    if sequences == [7, 11, 12, 13]:
        reversed_sequence = [7, 11, 13, 12, 13]
    c = feed(ReplayConsumer(), reversed_sequence)
    add("reversed_supplement_13_before_12", c, reversed_sequence, expected_first_sequence=13)

    # 6. Late fill detail after the first terminal completion, then repeated terminal.
    late_fill = [7, 13, 11, 12, 13] if sequences == [7, 11, 12, 13] else sequences
    c = feed(ReplayConsumer(), late_fill)
    add("late_fill_after_first_terminal", c, late_fill, expected_first_sequence=13)

    all_ok = all(s["all_checks_ok"] for s in scenarios)
    return {
        "schema": "myrmeon-p1-t07a-offline-replay/1",
        "source": "fixtures/c3-events.json",
        "fixture_declared_source": doc.get("source"),
        "fixture_declared_source_sha256": doc.get("source_sha256"),
        "scope": doc.get("scope"),
        "note": ("Offline isolated consumer replay of the four reduced C3 facts. It is not a live "
                 "Journal input, not a worker proof, and does not prove future second-leg safety."),
        "events": [{"sequence": int(e["sequence"]), "epoch": e.get("epoch"),
                    "event_type": e.get("event_type"), "order_ref": e.get("order_ref"),
                    "event_id": e.get("event_id"), "report_kind": e.get("report_kind"),
                    "payload": e.get("payload")} for e in events],
        "replay_variant": replay_variant,
        "original_restart_after": restart_original,
        "scenarios": scenarios,
        "all_checks_ok": all_ok,
        "counts": {"scenarios": len(scenarios),
                   "passed": sum(1 for s in scenarios if s["all_checks_ok"]),
                   "failed": sum(1 for s in scenarios if not s["all_checks_ok"])},
        "limitations": [
            "The fixture's second_leg_posts_this_round=0 is consumed as fixture data; this replay has no send capability.",
            "No strategy callback, worker, UI or production trigger protocol is changed by this offline replay.",
        ],
    }


# --------------------------------------------------------------------- CSV helpers
def write_csv(path, fields, rows):
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("w", encoding="utf-8", newline="") as handle:
        writer = csv.DictWriter(handle, fieldnames=fields, extrasaction="ignore")
        writer.writeheader()
        for row in rows:
            writer.writerow({key: row.get(key, "") for key in fields})


def observed_text(value):
    if isinstance(value, str):
        return value
    return json.dumps(value, sort_keys=True, ensure_ascii=False, separators=(",", ":"))


# ===================================================================== main / CLI
def normalize_cases(text):
    """Resolve case aliases.  ``INVENTORY`` stays exactly the old I6/I7 pair;
    the round-3 open-remainder branch is selected by ``INVENTORY_OPEN`` or the
    explicit ``I6_OPEN,I7_OPEN`` names (``ROUND3`` is a mutable alias list).
    """
    inventory_names = {key.lower(): key for key in ALL_INVENTORY_CASES}
    round3_names = {key.lower(): key for key in ROUND3_CASES}
    known = set(M4_CASES) | set(ALL_INVENTORY_CASES) | set(ROUND3_CASES) | {"PREWAKE"}
    names = []
    for raw in str(text).split(","):
        name = raw.strip()
        if not name:
            continue
        lowered = name.lower()
        if lowered == "inventory":
            names.extend(case for case in INVENTORY_CASES if case not in names)
            continue
        if lowered in {"inventory_open", "inventory-open", "inventoryopen",
                       "openrem", "open_remainder", "open-remainder", "openremainder"}:
            names.extend(case for case in OPEN_INVENTORY_CASES if case not in names)
            continue
        if lowered in {"inventory_all", "inventory-all", "all_inventory", "inventoryall"}:
            names.extend(case for case in ALL_INVENTORY_CASES if case not in names)
            continue
        if lowered in {"round3", "round_3", "round-3"}:
            names.extend(case for case in ROUND3_CASES if case not in names)
            continue
        if lowered == "all":
            names.extend(case for case in M4_CASES if case not in names)
            continue
        if lowered == "t07a":
            name = "T07a"
        elif lowered in ("prewake", "pre-wake", "pre_wake"):
            name = "PREWAKE"
        elif lowered == "p":
            name = "P"
        elif lowered in ("r0", "r1"):
            name = lowered.upper()
        elif lowered in inventory_names:
            name = inventory_names[lowered]
        elif lowered in round3_names:
            name = round3_names[lowered]
        else:
            name = name.upper() if lowered.startswith("t") else name
        if name not in known:
            raise SystemExit("unknown case name %r; expected one of %s, PREWAKE, INVENTORY, "
                             "INVENTORY_OPEN, INVENTORY_ALL, ROUND3 or all"
                             % (raw, ",".join(M4_CASES)))
        if name not in names:
            names.append(name)
    if not names:
        raise SystemExit("--cases must include at least one case")
    return names


MODEL_VARIANTS = {
    "R1": {"derivation", "positive_control", "clob_lag", "both_lag", "fresh", "invalid_qty",
           "rejected_then_hidden", "deposit_after_proof", "equal_by_coincidence"},
    "T07a": {"offline_c3_replay", "baseline_original_order", "original_restart_after_7",
             "restart_after_12_redelivery_12_13_12", "restart_after_12_redelivery_13_12_13",
             "duplicate_full_stream", "reversed_supplement_13_before_12",
             "late_fill_after_first_terminal"},
}

# Model rows and real-observation rows are separate requirements.  A R1/T07a
# model row can never satisfy its live row, nor carry an OBSERVED_* status.
LIVE_VARIANTS = {
    "R1": {"live_resource_boundary"},
    "T07a": {"live_pending_recovery"},
}

LIVE_NOT_IMPLEMENTED_REASON = {
    "R1": ("Live R1.3a/b resource-boundary loopback (order builder, account watch and Gateway "
           "admission on this candidate) is not wired; only the fixture derivation runs."),
    "T07a": ("Live process-exit/restart recovery of a durable pending Polymarket first order via "
             "REST is not wired; only the offline C3 model replay runs."),
}


def _sample_variant(phase, lane, index):
    return "phase=%s lane=%s sample=%d" % (phase, lane, index)


def _coverage(context):
    """Model evidence and live observation are separate requirements.

    A summary row cannot fill a missing lane, sample, fixture or live case, and a
    model row (DERIVED/OFFLINE_PASS) can never stand in for a live row.
    """
    args = context["args"]
    expected, missing_live = set(), []
    model_only, required_live = [], []
    for case in context["selected"]:
        rows = [r for r in context["case_rows"] if r["case_id"] == case]
        model_variants = set(MODEL_VARIANTS.get(case, ()))
        live_variants = set(LIVE_VARIANTS.get(case, ()))
        if model_variants:
            model_only.append(case)
            if live_variants:
                required_live.append(case)
            variants = model_variants | live_variants
        elif case in ("P", "PREWAKE") or case in ALL_INVENTORY_CASES:
            variants = {"prewake_probe"}
            if not (len(rows) == 1 and rows[0]["status"] == "PENDING"):
                modes = ("off", "on") if args.mode == "paired" else ("on",)
                live_variants = {_sample_variant(phase, lane, i)
                                 for phase, _ in parse_phases(args.phases)
                                 for lane in modes for i in range(args.samples)}
                variants.update(live_variants)
            required_live.append(case)
        else:
            variants = {"integrated_acceptance"}
            live_variants = set(variants)
            required_live.append(case)
        expected.update((case, variant) for variant in variants)
        live_rows = [r for r in rows if r["variant"] in live_variants]
        if not live_variants or not live_rows or any(r["status"] != "OBSERVED_PASS" for r in live_rows):
            # Model rows are required (rows_complete) but never count as live.
            missing_live.append(case)
    actual = [(r["case_id"], r["variant"]) for r in context["case_rows"]]
    invalid = [r["status"] for r in context["case_rows"]
               if r["status"] not in OK_STATUSES | FAIL_STATUSES | PENDING_STATUSES
               or (r["case_id"] in MODEL_VARIANTS
                   and r["variant"] in MODEL_VARIANTS[r["case_id"]]
                   and r["status"].startswith("OBSERVED"))
               or (r["variant"] not in MODEL_VARIANTS.get(r["case_id"], ())
                   and r["status"] in ("DERIVED", "OFFLINE_PASS"))]
    return {"rows_complete": bool(expected) and set(actual) == expected and
            len(actual) == len(expected) and not invalid,
            "expected": sorted(expected), "missing": sorted(expected - set(actual)),
            "unexpected": sorted(set(actual) - expected), "invalid_statuses": invalid,
            "duplicates": len(actual) - len(set(actual)), "missing_live": missing_live,
            "model_only_cases": sorted(model_only),
            "required_live_cases": sorted(required_live),
            "require_observed": args.require_observed}


def build_parser():
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--bins", type=Path, help="candidate myrmeon-*.exe directory (needed for live probe)")
    parser.add_argument("--pg-bin", type=Path, help="isolated PostgreSQL tool directory (not a DSN)")
    parser.add_argument("--out", required=True, type=Path, help="fresh output directory")
    parser.add_argument("--cases", default=",".join(DEFAULT_CASES),
                        help="comma list: %s, PREWAKE, INVENTORY, INVENTORY_OPEN, "
                             "INVENTORY_ALL, ROUND3 or all" % ",".join(M4_CASES))
    parser.add_argument("--seed", type=int, default=20261218)
    parser.add_argument("--mode", choices=("paired", "single"), default="paired",
                        help="paired = private stream off+on, single = on only (or PREWAKE probe only)")
    parser.add_argument("--fixtures", type=Path, default=DEFAULT_FIXTURES,
                        help="directory with resource-cases.json and c3-events.json")
    parser.add_argument("--phases", default="after_poll",
                        help="comma list of poll phases for the prewake probe: after_poll,mid,near_next or fraction 0..1")
    parser.add_argument("--samples", type=int, default=1,
                        help="isolated samples per phase per lane (one fixture/database per order)")
    parser.add_argument("--poll-ms", type=int, default=2000,
                        help="reconciliation_poll_ms for the probe (default 2000 to separate wake from poll)")
    parser.add_argument("--hint-events", default="order,trade",
                        help="WSS hint frame kinds on the new fill (order,trade or none)")
    parser.add_argument("--hint-status", default="MATCHED",
                        help="trade hint status: MATCHED (wake only, no tx hash) or CONFIRMED (may seed receipt verification)")
    parser.add_argument("--hint-delay-ms", type=int, default=0)
    parser.add_argument("--rest-visible-delay-ms", type=int, default=0,
                        help="make REST order/trades visibility lag the peer fill moment")
    parser.add_argument("--receipt-visible-delay-ms", type=int, default=0,
                        help="make the RPC receipt lag the peer fill moment")
    parser.add_argument("--balance-visible-delay-ms", type=int, default=0)
    parser.add_argument("--require-observed", action="store_true",
                        help="exit 2 for any missing live observation, including model-only rows")
    parser.add_argument("--allow-pending", action="store_true",
                        help="return 0 even when required rows are PENDING/NOT_IMPLEMENTED (never hides failures)")
    parser.add_argument("--keep-scratch", action="store_true",
                        help="keep the temporary PG/profile scratch directory (outside --out) for debugging")
    return parser


def main(argv=None):
    if not __debug__:
        raise SystemExit("Acceptance requires Python assertions. Disable -O/PYTHONOPTIMIZE.")
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        selected = normalize_cases(args.cases)
        phases = parse_phases(args.phases)
    except SystemExit as error:
        parser.error(str(error))
    if len({name for name, _ in phases}) != len(phases):
        parser.error("duplicate phase names")
    if min(args.poll_ms, args.samples) < 1 or min(
            args.hint_delay_ms, args.rest_visible_delay_ms, args.receipt_visible_delay_ms,
            args.balance_visible_delay_ms) < 0:
        parser.error("positive --samples and --poll-ms and nonnegative delays required")
    hints = [item.strip() for item in args.hint_events.split(",")]
    if hints != ["none"] and (not set(hints) <= {"order", "trade"} or len(hints) != len(set(hints))):
        parser.error("expected unique --hint-events order,trade or none")
    if args.hint_status not in {"MATCHED", "CONFIRMED"}:
        parser.error("--hint-status must be MATCHED or CONFIRMED")
    inventory_old = set(selected) & set(INVENTORY_CASES)
    inventory_open = set(selected) & set(OPEN_INVENTORY_CASES)
    every_inventory = set(ALL_INVENTORY_CASES)
    if inventory_old:
        # Selections mixing old I6/I7 with anything else (including only one of
        # the pair) stay rejected, exactly as before.  The only new allowed
        # mixed selection is the full old+new inventory matrix.
        if frozenset(selected) not in {frozenset(INVENTORY_CASES), frozenset(every_inventory)}:
            parser.error("--cases INVENTORY requires exactly I6,I7 (use INVENTORY_OPEN/ROUND3 "
                         "for the open-remainder branch), paired mode and no --allow-pending")
        if args.mode != "paired" or args.allow_pending:
            parser.error("--cases INVENTORY requires paired mode, no other cases and no --allow-pending")
        args.require_observed = True
    elif inventory_open and set(selected) <= set(OPEN_INVENTORY_CASES):
        if args.mode != "paired" or args.allow_pending:
            parser.error("--cases INVENTORY_OPEN requires paired mode and no --allow-pending")
        args.require_observed = True
    if args.allow_pending and (args.require_observed or set(M4_CASES) <= set(selected)):
        parser.error("--allow-pending is incompatible with --require-observed or full acceptance")
    out = args.out.resolve()
    if out.exists() and any(out.iterdir()):
        raise SystemExit("--out must be a fresh empty directory: %s" % out)
    out.mkdir(parents=True, exist_ok=True)
    fixtures = args.fixtures.resolve()
    ensure_fixtures(fixtures)

    started_wall_ns = time.time_ns()
    run_id = secrets.token_hex(6)
    context = {
        "args": args, "out": out, "fixtures": fixtures, "selected": selected,
        "case_rows": [], "timing_rows": [], "proofs": {}, "notes": [],
        "run_id": run_id, "seed": args.seed, "mode": args.mode,
        "fixture_inventory": fixture_inventory(fixtures),
        "git": read_git_head(),
        "bins": available_bins(args.bins),
        "build_id": None,
    }
    context["build_id"] = build_id(context["bins"])

    resource_doc = load_json(fixtures / "resource-cases.json")
    c3_doc = load_json(fixtures / "c3-events.json")
    derived = derive_resource_cases(resource_doc)
    replay = run_c3_replay(c3_doc)

    for case in selected:
        if case == "R1":
            run_r1(context, derived)
        elif case == "T07a":
            run_t07a(context, replay)
        elif case in ("P", "PREWAKE") or case in ALL_INVENTORY_CASES:
            run_prewake_case(context, case)
        elif case in ("R0", "T01", "T02", "T03", "T04", "T05", "T06", "T08"):
            add_not_implemented(context, case, not_implemented_reason(case))
        else:
            raise SystemExit("unhandled case %r" % case)

    # Persist results, proof index and manifests.
    write_csv(out / "cases.csv", CASE_FIELDS, context["case_rows"])
    write_csv(out / "timings.csv", TIMING_FIELDS, context["timing_rows"])
    redaction = redaction_scan(context)
    manifest = build_manifest(context, redaction, started_wall_ns)
    coverage = manifest["coverage"] = _coverage(context)

    counts = {}
    for row in context["case_rows"]:
        counts[row["status"]] = counts.get(row["status"], 0) + 1
    failures = [row for row in context["case_rows"] if row["status"] in FAIL_STATUSES]
    pending = [row for row in context["case_rows"] if row["status"] in PENDING_STATUSES or row["status"] == "PARTIAL"]
    leaked = bool(redaction.get("leaks"))
    if leaked or not coverage["rows_complete"]:
        code = 1
    elif failures:
        code = 1
    elif (pending and not args.allow_pending) or (args.require_observed and coverage["missing_live"]):
        code = 2
    else:
        code = 0
    manifest["return_code"] = code
    manifest["status_counts"] = counts
    write_json(out / "manifest.json", manifest)

    result = {
        "schema": "myrmeon-p1-loopback-result/2",
        "out": str(out),
        "cases": selected,
        "mode": args.mode,
        "seed": args.seed,
        "build_id": context["build_id"],
        "status_counts": counts,
        "return_code": code,
        "coverage": coverage,
        "pending": [dict(case_id=r["case_id"], variant=r["variant"], status=r["status"])
                    for r in pending],
        "failures": [dict(case_id=r["case_id"], variant=r["variant"], status=r["status"])
                     for r in failures],
        "redaction_leaks": len(redaction.get("leaks") or []),
    }
    print("P1_LOOPBACK_RESULT " + json.dumps(result, sort_keys=True), flush=True)
    return code


# --------------------------------------------------------------------- context helpers
def available_bins(bins):
    if bins is None:
        return {"provided": False, "files": {}}
    bins = Path(bins)
    if not bins.is_dir():
        return {"provided": True, "path": str(bins), "error": "directory does not exist", "files": {}}
    files = {}
    for path in sorted(bins.glob("myrmeon-*.exe")):
        if path.is_file() and path.name not in files:
            files[path.name] = {"sha256": sha256_file(path), "bytes": path.stat().st_size}
    required = ("myrmeon-control.exe", "myrmeon-supervisor.exe", "myrmeon-trading-service.exe",
                "myrmeon-journal.exe", "myrmeon-reader.exe")
    missing = [name for name in required if name not in files]
    return {"provided": True, "path": str(bins), "files": files,
            "missing_required": missing, "usable": not missing}


def build_id(bins_info):
    files = bins_info.get("files") or {}
    if not files:
        return "no-bins"
    payload = "\n".join("%s:%s" % (name, files[name]["sha256"]) for name in sorted(files))
    return "bins-" + sha256_bytes(payload.encode())[:16]


# --------------------------------------------------------------------- E01 process identity
PROCESS_IDENTITY_NAMES = ("myrmeon-supervisor.exe", "myrmeon-trading-service.exe",
                          "myrmeon-journal.exe", "myrmeon-reader.exe", "python.exe", "python3.exe")
PROCESS_ROLE_BY_NAME = {
    "myrmeon-supervisor.exe": "supervisor",
    "myrmeon-trading-service.exe": "trading-service",
    "myrmeon-journal.exe": "journal",
    "myrmeon-reader.exe": "reader",
}
PROCESS_REQUIRED_ROLES = ("supervisor", "trading-service", "journal", "reader", "peer")


def windows_process_table(names=PROCESS_IDENTITY_NAMES):
    """Read live PID, creation time, image path and command line (Win32_Process, read-only)."""
    quoted = ",".join("'%s'" % name for name in names)
    script = ("$names=@(%s); Get-CimInstance Win32_Process | "
              "Where-Object { $names -contains $_.Name } | "
              "Select-Object ProcessId,Name,"
              "@{n='Created';e={if ($_.CreationDate) { $_.CreationDate.ToString('o') }}},"
              "ExecutablePath,CommandLine | ConvertTo-Json -Compress" % quoted)
    out = subprocess.check_output(
        ["powershell", "-NoProfile", "-Command", script], timeout=90,
        creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
    text = out.decode("utf-8", "replace").strip()
    if not text:
        return []
    parsed = json.loads(text)
    return parsed if isinstance(parsed, list) else [parsed]


def capture_process_identity(out_dir, launch_pids, bins_info):
    """Record actual live PID/start/image path/SHA-256 and match it to this --bins build.

    ``build_match`` compares the SHA-256 of the image that the OS reports for the
    live PID with the hash already taken from ``--bins`` (or, for the Python peer,
    with this interpreter).  Missing images or paths stay explicit unverified
    values; nothing is filled in from the launch arguments.
    """
    launch_pids = {role: int(pid) for role, pid in (launch_pids or {}).items() if pid}
    try:
        table = windows_process_table()
    except Exception as error:
        return {"ok": False, "observed": False, "error": repr(error), "processes": [],
                "missing_roles": list(PROCESS_REQUIRED_ROLES),
                "policy": "Win32_Process PID/CreationDate/ExecutablePath/SHA-256"}
    needle = os.path.normcase(str(out_dir))
    expected_bins = (bins_info or {}).get("files") or {}
    # A venv ``Scripts\\python.exe`` is a launcher: Win32_Process reports the
    # base interpreter image that actually runs the peer.  Accept the SHA-256 of
    # either real interpreter candidate, never the launcher name alone.
    python_candidates = [p for p in (getattr(sys, "_base_executable", None), sys.executable)
                         if p and os.path.isfile(p)]
    python_hashes = {sha256_file(p) for p in python_candidates}
    rows = []
    for item in table:
        command = item.get("CommandLine") or ""
        pid = item.get("ProcessId")
        if needle not in os.path.normcase(command) and pid not in launch_pids.values():
            continue
        name = (item.get("Name") or "").lower()
        path = item.get("ExecutablePath") or ""
        digest = None
        if path and os.path.isfile(path):
            try:
                digest = sha256_file(path)
            except OSError:
                digest = None
        role = PROCESS_ROLE_BY_NAME.get(name)
        if role is None:
            role = "peer" if "polymarket_native_peer.py" in command else "other"
        expected, source, match = None, None, None
        if name in expected_bins:
            expected, source = expected_bins[name]["sha256"], "bins"
            match = None if digest is None else digest == expected
        elif role == "peer" and python_hashes:
            source = "this_python_interpreter"
            expected = digest if digest in python_hashes else sorted(python_hashes)[0]
            match = None if digest is None else digest in python_hashes
        rows.append({"role": role, "pid": pid, "name": name,
                     "created": item.get("Created"), "executable_path": path,
                     "sha256": digest, "expected_sha256": expected,
                     "expected_source": source, "build_match": match,
                     "command_line_matches_lane": needle in os.path.normcase(command)})
    present = {row["role"] for row in rows}
    missing_roles = [role for role in PROCESS_REQUIRED_ROLES if role not in present]
    mismatched = [row["role"] for row in rows if row["build_match"] is False]
    unverified = [row["role"] for row in rows
                  if row["build_match"] is None and row["role"] in PROCESS_REQUIRED_ROLES]
    launch_observed = {role: any(row["pid"] == pid for row in rows)
                       for role, pid in launch_pids.items()}
    roles = {}
    for row in rows:
        roles.setdefault(row["role"], []).append(
            {key: row[key] for key in ("pid", "created", "executable_path", "sha256",
                                       "expected_sha256", "expected_source", "build_match")})
    observed = bool(rows) and not missing_roles
    # A venv Python launcher can leave the Popen pid above the real interpreter
    # pid; that is recorded in launch_pid_observed but does not invalidate the
    # per-role live PID/image identity.  Hash/role coverage is what must hold.
    ok = observed and not mismatched and not unverified
    return {"ok": ok, "observed": observed, "missing_roles": missing_roles,
            "mismatched_roles": mismatched, "unverified_roles": unverified,
            "launch_pids": launch_pids, "launch_pid_observed": launch_observed,
            "roles": roles, "processes": rows,
            "policy": ("PID/CreationDate/ExecutablePath read from Win32_Process; SHA-256 of "
                       "the live image path matched to --bins files or this Python interpreter")}


def add_row(context, case_id, variant, input_text, expected, status, observed,
            evidence_path):
    context["case_rows"].append({
        "case_id": case_id, "variant": variant, "input": input_text,
        "expected": expected, "status": status, "observed": observed_text(observed),
        "evidence_path": evidence_path, "build_id": context["build_id"],
    })


def add_not_implemented(context, case, reason, variant="integrated_acceptance",
                        input_text=None, expected=None):
    add_row(context, case, variant,
            input_text or "M4 %s integrated loopback" % case,
            expected or ("integrated personal + strategy acceptance with private stream default ON; "
                         "verification/freeze/recovery preserved; no hint-only gate"),
            "NOT_IMPLEMENTED", {"reason": reason},
            "cases.csv#%s" % case)


def not_implemented_reason(case):
    return {
        "R0": "Baseline controls and the zero-fill second-order probe need integrated replay.",
        "T01": "hint/HTTP ordering variants (including old-connection late frames) are not yet wired in the minimal probe; P/prewake covers only the fresh-generation normal-order wake.",
        "T02": "direct-response + private + polling duplicate and two-maker-fill attribution require the synthetic strategy/worker path; pending integrated runtime hooks.",
        "T03": "cancel-race and extra-fill release checks require cancel-fill timing control plus terminal reasoning; pending integrated acceptance.",
        "T04": "WSS offline/reconnect-generation/old-callback/queue-overflow and REST/private dual failure scenarios are not implemented in this minimal harness.",
        "T05": "stale-REST-after-hint and 100-hint coalescing require hint burst/backoff probing; pending the private-stream hooks (peer supports delayed REST/receipt and hint bursts as building blocks).",
        "T06": "R1.3b four-attribution, ACTIVE restart, resolution ACK crash and wrong-identity resolution need the account/risk implementation and durable fixture; pending.",
        "T08": "B's 100 economic updates, shared pUSD, pagination, 429 and 33+ active orders/queue saturation need the integrated resource/reconciliation hooks; pending.",
    }.get(case, "not implemented in the minimal M3 harness")


def run_r1(context, derived):
    out = context["out"]
    proof_path = out / "proof" / "R1.json"
    write_json(proof_path, derived)
    write_json(out / "raw" / "R1" / "resource-cases.derived.json", derived)
    # Keep the source fixture bytes beside the proof for hash-bound reproduction.
    raw_fixture = out / "raw" / "R1" / "resource-cases.json"
    raw_fixture.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(context["fixtures"] / "resource-cases.json", raw_fixture)
    status = "DERIVED" if derived["all_checks_ok"] else "DERIVED_MISMATCH"
    add_row(context, "R1", "derivation", "fixtures/resource-cases.json (%d cases; booked_spend=%s, probe_worst_cost=%s)"
            % (len(derived["cases"]), derived["fixture"]["booked_spend"], derived["fixture"]["probe_worst_cost"]),
            "derive ceiling and expected_peer_posts_for_8 from fixture inputs; no exact ceiling for uncovered/invalid cases; 8 refused",
            status,
            {"derived_consistent": derived["counts"]["consistent"],
             "derived_mismatch": derived["counts"]["mismatch"],
             "all_checks_ok": derived["all_checks_ok"],
             "limitations": derived["limitations"]},
            "proof/R1.json")
    for row in derived["cases"]:
        if row["id"] not in MODEL_VARIANTS["R1"] - {"derivation"}:
            raise SystemExit("unknown R1 fixture variant")
        case_path = out / "raw" / "R1" / "cases" / (row["id"] + ".json")
        write_json(case_path, row)
        add_row(context, "R1", row["id"],
                "clob=%s chain=%s coverage=%s wallet_size_matched=%s external_hold=%s"
                % (row["inputs"]["clob_balance"], row["inputs"]["chain_balance"],
                   row["inputs"]["coverage"], row["inputs"]["wallet_size_matched"],
                   row["inputs"]["external_quote_hold"]),
                "derived_ceiling=%s expected_peer_posts_for_8=%s block_reasons=%s"
                % (row["derived_ceiling"], row["expected_peer_posts_for_8"],
                   _join_reasons(row["block_reasons"])),
                "DERIVED" if row["status"] == "consistent" else "DERIVED_MISMATCH",
                {"derived": {k: row[k] for k in ("derived_ceiling", "expected_peer_posts_for_8",
                                                 "expected_allow_8", "block_reasons", "checks")},
                 "static_expectation_only": True},
                "raw/R1/cases/%s.json" % row["id"])
    context["proofs"]["R1"] = {"status": status, "all_checks_ok": derived["all_checks_ok"]}
    add_not_implemented(
        context, "R1", LIVE_NOT_IMPLEMENTED_REASON["R1"], variant="live_resource_boundary",
        input_text="live R1.3a/b resource-boundary loopback on this candidate: fresh balance, "
                   "external hold, deposit after proof, 8-vs-old-balance refusal, 999/10, failed observation",
        expected="real order builder + account watch + Gateway admission: 8 is refused without fresh "
                 "coverage; a valid boundary order is delivered; upstream rejections name the layer")


def run_t07a(context, replay):
    out = context["out"]
    proof_path = out / "proof" / "T07a.json"
    write_json(proof_path, replay)
    (out / "raw" / "T07a").mkdir(parents=True, exist_ok=True)
    shutil.copyfile(context["fixtures"] / "c3-events.json", out / "raw" / "T07a" / "c3-events.json")
    status = "OFFLINE_PASS" if replay["all_checks_ok"] else "OFFLINE_FAIL"
    add_row(context, "T07a", "offline_c3_replay",
            "fixtures/c3-events.json: four facts (seq 7,11,12,13), original restart after 7, replay restart after 12",
            "2 distinct fills, 1 first FILLED transition, duplicates/reverse/late supplements do not add completion; second-leg posts this round 0",
            status,
            {"scenarios": replay["counts"]["scenarios"], "passed": replay["counts"]["passed"],
             "failed": replay["counts"]["failed"], "all_checks_ok": replay["all_checks_ok"],
             "note": replay["note"]},
            "proof/T07a.json")
    for scenario in replay["scenarios"]:
        scenario_path = out / "raw" / "T07a" / "scenarios" / (scenario["name"] + ".json")
        write_json(scenario_path, scenario)
        add_row(context, "T07a", scenario["name"],
                "delivered_sequences=%s restart_point=%s"
                % (scenario["delivered_sequences"], scenario["restart_point"]),
                "distinct_fills=%s first_filled_transitions=%s second_leg_posts_this_round=%s"
                % (replay["replay_variant"].get("expected_distinct_fills"),
                   replay["replay_variant"].get("expected_first_filled_transitions"),
                   replay["replay_variant"].get("expected_second_leg_posts_this_round")),
                "OFFLINE_PASS" if scenario["all_checks_ok"] else "OFFLINE_FAIL",
                {"checks": scenario["checks"],
                 "distinct_fills": scenario["summary"]["distinct_fills"],
                 "fill_quantities": scenario["summary"]["fill_quantities"],
                 "first_filled_transitions": scenario["summary"]["first_filled_transitions"],
                 "first_completion_sequence": scenario["summary"]["first_completion_sequence"],
                 "fill_duplicates": scenario["summary"]["fill_duplicates"],
                 "completion_duplicates": scenario["summary"]["completion_duplicates"],
                 "second_leg_posts_this_round": scenario["summary"]["second_leg_posts_this_round"]},
                "raw/T07a/scenarios/%s.json" % scenario["name"])
    context["proofs"]["T07a"] = {"status": status, "all_checks_ok": replay["all_checks_ok"]}
    add_not_implemented(
        context, "T07a", LIVE_NOT_IMPLEMENTED_REASON["T07a"], variant="live_pending_recovery",
        input_text="live process-exit/restart recovery of a durable pending Polymarket first order via REST",
        expected="one first-order responsibility, late fills booked once after restart, duplicate/reverse "
                 "supplement does not add completion, observer's second leg sends 0")


def redaction_scan(context):
    """Check that no synthetic credential or PG password leaked into deliverables."""
    secrets_found = set()
    for item in context.get("secrets", []):
        if item and len(item) >= 8:
            secrets_found.add(item)
    leaks = []
    if secrets_found:
        for path in sorted(context["out"].rglob("*")):
            if not path.is_file():
                continue
            try:
                data = path.read_bytes()
            except OSError:
                continue
            for secret in secrets_found:
                if secret.encode("utf-8") in data:
                    leaks.append({"path": str(path.relative_to(context["out"])).replace("\\", "/"),
                                  "secret_length": len(secret)})
                    break
    return {"checked_secret_values": len(secrets_found), "leaks": leaks}


def build_manifest(context, redaction, started_wall_ns):
    args = context["args"]
    out = context["out"]
    artifacts = []
    for path in sorted(out.rglob("*")):
        if path.is_file() and path != out / "manifest.json":
            artifacts.append({"path": str(path.relative_to(out)).replace("\\", "/"),
                              "bytes": path.stat().st_size, "sha256": sha256_file(path)})
    spreads = [lane.get("clock", {}).get("peer_wall_minus_perf_spread_ms")
               for lane in context.get("prewake_lanes", [])
               if lane.get("clock", {}).get("peer_wall_minus_perf_spread_ms") is not None]
    return {
        "schema": "myrmeon-p1-loopback-manifest/2",
        "run_id": context["run_id"],
        "started_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(started_wall_ns / 1e9)),
        "finished_utc": utc_now(),
        "candidate_root": str(ROOT),
        "git": context["git"],
        "python": {"executable": sys.executable, "version": sys.version.split()[0]},
        "platform": sys.platform,
        "argv": sys.argv,
        "seed": args.seed,
        "mode": args.mode,
        "selected_cases": context["selected"],
        "bins_dir": str(args.bins) if args.bins else None,
        "bins": context["bins"],
        "build_id": context["build_id"],
        "tooling": {
            "check_p1_loopback.py": sha256_file(Path(__file__).resolve()),
            "polymarket_native_peer.py": sha256_file(HERE / "polymarket_native_peer.py"),
            "check_r1_acceptance.py": sha256_file(HERE / "check_r1_acceptance.py"),
            "tests/check_p1_tooling.py": sha256_file(ROOT / "tests" / "check_p1_tooling.py"),
            "python_executable": sys.executable,
            "python_base_executable": getattr(sys, "_base_executable", None),
        },
        "pg_bin": str(args.pg_bin) if args.pg_bin else None,
        "fixtures": context["fixture_inventory"],
        "probe_options": {
            "phases": args.phases, "samples": args.samples, "poll_ms": args.poll_ms,
            "hint_events": args.hint_events, "hint_status": args.hint_status,
            "hint_delay_ms": args.hint_delay_ms,
            "rest_visible_delay_ms": args.rest_visible_delay_ms,
            "receipt_visible_delay_ms": args.receipt_visible_delay_ms,
            "balance_visible_delay_ms": args.balance_visible_delay_ms,
        },
        "status_vocabulary": {
            "DERIVED": "static expectation derivation only; no app observation",
            "OFFLINE_PASS": "Python model replay only",
            "OFFLINE_FAIL": "Python model replay failed",
            "OBSERVED_PASS": "live loopback observation passed",
            "OBSERVED_FAIL": "observation or assertion failed",
            "PENDING": "blocked on runtime hooks or not exercised (honest missing)",
            "NOT_IMPLEMENTED": "selected M4 scenario not implemented in the minimal M3 harness",
        },
        "status_counts": {},
        "blocked": blocked_notes(context),
        "process_identity": {
            "policy": ("E01: live PID, process creation time, actual image path and SHA-256 from "
                       "Win32_Process, matched to the --bins file hashes and this Python interpreter"),
            "build_closure": {
                "git_dirty": (context.get("git") or {}).get("dirty"),
                "note": ("live image hashes match the --bins files of this run; a dirty worktree "
                         "means those hashes are not a frozen-commit build"),
            },
            "lanes": [{"phase": lane.get("phase"), "lane": lane.get("lane"),
                       "index": lane.get("index"),
                       "observed": (lane.get("process_identity") or {}).get("observed"),
                       "ok": (lane.get("process_identity") or {}).get("ok"),
                       "missing_roles": (lane.get("process_identity") or {}).get("missing_roles"),
                       "mismatched_roles": (lane.get("process_identity") or {}).get("mismatched_roles"),
                       "roles": (lane.get("process_identity") or {}).get("roles")}
                      for lane in context.get("prewake_lanes", [])],
        },
        "unmeasured_timings": {
            "fields": ["t_strategy", "t_inventory", "t_core_fill", "t_receipt_verified",
                       "t_worker_notification", "t_sellable"],
            "reason": ("no candidate event carries strategy on_event, inventory-sellable, core "
                       "verification/apply or worker notification monotonic timestamps; they are "
                       "left blank and listed in timings.csv missing_fields, never filled from "
                       "peer or Journal visibility times"),
        },
        "redaction": redaction,
        "timing_clock": {
            "basis": "time.perf_counter_ns (same-host QPC) with peer wall/perf offset cross-check",
            "peer_wall_minus_perf_spread_max_ms": max(spreads) if spreads else None,
            "note": "All *_rel_ms columns are (perf_counter_ns event - peer fill_generated perf_ns)/1e6; negative values are before t0.",
        },
        "scratch": {"kept": bool(context.get("kept_scratch")),
                    "path": context.get("kept_scratch")},
        "return_code": None,
        "artifacts": artifacts,
    }


def blocked_notes(context):
    notes = [
        "Live R1.3a/b resource-boundary loopback is not claimed: R1 has model DERIVED rows plus a required live_resource_boundary NOT_IMPLEMENTED row; T07a has OFFLINE_PASS rows plus a required live_pending_recovery NOT_IMPLEMENTED row.",
        "Integrated personal + synthetic-strategy acceptance, default-ON private stream, verification/freeze/recovery are pending the M1/M2/M4 runtime wiring.",
        "T01-T06/T08 beyond the focused P/prewake probe are not implemented in this minimal M3 harness.",
        "The probe records peer result timestamps and Journal visibility, without claiming an internal verification time.",
        "Strategy t_strategy and inventory t_inventory are not measured by this personal-line probe and are listed missing in timings.csv.",
    ]
    if (context.get("git") or {}).get("dirty"):
        notes.append("The candidate worktree was dirty during this run: process image hashes match "
                     "the --bins files but are not a frozen-commit build.")
    return notes


# ===================================================================== P / prewake probe
PHASE_FRACTIONS = {"after_poll": 0.08, "mid": 0.5, "near_next": 0.85}


def parse_phases(text):
    phases = []
    for raw in str(text).split(","):
        value = raw.strip()
        if not value:
            continue
        if value == "all":
            for name in ("after_poll", "mid", "near_next"):
                if (name, PHASE_FRACTIONS[name]) not in phases:
                    phases.append((name, PHASE_FRACTIONS[name]))
            continue
        if value in PHASE_FRACTIONS:
            phases.append((value, PHASE_FRACTIONS[value]))
            continue
        try:
            fraction = float(value)
        except ValueError:
            raise SystemExit("invalid --phases entry %r" % value)
        if not 0 <= fraction < 0.95:
            raise SystemExit("--phases fraction must be in [0, 0.95): %r" % value)
        phases.append(("phase_%g" % fraction, fraction))
    if not phases:
        raise SystemExit("--phases must name at least one phase")
    return phases


def _live_modules():
    for path in (str(ROOT / "tools"), str(ROOT / "mcp"), str(ROOT / "release/runtime")):
        if path not in sys.path:
            sys.path.insert(0, path)
    import check_r1_acceptance as accept
    from check_supervised_execution import database
    import pg8000.dbapi as pg8000
    return accept, database, pg8000


def _validate_live(context):
    args = context["args"]
    if args.bins is None or args.pg_bin is None:
        return {"ok": False, "reason": "--bins and --pg-bin are required for the live P/prewake probe"}
    bins, pg_bin = Path(args.bins), Path(args.pg_bin)
    if not bins.is_dir():
        return {"ok": False, "reason": "bins directory does not exist: %s" % bins}
    need_exe = ("myrmeon-control.exe", "myrmeon-supervisor.exe", "myrmeon-trading-service.exe",
                "myrmeon-journal.exe", "myrmeon-reader.exe")
    missing = [name for name in need_exe if not (bins / name).is_file()]
    if missing:
        return {"ok": False, "reason": "candidate bins missing: %s" % ", ".join(missing)}
    need_pg = ("initdb.exe", "pg_ctl.exe", "postgres.exe")
    if not all((pg_bin / name).is_file() for name in need_pg):
        missing_pg = [name for name in need_pg if not (pg_bin / name).is_file()]
        return {"ok": False, "reason": "--pg-bin missing %s" % ", ".join(missing_pg)}
    try:
        _live_modules()
    except Exception as error:
        return {"ok": False, "reason": "live Python dependencies unavailable: %r" % (error,)}
    return {"ok": True}


def _peer_rows(out, *, strict=False):
    path = Path(out) / "peer.jsonl"
    rows = []
    if not path.exists() and not strict:
        return rows
    try:
        text = path.read_text(encoding="utf-8", errors="strict" if strict else "replace")
    except OSError:
        if strict:
            raise
        return rows
    for line in text.splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            item = json.loads(line)
            if not isinstance(item, dict):
                raise ValueError("malformed peer row")
            rows.append(item)
        except ValueError:
            if strict:
                raise
    return rows


def _request_start(row):
    return row.get("started_perf_ns") or row.get("received_perf_ns")


def _request_end(row):
    return row.get("received_perf_ns") or row.get("started_perf_ns")


def poll_until(read_status, predicate, timeout, interval=0.02):
    deadline = time.monotonic() + float(timeout)
    value = read_status()
    while not predicate(value):
        if time.monotonic() >= deadline:
            return value
        time.sleep(interval)
        value = read_status()
    return value


class JournalWatcher(threading.Thread):
    """Observe durable Journal rows and record the wall/perf time they were first seen."""

    def __init__(self, journal):
        super().__init__(name="p1-journal-watch", daemon=True)
        self.journal = journal
        self.stop_event = threading.Event()
        self.lock = threading.Lock()
        self.rows = {}
        self.errors = []

    def run(self):
        while not self.stop_event.is_set():
            try:
                rows = self.journal.events()
            except Exception as error:
                self.errors.append(repr(error))
                time.sleep(0.05)
                continue
            now_perf, now_wall = time.perf_counter_ns(), time.time_ns()
            with self.lock:
                for row in rows:
                    sequence = int(row["sequence"])
                    if sequence not in self.rows:
                        self.rows[sequence] = dict(row, observed_perf_ns=now_perf,
                                                   observed_wall_ns=now_wall)
            time.sleep(0.01)

    def snapshot(self):
        with self.lock:
            return [copy.deepcopy(self.rows[key]) for key in sorted(self.rows)]

    def stop(self):
        self.stop_event.set()
        self.join(timeout=5)


def _configure_venue(fixture, h1_cfg, poll_ms, order_deadline_ns=None):
    path = fixture.out / "service.json"
    svc = load_json(path)
    venue = svc["venue"]
    venue["reconciliation_poll_ms"] = int(poll_ms)
    if h1_cfg is None:
        venue.pop("h1", None)
    else:
        venue["h1"] = copy.deepcopy(h1_cfg)
    if order_deadline_ns is not None:
        # Open-remainder lanes keep the BUY live through the SELL leg; the
        # fixture default is 5s and would expire it mid-branch.
        svc["order_deadline_ns"] = int(order_deadline_ns)
    path.write_text(json.dumps(svc, indent=2), encoding="utf-8")
    fixture.svc = svc
    fixture.venue = venue
    return svc


def _atomic_write_json(path, value):
    path = Path(path)
    temp = path.with_name(path.name + ".tmp")
    temp.write_text(json.dumps(value, separators=(",", ":")), encoding="utf-8")
    os.replace(temp, path)


def _h1_counters(h1):
    if not isinstance(h1, dict):
        return {}
    wanted = ("wakes", "dispatches", "followups", "duplicates", "ambiguous", "overflow",
              "rate_limited", "generation", "connected", "hints", "covered_orders")
    result = {}
    # r14's snapshot may be flat or nested (e.g. {"counters": {...}}); accept both.
    for key in wanted:
        if key in h1:
            result[key] = h1[key]
    for nested in ("counters", "stats", "status"):
        if isinstance(h1.get(nested), dict):
            for key in wanted:
                if key in h1[nested] and key not in result:
                    result[key] = h1[nested][key]
    return result


def _amount(value, expected):
    try:
        actual = _dec(value)
        return actual.is_finite() and actual == _dec(expected)
    except (ValueError, InvalidOperation):
        return False


def _single(items):
    items = list(items)
    return items[0] if len(items) == 1 else {}


def _private_traffic(row):
    return any(key.startswith(("wss_", "p1_wss_")) and key != "p1_wss_hint_skipped"
               for key in row)


def _status_evidence(status):
    fields = ("id", "venue_order_id", "state", "filled", "quantity", "cancelable", "revision")
    return {"funds_reserved": status.get("funds_reserved"),
            "journal_sequence": status.get("journal_sequence"),
            "orders": [{k: row.get(k) for k in fields} for row in status.get("orders", [])]}


def _service_evidence(status):
    resp = status.get("responsibilities") or {}
    journal = status.get("journal") or {}
    return {"seq": status.get("seq"), "journal_durable": status.get("journal_durable"),
            # E11: the top-level field is the prefix seen at restore/start, while
            # journal.durable_prefix is the current durable prefix.  Keep both
            # under unambiguous names; never use the restore value as current.
            "restore_durable_prefix": status.get("durable_prefix"),
            "current_durable_prefix": journal.get("durable_prefix"),
            "journal": {k: (status.get("journal") or {}).get(k)
                        for k in ("durable_prefix", "durable_digest")},
            "responsibilities": {k: resp.get(k) for k in ("journal_durable", "reserved",
                                                         "positions", "order_count")},
            "owner_free": (((resp.get("risk") or {}).get("resource") or {})
                           .get("owner_free", {}).get("desk-tickets", {}))}


def _status_matches(status, order_id, venue, partial):
    row = _single(status.get("orders", []))
    return (row.get("id") == order_id and row.get("venue_order_id") == venue
            and row.get("state") == ("PARTIALLY_FILLED" if partial else "CANCELED")
            and row.get("cancelable") is partial and status.get("funds_reserved") is partial
            and _amount(row.get("quantity"), 10) and _amount(row.get("filled"), 6))


def _trade_page(row, post, maker):
    parsed = urlsplit(row.get("get", ""))
    query = parse_qs(parsed.query)
    return (parsed.path == "/data/trades" and query.get("market") == [post.get("condition")]
            and query.get("maker_address") == [maker.lower()])


def _trades_row_has_fill(row, fill_tx, trade_id, post, maker, archived=False):
    """Only the controlled maker leg in P. Other scenarios need their own attribution."""
    trade = _single(t for t in (row.get("result") or {}).get("data", [])
                    if t.get("id") == trade_id or t.get("transaction_hash") == fill_tx)
    leg = _single(t for t in trade.get("maker_orders", []) if t.get("order_id") == post.get("id"))
    return bool(trade and leg and trade.get("id") == trade_id and trade.get("transaction_hash") == fill_tx
                and trade.get("market") == post.get("condition") and trade.get("status") == "MATCHED"
                and trade.get("taker_order_id") and (archived or trade["taker_order_id"] != post["id"])
                and trade.get("side") == "SELL" and leg.get("side") == "BUY"
                and trade.get("asset_id") == leg.get("asset_id") == post.get("asset")
                and leg.get("maker_address", "").lower() == maker.lower()
                and _amount(leg.get("matched_amount"), 6) and _amount(trade.get("size"), 6)
                and all(_amount(t.get("price"), "0.5") for t in (trade, leg)))


def _order_query_has_fill(row, expected_matched):
    return _amount((row.get("result") or {}).get("size_matched"), expected_matched)


def _receipt_chain(rows, receipt, post, maker, tx, native, reported_at, archived):
    """Return the peer timestamp of the final header read, never a core timestamp."""
    body = receipt["result"]
    log = _single(body.get("logs", []))
    height, digest = body.get("blockNumber"), body.get("blockHash")
    topics = log.get("topics", [])
    data = log.get("data", "")
    expected = (0, int(post["asset"]), 3_000_000, 6_000_000, 120_000, 0, int(post["metadata"], 16))
    if not (body.get("status") == "0x1" and tx == body.get("transactionHash") == log.get("transactionHash")
            and height and height == log.get("blockNumber") and digest and digest == log.get("blockHash")
            and log.get("removed") is False and log.get("address") == post.get("exchange")
            and native == "137:%s:%d" % (tx, int(log["logIndex"], 16))
            and len(topics) == 4 and topics[0] == "0xd543adfd945773f1a62f74f0ee55a5e3b9b1a28262980ba90b1a89f2ea84d8ee"
            and topics[1] == post["id"] and topics[2] == "0x" + maker[2:].lower().zfill(64)
            and data.lower() == "0x" + "".join("%064x" % n for n in expected)):
        return None
    if not any(r.get("method") == "eth_chainId" and r.get("result") == "0x89"
               and _request_end(r) <= _request_start(receipt) for r in rows):
        return None
    blocks = [r for r in rows if r.get("method") == "eth_getBlockByNumber" and r.get("result")]
    if not archived and not any(r["params"][0] == "finalized" and
                                _request_end(r) < _request_start(receipt) and
                                int(r["result"]["number"], 16) < int(height, 16) for r in blocks):
        return None
    for head in blocks:
        if (head["params"][0] != "finalized" or _request_start(head) < _request_end(receipt)
                or int(head["result"]["number"], 16) < int(height, 16)):
            continue
        for read in blocks:
            header = read["result"]
            if (read["params"][0] == height == header.get("number") and digest == header.get("hash")
                    and (head["result"]["number"] != height or head["result"] == header)
                    and int(header["timestamp"], 16) * 10**9 == reported_at
                    and _request_end(head) <= _request_start(read)):
                return _request_end(read)
    return None


def _journal_checks(rows, order_id, venue, service):
    """Fixed GTC P scenario only. This ordering is not a general recovery invariant."""
    def event(name, kind=None):
        return _single(r for r in rows if r.get("event_type") == name
                       and (kind is None or r["payload"].get("kind") == kind))

    installed = event("ORDER_INSTALLED")
    order = installed.get("payload", {})
    start, handoff = [event("TRANSPORT_INSTALLED", k) for k in ("WRITER_STARTED", "HANDED_OFF")]
    ack, fill, term = [event(k) for k in ("ORDER_ACKNOWLEDGED", "FILL_APPLIED", "ORDER_TERMINAL")]
    stopping, stopped = [event("TRANSPORT_INSTALLED", k) for k in
                         ("CANCEL_WRITER_STARTED", "CANCEL_HANDED_OFF")]
    path = [installed, start, handoff, ack, fill, stopping, stopped, term]
    checks = {"ordered_journal": all(path) and
              all(a["sequence"] < b["sequence"] and a["observed_perf_ns"] <= b["observed_perf_ns"]
                  for a, b in zip(path, path[1:])) and
              all(r["order_ref"] == order_id for r in path) and
              sum(r["event_type"] == "TRANSPORT_INSTALLED" for r in rows) == 4}
    checks["journal_envelope"] = (
        [r["sequence"] for r in rows] == list(range(1, len(rows) + 1))
        and len({r["event"]["event_id"] for r in rows}) == len(rows)
        and all(r["event"]["type"] == r["event_type"] and r["event"]["sequence"] == r["sequence"]
                and r["event"]["payload"] == r["payload"] and r["event"]["order_ref"] == r["order_ref"]
                for r in rows))
    if not all(path):
        return checks, {}, None
    aid = start["payload"]["attempt_id"]
    cid = stopping["payload"]["attempt_id"]
    checks["attempt_identity"] = (
        bool(aid and cid and aid != cid)
        and all(r["event"]["attempt_ref"] == aid for r in (start, handoff, ack, fill, term))
        and all(r["event"]["attempt_ref"] == cid for r in (stopping, stopped))
        and all(r["payload"]["logical_order_id"] == order_id and
                r["payload"]["attempt_id"] == r["event"]["attempt_ref"] for r in
                (start, handoff, stopping, stopped)))
    asset = order["instrument"]
    fp, tp = fill["payload"], term["payload"]
    econ, settlement, report = fp["economic_fill_id"], fp["settlement"], fp["report"]
    native = fp["native_trade_id"]
    checks["order_and_fill_identity"] = (
        order["order_id"] == order_id and order["side"] == "BUY"
        and ack["payload"]["venue_order_id"] == venue and ack["payload"]["state"] == "ACKED"
        and fp["fill_ref"] and fp["fill_ref"] == fill["event"]["fill_ref"]
        and econ["risk_domain"] == fill["event"]["domain_id"]
        and econ["instrument"] == asset and econ["venue"] == order["venue"] == "polymarket"
        and econ["product"] == order["product"] == fp["product"] == "PREDICTION_CLAIM"
        and native == econ["native_trade_id"] == report["native_trade_id"]
        and fp["client_order_id"] == order["client_order_id"]
        and all(r["venue_order_id"] == venue and r["account"] == econ["account"]
                and r["instrument"] == asset and r["venue"] == "polymarket"
                and r["client_order_id"] == order["client_order_id"]
                for r in (ack["payload"]["report"], report, tp["report"])))
    checks["exact_fill_economics"] = (
        _amount(order["qty"], 10) and _amount(order["reserved_cash"], "5.5")
        and all(_amount(r["price"], "0.5") for r in (order, fp, report))
        and all(_amount(r["qty"], 6) and r["kind"] == "PARTIALLY_FILLED" for r in (fp, report))
        and all(_amount(r["fee"], "0.12") for r in (fp, report, settlement))
        and _amount(report["gross_quote"], 3) and report["fee_asset"] == "pUSD"
        and _amount(settlement["cost_basis"], 3) and _amount(settlement["released_reservation"], 0))
    checks["terminal_release"] = (tp["state"] == tp["report"]["kind"] == "CANCELED"
                                  and _amount(tp["filled_qty"], 6) and _amount(tp["report"]["qty"], 6)
                                  and _amount(tp["released"], "2.38"))
    snapshot = _service_evidence(service)
    resp, free = snapshot["responsibilities"], snapshot["owner_free"]
    checks["durable_final_balance"] = (len(rows) == snapshot["seq"] == snapshot["journal_durable"]
        == resp["journal_durable"] == snapshot["journal"]["durable_prefix"]
        and snapshot["journal"]["durable_digest"] == rows[-1]["event"]["event_id"]
        and resp["reserved"] == [] and resp["order_count"] == 0
        and resp["positions"] == [{"asset": asset, "quantity": "6"}]
        and _amount(free.get("pUSD"), "14.88") and _amount(free.get(asset), 6))
    # E11: top-level durable_prefix is restore/start state (0 here), not the
    # current durable prefix (all rows).  Both are recorded; only the journal
    # fields may prove the current durable prefix.
    checks["durable_prefix_separation"] = (
        snapshot["restore_durable_prefix"] is not None
        and snapshot["current_durable_prefix"] == snapshot["journal_durable"]
        == resp["journal_durable"] == snapshot["journal"]["durable_prefix"]
        and snapshot["restore_durable_prefix"] <= snapshot["journal_durable"])
    return checks, fp, term["observed_perf_ns"]


# Inventory follow-up runs only on the synthetic I6/I7 branches.  Never turn
# these into a second-leg trigger in the service or in a real-account client.
INVENTORY_CASES = {"I6": 6, "I7": 7}
INVENTORY_CODES = {"RESOURCE_BUDGET_INSUFFICIENT", "INSUFFICIENT_INVENTORY"}

# Round-3 open-remainder inventory variant.  The BUY is *not* canceled before
# the SELL: BUY 4 and SELL 6 are live at the same time on one synthetic
# account.  `--cases INVENTORY` must continue to select only I6/I7.
OPEN_INVENTORY_CASES = {"I6_OPEN": 6, "I7_OPEN": 7}
ALL_INVENTORY_CASES = dict(INVENTORY_CASES, **OPEN_INVENTORY_CASES)
# Mutable alias for the round-3 runner; root may append more round-3 cases.
ROUND3_CASES = ["I6_OPEN", "I7_OPEN"]
OPEN_SELL_PRICE = "0.55"
OPEN_SELL_QUANTITY = 6
OPEN_SYNTHETIC_BID = "0.45"
OPEN_SYNTHETIC_ASK = "0.55"
OPEN_ORDER_DEADLINE_NS = 120_000_000_000
OPEN_SELL_WIRE_MAKER = "6000000"
OPEN_SELL_WIRE_TAKER = "3300000"


def inventory_view(status):
    """Retain enough of the original cross-checks to replay each change."""
    resp = status["responsibilities"]
    risk = resp["risk"]
    return {
        "seq": status["seq"], "writer": status["writer_instance_id"],
        "epoch": status["restore_epoch"], "auth_generation": status["auth_generation"],
        "journal": status["journal"], "durable": status["journal_durable"],
        "send_control": status["send_control"], "stopped": status["stopped"],
        "gateway_stopped": status["gateway_stopped"],
        "unresolved": status["financial_reconciliation"]["unresolved"],
        "positions": resp["positions"], "reserved": resp["reserved"],
        # Old I6/I7 never read this; round-3 open-remainder checks need the
        # per-order reservation identity in the same sampler snapshot.
        "orders": resp.get("orders", []),
        "order_count": resp["order_count"], "pending_fills": resp["pending_fills"],
        "unknown_count": resp["unknown_count"], "journal_durable": resp["journal_durable"],
        "account": risk["account_runtime"]["account"], "conflict": risk["conflict"],
        "watch": risk["account_watch"], "inventory": risk["inventory"],
        "readiness": risk["readiness"], "resource": risk["resource"],
    }


def partial_ready(item, asset, fill_seq):
    """Token readiness while the original BUY is still open. No credit for cash."""
    try:
        v = item["view"]
        r, a = v["resource"], v["readiness"]
        row, = [x for x in a["assets"] if x["asset"] == asset]
        return (v["order_count"] == 1 and v["pending_fills"] == v["unknown_count"] == 0
                and a["sync_ready"] is True and v["send_control"] == "AUTHORIZED"
                and v["stopped"] is False and v["gateway_stopped"] is False
                and v["conflict"] is False and r["conflict"] is None
                and not v["inventory"]["rechecking"] and not v["inventory"]["gaps"]
                and r["external_count"] == 0 and asset not in r["stale_assets"]
                and asset not in r["unavailable_assets"] and asset not in r["shortages"]
                and row["ready"] is True and row["observed"] is True and row["stale"] is False
                and row["reason"] is None and row["version"] == r["asset_versions"][asset]
                and r["epoch"] == v["epoch"] and r["generation"] == v["auth_generation"]
                and 0 < fill_seq <= r["start_sequence"] <= r["end_sequence"] <= v["seq"]
                and _amount(r["assets"][asset]["available"], 6)
                and _amount(r["owner_free"]["desk-tickets"][asset], 6)
                and _amount(r["ceilings"]["desk-tickets"][asset], 6))
    except (KeyError, TypeError, ValueError, AttributeError):
        return False


def observe_partial_sell(fixture, sampler, watcher, fill, proof):
    """One read-only SELL preview before the BUY cancellation. No submission."""
    root, = [r["payload"]["terms"] for r in watcher.snapshot()
             if r["event_type"] == "PERSONAL_REQUEST_CHANGED" and r["payload"]["request"] == "WAITING"]
    asset = root["order"]["instrument"]
    def latest():
        if sampler.timeline:
            item = sampler.timeline[-1]
            if partial_ready(item, asset, fill["sequence"]):
                return copy.deepcopy(item)
    item = poll_until(latest, bool, timeout=15)
    if not item:
        raise AssertionError("SELL 6 unavailable with 4 BUY still resting")
    terms = copy.deepcopy(root)
    key = "sell-six-while-four-resting"
    terms.update(request_id=key, deadline_ns=str(time.time_ns() + 30_000_000_000))
    terms["order"].update(side="SELL", price="0.5", quantity="6")
    proof.update(cut=item, terms=terms, start_ns=time.perf_counter_ns())
    proof["response"] = fixture.op("PREVIEW", key, terms=terms)
    proof["seen_ns"] = time.perf_counter_ns()


def partial_proven(proof, trace, journal, peer, sample):
    try:
        fill, = [r for r in journal if r["event_type"] == "FILL_APPLIED"]
        first_cancel = next(r for r in peer if r.get("cancel") == sample["venue_order_id"])
        item, terms, p = proof["cut"], proof["terms"], proof["response"]
        asset = terms["order"]["instrument"]
        action = p["readiness"]["action"]
        return (not proof.get("error") and partial_ready(item, asset, fill["sequence"])
                and any(r["first_ns"] == item["first_ns"] and r["view"] == item["view"]
                        for r in trace["transitions"])
                and p["request_id"] == terms["request_id"] == "sell-six-while-four-resting"
                and p["allowed"] is p["readiness"]["action_ready"] is True
                and p["reason"] is p["readiness"]["action_reason"] is None
                and p["observation_generation"] == item["view"]["auth_generation"]
                and p["observation_epoch"] == item["view"]["epoch"]
                and terms["account_scope"] == item["view"]["account"]
                and fill["order_ref"] == sample["order_id"]
                and fill["payload"]["report"]["instrument"] == asset
                and action == dict(side="SELL", instrument=asset, product="PREDICTION_CLAIM")
                and terms["order"]["side"] == "SELL" and terms["order"]["quantity"] == "6"
                and terms["order"]["quantity_kind"] == "SHARES"
                and sample["t0_perf_ns"] <= item["first_ns"] <= proof["start_ns"]
                <= proof["seen_ns"] <= _request_start(first_cancel))
    except (KeyError, StopIteration, ValueError, TypeError, IndexError, AttributeError):
        return False


def inventory_ready(v, asset, terminal):
    """Fixture-specific observed *post-cancel* capacity, never owner_free alone."""
    try:
        r, w, a = v["resource"], v["watch"], v["readiness"]
        obs = a["observation"]
        rows = a["assets"]
        active = {x["asset"]: x for x in rows}
        if not (len(rows) == len(active) == 2 and asset != "pUSD"
                and v["writer"] and w["account"] == v["account"]
                and v["seq"] == v["durable"] == v["journal"]["durable_prefix"] == v["journal_durable"]
                and 0 < terminal <= w["cut"] == r["start_sequence"] == obs["start_sequence"]
                <= r["end_sequence"] <= v["seq"]
                and r["generation"] == obs["generation"] == v["auth_generation"]
                and r["epoch"] == obs["epoch"] == v["epoch"] == w["epoch"]
                and obs["stale"] is False and obs["conflict"] is None
                and obs["observed_ns"] == r["observed_ns"] < r["valid_until_ns"]
                and v["send_control"] == "AUTHORIZED" and v["stopped"] is v["gateway_stopped"] is False
                and v["unresolved"] is False and v["conflict"] is False
                and w["state"] == "MATCHED" and w["trusted"] is True and w["remaining_ns"] > 0
                and (w["coverage"]["open_orders"] == 0
                     or (w["cut"] < v["seq"] and w["coverage"]["open_orders"] == 1))
                and a["sync_ready"] is True
                and v["order_count"] == v["pending_fills"] == v["unknown_count"] == 0
                and v["reserved"] == [] and v["inventory"]["gaps"] == v["inventory"]["rechecking"] == []
                and v["positions"] == [{"asset": asset, "quantity": "6"}]
                and r["stale_assets"] == r["unavailable_assets"] == [] and r["conflict"] is None
                and r["shortages"] == {} and r["external_count"] == 0 and r["external_holds"] == {}
                and r["external_fee_bounds"] == {} and r["unreflected"] == []):
            return False
        for name, qty, total in ((asset, 6, 6), ("pUSD", "14.88", "16.88")):
            row = active[name]
            if not (row["observed"] is row["ready"] is True and row["stale"] is False
                    and row["reason"] is None and row["shortage"] is None
                    and row["version"] == r["asset_versions"][name] and row["version"] is not None
                    and _amount(r["assets"][name]["total"], total)
                    and _amount(r["assets"][name]["available"], total)
                    and _amount(r["ceilings"]["desk-tickets"][name], qty)
                    and _amount(r["owner_free"]["desk-tickets"][name], qty)):
                return False
        return True
    except (KeyError, TypeError, ValueError):
        return False


class InventorySampler(threading.Thread):
    """Read the local status file only. Keep transitions and repeat counts."""
    def __init__(self, root):
        super().__init__(daemon=True, name="p1-inventory-sampler")
        self.path = root / "service-status.json"
        self.done = threading.Event()
        self.timeline = []
        self.error = None
        self.read_errors = self.reads = self.max_interval_ns = 0

    def run(self):
        try:
            last = 0
            while not self.done.is_set():
                try:
                    status = load_json(self.path)
                except (OSError, ValueError):
                    self.read_errors += 1
                else:
                    t = time.perf_counter_ns()
                    if last:
                        self.max_interval_ns = max(self.max_interval_ns, t - last)
                    last = t
                    self.reads += 1
                    view = inventory_view(status)
                    if not self.timeline or view != self.timeline[-1]["view"]:
                        if len(self.timeline) >= 4096:
                            raise ValueError("too many inventory transitions")
                        self.timeline.append(dict(first_ns=t, last_ns=t, view=view, repeats=0))
                    self.timeline[-1]["last_ns"] = t
                    self.timeline[-1]["repeats"] += 1
                self.done.wait(0.02)
        except Exception as exc:
            self.error = repr(exc)

    def finish(self):
        self.done.set()
        self.join(timeout=3)
        return dict(error=self.error, stopped=not self.is_alive(), reads=self.reads,
                    read_errors=self.read_errors, max_interval_ns=self.max_interval_ns,
                    transitions=self.timeline)


def _inventory_cut(sampler, asset, seq, floor_ns, timeout, min_seq=0):
    def eligible():
        for item in sampler.timeline:
            if item["first_ns"] >= floor_ns and item["view"]["seq"] >= min_seq and inventory_ready(item["view"], asset, seq):
                return copy.deepcopy(item)
        return None
    ready = poll_until(eligible, bool, timeout=timeout)
    if not ready:
        raise AssertionError("no fresh post-terminal cut with 6 shares and 14.88 pUSD")
    return ready


def _inventory_branch(fixture, watcher, sampler, sample, proof, qty, timeout):
    """Use only the tested public control flow. One confirmation, no retry."""
    initial = watcher.snapshot()
    buy, = [r["payload"] for r in initial if r["event_type"] == "PERSONAL_REQUEST_CHANGED"
            and r["payload"]["request"] == "WAITING"]
    term, = [r for r in initial if r["event_type"] == "ORDER_TERMINAL"]
    terms = copy.deepcopy(buy["terms"])
    asset = terms["order"]["instrument"]
    key = "inventory-%d-%s" % (qty, sample["lane"])
    proof["buy_terminal_seq"] = term["sequence"]
    fill, = [r for r in initial if r["event_type"] == "FILL_APPLIED"]
    proof["fill_seq"] = fill["sequence"]
    # Resource cuts covering the fill are valid even if terminal did not
    # invalidate the asset version. Do not force an extra REST cycle here.
    proof["before"] = _inventory_cut(sampler, asset, fill["sequence"], sample["t0_perf_ns"],
                                     timeout, min_seq=term["sequence"])
    terms.update(request_id=key, deadline_ns=str(time.time_ns() + 30_000_000_000))
    terms["order"].update(side="SELL", price="0.5", quantity=str(qty))
    if qty == 7:
        positive = copy.deepcopy(terms)
        positive["request_id"] += "-control"
        positive["order"]["quantity"] = "6"
        proof["control"] = fixture.op("PREVIEW", positive["request_id"], terms=positive)
        proof["control_seen_ns"] = time.perf_counter_ns()
    proof.update(terms=terms, preview_started_ns=time.perf_counter_ns())
    review = proof["preview"] = fixture.op("PREVIEW", key, terms=terms)
    proof["preview_seen_ns"] = time.perf_counter_ns()
    # For the isolated negative case SUBMIT even after a denied preview: verifies
    # the server-side guard.  The fixture must issue a review digest in both cases.
    assert review["request_id"] == key and review["review_sha256"]
    proof["submit_started_ns"] = time.perf_counter_ns()
    proof["submission"] = fixture.op("SUBMIT", key, terms=terms, review_sha256=review["review_sha256"])
    proof["submit_returned_ns"] = time.perf_counter_ns()
    status = proof["resolution"] = poll_until(
        lambda: fixture.op("STATUS", key),
        lambda v: "REJECTED" in [v.get(k) for k in ("state", "request", "admission")]
                  or v.get("state") == "ACKED", timeout=20, interval=.05)
    if status.get("state") == "ACKED":
        sell, = status["orders"]
        fixture.op("CANCEL", key, order=sell["id"], order_revision=sell["revision"])
        proof["canceled"] = fixture.until(key, "CANCELED", "CANCELLED", seconds=20)
    def resolved_seq():
        return [r["sequence"] for r in watcher.snapshot()
                if (r["event_type"] == "PERSONAL_REQUEST_CHANGED"
                    and r["payload"]["terms"]["request_id"] == key
                    and r["payload"]["request"] == "REJECTED")
                or (r["event_type"] == "ORDER_TERMINAL" and r["sequence"] > term["sequence"])]
    observed = poll_until(resolved_seq, bool, timeout=5)
    assert len(observed) == 1, "expected exactly one sell terminal or inventory rejection"
    # A rejected SELL 7 changes neither asset versions nor reservations, so
    # the fresh cut only needs to cover the BUY terminal release (seq), not the
    # later no-op rejection sequence. It still must be a post-submit status
    # observation with a valid cut; never fabricate a new observed_ns.
    release_cut = observed[0] if qty == 6 else proof["buy_terminal_seq"]
    proof["after"] = _inventory_cut(sampler, asset, release_cut, proof["submit_started_ns"], timeout)
    poll_until(watcher.snapshot, lambda rows: len(rows) >= proof["after"]["view"]["seq"], timeout=3)


def inventory_checks(qty, sample, proof, rows, journal, trace):
    checks = {}
    def require(name, ok):
        checks[name] = bool(ok)
    try:
        terms, preview = proof["terms"], proof["preview"]
        key, asset = terms["request_id"], terms["order"]["instrument"]
        before, after = proof["before"], proof["after"]
        seq = proof["buy_terminal_seq"]
        timeline = trace["transitions"]
        require("timeline", trace["stopped"] is True and trace["error"] is None
                and trace["reads"] == sum(r["repeats"] for r in timeline)
                and timeline[0]["first_ns"] < sample["t0_perf_ns"] and any(r["view"] == before["view"] and r["first_ns"] == before["first_ns"] for r in timeline)
                and any(r["view"] == after["view"] and r["first_ns"] == after["first_ns"] for r in timeline)
                and all(a["last_ns"] < b["first_ns"] for a, b in zip(timeline, timeline[1:])))
        fill, = [r for r in journal if r["event_type"] == "FILL_APPLIED"]
        require("before", inventory_ready(before["view"], asset, fill["sequence"])
                and fill["sequence"] == proof["fill_seq"] < seq <= before["view"]["seq"]
                and journal[seq - 1]["event_type"] == "ORDER_TERMINAL"
                and journal[seq - 1]["order_ref"] == sample["order_id"]
                and before["view"]["account"] == terms["account_scope"]
                and before["view"]["writer"] == after["view"]["writer"]
                and sample["t0_perf_ns"] <= before["first_ns"] <= proof["preview_started_ns"]
                <= proof["preview_seen_ns"] <= proof["submit_started_ns"]
                <= proof["submit_returned_ns"] <= after["first_ns"])
        require("own_not_external", all(r["view"]["resource"] is None
                                         or r["view"]["resource"]["external_count"] == 0
                                         for r in timeline))
        require("preview", preview["request_id"] == key and preview["review_sha256"]
                and preview["readiness"]["action_ready"] is preview["allowed"]
                and preview["readiness"]["action_reason"] == preview["reason"]
                and preview["allowed"] is (qty == 6)
                and (preview["reason"] is None if qty == 6 else preview["reason"] in INVENTORY_CODES)
                and preview["readiness"]["action"] == dict(side="SELL", instrument=asset,
                                                           product="PREDICTION_CLAIM"))
        positive = preview if qty == 6 else proof["control"]
        require("positive_6", positive["request_id"] == (key if qty == 6 else key + "-control")
                and positive["allowed"] is True and positive["reason"] is None
                and positive["readiness"]["action_ready"] is True
                and positive["readiness"]["action_reason"] is None
                and positive["readiness"]["action"] == preview["readiness"]["action"]
                and positive["observation_generation"] == preview["observation_generation"]
                == before["view"]["auth_generation"]
                and positive["observation_epoch"] == preview["observation_epoch"] == before["view"]["epoch"]
                and (qty == 6 or before["first_ns"] <= proof["control_seen_ns"] <= proof["preview_started_ns"]))
        status = proof["resolution"]
        order = terms["order"]
        require("terms", qty in (6, 7) and order["side"] == "SELL" and order["quantity"] == str(qty)
                and order["quantity_kind"] == "SHARES" and order["order_type"] == "GTC"
                and _amount(order["price"], "0.5") and order["market_spec"]["asset_id"] == "512"
                and status["request_id"] == key)
        events = [r for r in journal if r["sequence"] > seq]
        decisions = [r["payload"] for r in events if r["event_type"] == "PERSONAL_REQUEST_CHANGED"]
        require("decision", [r["request"] for r in decisions] ==
                ["WAITING", "ADMITTED" if qty == 6 else "REJECTED"]
                and all(r["terms"] == terms for r in decisions))
        n = 2 if qty == 6 else 1
        posts = [r for r in rows if "post" in r]
        cancels = [r for r in rows if "cancel" in r]
        require("peer", len(posts) == len(cancels) == n
                and [_request_start(r) for r in rows if r.get("p1_post_attempt") is True]
                == [_request_start(r) for r in posts] and all(_request_start(r) for r in posts)
                and [r["received_tif"] for r in rows if "received_tif" in r] == ["GTC"] * n
                and posts[0]["post"]["id"] == cancels[0]["cancel"] == sample["venue_order_id"]
                and not any("error" in r for r in rows))
        require("journal", len(journal) == after["view"]["seq"]
                and [r["sequence"] for r in journal] == list(range(1, len(journal) + 1))
                and len({r["event"]["event_id"] for r in journal}) == len(journal)
                and all(r["event"]["payload"] == r["payload"] and r["event"]["type"] == r["event_type"]
                        and r["event"]["sequence"] == r["sequence"] and r["event"]["order_ref"] == r["order_ref"]
                        for r in journal)
                and journal[-1]["event"]["event_id"] == after["view"]["journal"]["durable_digest"]
                and sum(r["event_type"] == "FILL_APPLIED" for r in journal) == 1
                and sum(r["event_type"] == "ORDER_INSTALLED" for r in journal) == n)
        if qty == 7:
            require("oversell_denied", "REJECTED" in [status.get(k) for k in ("state", "request", "admission")]
                    and status["funds_reserved"] is False and not status.get("orders")
                    and status["reason"] == decisions[-1]["rejection"]["code"] in INVENTORY_CODES
                    and not any(r["event_type"] in ("TRANSPORT_INSTALLED", "ORDER_ACKNOWLEDGED",
                                                     "ORDER_TERMINAL") for r in events))
            # The rejected request made no asset-version change. The existing
            # cut covering the buy terminal release remains the correct proof.
            floor = seq
        else:
            sale, = status["orders"]
            oid, venue = sale["id"], sale["venue_order_id"]
            canceled = proof["canceled"]
            final, = canceled["orders"]
            require("ack_cancel", status["state"] == "ACKED" and status["funds_reserved"] is True
                    and sale["cancelable"] is True and _amount(sale["quantity"], 6) and _amount(sale["filled"], 0)
                    and canceled["request_id"] == key and canceled["funds_reserved"] is False
                    and final["id"] == oid != sample["order_id"] and final["venue_order_id"] == venue
                    and final["state"] == "CANCELED" and _amount(final["filled"], 0))
            _, post = posts
            wire, item = post["wire"], post["post"]
            require("sell_post", item["id"] == venue != sample["venue_order_id"]
                    and cancels[1]["cancel"] == venue and item["sale"] is item["resting"] is True
                    and item["shares"] == item["principal"] == item["fee"] == 0
                    and wire["metadata"] == item["metadata"] == "0x" + oid
                    and wire["maker"] == posts[0]["wire"]["maker"]
                    and wire["side"] == "SELL" and wire["tokenId"] == item["asset"] == "512"
                    and wire["makerAmount"] == "6000000" and wire["takerAmount"] == "3000000"
                    and proof["submit_started_ns"] <= _request_start(post) <= _request_end(post)
                    <= _request_start(cancels[1]) <= after["first_ns"])
            installed, = [r["payload"] for r in events if r["event_type"] == "ORDER_INSTALLED"]
            term, = [r for r in events if r["event_type"] == "ORDER_TERMINAL"]
            ack, = [r for r in events if r["event_type"] == "ORDER_ACKNOWLEDGED"]
            tx = [r for r in events if r["event_type"] == "TRANSPORT_INSTALLED"]
            require("sell_journal", installed["request_id"] == key and installed["order_id"] == oid
                    and installed["side"] == "SELL" and installed["instrument"] == asset
                    and _amount(installed["qty"], 6) and _amount(installed["reserved_qty"], 6)
                    and ack["payload"]["venue_order_id"] == venue == term["payload"]["report"]["venue_order_id"]
                    and all(r["order_ref"] == oid for r in [ack, term, *tx])
                    and [r["payload"]["kind"] for r in tx] ==
                    ["WRITER_STARTED", "HANDED_OFF", "CANCEL_WRITER_STARTED", "CANCEL_HANDED_OFF"]
                    and tx[1]["sequence"] < ack["sequence"] < tx[2]["sequence"] < tx[3]["sequence"] < term["sequence"]
                    and term["payload"]["state"] == "CANCELED" and _amount(term["payload"]["filled_qty"], 0))
            floor = term["sequence"]
        require("released", inventory_ready(after["view"], asset, floor)
                and (qty == 7
                     or after["view"]["resource"]["observed_ns"] > before["view"]["resource"]["observed_ns"]))
    except (KeyError, ValueError, TypeError, IndexError, AttributeError, ArithmeticError):
        require("complete", False)
    return checks


# ------------------------------------------------------------ open-remainder inventory
# Round-3 branch, independent of the old post-cancel I6/I7 path.  The BUY keeps
# 4 shares and its 2.38 pUSD reservation while a personal SELL 6 is actually
# submitted at a non-crossing 0.55 against synthetic bid 0.45 / ask 0.55.  It
# runs only on the loopback-only I6_OPEN/I7_OPEN cases.  Never turn this into a
# second-leg trigger in the service or a real-account client.
def _open_reserved_ok(view, expected):
    try:
        got = {row.get("asset"): row.get("amount") for row in view.get("reserved", [])}
        return (set(got) == set(expected)
                and all(_amount(got[name], value) for name, value in expected.items()))
    except (AttributeError, TypeError, ValueError):
        return False


def _open_order(view, order_id):
    rows = [row for row in view.get("orders", []) if row.get("order_id") == order_id]
    return rows[0] if len(rows) == 1 else None


def _open_common_ok(view, asset):
    """Shared invariants of every fresh open-remainder observation."""
    try:
        r, w, a = view["resource"], view["watch"], view["readiness"]
        obs = a["observation"]
        rows = a["assets"]
        active = {row["asset"]: row for row in rows}
        if not (len(rows) == len(active) == 2 and asset != "pUSD"
                and view["writer"] and w["account"] == view["account"]
                and view["seq"] == view["durable"] == view["journal"]["durable_prefix"]
                == view["journal_durable"]
                and r["start_sequence"] == w["cut"] == obs["start_sequence"]
                and r["start_sequence"] <= r["end_sequence"] <= view["seq"]
                and r["generation"] == obs["generation"] == view["auth_generation"]
                and r["epoch"] == obs["epoch"] == view["epoch"] == w["epoch"]
                and obs["stale"] is False and obs["conflict"] is None
                and obs["observed_ns"] == r["observed_ns"] < r["valid_until_ns"]
                and view["send_control"] == "AUTHORIZED"
                and view["stopped"] is False and view["gateway_stopped"] is False
                and view["unresolved"] is False and view["conflict"] is False
                and w["state"] == "MATCHED" and w["trusted"] is True and w["remaining_ns"] > 0
                and a["sync_ready"] is True
                and view["pending_fills"] == view["unknown_count"] == 0
                and view["inventory"]["gaps"] == [] and view["inventory"]["rechecking"] == []
                and view["positions"] == [{"asset": asset, "quantity": "6"}]
                and r["stale_assets"] == r["unavailable_assets"] == [] and r["conflict"] is None
                and r["shortages"] == {} and r["external_count"] == 0
                and r["external_holds"] == {} and r["external_fee_bounds"] == {}):
            return False
        for name in (asset, "pUSD"):
            row = active[name]
            if not (row["observed"] is row["ready"] is True and row["stale"] is False
                    and row["reason"] is None and row["shortage"] is None
                    and row["version"] == r["asset_versions"][name]
                    and row["version"] is not None):
                return False
        return (_amount(r["assets"][asset]["total"], 6)
                and _amount(r["assets"][asset]["available"], 6)
                and _amount(r["assets"]["pUSD"]["total"], "16.88")
                and _amount(r["assets"]["pUSD"]["available"], "16.88"))
    except (KeyError, TypeError, ValueError, AttributeError):
        return False


def open_buy_only_ready(item, asset, order_id, floor_seq):
    """BUY only (4 remaining) + 2.38 pUSD reserve + 6 free shares, fresh cut."""
    v = item["view"]
    if not _open_common_ok(v, asset):
        return False
    try:
        r, w = v["resource"], v["watch"]
        row = _open_order(v, order_id)
        free = r["owner_free"]["desk-tickets"]
        ceil = r["ceilings"]["desk-tickets"]
        return (v["order_count"] == 1 and floor_seq <= r["start_sequence"]
                and w["coverage"]["open_orders"] == 1
                and _open_reserved_ok(v, {"pUSD": "2.38"})
                and row is not None and row["state"] == "PARTIALLY_FILLED"
                and _amount(row["reserved_cash"], "2.38") and _amount(row["reserved_qty"], 0)
                and _amount(row["installed_qty"], 6)
                and _amount(free[asset], 6) and _amount(free["pUSD"], "12.5")
                and _amount(ceil[asset], 6) and _amount(ceil["pUSD"], "12.5"))
    except (KeyError, TypeError, ValueError, AttributeError):
        return False


def open_both_active_ready(item, asset, buy_order_id, sell_order_id, floor_seq):
    """BUY 4 + SELL 6 both active; the SELL reserves all 6 free shares."""
    v = item["view"]
    if not _open_common_ok(v, asset):
        return False
    try:
        r, w = v["resource"], v["watch"]
        buy, sell = _open_order(v, buy_order_id), _open_order(v, sell_order_id)
        free = r["owner_free"]["desk-tickets"]
        ceil = r["ceilings"]["desk-tickets"]
        return (v["order_count"] == 2 and floor_seq <= r["start_sequence"]
                and w["coverage"]["open_orders"] == 2
                and _open_reserved_ok(v, {"pUSD": "2.38", asset: "6"})
                and buy is not None and buy["state"] == "PARTIALLY_FILLED"
                and _amount(buy["reserved_cash"], "2.38") and _amount(buy["reserved_qty"], 0)
                and _amount(buy["installed_qty"], 6)
                and sell is not None and sell["state"] == "ACKED"
                and _amount(sell["reserved_cash"], 0) and _amount(sell["reserved_qty"], 6)
                and _amount(sell["installed_qty"], 0)
                and _amount(free[asset], 0) and _amount(free["pUSD"], "12.5")
                and _amount(ceil[asset], 0) and _amount(ceil["pUSD"], "12.5"))
    except (KeyError, TypeError, ValueError, AttributeError):
        return False


def _open_cut(sampler, predicate, floor_ns, timeout, what):
    def eligible():
        for item in sampler.timeline:
            if item["first_ns"] >= floor_ns and predicate(item):
                return copy.deepcopy(item)
        return None
    ready = poll_until(eligible, bool, timeout=timeout)
    if not ready:
        tail = sampler.timeline[-1]["view"] if sampler.timeline else {}
        raise AssertionError("no fresh %s cut: seq=%s order_count=%s reserved=%s owner_free=%s"
                             % (what, tail.get("seq"), tail.get("order_count"),
                                tail.get("reserved"),
                                (tail.get("resource") or {}).get("owner_free")))
    return ready


def _open_latest(sampler, predicate, since_ns, timeout=2.0):
    """Latest sampled view after a no-op rejection; no transition is expected."""
    def ready():
        if sampler.timeline:
            item = sampler.timeline[-1]
            if item["last_ns"] >= since_ns and predicate(item):
                return copy.deepcopy(item)
        return None
    return poll_until(ready, bool, timeout=timeout)


def _account_snapshot(fixture):
    try:
        status = load_json(fixture.out / "service-status.json")
    except (OSError, ValueError):
        return {}
    resp = status.get("responsibilities") or {}
    return {"seq": status.get("seq"), "order_count": resp.get("order_count"),
            "reserved": resp.get("reserved"), "orders": resp.get("orders")}


def _open_denied_sell(fixture, watcher, terms_root, request_id, qty, timeout=20):
    """Preview then submit a SELL that must be denied without an order or POST."""
    terms = copy.deepcopy(terms_root)
    terms.update(request_id=request_id,
                 deadline_ns=str(time.time_ns() + OPEN_ORDER_DEADLINE_NS))
    terms["order"].update(side="SELL", price=OPEN_SELL_PRICE, quantity=str(qty))
    item = {"terms": terms, "request_id": request_id}
    item["preview_started_ns"] = time.perf_counter_ns()
    item["preview"] = fixture.op("PREVIEW", request_id, terms=terms)
    item["preview_seen_ns"] = time.perf_counter_ns()
    review = item["preview"].get("review_sha256")
    if not review:
        raise AssertionError("denied SELL preview returned no review digest: %r"
                             % (item["preview"],))
    item["submit_started_ns"] = time.perf_counter_ns()
    item["submission"] = fixture.op("SUBMIT", request_id, terms=terms, review_sha256=review)
    item["submit_returned_ns"] = time.perf_counter_ns()
    status = poll_until(lambda: fixture.op("STATUS", request_id),
                        lambda v: "REJECTED" in [v.get(k) for k in ("state", "request", "admission")]
                                  or v.get("state") == "ACKED",
                        timeout=timeout, interval=0.05)
    item["resolution"] = status
    item["settled_ns"] = time.perf_counter_ns()
    ack_ids = set()
    if status.get("state") == "ACKED":
        item["unexpected_ack"] = True
        sale = (status.get("orders") or [{}])[0]
        ack_ids = {row.get("id") for row in status.get("orders") or []}
        if sale.get("id"):
            fixture.op("CANCEL", request_id, order=sale["id"],
                       order_revision=sale.get("revision"))
            item["cleanup"] = fixture.until(request_id, "CANCELED", "CANCELLED", seconds=20)
    def seen():
        rows = watcher.snapshot()
        if any(r["event_type"] == "PERSONAL_REQUEST_CHANGED"
               and r["payload"].get("request") == "REJECTED"
               and (r["payload"].get("terms") or {}).get("request_id") == request_id
               for r in rows):
            return True
        return bool(item.get("unexpected_ack") and any(
            r["event_type"] == "ORDER_TERMINAL" and r.get("order_ref") in ack_ids
            for r in rows))
    item["rejected_observed_ns"] = time.perf_counter_ns()
    if poll_until(seen, bool, timeout=10, interval=0.01):
        item["rejected_observed_ns"] = time.perf_counter_ns()
    rows = _peer_rows(fixture.out)
    item["peer_posts_at_settle"] = sum("post" in r for r in rows)
    item["peer_post_attempts_at_settle"] = sum("p1_post_attempt" in r for r in rows)
    item["peer_cancels_at_settle"] = sum("cancel" in r for r in rows)
    item["account_at_settle"] = _account_snapshot(fixture)
    return item


def run_open_inventory_sample(context, accept, fixture, journal, watcher, key, lane,
                              phase_name, fraction, index, sampler, proof):
    """First leg + open-remainder branch while the original BUY is still live."""
    args = context["args"]
    case_id = proof["case_id"]
    h1_requested = lane == "on"
    duration_s = OPEN_ORDER_DEADLINE_NS // 1_000_000_000
    pin = fixture.review(key, qty="10", price="0.5", fee_bps=1000, max_order="18",
                         duration=duration_s)
    submit_started = time.perf_counter_ns()
    submission = fixture.op("SUBMIT", key, **pin)
    submit_returned = time.perf_counter_ns()
    ack = poll_until(lambda: fixture.op("STATUS", key),
                     lambda v: bool(v.get("orders")) and bool(v["orders"][0].get("venue_order_id"))
                     and bool(v["orders"][0].get("cancelable")),
                     timeout=20, interval=0.05)
    ack_observed = time.perf_counter_ns()
    orders = ack.get("orders") or []
    if not orders or not orders[0].get("venue_order_id"):
        raise AssertionError("BUY 10 ack missing venue_order_id: %r" % (ack,))
    row = orders[0]
    order_id, venue_order_id = row["id"], row["venue_order_id"]
    proof["t0_perf_ns"] = None

    def order_queries():
        return [item for item in _peer_rows(fixture.out)
                if isinstance(item.get("get"), str)
                and item["get"].startswith("/data/order/" + venue_order_id)
                and "result" in item]
    polls = poll_until(order_queries, bool, timeout=15, interval=0.02)
    if not polls:
        raise AssertionError("no baseline order poll for BUY %s" % venue_order_id)
    last_before = None
    deadline = time.monotonic() + max(8.0, args.poll_ms / 1000.0 * 2 + 5)
    while time.monotonic() < deadline:
        polls = order_queries()
        latest = max(polls, key=_request_end)
        last_before = latest
        target = int(_request_end(latest)) + int(fraction * args.poll_ms * 1_000_000)
        now = time.perf_counter_ns()
        if now >= target:
            break
        time.sleep(min(0.01, (target - now) / 1e9))
    else:
        raise AssertionError("phase target timeout for open inventory probe")
    hint_events = [item.strip() for item in str(args.hint_events).split(",") if item.strip()]
    if hint_events == ["none"]:
        hint_events = []
    trigger = {"id": uuid.uuid4().hex, "actions": [{
        "action": "fill", "venue_order_id": venue_order_id, "shares": 6,
        "hint": bool(hint_events), "hint_events": hint_events,
        "hint_status": args.hint_status, "hint_delay_ms": args.hint_delay_ms,
        "rest_visible_after_ms": args.rest_visible_delay_ms,
        "receipt_visible_after_ms": args.receipt_visible_delay_ms,
        "balance_visible_after_ms": args.balance_visible_delay_ms,
    }]}
    trigger_written = time.perf_counter_ns()
    _atomic_write_json(fixture.out / "p1-control.json", trigger)

    def generated():
        return [item["p1_fill_generated"] for item in _peer_rows(fixture.out)
                if "p1_fill_generated" in item
                and item["p1_fill_generated"].get("venue_order_id") == venue_order_id
                and int(item["p1_fill_generated"].get("perf_ns", 0)) >= trigger_written - 1_000_000]
    generated_rows = poll_until(generated, bool, timeout=6, interval=0.005)
    if not generated_rows:
        raise AssertionError("fill trigger not observed")
    fill_info = generated_rows[0]
    t0 = int(fill_info["perf_ns"])
    proof["t0_perf_ns"] = t0
    fill_tx = fill_info["fills"][0]["tx"]
    trade_id = fill_info["fills"][0]["trade_id"]
    new_qty = int(fill_info["fills"][0]["shares"])
    expected_matched = int(fill_info.get("size_matched", new_qty))

    def applied_events():
        return [item for item in watcher.snapshot()
                if item["event_type"] == "FILL_APPLIED"
                and item.get("order_ref") == order_id
                and canonical(item.get("payload", {}).get("qty")) == canonical(new_qty)]
    timeout_s = max(7.0, args.poll_ms / 1000.0 * 3.0 + 3.0)
    applied = poll_until(applied_events, bool, timeout=timeout_s, interval=0.01)
    after_fill_observed = time.perf_counter_ns()
    if len(applied) != 1:
        raise AssertionError("expected one FILL_APPLIED for BUY, got %d" % len(applied))
    fill_event = applied[0]
    after_fill = poll_until(
        lambda: fixture.op("STATUS", key),
        lambda v: bool(v.get("orders"))
        and canonical(v["orders"][0].get("filled", "0")) == canonical(new_qty),
        timeout=6, interval=0.05)
    status_after_fill_observed = time.perf_counter_ns()
    after_fill_row = (after_fill.get("orders") or [row])[0]
    if after_fill_row.get("state") != "PARTIALLY_FILLED" or not after_fill_row.get("cancelable"):
        raise AssertionError("BUY is not partially filled/cancelable after fill: %r"
                             % (after_fill_row,))

    def root_terms():
        for item in watcher.snapshot():
            if (item["event_type"] == "PERSONAL_REQUEST_CHANGED"
                    and item["payload"].get("request") == "WAITING"
                    and (item["payload"].get("terms") or {}).get("request_id") == key):
                return copy.deepcopy(item["payload"]["terms"])
        return None
    root = poll_until(root_terms, bool, timeout=6, interval=0.01)
    if not root:
        raise AssertionError("BUY terms not observed in journal")
    asset = root["order"]["instrument"]
    proof.update({
        "asset": asset,
        "scope": {"collateral_units": 20_000_000, "allocation": "18",
                  "external_fixture": False,
                  "synthetic_bid": OPEN_SYNTHETIC_BID,
                  "synthetic_ask": OPEN_SYNTHETIC_ASK,
                  "sell_price": OPEN_SELL_PRICE, "buy_price": "0.5"},
        "buy": {"request_id": key, "terms": root, "order_id": order_id,
                "venue_order_id": venue_order_id,
                "client_order_id": row.get("client_order_id")},
        "fill": {"event": fill_event, "info": fill_info, "tx": fill_tx,
                 "trade_id": trade_id, "qty": new_qty},
        "after_fill_status": after_fill,
        "expected_peer_posts": 2, "expected_peer_cancels": 2,
    })
    proof["open_before"] = _open_cut(
        sampler, lambda item: open_buy_only_ready(item, asset, order_id, fill_event["sequence"]),
        t0, timeout=30, what="after-fill BUY-open")

    if case_id == "I7_OPEN":
        proof["oversell"] = _open_denied_sell(
            fixture, watcher, root,
            "inventory-open-sell7-%s-%d" % (lane, index), 7)
        proof["after_oversell"] = _open_latest(
            sampler, lambda item: open_buy_only_ready(item, asset, order_id, fill_event["sequence"]),
            proof["oversell"]["settled_ns"], timeout=2.0)

    sell_key = "inventory-open-sell6-%s-%d" % (lane, index)
    sell_terms = copy.deepcopy(root)
    sell_terms.update(request_id=sell_key,
                      deadline_ns=str(time.time_ns() + OPEN_ORDER_DEADLINE_NS))
    sell_terms["order"].update(side="SELL", price=OPEN_SELL_PRICE, quantity="6")
    sell = {"request_id": sell_key, "terms": sell_terms}
    sell["preview_started_ns"] = time.perf_counter_ns()
    sell["preview"] = fixture.op("PREVIEW", sell_key, terms=sell_terms)
    sell["preview_seen_ns"] = time.perf_counter_ns()
    proof["sell"] = sell
    if not sell["preview"].get("review_sha256"):
        raise AssertionError("SELL 6 preview missing review digest: %r" % (sell["preview"],))
    sell["submit_started_ns"] = time.perf_counter_ns()
    sell["submission"] = fixture.op("SUBMIT", sell_key, terms=sell_terms,
                                    review_sha256=sell["preview"]["review_sha256"])
    sell["submit_returned_ns"] = time.perf_counter_ns()
    sell_ack = poll_until(lambda: fixture.op("STATUS", sell_key),
                          lambda v: v.get("state") == "ACKED"
                                    or v.get("state") == "REJECTED"
                                    or "REJECTED" in [v.get(k) for k in ("state", "request", "admission")],
                          timeout=20, interval=0.05)
    sell["ack_status"] = sell_ack
    sell["ack_observed_ns"] = time.perf_counter_ns()
    if sell_ack.get("state") != "ACKED" or not sell_ack.get("orders"):
        raise AssertionError("SELL 6 while BUY is open was not ACKED: %r" % (sell_ack,))
    sale = sell_ack["orders"][0]
    sell.update(order_id=sale["id"], venue_order_id=sale["venue_order_id"],
                revision=sale["revision"], order_row=sale)

    def sell_install_event():
        found = [r for r in watcher.snapshot()
                 if r["event_type"] == "ORDER_INSTALLED"
                 and r["payload"].get("request_id") == sell_key]
        return found[0] if len(found) == 1 else None
    sell["install_event"] = poll_until(sell_install_event, bool, timeout=8, interval=0.01)
    if not sell["install_event"]:
        raise AssertionError("SELL 6 ORDER_INSTALLED not observed")
    proof["both_active"] = _open_cut(
        sampler,
        lambda item: open_both_active_ready(item, asset, order_id, sell["order_id"],
                                             sell["install_event"]["sequence"]),
        sell["submit_started_ns"], timeout=30, what="BUY4+SELL6 both active")
    sell["active_status"] = fixture.op("STATUS", sell_key)
    proof["buy_status_while_sell_active"] = fixture.op("STATUS", key)
    proof["account_both_active"] = _account_snapshot(fixture)

    if case_id == "I6_OPEN":
        proof["extra"] = _open_denied_sell(
            fixture, watcher, root,
            "inventory-open-extra6-%s-%d" % (lane, index), 6)
        proof["after_extra"] = _open_latest(
            sampler,
            lambda item: open_both_active_ready(item, asset, order_id, sell["order_id"],
                                                 sell["install_event"]["sequence"]),
            proof["extra"]["settled_ns"], timeout=2.0)

    sell["cancel_started_ns"] = time.perf_counter_ns()
    fixture.op("CANCEL", sell_key, order=sell["order_id"], order_revision=sell["revision"])
    sell["canceled_status"] = poll_until(
        lambda: fixture.op("STATUS", sell_key),
        lambda v: bool(v.get("orders"))
        and v["orders"][0].get("state") in ("CANCELED", "CANCELLED")
        and v.get("funds_reserved") is False,
        timeout=20, interval=0.05)
    sell["canceled_observed_ns"] = time.perf_counter_ns()
    sell["peer_cancels_at_settle"] = sum("cancel" in r for r in _peer_rows(fixture.out))

    def sell_terminal_event():
        found = [r for r in watcher.snapshot()
                 if r["event_type"] == "ORDER_TERMINAL"
                 and r.get("order_ref") == sell["order_id"]]
        return found[0] if len(found) == 1 else None
    sell["terminal_event"] = poll_until(sell_terminal_event, bool, timeout=10, interval=0.01)
    if not sell["terminal_event"]:
        raise AssertionError("SELL 6 terminal event not observed")
    proof["after_sell_cancel"] = _open_cut(
        sampler,
        lambda item: open_buy_only_ready(item, asset, order_id,
                                          sell["terminal_event"]["sequence"]),
        sell["cancel_started_ns"], timeout=30, what="SELL canceled / BUY still open")
    proof["buy_status_after_sell_cancel"] = fixture.op("STATUS", key)
    buy_cancel_row = (proof["buy_status_after_sell_cancel"].get("orders") or [{}])[0]
    buy_cancel_revision = buy_cancel_row.get("revision")
    buy_cancel = {"started_ns": time.perf_counter_ns(),
                  "order_revision": buy_cancel_revision}
    fixture.op("CANCEL", key, order=order_id, order_revision=buy_cancel_revision)
    buy_cancel["canceled_status"] = poll_until(
        lambda: fixture.op("STATUS", key),
        lambda v: bool(v.get("orders"))
        and v["orders"][0].get("state") in ("CANCELED", "CANCELLED", "FILLED", "EXPIRED"),
        timeout=20, interval=0.05)
    buy_cancel["canceled_observed_ns"] = time.perf_counter_ns()

    def buy_terminal_event():
        found = [r for r in watcher.snapshot()
                 if r["event_type"] == "ORDER_TERMINAL" and r.get("order_ref") == order_id]
        return found[0] if len(found) == 1 else None
    buy_cancel["terminal_event"] = poll_until(buy_terminal_event, bool, timeout=10, interval=0.01)
    proof["buy_cancel"] = buy_cancel
    if not buy_cancel["terminal_event"]:
        raise AssertionError("BUY terminal event not observed")
    proof["after"] = _inventory_cut(sampler, asset, buy_cancel["terminal_event"]["sequence"],
                                    buy_cancel["started_ns"], timeout=30)
    proof["final_buy_status"] = buy_cancel["canceled_status"]
    proof["timings"] = {
        "t0": t0,
        "open_before": proof["open_before"]["first_ns"],
        "sell_preview_started": sell["preview_started_ns"],
        "sell_preview_seen": sell["preview_seen_ns"],
        "sell_submit_started": sell["submit_started_ns"],
        "sell_submit_returned": sell["submit_returned_ns"],
        "sell_ack_observed": sell["ack_observed_ns"],
        "both_active": proof["both_active"]["first_ns"],
        "sell_cancel_started": sell["cancel_started_ns"],
        "sell_canceled_observed": sell["canceled_observed_ns"],
        "after_sell_cancel": proof["after_sell_cancel"]["first_ns"],
        "buy_cancel_started": buy_cancel["started_ns"],
        "buy_canceled_observed": buy_cancel["canceled_observed_ns"],
        "final": proof["after"]["first_ns"],
    }
    if proof.get("oversell"):
        proof["timings"].update(
            oversell_preview_seen=proof["oversell"]["preview_seen_ns"],
            oversell_rejected=proof["oversell"]["rejected_observed_ns"])
    if proof.get("extra"):
        proof["timings"].update(
            extra_preview_seen=proof["extra"]["preview_seen_ns"],
            extra_rejected=proof["extra"]["rejected_observed_ns"])
    rows_now = _peer_rows(fixture.out, strict=True)
    sell_post_row = _single(r for r in rows_now
                            if "post" in r and r.get("wire", {}).get("side") == "SELL")
    proof["peer_posts"] = sum("post" in r for r in rows_now)
    proof["peer_sell_posts"] = sum("post" in r and r.get("wire", {}).get("side") == "SELL"
                                   for r in rows_now)
    proof["peer_cancels"] = sum("cancel" in r for r in rows_now)
    proof["fill_count"] = sum("p1_fill_generated" in r for r in rows_now)
    if sell_post_row:
        proof["timings"]["sell_post_start"] = _request_start(sell_post_row)
        proof["timings"]["sell_post_end"] = _request_end(sell_post_row)
    final_row = (buy_cancel["canceled_status"].get("orders") or [{}])[0]
    return {
        "label": "%s:%s:%d" % (phase_name, lane, index),
        "phase": phase_name, "lane": lane, "index": index,
        "h1_requested": h1_requested, "h1_connected": False,
        "order_id": order_id, "venue_order_id": venue_order_id,
        "sell_order_id": sell["order_id"], "sell_venue_order_id": sell["venue_order_id"],
        "fill_tx": fill_tx, "trade_id": trade_id, "new_qty": new_qty,
        "t0_perf_ns": t0, "t0_wall_ns": fill_info.get("wall_ns"),
        "poll_ms": args.poll_ms,
        "submit_started_perf_ns": submit_started,
        "submit_returned_perf_ns": submit_returned,
        "ack_observed_perf_ns": ack_observed,
        "fill_applied_perf_ns": fill_event["observed_perf_ns"],
        "after_fill_observed_perf_ns": after_fill_observed,
        "status_after_fill_observed_perf_ns": status_after_fill_observed,
        "order_state_after_fill": after_fill_row.get("state"),
        "cancelable_after_fill": bool(after_fill_row.get("cancelable")),
        "funds_reserved_after_fill": after_fill.get("funds_reserved"),
        "final_state": final_row.get("state"),
        "funds_reserved_after_cancel": buy_cancel["canceled_status"].get("funds_reserved"),
        "cancelable_after_cancel": bool(final_row.get("cancelable")),
        "fill_applied_count": 1, "fill_events_all_count": 1, "fill_duplicate_count": 0,
        "order_filled_after": "6", "quantity_after": "10",
        "remaining_after": "4", "order_reposts": 0,
        "open_variant": True, "open_inventory": True,
        "verdict": "PASS", "classification": "open_remainder_probe",
        "evidence_ok": False, "failed_checks": [], "checks": {},
        "missing_fields": ["t_strategy", "t_inventory", "t_core_fill", "t_receipt_verified",
                           "t_worker_notification", "t_sellable"],
    }


def _open_status_row(status, order_id, venue_order_id, state, quantity, filled,
                     cancelable, reserved):
    try:
        rows = status.get("orders") or []
        if len(rows) != 1:
            return False
        row = rows[0]
        return (row.get("id") == order_id and row.get("venue_order_id") == venue_order_id
                and row.get("state") == state
                and _amount(row.get("quantity"), quantity) and _amount(row.get("filled"), filled)
                and bool(row.get("cancelable")) is cancelable
                and status.get("funds_reserved") is reserved)
    except (AttributeError, TypeError, ValueError):
        return False


def _open_decisions(journal, request_id):
    return [r["payload"] for r in journal
            if r["event_type"] == "PERSONAL_REQUEST_CHANGED"
            and (r["payload"].get("terms") or {}).get("request_id") == request_id]


def _open_denied_evidence(item, journal, expected_order_count, expected_reserved,
                          expected_order_ids, expected_posts, expected_attempts,
                          expected_cancels, label):
    """A preview+submit that must leave no POST, order, reserve or fill."""
    try:
        terms, preview = item["terms"], item["preview"]
        rid, qty = item["request_id"], terms["order"]["quantity"]
        decisions = _open_decisions(journal, rid)
        installs = [r for r in journal
                    if r["event_type"] == "ORDER_INSTALLED"
                    and r["payload"].get("request_id") == rid]
        resolution = item["resolution"]
        account = item.get("account_at_settle") or {}
        order_ids = {row.get("order_id") for row in account.get("orders") or []}
        return (not item.get("unexpected_ack")
                and terms["order"]["side"] == "SELL"
                and _amount(terms["order"]["price"], OPEN_SELL_PRICE)
                and _amount(terms["order"]["quantity"], qty)
                and terms["order"].get("quantity_kind") == "SHARES"
                and terms["order"].get("order_type") == "GTC"
                and preview.get("request_id") == rid
                and preview.get("review_sha256")
                and preview.get("allowed") is False
                and preview.get("reason") in INVENTORY_CODES
                and preview["readiness"].get("action_ready") is False
                and preview["readiness"].get("action_reason") == preview.get("reason")
                and preview["readiness"].get("action", {}).get("side") == "SELL"
                and "REJECTED" in [resolution.get(k) for k in ("state", "request", "admission")]
                and resolution.get("funds_reserved") is False
                and not resolution.get("orders")
                and resolution.get("reason") in INVENTORY_CODES
                and [d.get("request") for d in decisions] == ["WAITING", "REJECTED"]
                and all(d.get("terms") == terms for d in decisions)
                and decisions[-1].get("rejection", {}).get("code") == resolution.get("reason")
                and not installs
                and item.get("peer_posts_at_settle") == expected_posts
                and item.get("peer_post_attempts_at_settle") == expected_attempts
                and item.get("peer_cancels_at_settle") == expected_cancels
                and account.get("order_count") == expected_order_count
                and _open_reserved_ok({"reserved": account.get("reserved") or []},
                                      expected_reserved)
                and order_ids == set(expected_order_ids)
                and item["submit_started_ns"] <= item["submit_returned_ns"]
                <= item["rejected_observed_ns"])
    except (KeyError, TypeError, ValueError, AttributeError, IndexError):
        return False


def open_inventory_checks(case_id, sample, proof, rows, journal, trace):
    """Distinct round-3 checks.  Old I6/I7 check names and semantics are untouched."""
    checks = {}
    def require(name, ok):
        checks[name] = bool(ok)
    try:
        if proof.get("error"):
            require("probe_complete", False)
        asset = proof["asset"]
        buy, sell = proof["buy"], proof["sell"]
        buy_oid, buy_venue = buy["order_id"], buy["venue_order_id"]
        sell_oid, sell_venue = sell["order_id"], sell["venue_order_id"]
        fill = proof["fill"]["event"]
        fill_seq = fill["sequence"]
        open_before, both_active = proof["open_before"], proof["both_active"]
        after_sell_cancel, after = proof["after_sell_cancel"], proof["after"]
        buy_cancel = proof["buy_cancel"]
        buy_terminal = buy_cancel["terminal_event"]
        sell_terminal = sell["terminal_event"]
        timeline = trace.get("transitions") or []

        # ---- sampler timeline and no external/private mislabeling
        stage_cuts = [open_before, both_active, after_sell_cancel, after]
        require("timeline", trace.get("stopped") is True and trace.get("error") is None
                and bool(timeline)
                and trace.get("reads") == sum(r["repeats"] for r in timeline)
                and timeline[0]["first_ns"] < sample["t0_perf_ns"]
                and all(a["last_ns"] < b["first_ns"] for a, b in zip(timeline, timeline[1:]))
                and all(any(r["first_ns"] == cut["first_ns"] and r["view"] == cut["view"]
                            for r in timeline) for cut in stage_cuts)
                and stage_cuts[0]["first_ns"] < stage_cuts[1]["first_ns"]
                < stage_cuts[2]["first_ns"] < stage_cuts[3]["first_ns"])
        require("own_not_external", all(
            r["view"]["resource"] is None
            or (r["view"]["resource"]["external_count"] == 0
                and r["view"]["resource"]["external_holds"] == {}
                and r["view"]["resource"]["external_fee_bounds"] == {})
            for r in timeline))

        # ---- peer rows / exact POST, cancel, fill and attempt counts
        posts = [r for r in rows if "post" in r]
        attempts = [r for r in rows if "p1_post_attempt" in r]
        cancels = [r for r in rows if "cancel" in r]
        generated = [r["p1_fill_generated"] for r in rows if "p1_fill_generated" in r]
        buy_posts = [r for r in posts if r.get("wire", {}).get("side") == "BUY"]
        sell_posts = [r for r in posts if r.get("wire", {}).get("side") == "SELL"]
        buy_post = _single(buy_posts)
        sell_post = _single(sell_posts)
        require("peer_counts", len(posts) == 2 and len(attempts) == 2 and len(cancels) == 2
                and len(generated) == 1
                and [r.get("received_tif") for r in rows if "received_tif" in r] == ["GTC", "GTC"]
                and [_request_start(r) for r in attempts] == [_request_start(r) for r in posts]
                and [r["wire"]["side"] for r in posts] == ["BUY", "SELL"]
                and [r["post"]["id"] for r in posts] == [buy_venue, sell_venue]
                and [r["cancel"] for r in cancels] == [sell_venue, buy_venue]
                and not any("error" in r for r in rows))

        # ---- exact fill economics, once (principal 3.00 / fee 0.12)
        fills = [r for r in journal if r["event_type"] == "FILL_APPLIED"]
        fill_ok = len(fills) == 1 and len(generated) == 1
        if fill_ok:
            fp = fills[0]["payload"]
            report, settle = fp["report"], fp["settlement"]
            g = generated[0]
            fill_ok = (fills[0]["order_ref"] == buy_oid
                       and _amount(fp["qty"], 6) and _amount(fp["price"], "0.5")
                       and _amount(fp["fee"], "0.12")
                       and report["kind"] == "PARTIALLY_FILLED"
                       and _amount(report["qty"], 6) and _amount(report["fee"], "0.12")
                       and _amount(report["gross_quote"], 3) and report["fee_asset"] == "pUSD"
                       and _amount(settle["cost_basis"], 3)
                       and _amount(settle["released_reservation"], 0)
                       and _amount(settle["fee"], "0.12")
                       and g.get("venue_order_id") == buy_venue
                       and g.get("size_matched") == 6
                       and len(g.get("fills") or []) == 1
                       and _amount(g["fills"][0]["shares"], 6)
                       and int(g["fills"][0]["principal"]) == 3_000_000
                       and int(g["fills"][0]["fee"]) == 120_000
                       and g["fills"][0]["tx"] == sample["fill_tx"]
                       and g["fills"][0]["trade_id"] == sample["trade_id"])
        require("fill_once_economics", fill_ok)

        # ---- original BUY identity and 4 remaining resting with 2.38 reserved
        j_installed = [r for r in journal if r["event_type"] == "ORDER_INSTALLED"]
        buy_install = _single(r for r in j_installed
                              if r["payload"].get("request_id") == buy["request_id"])
        sell_install = _single(r for r in j_installed
                               if r["payload"].get("request_id") == sell["request_id"])
        j_ack = [r for r in journal if r["event_type"] == "ORDER_ACKNOWLEDGED"]
        buy_ack = _single(r for r in j_ack if r.get("order_ref") == buy_oid)
        sell_ack_j = _single(r for r in j_ack if r.get("order_ref") == sell_oid)
        j_term = [r for r in journal if r["event_type"] == "ORDER_TERMINAL"]
        buy_term_j = _single(r for r in j_term if r.get("order_ref") == buy_oid)
        sell_term_j = _single(r for r in j_term if r.get("order_ref") == sell_oid)
        buy_queries = [r for r in rows if isinstance(r.get("get"), str)
                       and r["get"] == "/data/order/" + buy_venue
                       and "result" in r and _request_start(r) >= sample["t0_perf_ns"]
                       and _request_end(r) <= sell["cancel_started_ns"]]
        buy_query_after_fill = [r for r in buy_queries
                                if _amount(r["result"].get("size_matched"), 6)]
        require("buy_original_identity",
                buy_install and sell_install
                and buy_install["payload"].get("order_id") == buy_oid
                and buy_install["payload"].get("side") == "BUY"
                and _amount(buy_install["payload"].get("qty"), 10)
                and _amount(buy_install["payload"].get("price"), "0.5")
                and _amount(buy_install["payload"].get("reserved_cash"), "5.5")
                and buy_ack and buy_ack["payload"].get("venue_order_id") == buy_venue
                and buy_ack["payload"].get("state") == "ACKED"
                and buy_post and buy_post["post"]["id"] == buy_venue
                and buy_post["wire"]["metadata"] == "0x" + buy_oid
                and buy_post["wire"]["makerAmount"] == "5000000"
                and buy_post["wire"]["takerAmount"] == "10000000"
                and buy_post["post"].get("full_shares") == 10
                and _amount(buy_post["post"].get("original_price"), "0.5")
                and buy_oid != sell_oid and buy_venue != sell_venue
                and _open_status_row(proof["after_fill_status"], buy_oid, buy_venue,
                                     "PARTIALLY_FILLED", 10, 6, True, True)
                and _open_status_row(proof["buy_status_while_sell_active"], buy_oid, buy_venue,
                                     "PARTIALLY_FILLED", 10, 6, True, True)
                and _open_status_row(proof["buy_status_after_sell_cancel"], buy_oid, buy_venue,
                                     "PARTIALLY_FILLED", 10, 6, True, True)
                and buy_query_after_fill
                and all(r["result"].get("original_size") == "10"
                        and r["result"].get("side") == "BUY"
                        and r["result"].get("status") == "LIVE"
                        for r in buy_query_after_fill))
        require("buy_open_after_fill",
                open_buy_only_ready(open_before, asset, buy_oid, fill_seq)
                and _open_reserved_ok(open_before["view"], {"pUSD": "2.38"})
                and _amount(_open_order(open_before["view"], buy_oid)["installed_qty"], 6)
                and open_before["view"]["watch"]["coverage"]["open_orders"] == 1)

        # ---- actual personal SELL 6 preview + submit while BUY is open
        st = sell["terms"]
        preview = sell["preview"]
        preview_seq = preview.get("observation_sequence")
        require("sell_terms_preview",
                st["request_id"] == sell["request_id"]
                and st["account_scope"] == open_before["view"]["account"]
                and st["order"]["side"] == "SELL"
                and _amount(st["order"]["quantity"], 6)
                and _amount(st["order"]["price"], OPEN_SELL_PRICE)
                and st["order"].get("quantity_kind") == "SHARES"
                and st["order"].get("order_type") == "GTC"
                and (st["order"].get("market_spec") or {}).get("asset_id") == "512"
                and preview.get("request_id") == sell["request_id"]
                and preview.get("review_sha256")
                and preview.get("allowed") is True and preview.get("reason") is None
                and preview["readiness"].get("action_ready") is True
                and preview["readiness"].get("action_reason") is None
                and preview["readiness"].get("action") == dict(
                    side="SELL", instrument=asset, product="PREDICTION_CLAIM")
                and preview.get("observation_generation") == open_before["view"]["auth_generation"]
                and preview.get("observation_epoch") == open_before["view"]["epoch"]
                and isinstance(preview_seq, int) and fill_seq <= preview_seq
                and open_before["first_ns"] <= sell["preview_started_ns"]
                <= sell["preview_seen_ns"] <= sell["submit_started_ns"]
                <= sell["submit_returned_ns"])
        peer_sell_post_ok = bool(sell_post)
        if peer_sell_post_ok:
            post, wire = sell_post["post"], sell_post["wire"]
            peer_sell_post_ok = (
                post.get("id") == sell_venue and post.get("sale") is True
                and post.get("resting") is True
                and post.get("shares") == post.get("principal") == post.get("fee") == 0
                and post.get("full_shares") == 6 and post.get("full_principal") == 3_300_000
                and _amount(post.get("original_price"), OPEN_SELL_PRICE)
                and wire.get("metadata") == "0x" + sell_oid
                and wire.get("side") == "SELL" and wire.get("tokenId") == "512"
                and wire.get("makerAmount") == OPEN_SELL_WIRE_MAKER
                and wire.get("takerAmount") == OPEN_SELL_WIRE_TAKER
                and wire.get("maker") == buy_post["wire"]["maker"]
                and sell["submit_started_ns"] <= _request_start(sell_post)
                <= _request_end(sell_post) <= sell["ack_observed_ns"])
        require("sell_peer_post", peer_sell_post_ok)

        require("sell_ack_install",
                _open_status_row(sell["ack_status"], sell_oid, sell_venue, "ACKED", 6, 0,
                                 True, True)
                and sell_install and sell_install["payload"].get("order_id") == sell_oid
                and sell_install["payload"].get("side") == "SELL"
                and _amount(sell_install["payload"].get("qty"), 6)
                and _amount(sell_install["payload"].get("price"), OPEN_SELL_PRICE)
                and _amount(sell_install["payload"].get("reserved_qty"), 6)
                and _amount(sell_install["payload"].get("reserved_cash"), 0)
                and sell_install["payload"].get("request_id") == sell["request_id"]
                and sell_ack_j and sell_ack_j["payload"].get("venue_order_id") == sell_venue
                and sell_ack_j["payload"].get("state") == "ACKED")

        # ---- BUY4 and SELL6 active simultaneously, with the same reservations
        acct_both = proof.get("account_both_active") or {}
        acct_both_ids = {row.get("order_id") for row in acct_both.get("orders") or []}
        require("both_active",
                open_both_active_ready(both_active, asset, buy_oid, sell_oid,
                                       sell["install_event"]["sequence"])
                and acct_both.get("order_count") == 2
                and _open_reserved_ok({"reserved": acct_both.get("reserved") or []},
                                      {"pUSD": "2.38", asset: "6"})
                and acct_both_ids == {buy_oid, sell_oid}
                and _open_status_row(proof["buy_status_while_sell_active"], buy_oid, buy_venue,
                                     "PARTIALLY_FILLED", 10, 6, True, True)
                and _open_status_row(sell["active_status"], sell_oid, sell_venue, "ACKED", 6, 0,
                                     True, True)
                and _open_order(both_active["view"], buy_oid)["installed_qty"] == "6"
                and _amount(_open_order(both_active["view"], sell_oid)["reserved_qty"], 6))

        # ---- BUY's 2.38 pUSD reservation is unchanged throughout
        require("buy_reserve_unchanged",
                _open_reserved_ok(open_before["view"], {"pUSD": "2.38"})
                and _open_reserved_ok(both_active["view"], {"pUSD": "2.38", asset: "6"})
                and _open_reserved_ok(after_sell_cancel["view"], {"pUSD": "2.38"})
                and all(_amount(_open_order(cut["view"], buy_oid)["reserved_cash"], "2.38")
                        for cut in (open_before, both_active, after_sell_cancel))
                and all(_amount(cut["view"]["resource"]["owner_free"]["desk-tickets"]["pUSD"], "12.5")
                        for cut in (open_before, both_active, after_sell_cancel))
                and all(_amount(cut["view"]["resource"]["ceilings"]["desk-tickets"]["pUSD"], "12.5")
                        for cut in (open_before, both_active, after_sell_cancel)))

        # ---- second SELL6 (I6_OPEN) after the reservation is denied
        if case_id == "I6_OPEN":
            extra = proof.get("extra") or {}
            require("extra_sell6_denied",
                    _open_denied_evidence(
                        extra, journal, 2, {"pUSD": "2.38", asset: "6"},
                        [buy_oid, sell_oid], 2, 2, 0, "extra")
                    and both_active["first_ns"] <= extra["preview_started_ns"]
                    <= extra["preview_seen_ns"] <= extra["submit_started_ns"]
                    <= extra["submit_returned_ns"] <= extra["rejected_observed_ns"]
                    <= sell["cancel_started_ns"]
                    and (proof.get("after_extra") is None
                         or open_both_active_ready(
                             proof["after_extra"], asset, buy_oid, sell_oid,
                             sell["install_event"]["sequence"])))

        # ---- SELL7 before any reservation (I7_OPEN) is denied at the boundary
        if case_id == "I7_OPEN":
            over = proof.get("oversell") or {}
            require("sell7_denied_clean",
                    over.get("terms", {}).get("order", {}).get("quantity") == "7"
                    and _open_denied_evidence(
                        over, journal, 1, {"pUSD": "2.38"}, [buy_oid], 1, 1, 0, "sell7")
                    and open_before["first_ns"] <= over["preview_started_ns"]
                    <= over["preview_seen_ns"] <= over["submit_started_ns"]
                    <= over["submit_returned_ns"] <= over["rejected_observed_ns"]
                    <= sell["preview_started_ns"]
                    and (proof.get("after_oversell") is None
                         or open_buy_only_ready(proof["after_oversell"], asset, buy_oid, fill_seq)))

        # ---- SELL transport + cancel, then 6 shares usable while BUY still rests
        transport = [r for r in journal if r["event_type"] == "TRANSPORT_INSTALLED"]
        sell_tx = [r for r in transport if r.get("order_ref") == sell_oid]
        buy_tx = [r for r in transport if r.get("order_ref") == buy_oid]
        sell_kinds = [r["payload"].get("kind") for r in sell_tx]
        buy_kinds = [r["payload"].get("kind") for r in buy_tx]
        require("sell_journal_cancel",
                sell_kinds == ["WRITER_STARTED", "HANDED_OFF",
                               "CANCEL_WRITER_STARTED", "CANCEL_HANDED_OFF"]
                and [r["sequence"] for r in sell_tx] == sorted(r["sequence"] for r in sell_tx)
                and sell_install["sequence"] < sell_tx[0]["sequence"]
                and sell_tx[0]["sequence"] < sell_ack_j["sequence"] < sell_tx[2]["sequence"]
                and sell_tx[3]["sequence"] < sell_term_j["sequence"]
                and _open_status_row(sell["canceled_status"], sell_oid, sell_venue,
                                     "CANCELED", 6, 0, False, False)
                and sell["canceled_status"].get("request_id") == sell["request_id"]
                and sell_term_j["payload"].get("state") == "CANCELED"
                and _amount(sell_term_j["payload"].get("filled_qty"), 0)
                and _amount(sell_term_j["payload"].get("released"), 6)
                and sell_term_j["payload"].get("report", {}).get("kind") == "CANCELED")
        sell_cancel_rows = [r for r in cancels if r.get("cancel") == sell_venue]
        require("after_sell_cancel",
                open_buy_only_ready(after_sell_cancel, asset, buy_oid, sell_terminal["sequence"])
                and _open_status_row(proof["buy_status_after_sell_cancel"], buy_oid, buy_venue,
                                     "PARTIALLY_FILLED", 10, 6, True, True)
                and len(sell_cancel_rows) == 1
                and sell["cancel_started_ns"] <= _request_start(sell_cancel_rows[0])
                <= _request_end(sell_cancel_rows[0]) <= sell["canceled_observed_ns"]
                and sell["peer_cancels_at_settle"] == 1
                and sell["cancel_started_ns"] <= after_sell_cancel["first_ns"]
                and after_sell_cancel["first_ns"] < buy_cancel["started_ns"]
                and _amount(after_sell_cancel["view"]["resource"]["owner_free"]
                            ["desk-tickets"][asset], 6)
                and _amount(after_sell_cancel["view"]["resource"]["ceilings"]
                            ["desk-tickets"][asset], 6))

        # ---- then cancel BUY: 2.38 released, final 16.88 / 14.88, 6 shares
        buy_cancel_rows = [r for r in cancels if r.get("cancel") == buy_venue]
        final_view = after["view"]
        require("buy_cancel_final",
                inventory_ready(final_view, asset, buy_terminal["sequence"])
                and _open_status_row(buy_cancel["canceled_status"], buy_oid, buy_venue,
                                     "CANCELED", 10, 6, False, False)
                and buy_term_j["payload"].get("state") == "CANCELED"
                and _amount(buy_term_j["payload"].get("filled_qty"), 6)
                and _amount(buy_term_j["payload"].get("released"), "2.38")
                and buy_term_j["payload"].get("report", {}).get("kind") == "CANCELED"
                and len(buy_cancel_rows) == 1
                and buy_cancel["started_ns"] <= _request_start(buy_cancel_rows[0])
                <= _request_end(buy_cancel_rows[0]) <= buy_cancel["canceled_observed_ns"]
                and buy_cancel["started_ns"] <= after["first_ns"]
                and buy_kinds == ["WRITER_STARTED", "HANDED_OFF",
                                  "CANCEL_WRITER_STARTED", "CANCEL_HANDED_OFF"]
                and buy_install["sequence"] < buy_tx[0]["sequence"]
                and buy_tx[1]["sequence"] < fill_seq < buy_tx[2]["sequence"]
                and buy_tx[3]["sequence"] < buy_term_j["sequence"]
                and sell_term_j["sequence"] < buy_tx[2]["sequence"] < buy_term_j["sequence"])

        require("final_balance_16_88_scope",
                proof.get("scope") == {"collateral_units": 20_000_000, "allocation": "18",
                                       "external_fixture": False,
                                       "synthetic_bid": OPEN_SYNTHETIC_BID,
                                       "synthetic_ask": OPEN_SYNTHETIC_ASK,
                                       "sell_price": OPEN_SELL_PRICE, "buy_price": "0.5"}
                and _amount(final_view["resource"]["assets"]["pUSD"]["total"], "16.88")
                and _amount(final_view["resource"]["assets"]["pUSD"]["available"], "16.88")
                and _amount(final_view["resource"]["owner_free"]["desk-tickets"]["pUSD"], "14.88")
                and _amount(final_view["resource"]["ceilings"]["desk-tickets"]["pUSD"], "14.88")
                and _amount(final_view["resource"]["owner_free"]["desk-tickets"][asset], 6)
                and _amount(final_view["resource"]["ceilings"]["desk-tickets"][asset], 6)
                and final_view["positions"] == [{"asset": asset, "quantity": "6"}])

        # ---- journal envelope, approvals/rejections and strict event ordering
        def ev(kind, order_ref=None, request_id=None):
            found = [r for r in journal if r["event_type"] == kind
                     and (order_ref is None or r.get("order_ref") == order_ref)
                     and (request_id is None
                          or (r.get("payload") or {}).get("request_id") == request_id)]
            return found[0] if len(found) == 1 else None
        buy_wait = ev("PERSONAL_REQUEST_CHANGED", request_id=None)
        buy_dec = _open_decisions(journal, buy["request_id"])
        sell_dec = _open_decisions(journal, sell["request_id"])
        denied = proof.get("extra") if case_id == "I6_OPEN" else proof.get("oversell")
        denied_dec = _open_decisions(journal, denied["request_id"]) if denied else []
        require("journal_envelope",
                len(journal) == final_view["seq"]
                and [r["sequence"] for r in journal] == list(range(1, len(journal) + 1))
                and len({r["event"]["event_id"] for r in journal}) == len(journal)
                and all(r["event"]["payload"] == r["payload"]
                        and r["event"]["type"] == r["event_type"]
                        and r["event"]["sequence"] == r["sequence"]
                        and r["event"]["order_ref"] == r["order_ref"] for r in journal)
                and journal[-1]["event"]["event_id"] == final_view["journal"]["durable_digest"]
                and [d.get("request") for d in buy_dec] == ["WAITING", "ADMITTED"]
                and all(d.get("terms") == buy["terms"] for d in buy_dec)
                and [d.get("request") for d in sell_dec] == ["WAITING", "ADMITTED"]
                and all(d.get("terms") == sell["terms"] for d in sell_dec)
                and [d.get("request") for d in denied_dec] == ["WAITING", "REJECTED"]
                and all(d.get("terms") == denied["terms"] for d in denied_dec)
                and sum(r["event_type"] == "FILL_APPLIED" for r in journal) == 1
                and sum(r["event_type"] == "ORDER_INSTALLED" for r in journal) == 2
                and sum(r["event_type"] == "ORDER_ACKNOWLEDGED" for r in journal) == 2
                and sum(r["event_type"] == "ORDER_TERMINAL" for r in journal) == 2
                and sum(r["event_type"] == "TRANSPORT_INSTALLED" for r in journal) == 8
                and {r["payload"].get("request_id") for r in j_installed}
                == {buy["request_id"], sell["request_id"]}
                and journal[-1]["event_type"] == "ORDER_TERMINAL"
                and journal[-1]["order_ref"] == buy_oid)
        # Ordering: fill < SELL lifecycle < SELL cancel < BUY cancel < BUY terminal.
        seq_of = lambda rows_, kind: next((r["sequence"] for r in rows_
                                           if r["event_type"] == kind), None)
        denied_wait = next((d.get("sequence") for d in denied_dec if d.get("request") == "WAITING"), None)
        denied_reject = next((d.get("sequence") for d in denied_dec if d.get("request") == "REJECTED"), None)
        sell_wait = next((d.get("sequence") for d in sell_dec if d.get("request") == "WAITING"), None)
        sell_admit = next((d.get("sequence") for d in sell_dec if d.get("request") == "ADMITTED"), None)
        if case_id == "I6_OPEN":
            order_ok = (fill_seq < sell_install["sequence"] < sell_ack_j["sequence"]
                        < denied_wait < denied_reject
                        < sell_tx[2]["sequence"] < sell_term_j["sequence"]
                        < buy_tx[2]["sequence"] < buy_term_j["sequence"])
        else:
            order_ok = (fill_seq < denied_wait < denied_reject
                        < sell_wait < sell_admit < sell_install["sequence"]
                        < sell_ack_j["sequence"] < sell_tx[2]["sequence"]
                        < sell_term_j["sequence"] < buy_tx[2]["sequence"]
                        < buy_term_j["sequence"])
        require("order_sequence", order_ok and sell_wait < sell_admit)

        # ---- wall-cross-checks: all external timestamps in causal order
        extra = proof.get("extra") or {}
        over = proof.get("oversell") or {}
        timing_ok = (sample["t0_perf_ns"] <= open_before["first_ns"]
                     <= sell["preview_started_ns"] <= sell["preview_seen_ns"]
                     <= sell["submit_started_ns"] <= sell["submit_returned_ns"]
                     <= _request_start(sell_post) <= _request_end(sell_post)
                     <= sell["ack_observed_ns"]
                     and sell["submit_started_ns"] <= both_active["first_ns"])
        if case_id == "I6_OPEN":
            timing_ok = (timing_ok
                         and both_active["first_ns"] <= extra["preview_started_ns"]
                         <= extra["preview_seen_ns"] <= extra["submit_started_ns"]
                         <= extra["submit_returned_ns"] <= extra["rejected_observed_ns"]
                         <= sell["cancel_started_ns"])
        else:
            timing_ok = (timing_ok
                         and open_before["first_ns"] <= over["preview_started_ns"]
                         <= over["preview_seen_ns"] <= over["submit_started_ns"]
                         <= over["submit_returned_ns"] <= over["rejected_observed_ns"]
                         <= sell["preview_started_ns"])
        timing_ok = (timing_ok and sell["cancel_started_ns"] <= after_sell_cancel["first_ns"]
                     < buy_cancel["started_ns"] <= after["first_ns"]
                     and _request_start(buy_cancel_rows[0]) >= buy_cancel["started_ns"])
        require("timing_order", timing_ok)
    except (KeyError, ValueError, TypeError, IndexError, AttributeError, ArithmeticError):
        require("complete", False)
    return checks


def _open_timing_fields(sample, proof):
    """Attach distinct round-3 timings/identities to the sample + timings.csv."""
    t0 = proof.get("t0_perf_ns")
    if not t0:
        return
    buy, sell = proof.get("buy") or {}, proof.get("sell") or {}
    timings = proof.get("timings") or {}
    sample.update({
        "open_variant": "open_remainder",
        "open_buy_order_id": buy.get("order_id"),
        "open_sell_order_id": sell.get("order_id"),
        "open_buy_venue_order_id": buy.get("venue_order_id"),
        "open_sell_venue_order_id": sell.get("venue_order_id"),
        "open_peer_posts": proof.get("peer_posts", ""),
        "open_peer_sell_posts": proof.get("peer_sell_posts", ""),
        "open_peer_cancels": proof.get("peer_cancels", ""),
        "open_fill_count": proof.get("fill_count", ""),
        "open_principal": "3", "open_fee": "0.12",
        "t_open_buy_open_rel_ms": _rel_ms(timings.get("open_before"), t0),
        "t_open_sell_preview_rel_ms": _rel_ms(timings.get("sell_preview_seen"), t0),
        "t_open_sell_submit_rel_ms": _rel_ms(timings.get("sell_submit_started"), t0),
        "t_open_sell_post_rel_ms": _rel_ms(timings.get("sell_post_end"), t0),
        "t_open_sell_ack_rel_ms": _rel_ms(timings.get("sell_ack_observed"), t0),
        "t_open_both_active_rel_ms": _rel_ms(timings.get("both_active"), t0),
        "t_open_oversell_preview_rel_ms": _rel_ms(timings.get("oversell_preview_seen"), t0),
        "t_open_oversell_rejected_rel_ms": _rel_ms(timings.get("oversell_rejected"), t0),
        "t_open_extra_preview_rel_ms": _rel_ms(timings.get("extra_preview_seen"), t0),
        "t_open_extra_rejected_rel_ms": _rel_ms(timings.get("extra_rejected"), t0),
        "t_open_sell_canceled_rel_ms": _rel_ms(timings.get("sell_canceled_observed"), t0),
        "t_open_inventory_restored_rel_ms": _rel_ms(timings.get("after_sell_cancel"), t0),
        "t_open_buy_canceled_rel_ms": _rel_ms(timings.get("buy_canceled_observed"), t0),
        "t_open_final_rel_ms": _rel_ms(timings.get("final"), t0),
    })


def run_prewake_case(context, case_id):
    args = context["args"]
    out = context["out"]
    live = _validate_live(context)
    proof_path = out / "proof" / (case_id + ".json")
    if not live["ok"]:
        payload = {"schema": "myrmeon-p1-prewake-proof/2", "case_id": case_id,
                   "status": "PENDING", "reason": live["reason"],
                   "mode": args.mode, "seed": args.seed, "samples": []}
        write_json(proof_path, payload)
        add_row(context, case_id, "prewake_probe",
                "GTC BUY 10 @0.50, new fill 6, still 4 resting; measure new-fill query vs poll due",
                "actually fetched new fill (order/trades/receipt) before baseline poll due; verified FillApplied 6; no duplicate/repost",
                "PENDING", {"reason": live["reason"]}, "proof/%s.json" % case_id)
        context["proofs"][case_id] = payload
        return

    accept, database, pg8000 = _live_modules()
    phases = parse_phases(args.phases)
    lanes = ["off", "on"] if args.mode == "paired" else ["on"]
    # Scratch (isolated PG cluster, tokens, synthetic credentials) stays outside
    # the deliverable output directory; it is deleted when the process exits.
    scratch_root = Path(tempfile.mkdtemp(prefix="myrmeon-p1-"))
    if getattr(args, "keep_scratch", False):
        context["kept_scratch"] = str(scratch_root)
    else:
        atexit.register(shutil.rmtree, scratch_root, ignore_errors=True)
    scratch = scratch_root / case_id
    scratch.mkdir(parents=True, exist_ok=True)
    all_lanes = []
    all_samples = []
    with database(scratch, args.pg_bin) as db:
        base_params = load_json(scratch / "test.json")["pg"]
        for phase_index, (phase_name, fraction) in enumerate(phases):
            order = list(lanes)
            # Alternate the off/on order by phase, offset by the seed.
            if len(order) == 2 and (phase_index + int(args.seed)) % 2:
                order.reverse()
            # A complete single-order trace isolates retries, orphans and final balances.
            for lane_index, lane in enumerate(order * args.samples):
                index = lane_index // len(order)
                safe_phase = phase_name.replace(".", "_")
                db_name = ("p1_%s_%s_%s_%s" % (context["run_id"], safe_phase, lane, index))[:60]
                cursor = db.cursor()
                cursor.execute('CREATE DATABASE "%s"' % db_name)
                lane_params = dict(base_params)
                lane_params["database"] = db_name
                lane_root = scratch / phase_name / ("%d-%s" % (lane_index, lane))
                lane_root.mkdir(parents=True, exist_ok=False)
                write_json(lane_root / "test.json", {"pg": lane_params})
                try:
                    lane_summary = run_prewake_lane(
                        context, case_id, phase_name, fraction, lane, lane_params, lane_root, index)
                except Exception as error:
                    raw_dir = _lane_dir(case_id, phase_name, lane, args.samples, index)
                    lane_summary = {
                        "case_id": case_id, "phase": phase_name, "phase_fraction": fraction,
                        "lane": lane, "h1_requested": lane == "on", "h1_connected": False,
                        "status": "FAIL", "error": repr(error), "samples": [],
                        "raw_dir": raw_dir,
                    }
                    write_json(out / raw_dir / "lane-summary.json", lane_summary)
                    write_json(out / raw_dir / "samples.json", [])
                lane_summary["index"] = index
                all_lanes.append(lane_summary)
                all_samples.extend(lane_summary.get("samples") or [])

    context.setdefault("prewake_lanes", []).extend(all_lanes)
    statuses = [lane.get("status") for lane in all_lanes]
    if any(status in ("FAIL", "OBSERVED_FAIL") for status in statuses):
        overall = "OBSERVED_FAIL"
    elif any(status == "PENDING" for status in statuses):
        overall = "PENDING"
    elif any(status == "OBSERVED_PASS" for status in statuses):
        overall = "OBSERVED_PASS"
    else:
        overall = "PENDING"
    proof = {
        "schema": "myrmeon-p1-prewake-proof/2",
        "case_id": case_id, "mode": args.mode, "seed": args.seed,
        "inventory_variant": ("open_remainder" if case_id in OPEN_INVENTORY_CASES
                              else ("post_cancel" if case_id in INVENTORY_CASES else None)),
        "phases": [{"name": name, "fraction": fraction} for name, fraction in phases],
        "poll_ms": args.poll_ms, "samples_per_lane": args.samples,
        "hint_events": [item for item in str(args.hint_events).split(",") if item.strip()],
        "hint_status": args.hint_status,
        "delays_ms": {"hint": args.hint_delay_ms, "rest": args.rest_visible_delay_ms,
                      "receipt": args.receipt_visible_delay_ms,
                      "balance": args.balance_visible_delay_ms},
        "status": overall, "lanes": all_lanes,
        "notes": [
            "P requires a matching receipt and finalized header before Journal visibility. Hints have no accounting authority.",
            "Off lane is a same-fixture pure-REST baseline (no private stream config). On lane enables venue.h1 with the loopback WSS URL and ca_der.",
            "t_strategy and t_inventory are not measured by this personal-line probe; integrated strategy acceptance is pending.",
            ("After the buy is canceled, attempt a separate SELL %d on this isolated personal lane. "
             "External observation times only. No strategy action." % INVENTORY_CASES[case_id]
             if case_id in INVENTORY_CASES else
             ("Round-3 open-remainder branch: the BUY stays live (4 remaining, original id and pUSD reserve) "
              "while a personal SELL 6 is actually submitted at non-crossing 0.55 against synthetic bid 0.45/ask 0.55. "
              "External observation times only. No strategy action."
              if case_id in OPEN_INVENTORY_CASES else
              "The probe stops the order after observing the partial fill; it does not claim a second-leg send.")),
        ],
    }
    write_json(proof_path, proof)
    context["proofs"][case_id] = {"status": overall, "lanes": len(all_lanes)}

    expected_text = ("on with hints: early query and Journal visibility before estimated due; fill 6, cancel 4, "
                     "no duplicate fill/repost; hint alone is insufficient")
    if case_id in INVENTORY_CASES:
        expected_text += ("; observe trusted sellable ceiling 6 after cancel; "
                          + ("sell 6 reaches peer once, cancel releases 6" if case_id == "I6"
                             else "sell 7 is inventory-rejected, zero extra POST attempts"))
    elif case_id == "I6_OPEN":
        expected_text += ("; BUY stays open with 4 remaining, original order id and 2.38 pUSD reserve; "
                          "submit a personal SELL 6 at non-crossing 0.55 (synthetic bid 0.45/ask 0.55); "
                          "exactly one accepted SELL POST with zero fills; BUY4 and SELL6 both active; "
                          "a second SELL 6 is denied after the sell reservation with zero POST/reserve; "
                          "cancel SELL restores 6 shares while BUY4/reserve 2.38 remain; "
                          "cancel BUY releases 2.38; final 16.88 pUSD total / 14.88 owner free")
    elif case_id == "I7_OPEN":
        expected_text += ("; BUY stays open with 4 remaining, original order id and 2.38 pUSD reserve; "
                          "before any sell reservation a SELL 7 is rejected at the inventory boundary with "
                          "zero POST/new reservation/order; the SELL 6 positive control is actually admitted, "
                          "posts once, is canceled leaving 6 shares; then cancel BUY releases 2.38; "
                          "final 16.88 pUSD total / 14.88 owner free")
    add_row(context, case_id, "prewake_probe",
            "GTC BUY 10 @0.50; peer generates new fill 6 at t0; poll_ms=%d; hint=%s/%s; rest_delay=%dms; receipt_delay=%dms"
            % (args.poll_ms, args.hint_events, args.hint_status,
               args.rest_visible_delay_ms, args.receipt_visible_delay_ms),
            expected_text, overall,
            {"mode": args.mode, "lanes": len(all_lanes), "samples": len(all_samples),
             "lane_statuses": [{"phase": l.get("phase"), "lane": l.get("lane"),
                                "status": l.get("status"), "h1_connected": l.get("h1_connected")}
                               for l in all_lanes]},
            "proof/%s.json" % case_id)
    for lane in all_lanes:
        add_row(context, case_id,
                _sample_variant(lane["phase"], lane["lane"], lane["index"]),
                "h1_requested=%s poll_ms=%d phase_fraction=%s"
                % (lane.get("h1_requested"), args.poll_ms, lane.get("phase_fraction")),
                expected_text, lane.get("status", "PENDING"),
                {"h1_connected": lane.get("h1_connected"),
                 "h1_error": lane.get("error"),
                 "h1_counters": lane.get("h1_counters"),
                 "h1_peer_errors": lane.get("h1_peer_errors"),
                 "samples": [{"verdict": s.get("verdict"),
                              "classification": s.get("classification"),
                              "early_wakeup": s.get("early_wakeup"),
                              "new_fill_query_before_due": s.get("new_fill_query_before_due"),
                              "first_new_fill_query_rel_ms": s.get("first_new_fill_query_rel_ms"),
                              "t_journal_fill_seen_rel_ms": s.get("t_journal_fill_seen_rel_ms"),
                              "fill_applied_count": s.get("fill_applied_count"),
                              "hint_frames_sent": s.get("hint_sent_count"),
                              "hint_skips": s.get("hint_skip_count"),
                              "remaining_after": s.get("remaining_after")}
                             for s in lane.get("samples") or []],
                 "raw_dir": lane.get("raw_dir")},
                (lane.get("raw_dir") or "proof") + "/samples.json")
    for sample in all_samples:
        context["timing_rows"].append(sample_timing_row(context, case_id, sample))


def _lane_dir(case, phase, lane, samples, index):
    return "raw/%s/%s/%s" % (case, phase, lane) + ("/%d" % index if samples > 1 else "")


def run_prewake_lane(context, case_id, phase_name, fraction, lane, lane_params, lane_root, index):
    accept, _, pg8000 = _live_modules()
    args = context["args"]
    out = context["out"]
    h1_requested = lane == "on"
    qty = ALL_INVENTORY_CASES.get(case_id)
    open_variant = case_id in OPEN_INVENTORY_CASES
    scenario = {"p1": {"wss": True}}
    if open_variant:
        # Keep the original BUY live: non-crossing SELL 6 at 0.55 against
        # synthetic depth bid 0.45 x 100 / ask 0.55 x 100.  Exact signed wire
        # amounts are 6.00 shares out / 3.30 pUSD in.
        scenario["p1"].update(inventory_probe=True, inventory_open=True,
                              inventory_sell_price=OPEN_SELL_PRICE)
        scenario["wire_amounts"] = [["5000000", "10000000"],
                                     ["6000000", "3300000"]]
        scenario["bid_price"] = OPEN_SYNTHETIC_BID
        scenario["ask_price"] = OPEN_SYNTHETIC_ASK
    elif qty:
        scenario["p1"]["inventory_probe"] = True
        scenario["wire_amounts"] = [["5000000", "10000000"], ["6000000", "3000000"]]
    inventory_proof, trace, sampler = {}, {}, None
    fixture = accept.Fixture(lane_root, args.bins, args.pg_bin,
                             scenario,
                             "%s %s %s" % (case_id, phase_name, lane)).build()
    if open_variant:
        # The reader's default exact-cut deadline is 5s, which would expire the
        # still-resting BUY while the SELL leg runs.  Extend only this test
        # reader's cut window; both reader and admitted orders stay synthetic.
        reader_path = fixture.out / "reader.json"
        reader_cfg = load_json(reader_path)
        reader_cfg.pop("market_policy", None)
        reader_cfg["cut_deadline_ns"] = int(OPEN_ORDER_DEADLINE_NS)
        reader_path.write_text(json.dumps(reader_cfg, indent=2), encoding="utf-8")
    secret_values = context.setdefault("secrets", set())
    for value in (fixture.keys or {}).values():
        if value:
            secret_values.add(str(value))
    initial_svc = load_json(fixture.out / "service.json")
    for key in ("token", "control_token"):
        if initial_svc.get(key):
            secret_values.add(str(initial_svc[key]))
    if lane_params.get("password"):
        secret_values.add(str(lane_params["password"]))
    lane_db = pg8000.connect(**lane_params)
    lane_db.autocommit = True
    peer_ready = load_json(fixture.out / "peer-ready.json")
    h1_cfg = None
    h1_setup_notes = []
    if h1_requested:
        if "wss" in peer_ready:
            port = int(str(peer_ready["wss"]).rsplit(":", 1)[1])
            h1_cfg = {
                "enabled": True, "url": "wss://localhost:%d/ws/user" % port,
                "ca_der": str(accept.TLS / "ca.der"),
                "ping_ms": 10000, "pong_timeout_ms": 5000, "connect_timeout_ms": 3000,
                "reconnect_ms": 200, "max_reconnect_ms": 2000, "queue": 256,
                "status_file": str(fixture.out / "h1.json"),
            }
        else:
            h1_setup_notes.append("peer-ready.json has no wss endpoint")
    svc = _configure_venue(fixture, h1_cfg, args.poll_ms,
                           order_deadline_ns=(OPEN_ORDER_DEADLINE_NS if open_variant else None))
    watcher = None
    journal_rows = []
    samples = []
    h1_connected = False
    error = None
    h1_final = None
    process_identity = {"ok": False, "observed": False, "error": "not captured"}
    try:
        fixture.start()
        fixture.await_watch()
        fixture.start_reader()
        launch = {}
        if getattr(fixture, "proc", None) is not None:
            launch["supervisor"] = fixture.proc.pid
        if getattr(fixture, "peer", None) is not None:
            launch["peer"] = fixture.peer.pid
        for reader in (getattr(fixture, "readers", None) or []):
            launch.setdefault("reader", reader.pid)
        process_identity = capture_process_identity(fixture.out, launch, context.get("bins") or {})
        if h1_requested:
            rows = poll_until(lambda: _peer_rows(fixture.out),
                              lambda value: any("wss_subscribe" in r for r in value),
                              timeout=3.5, interval=0.02)
            h1_connected = any("wss_subscribe" in r for r in rows)
        journal = accept.Journal(lane_db, fixture.out)
        watcher = JournalWatcher(journal)
        watcher.start()
        if qty:
            sampler = InventorySampler(fixture.out)
            sampler.start()
        key = "prewake-%s-%s-%d" % (phase_name, lane, index)
        if open_variant:
            inventory_proof["case_id"] = case_id
            try:
                sample = run_open_inventory_sample(
                    context, accept, fixture, journal, watcher, key, lane,
                    phase_name, fraction, index, sampler, inventory_proof)
            except Exception as exc:
                inventory_proof["error"] = repr(exc)
                sample = {"label": "%s:%s:%d" % (phase_name, lane, index),
                          "phase": phase_name, "lane": lane, "index": index,
                          "h1_requested": h1_requested, "h1_connected": h1_connected,
                          "verdict": "FAIL", "classification": "open_probe_exception",
                          "error": repr(exc), "t0_perf_ns": inventory_proof.get("t0_perf_ns"),
                          "open_variant": True, "open_inventory": True,
                          "missing_fields": ["t_strategy", "t_inventory", "t_core_fill",
                                             "t_receipt_verified", "t_worker_notification",
                                             "t_sellable"]}
            sample["h1_connected"] = bool(sample.get("h1_connected")) or h1_connected
        else:
            try:
                sample = run_prewake_sample(context, accept, fixture, journal, watcher,
                                            key, lane, phase_name, fraction, index,
                                            (sampler, inventory_proof) if qty == 6 else None)
            except Exception as exc:
                sample = {"label": "%s:%s:%d" % (phase_name, lane, index),
                          "phase": phase_name, "lane": lane, "index": index,
                          "h1_requested": h1_requested, "h1_connected": h1_connected,
                          "verdict": "FAIL", "classification": "probe_exception",
                          "error": repr(exc), "t0_perf_ns": None,
                          "missing_fields": ["t_strategy", "t_inventory", "t_core_fill", "t_receipt_verified", "t_worker_notification", "t_sellable"]}
        samples.append(sample)
        if qty and not open_variant and sample["verdict"] == "PASS":
            try:
                _inventory_branch(fixture, watcher, sampler, sample, inventory_proof, qty, timeout=25)
            except Exception as exc:
                inventory_proof["error"] = repr(exc)
                sample["verdict"] = "FAIL"
                sample["error"] = "inventory follow-up: " + repr(exc)
    except Exception as exc:
        error = repr(exc)
    finally:
        if sampler is not None:
            trace = sampler.finish()
        if watcher is not None:
            watcher.stop()
            journal_rows = watcher.snapshot()
        if (fixture.out / "h1.json").exists():
            try:
                h1_final = load_json(fixture.out / "h1.json")
            except Exception:
                h1_final = None
        shutdown_ns = time.perf_counter_ns()
        try:
            fixture.close()
        except Exception as exc:
            if qty:
                error = "fixture closure failed: " + repr(exc)
        if qty and watcher is not None:
            # Re-read the final durable stream after stopping the writer. The
            # sampler shares no connection with this read or JournalWatcher.
            if watcher.is_alive():
                error = "journal watcher did not stop"
            else:
                try:
                    settled = journal.events()
                    if settled != [{k: v for k, v in row.items()
                                    if k not in ("observed_perf_ns", "observed_wall_ns")} for row in journal_rows]:
                        error = "post-shutdown Journal differs from collected observations"
                except Exception as exc:
                    error = "post-shutdown journal read failed: " + repr(exc)
        try:
            lane_db.close()
        except Exception:
            pass

    raw_dir = _lane_dir(case_id, phase_name, lane, args.samples, index)
    for sample in samples:
        sample["evidence_path"] = raw_dir + "/samples.json"
    h1_connected = h1_connected or any(bool(sample.get("h1_connected")) for sample in samples)
    h1_counts = _h1_counters(h1_final)
    peer_clock_rows = _peer_rows(fixture.out, strict=True)
    h1_peer_errors = []
    for item in peer_clock_rows:
        if item.get("received_perf_ns", 0) >= shutdown_ns:
            continue
        for key in ("wss_tls_error", "wss_auth_failed", "wss_error", "wss_closed",
                    "p1_wss_send_error", "p1_wss_disconnect", "wss_invalid_json"):
            if key in item:
                h1_peer_errors.append({"kind": key, "detail": item[key]})
    offsets = [int(item["received_wall_ns"]) - int(item["received_perf_ns"])
               for item in peer_clock_rows
               if item.get("received_wall_ns") is not None and item.get("received_perf_ns") is not None]
    clock = {
        "basis": "time.perf_counter_ns (same-host QPC); cross-checked against peer wall/perf offset",
        "peer_rows_with_clock": len(offsets),
        "peer_wall_minus_perf_min_ms": round(min(offsets) / 1_000_000, 3) if offsets else None,
        "peer_wall_minus_perf_max_ms": round(max(offsets) / 1_000_000, 3) if offsets else None,
        "peer_wall_minus_perf_spread_ms": round((max(offsets) - min(offsets)) / 1_000_000, 3) if offsets else None,
    }
    if watcher is not None and (watcher.errors or watcher.is_alive()):
        error = "incomplete Journal observation"
    whole = 2 if (qty == 6 or open_variant) else 1
    if qty and len(samples) == 1:
        s = samples[0]
        if open_variant:
            checks = open_inventory_checks(case_id, s, inventory_proof,
                                           peer_clock_rows, journal_rows, trace)
            inventory_proof["checks"] = checks
            inventory_proof["variant"] = "open_remainder"
            if not checks or not all(checks.values()):
                s["verdict"] = "FAIL"
                s["evidence_ok"] = False
                s.setdefault("failed_checks", []).extend(
                    "open_inventory_" + k for k, ok in checks.items() if not ok)
            else:
                s["verdict"] = "PASS"
                s["evidence_ok"] = True
            s["open_inventory_checks"] = checks
            s["checks"] = checks
            _open_timing_fields(s, inventory_proof)
        else:
            checks = inventory_checks(qty, s, inventory_proof, peer_clock_rows, journal_rows, trace)
            inventory_proof["checks"] = checks
            if qty == 6:
                checks["partial_preview"] = partial_proven(
                    inventory_proof.get("partial", {}), trace, journal_rows, peer_clock_rows, s)
                if checks["partial_preview"]:
                    s["t_preview6_before_cancel_rel_ms"] = _rel_ms(
                        inventory_proof["partial"]["seen_ns"], s["t0_perf_ns"])
            if not checks or not all(checks.values()):
                s["verdict"] = "FAIL"
                s["evidence_ok"] = False
                s.setdefault("failed_checks", []).extend("inventory_" + k for k, ok in checks.items() if not ok)
            else:
                t0 = s["t0_perf_ns"]
                s.update(t_inventory_observed_rel_ms=_rel_ms(inventory_proof["before"]["first_ns"], t0),
                         t_preview6_observed_rel_ms=_rel_ms(inventory_proof.get("control_seen_ns", inventory_proof["preview_seen_ns"]), t0),
                         t_sell_preview_rel_ms=_rel_ms(inventory_proof["preview_seen_ns"], t0),
                         t_released_rel_ms=_rel_ms(inventory_proof["after"]["first_ns"], t0))
                if qty == 6:
                    sell = next(r for r in peer_clock_rows if r.get("wire", {}).get("side") == "SELL")
                    s["t_sell_post_rel_ms"] = _rel_ms(_request_end(sell), t0)
            s["inventory_checks"] = checks
    if (sum("post" in r for r in peer_clock_rows) != whole or
            sum("p1_post_attempt" in r for r in peer_clock_rows) != whole or
            sum("cancel" in r for r in peer_clock_rows) != whole or
            sum(r["event_type"] == "FILL_APPLIED" for r in journal_rows) != 1 or
            (lane != "on" and any(_private_traffic(r) for r in peer_clock_rows))):
        error = error or "unexpected whole-lane evidence cardinality or private traffic"
    if not process_identity.get("ok"):
        error = error or ("process identity not verified: missing=%s mismatched=%s unverified=%s error=%s"
                          % (process_identity.get("missing_roles"),
                             process_identity.get("mismatched_roles"),
                             process_identity.get("unverified_roles"),
                             process_identity.get("error")))
    if error is not None:
        lane_status = "FAIL"
    elif h1_peer_errors:
        lane_status = "FAIL"
        error = "h1 peer error(s): %s" % json.dumps(h1_peer_errors, sort_keys=True)
    elif any(s.get("verdict") == "FAIL" for s in samples):
        lane_status = "FAIL"
    elif h1_requested and not h1_connected:
        lane_status = "PENDING"
    elif any(s.get("verdict") == "PENDING" for s in samples):
        lane_status = "PENDING"
    elif len(samples) != 1 or samples[0].get("verdict") != "PASS":
        lane_status = "FAIL"
    else:
        lane_status = "OBSERVED_PASS"
    lane_summary = {
        "case_id": case_id, "phase": phase_name, "phase_fraction": fraction, "lane": lane,
        "inventory_variant": ("open_remainder" if open_variant
                              else ("post_cancel" if qty else None)),
        "h1_requested": h1_requested, "h1_connected": h1_connected,
        "h1_requests": {"events": [item for item in str(context["args"].hint_events).split(",") if item.strip()],
                        "status": context["args"].hint_status},
        "status": lane_status, "error": error, "setup_notes": h1_setup_notes,
        "poll_ms": context["args"].poll_ms, "samples": samples,
        "h1_counters": h1_counts, "raw_dir": raw_dir,
        "h1_peer_errors": h1_peer_errors,
        "clock": clock, "shutdown_requested_perf_ns": shutdown_ns, "index": index,
        "process_identity": process_identity,
        "journal_observation_errors": (watcher.errors if watcher is not None else []),
    }

    evidence = accept.Evidence(out)
    extra = {"lane-summary.json": lane_summary, "samples.json": samples,
             "peer-ready.json": peer_ready, "venue-config.json": svc.get("venue")}
    if qty:
        extra.update({"inventory-branch.json": inventory_proof, "inventory-trace.json": trace})
    if h1_final is not None:
        extra["h1.json"] = h1_final
    control_path = fixture.out / "p1-control.json"
    if control_path.exists():
        try:
            extra["p1-control.json"] = load_json(control_path)
        except Exception:
            pass
    try:
        evidence.snapshot(raw_dir[len("raw/"):], fixture, journal_events=journal_rows, extra=extra)
    except Exception as exc:
        lane_summary.setdefault("setup_notes", []).append("raw snapshot failed: %r" % (exc,))
        lane_summary["status"] = "FAIL"
    return lane_summary


def run_prewake_sample(context, accept, fixture, journal, watcher, key, lane, phase_name,
                       fraction, index, pending_preview=None):
    args = context["args"]
    h1_requested = lane == "on"
    pin = fixture.review(key, qty="10", price="0.5", fee_bps=1000, max_order="18")
    submit_started = time.perf_counter_ns()
    submission = fixture.op("SUBMIT", key, **pin)
    submit_returned = time.perf_counter_ns()
    ack = poll_until(lambda: fixture.op("STATUS", key),
                     lambda v: bool(v.get("orders")) and bool(v["orders"][0].get("venue_order_id"))
                     and bool(v["orders"][0].get("cancelable")),
                     timeout=20, interval=0.05)
    ack_observed = time.perf_counter_ns()
    orders = ack.get("orders") or []
    if not orders or not orders[0].get("venue_order_id"):
        return {"label": "%s:%s:%d" % (phase_name, lane, index), "phase": phase_name,
                "lane": lane, "index": index, "h1_requested": h1_requested,
                "h1_connected": False, "verdict": "FAIL",
                "classification": "no_ack_or_venue_order_id", "ack": ack,
                "t0_perf_ns": None, "fatal": True,
                "missing_fields": ["t_strategy", "t_inventory", "t_core_fill", "t_receipt_verified", "t_worker_notification", "t_sellable"]}
    row = orders[0]
    order_id = row["id"]
    venue_order_id = row["venue_order_id"]

    def order_queries():
        result = []
        for item in _peer_rows(fixture.out):
            path = item.get("get")
            if isinstance(path, str) and path.startswith("/data/order/" + venue_order_id) \
                    and "result" in item:
                result.append(item)
        return result

    polls = poll_until(order_queries, bool, timeout=15, interval=0.02)
    if not polls:
        return {"label": "%s:%s:%d" % (phase_name, lane, index), "phase": phase_name,
                "lane": lane, "index": index, "h1_requested": h1_requested,
                "h1_connected": False, "verdict": "FAIL",
                "classification": "no_baseline_order_poll", "order_id": order_id,
                "venue_order_id": venue_order_id, "t0_perf_ns": None, "fatal": True,
                "missing_fields": ["t_strategy", "t_inventory", "t_core_fill", "t_receipt_verified", "t_worker_notification", "t_sellable"]}
    # Trigger just after (fraction * poll interval) from the latest completed order poll.
    last_before = None
    target = None
    deadline = time.monotonic() + max(8.0, args.poll_ms / 1000.0 * 2 + 5)
    while time.monotonic() < deadline:
        polls = order_queries()
        latest = max(polls, key=_request_end)
        last_before = latest
        target = int(_request_end(latest)) + int(fraction * args.poll_ms * 1_000_000)
        now = time.perf_counter_ns()
        if now >= target:
            break
        time.sleep(min(0.01, (target - now) / 1e9))
    else:
        return {"label": "%s:%s:%d" % (phase_name, lane, index), "phase": phase_name,
                "lane": lane, "index": index, "h1_requested": h1_requested,
                "h1_connected": False, "verdict": "FAIL",
                "classification": "phase_target_timeout", "order_id": order_id,
                "venue_order_id": venue_order_id, "t0_perf_ns": None, "fatal": True,
                "missing_fields": ["t_strategy", "t_inventory", "t_core_fill", "t_receipt_verified", "t_worker_notification", "t_sellable"]}
    hint_events = [item.strip() for item in str(args.hint_events).split(",") if item.strip()]
    if hint_events == ["none"]:
        hint_events = []
    trigger = {"id": uuid.uuid4().hex, "actions": [{
        "action": "fill", "venue_order_id": venue_order_id, "shares": 6,
        "hint": bool(hint_events), "hint_events": hint_events,
        "hint_status": args.hint_status, "hint_delay_ms": args.hint_delay_ms,
        "rest_visible_after_ms": args.rest_visible_delay_ms,
        "receipt_visible_after_ms": args.receipt_visible_delay_ms,
        "balance_visible_after_ms": args.balance_visible_delay_ms,
    }]}
    trigger_written = time.perf_counter_ns()
    _atomic_write_json(fixture.out / "p1-control.json", trigger)

    def generated():
        return [item["p1_fill_generated"] for item in _peer_rows(fixture.out)
                if "p1_fill_generated" in item
                and item["p1_fill_generated"].get("venue_order_id") == venue_order_id
                and int(item["p1_fill_generated"].get("perf_ns", 0)) >= trigger_written - 1_000_000]

    generated_rows = poll_until(generated, bool, timeout=6, interval=0.005)
    if not generated_rows:
        return {"label": "%s:%s:%d" % (phase_name, lane, index), "phase": phase_name,
                "lane": lane, "index": index, "h1_requested": h1_requested,
                "h1_connected": False, "verdict": "FAIL",
                "classification": "fill_trigger_not_observed", "order_id": order_id,
                "venue_order_id": venue_order_id, "t0_perf_ns": None, "fatal": True,
                "missing_fields": ["t_strategy", "t_inventory", "t_core_fill", "t_receipt_verified", "t_worker_notification", "t_sellable"]}
    fill_info = generated_rows[0]
    t0 = int(fill_info["perf_ns"])
    fill_tx = fill_info["fills"][0]["tx"]
    trade_id = fill_info["fills"][0]["trade_id"]
    new_qty = int(fill_info["fills"][0]["shares"])
    expected_matched = int(fill_info.get("size_matched", new_qty))

    def applied_events():
        return [item for item in watcher.snapshot()
                if item["event_type"] == "FILL_APPLIED"
                and item.get("order_ref") == order_id
                and canonical(item.get("payload", {}).get("qty")) == canonical(new_qty)]

    timeout_s = max(7.0, args.poll_ms / 1000.0 * 3.0 + 3.0)
    applied = poll_until(applied_events, bool, timeout=timeout_s, interval=0.01)
    after_fill_observed = time.perf_counter_ns()
    after_fill = poll_until(
        lambda: fixture.op("STATUS", key),
        lambda v: bool(v.get("orders")) and canonical(v["orders"][0].get("filled", "0")) == canonical(new_qty),
        timeout=6, interval=0.05)
    status_after_fill_observed = time.perf_counter_ns()
    current = (after_fill.get("orders") or [row])[0]
    cancelable = bool(current.get("cancelable"))
    final = {}
    cancel_perf = None
    if pending_preview is not None and cancelable and len(applied) == 1:
        sampler, proof = pending_preview
        partial = proof["partial"] = {}
        try:
            observe_partial_sell(fixture, sampler, watcher, applied[0], partial)
        except Exception as exc:
            partial["error"] = repr(exc)
    if cancelable:
        try:
            fixture.op("CANCEL", key, order=current["id"], order_revision=current["revision"])
            final = poll_until(
                lambda: fixture.op("STATUS", key),
                lambda v: bool(v.get("orders")) and v["orders"][0].get("state")
                in ("CANCELED", "CANCELLED", "FILLED", "EXPIRED"),
                timeout=20, interval=0.05)
            cancel_perf = time.perf_counter_ns()
        except Exception as exc:
            final = {"error": repr(exc)}
    else:
        final = after_fill
    final_row = (final.get("orders") or [current])[0]

    # Let the peer flush the last log line and then analyze only this sample's window.
    time.sleep(0.05)
    def current_service():
        try:
            return load_json(fixture.out / "service-status.json")
        except (OSError, ValueError):
            return {}

    def service_settled(v):
        # A status read can expose seq N before the Journal durable prefix
        # catches up to N (the final balance checks require both). Wait for
        # the same coherent cut instead of sampling a transient status write.
        seq = v.get("seq", -1)
        return (seq >= final.get("journal_sequence", 0)
                and v.get("responsibilities", {}).get("order_count") == 0
                and v.get("journal_durable") == seq
                and (v.get("journal") or {}).get("durable_prefix") == seq)
    service = poll_until(current_service, service_settled, timeout=8)
    rows = _peer_rows(fixture.out, strict=True)
    journal_rows = watcher.snapshot()
    h1_status = None
    if (fixture.out / "h1.json").exists():
        try:
            h1_status = load_json(fixture.out / "h1.json")
        except Exception:
            h1_status = None
    analysis = analyze_prewake_sample(
        rows=rows, journal_rows=journal_rows, h1_status=h1_status, lane=lane,
        args=args, order_id=order_id, venue_order_id=venue_order_id, t0=t0,
        fill_info=fill_info, fill_tx=fill_tx, trade_id=trade_id,
        expected_matched=expected_matched, trigger_written=trigger_written,
        last_before=last_before, submit_started=submit_started,
        submit_returned=submit_returned, ack_observed=ack_observed,
        after_fill_observed=after_fill_observed,
        status_after_fill_observed=status_after_fill_observed,
        final=final, final_row=final_row, cancel_perf=cancel_perf,
        partial=after_fill, service=service)
    analysis.update({
        "label": "%s:%s:%d" % (phase_name, lane, index), "phase": phase_name,
        "lane": lane, "index": index, "h1_requested": h1_requested,
        "order_id": order_id, "venue_order_id": venue_order_id,
        "fill_tx": fill_tx, "trade_id": trade_id, "new_qty": new_qty,
        "order_state_after_fill": ((after_fill.get("orders") or [row])[0]).get("state"),
        "final_state": final_row.get("state"),
        "cancelable_after_fill": cancelable,
        "funds_reserved_after_fill": after_fill.get("funds_reserved"),
        "status_evidence": {"partial": _status_evidence(after_fill), "terminal": _status_evidence(final)},
        "service_evidence": _service_evidence(service),
    })
    return analysis


def analyze_prewake_sample(**inputs):
    """Malformed or incomplete evidence cannot become a positive observation."""
    try:
        return _analyze_prewake_sample(**inputs)
    except (KeyError, IndexError, ValueError, TypeError, AttributeError, ArithmeticError) as exc:
        return {"verdict": "FAIL", "classification": "invalid_evidence",
                "error": type(exc).__name__, "checks": {"parse_evidence": False},
                "failed_checks": ["parse_evidence"]}


def _analyze_prewake_sample(*, rows, journal_rows, h1_status, lane, args, order_id,
                           venue_order_id, t0, fill_info, fill_tx, trade_id,
                           expected_matched, trigger_written, last_before,
                           submit_started, submit_returned, ack_observed,
                           after_fill_observed, status_after_fill_observed,
                           final, final_row, cancel_perf, partial=None, service=None,
                           archived=False):
    h1_requested = lane == "on"
    hint_events_cfg = [item.strip() for item in str(args.hint_events).split(",") if item.strip()]
    hint_enabled = bool(hint_events_cfg) and hint_events_cfg != ["none"]

    checks, fp, terminal_seen = _journal_checks(journal_rows, order_id, venue_order_id, service or {})
    posts = [item for item in rows if "post" in item]
    post_row = _single(posts)
    post = post_row.get("post", {})
    wire = post_row.get("wire", {})
    maker = wire.get("maker", "")
    attempts = [r for r in rows if "p1_post_attempt" in r]
    checks["one_post"] = (len(posts) == 1 and post.get("id") == venue_order_id
                          and [r["received_tif"] for r in rows if "received_tif" in r] == ["GTC"]
                          and not any("error" in r for r in rows))
    checks["post_attempt"] = ((archived and not attempts) or
                              (len(attempts) == 1 and attempts[0]["p1_post_attempt"] is True and
                               _request_start(attempts[0]) == _request_start(post_row)))
    checks["signed_order_terms"] = (
        bool(maker) and post.get("metadata") == wire.get("metadata") == "0x" + order_id
        and post.get("asset") == wire.get("tokenId") == "512" and wire.get("side") == "BUY"
        and wire.get("makerAmount") == "5000000" and wire.get("takerAmount") == "10000000"
        and post.get("full_shares") == 10 and post.get("resting") is True
        and _amount(post.get("original_price"), "0.5"))
    generated = _single(r["p1_fill_generated"] for r in rows if "p1_fill_generated" in r)
    fact = _single(generated.get("fills", []))
    checks["peer_fill"] = (generated == fill_info and generated.get("perf_ns") == t0
        and generated.get("venue_order_id") == venue_order_id
        and generated.get("size_matched") == expected_matched == fact.get("shares") == 6
        and fact.get("tx") == fill_tx and fact.get("trade_id") == trade_id
        and trade_id == "trade-" + sha256_bytes(fill_tx.encode("ascii"))[:24]
        and fact.get("principal") == 3_000_000 and fact.get("fee") == 120_000)
    checks["peer_clock_order"] = all(
        0 < r.get("started_perf_ns", 0) <= r.get("received_perf_ns", 0) for r in rows
        if any(k in r for k in ("method", "post", "get", "cancel", "p1_post_attempt")))
    checks["strict_status_pair"] = (
        not archived and _status_matches(partial or {}, order_id, venue_order_id, True)
        and _status_matches(final, order_id, venue_order_id, False)
        and final["orders"][0] == final_row)
    if archived:
        # This compatibility route is never selectable from the live runner.
        checks.pop("strict_status_pair")

    def before_t0(item):
        return int(_request_end(item) or 0) < t0

    def after_t0(item):
        start = int(_request_start(item) or 0)
        return start >= t0 and start - t0 < 120_000_000_000

    order_queries_all = [item for item in rows
                         if isinstance(item.get("get"), str)
                         and item["get"] == "/data/order/" + venue_order_id
                         and "result" in item]
    orders_before = [item for item in order_queries_all if before_t0(item)]
    last_before = max(orders_before, key=_request_end, default=None)
    checks["baseline_order"] = (last_before is not None and _order_query_has_fill(last_before, 0)
        and all(r["result"].get("id") == venue_order_id and r["result"].get("asset_id") == post.get("asset")
                and r["result"].get("market") == post.get("condition")
                and r["result"].get("maker_address", "").lower() == maker.lower()
                for r in order_queries_all))
    baseline_due = None
    if last_before is not None:
        baseline_due = int(_request_end(last_before)) + int(args.poll_ms * 1_000_000)

    order_after = [item for item in order_queries_all if after_t0(item)]
    trades_after = [item for item in rows
                    if isinstance(item.get("get"), str)
                    and _trade_page(item, post, maker) and "result" in item
                    and after_t0(item)]
    receipts_after = [item for item in rows
                      if item.get("method") == "eth_getTransactionReceipt"
                      and (item.get("params") or [None])[0] == fill_tx
                      and after_t0(item)]

    order_new = [item for item in order_after if _order_query_has_fill(item, expected_matched)]
    trades_new = [item for item in trades_after if _trades_row_has_fill(
        item, fill_tx, trade_id, post, maker, archived)]
    receipt_new = [item for item in receipts_after if item.get("result") is not None]
    completed = []
    for receipt in receipt_new:
        if not fp or not post:
            continue
        checked = _receipt_chain(rows, receipt, post, maker, fill_tx, fp["native_trade_id"],
                                 fp["report"]["time"]["ticks_ns"], archived)
        if checked is not None:
            completed.append((checked, receipt))
    chain_end, evidence_receipt = min(completed, key=lambda pair: pair[0], default=(None, {}))
    checks["receipt_and_finality"] = chain_end is not None
    if not archived:
        # A fixed block number may not change header or balance during this scenario.
        cuts = {}
        consistent = True
        for r in rows:
            method = r.get("method")
            if method == "eth_getBlockByNumber" and r.get("result"):
                key = (method, r["result"]["number"])
                consistent &= r["params"][0] in ("finalized", "latest", key[1])
            elif method == "eth_call" and r["params"][1].startswith("0x"):
                key = (method, json.dumps(r["params"], sort_keys=True))
            else:
                continue
            consistent &= cuts.setdefault(key, r["result"]) == r["result"]
        checks["immutable_block_reads"] = consistent

    first_any = min((int(_request_start(item)) for item in (order_after + trades_new + receipts_after)),
                    default=None)
    first_order = min((int(_request_start(item)) for item in order_after), default=None)
    first_order_new = min((int(_request_start(item)) for item in order_new), default=None)
    first_trades_new = min((int(_request_start(item)) for item in trades_new), default=None)
    first_receipt_new = min((int(_request_start(item)) for item in receipt_new), default=None)
    new_candidates = []
    if first_order_new is not None:
        new_candidates.append((first_order_new, "order"))
    if first_trades_new is not None:
        new_candidates.append((first_trades_new, "trades"))
    if first_receipt_new is not None:
        new_candidates.append((first_receipt_new, "receipt"))
    if new_candidates:
        first_new, first_new_source = min(new_candidates, key=lambda value: value[0])
    else:
        first_new, first_new_source = None, "none"
    receipt_logged = _request_end(evidence_receipt)

    hint_sent_rows = []
    hint_skipped_rows = []
    for item in rows:
        if "p1_wss_hint_sent" in item:
            meta = item["p1_wss_hint_sent"]
            if meta.get("venue_order_id") == venue_order_id and int(meta.get("perf_ns", 0)) >= t0:
                hint_sent_rows.append(meta)
        if "p1_wss_hint_skipped" in item:
            meta = item["p1_wss_hint_skipped"]
            if meta.get("venue_order_id") == venue_order_id and int(meta.get("perf_ns", 0)) >= t0:
                hint_skipped_rows.append(meta)
    first_hint = min((int(meta["perf_ns"]) for meta in hint_sent_rows), default=None)
    opened = _single(r for r in rows if "wss_open" in r)
    sub = _single(r for r in rows if "wss_subscribe" in r)
    client = sub.get("wss_subscribe", {}).get("client")
    counts = _h1_counters(h1_status)
    h1_connected = bool(client and opened.get("wss_open", {}).get("client") == client
        and sub["wss_subscribe"]["type"] == "user"
        and sub["wss_subscribe"].get("markets") in (None, [], [post.get("condition")])
        and _request_end(opened) <= _request_end(sub) <= trigger_written <= t0
        and (counts.get("connected") is True or
             (not hint_enabled and (h1_status or {}).get("subscribed") is True))
        and counts.get("generation") == 1)
    if h1_requested:
        checks["private_channel"] = h1_connected and not any(
            any(k in r for k in ("wss_error", "wss_closed", "wss_tls_error", "wss_auth_failed",
                                 "p1_wss_disconnect", "p1_wss_send_error"))
            and (cancel_perf is None or _request_end(r) <= cancel_perf) for r in rows)
        if not archived:
            checks["clean_subscription"] = bool(h1_status and h1_status.get("subscribed") is True
                and all(h1_status.get(key) == 0 for key in
                        ("auth_rejections", "stream_gaps", "stream_dropped", "status_errors",
                         "connect_failures", "reconnects", "overflow")))
        checks["hints_delivered"] = (
            sorted(m["hint_event"] for m in hint_sent_rows) == sorted(hint_events_cfg if hint_enabled else [])
            and not hint_skipped_rows and all(
                m["clients"] == [client] and m["txs"] == [fill_tx] and m["hint_status"] == args.hint_status
                and m["event_type"] == m["hint_event"]
                and m["frame_id"] == (trade_id if m["hint_event"] == "trade" else venue_order_id)
                for m in hint_sent_rows)
            and (not hint_enabled or (counts.get("wakes", 0) > 0 and counts.get("dispatches", 0) > 0
                                      and h1_status.get("decoded", 0) >= len(hint_sent_rows)
                                      and h1_status.get("observations", 0) >= len(hint_sent_rows))))
    else:
        checks["private_channel"] = lane == "off" and not any(_private_traffic(r) for r in rows) and not h1_status
    post_perf = _request_start(post_row)
    order_reposts = max(0, len(posts) - 1)

    fill_events = [item for item in journal_rows
                   if item["event_type"] == "FILL_APPLIED"]
    new_fill_events = [item for item in fill_events
                       if canonical(item.get("payload", {}).get("qty")) == canonical(fill_info["fills"][0]["shares"])]
    fill_refs = [item.get("payload", {}).get("fill_ref") for item in fill_events]
    fill_duplicate_count = len(fill_events) - len(set(fill_refs))
    fill_applied_perf = (min(int(item["observed_perf_ns"]) for item in new_fill_events)
                         if new_fill_events else None)
    handoff_events = [item for item in journal_rows
                      if item["event_type"] == "TRANSPORT_INSTALLED"
                      and item.get("order_ref") == order_id
                      and (item.get("payload") or {}).get("kind") == "HANDED_OFF"]
    handoff_perf = (min(int(item["observed_perf_ns"]) for item in handoff_events)
                    if handoff_events else None)
    ack_events = [item for item in journal_rows
                  if item["event_type"] == "ORDER_ACKNOWLEDGED"
                  and item.get("order_ref") == order_id]
    ack_event_perf = (min(int(item["observed_perf_ns"]) for item in ack_events)
                      if ack_events else None)

    row = final_row or {}
    quantity = _dec(row.get("quantity", "0")) if row.get("quantity") is not None else D(0)
    filled = _dec(row.get("filled", "0")) if row.get("filled") is not None else D(0)
    remaining = quantity - filled
    final_state = row.get("state")

    early_margin_ns = max(50_000_000, min(250_000_000, int(args.poll_ms * 1_000_000 * 0.1)))
    early_wakeup = bool(first_any is not None and baseline_due is not None
                        and first_any < baseline_due - early_margin_ns)
    new_fill_query_before_due = bool(first_new is not None and baseline_due is not None
                                     and first_new < baseline_due - early_margin_ns)
    advance_ms = (round((baseline_due - first_any) / 1_000_000, 3)
                  if baseline_due is not None and first_any is not None else "")

    # A cumulative order quantity or a MATCHED frame cannot prove this fill.
    backed_by_trade = any(_request_end(r) <= _request_start(evidence_receipt)
                          for r in trades_new if evidence_receipt)
    backed_by_confirmed = any(
        m["hint_event"] == "trade" and m["hint_status"] == "CONFIRMED"
        and m["perf_ns"] <= _request_start(evidence_receipt) for m in hint_sent_rows if evidence_receipt)
    checks["receipt_source"] = backed_by_trade or backed_by_confirmed
    checks["receipt_log_consistency"] = (bool(evidence_receipt) and
        all(r["result"] == evidence_receipt["result"] for r in receipt_new))
    checks["fill_once"] = len(fill_events) == len(new_fill_events) == 1 and fill_duplicate_count == 0
    checks["final_state"] = quantity == 10 and filled == 6 and remaining == 4 and final_state == "CANCELED"
    checks["evidence_before_journal"] = (chain_end is not None and fill_applied_perf is not None
                                        and t0 <= chain_end <= fill_applied_perf)
    cancel = _single(r for r in rows if "cancel" in r)
    checks["cancel_after_fill"] = (cancel.get("cancel") == venue_order_id and terminal_seen is not None
        and fill_applied_perf is not None and fill_applied_perf <= _request_start(cancel)
        and _request_end(cancel) <= terminal_seen
        and any(_request_end(cancel) <= _request_start(r) and _request_end(r) <= terminal_seen
                and r["result"]["status"] == "CANCELED" for r in order_new))
    checks["observed_submit_ack"] = (post_perf is not None and ack_event_perf is not None
                                      and submit_started is not None and submit_returned is not None
                                      and submit_started <= submit_returned <= t0
                                      and submit_started <= post_perf <= ack_event_perf <= t0)
    if not archived:
        checks["status_observation_order"] = (fill_applied_perf is not None and bool(cancel) and
            fill_applied_perf <= after_fill_observed <= status_after_fill_observed
            <= _request_start(cancel) <= cancel_perf)
    evidence_ok = all(checks.values())
    journal_early = (baseline_due is not None and fill_applied_perf is not None
                     and fill_applied_perf < baseline_due)
    expect_advance = h1_requested and hint_enabled
    checks["early_resolution_if_requested"] = (not expect_advance or bool(
        early_wakeup and new_fill_query_before_due and journal_early
        and first_hint is not None and first_hint <= first_any))
    if not evidence_ok:
        classification = "invalid_evidence"
    elif not expect_advance:
        classification = "baseline_poll" if not h1_requested else "hint_disabled_rest_only"
    elif not checks["early_resolution_if_requested"]:
        classification = "early_wake_only" if early_wakeup else "no_early_query"
    else:
        classification = "early_journal_observation"
    # E08: the Journal event carries the runtime's own monotonic clock
    # (event.mono_time.ticks_ns).  Compare its offset against this driver's
    # QPC clock for every observed row; a stable spread validates the shared
    # time base.  Trigger/Journal-apply/peer-visibility are recorded separately;
    # sellable and worker notification are not emitted by this candidate and
    # stay blank + listed in missing_fields.
    mono_offsets = []
    for item in journal_rows:
        ticks = ((item.get("event") or {}).get("mono_time") or {}).get("ticks_ns")
        if isinstance(ticks, int) and item.get("observed_perf_ns") is not None:
            mono_offsets.append(int(item["observed_perf_ns"]) - ticks)
    event_mono_spread = (round((max(mono_offsets) - min(mono_offsets)) / 1_000_000, 3)
                         if len(mono_offsets) >= 2 else None)
    verdict = "FAIL" if not all(checks.values()) else ("ARCHIVE_ONLY" if archived else "PASS")
    return {
        "verdict": verdict, "classification": classification,
        "evidence_ok": evidence_ok, "journal_seen_before_estimated_due": journal_early,
        "failed_checks": sorted(k for k, v in checks.items() if not v),
        "archive_only": archived,
        "h1_requested": h1_requested, "h1_connected": h1_connected,
        "hint_enabled": hint_enabled, "hint_events": hint_events_cfg,
        "hint_status": args.hint_status,
        "t0_perf_ns": t0, "t0_wall_ns": fill_info.get("wall_ns"),
        "poll_ms": args.poll_ms, "phase_fraction": None,
        "last_order_query_before": last_before,
        "last_order_query_before_perf_ns": _request_end(last_before) if last_before else None,
        "last_order_query_before_rel_ms": _rel_ms(_request_end(last_before), t0) if last_before else "",
        "baseline_due_perf_ns": baseline_due,
        "baseline_next_poll_due_rel_ms": _rel_ms(baseline_due, t0),
        "first_any_query_perf_ns": first_any,
        "first_any_query_rel_ms": _rel_ms(first_any, t0),
        "first_order_query_after_t0_perf_ns": first_order,
        "first_order_query_after_t0_rel_ms": _rel_ms(first_order, t0),
        "first_new_fill_query_perf_ns": first_new,
        "first_new_fill_query_rel_ms": _rel_ms(first_new, t0),
        "first_new_fill_source": first_new_source,
        "first_order_new_fill_perf_ns": first_order_new,
        "first_order_new_fill_rel_ms": _rel_ms(first_order_new, t0),
        "first_trades_new_fill_perf_ns": first_trades_new,
        "first_trades_new_fill_rel_ms": _rel_ms(first_trades_new, t0),
        "first_receipt_new_fill_perf_ns": first_receipt_new,
        "first_receipt_new_fill_rel_ms": _rel_ms(first_receipt_new, t0),
        "peer_receipt_logged_perf_ns": receipt_logged,
        "t_peer_receipt_logged_rel_ms": _rel_ms(receipt_logged, t0),
        "t_peer_header_logged_rel_ms": _rel_ms(chain_end, t0),
        "t_peer_cancel_rel_ms": _rel_ms(_request_end(cancel), t0),
        "t_journal_terminal_seen_rel_ms": _rel_ms(terminal_seen, t0),
        "trigger_written_perf_ns": trigger_written,
        "t_trigger_rel_ms": _rel_ms(trigger_written, t0),
        "event_mono_samples": len(mono_offsets),
        "event_mono_spread_ms": event_mono_spread,
        "after_fill_observed_perf_ns": after_fill_observed,
        "status_after_fill_observed_perf_ns": status_after_fill_observed,
        "h1_at_analysis": {k: (h1_status or {}).get(k) for k in (
            "decoded", "observations", "subscribed", "auth_rejections", "stream_gaps", "stream_dropped",
            "status_errors", "connect_failures", "reconnects", "overflow", "wakes", "dispatches",
            "generation", "connected")} if h1_requested else {},
        "t_submit_started_rel_ms": _rel_ms(submit_started, t0),
        "t_submit_returned_rel_ms": _rel_ms(submit_returned, t0),
        "hint_sent_count": len(hint_sent_rows),
        "hint_skip_count": len(hint_skipped_rows),
        "hint_skip_reasons": sorted(set(str(item.get("reason")) for item in hint_skipped_rows)),
        "hint_events_sent": [item.get("hint_event") for item in hint_sent_rows],
        "hint_statuses_sent": [item.get("hint_status") for item in hint_sent_rows],
        "first_hint_perf_ns": first_hint,
        "t_peer_hint_sent_rel_ms": _rel_ms(first_hint, t0),
        "early_wakeup": early_wakeup,
        "new_fill_query_before_due": new_fill_query_before_due,
        "early_advance_ms": advance_ms,
        "early_margin_ms": round(early_margin_ns / 1_000_000, 1),
        "journal_fill_seen_perf_ns": fill_applied_perf,
        "t_journal_fill_seen_rel_ms": _rel_ms(fill_applied_perf, t0),
        "fill_applied_count": len(new_fill_events),
        "fill_duplicate_count": fill_duplicate_count,
        "fill_events_all_count": len(fill_events),
        "post_perf_ns": post_perf,
        "t_peer_post_rel_ms": _rel_ms(post_perf, t0),
        "handoff_perf_ns": handoff_perf,
        "t_journal_handoff_seen_rel_ms": _rel_ms(handoff_perf, t0),
        "ack_event_perf_ns": ack_event_perf,
        "t_journal_ack_seen_rel_ms": _rel_ms(ack_event_perf, t0),
        "submit_started_perf_ns": submit_started,
        "submit_returned_perf_ns": submit_returned,
        "t_status_after_fill_rel_ms": _rel_ms(status_after_fill_observed, t0),
        "cancel_perf_ns": cancel_perf,
        "t_status_terminal_seen_rel_ms": _rel_ms(cancel_perf, t0),
        "order_queries_after_t0": len(order_after),
        "order_queries_with_new_fill": len(order_new),
        "trades_pages_after_t0": len(trades_after),
        "trades_pages_with_new_fill": len(trades_new),
        "receipt_queries_after_t0": len(receipts_after),
        "receipt_queries_with_new_fill": len(receipt_new),
        "order_reposts": order_reposts,
        "order_filled_after": canonical(filled),
        "quantity_after": canonical(quantity),
        "remaining_after": canonical(remaining),
        "final_state": final_state,
        "funds_reserved_after_cancel": final.get("funds_reserved"),
        "cancelable_after_cancel": row.get("cancelable"),
        "h1_counters": counts,
        "h1_status_keys": sorted(h1_status.keys()) if isinstance(h1_status, dict) else [],
        "checks": checks,
        "missing_fields": ["t_strategy", "t_inventory", "t_core_fill", "t_receipt_verified", "t_worker_notification", "t_sellable"],
    }


def sample_timing_row(context, case_id, sample):
    counters = sample.get("h1_counters") or {}
    return {
        "case_id": case_id,
        "variant": context["mode"],
        "mode": context["mode"],
        "seed": context["seed"],
        "phase": sample.get("phase"),
        "sample": sample.get("index"),
        "label": sample.get("label"),
        "h1_requested": _bool_text(sample.get("h1_requested")),
        "h1_connected": _bool_text(sample.get("h1_connected")),
        "h1_events": ",".join(sample.get("hint_events") or []),
        "h1_status_requested": sample.get("hint_status", ""),
        "classification": sample.get("classification"),
        "verdict": sample.get("verdict"),
        "poll_ms": sample.get("poll_ms", ""),
        "last_order_query_before_rel_ms": sample.get("last_order_query_before_rel_ms", ""),
        "baseline_next_poll_due_rel_ms": sample.get("baseline_next_poll_due_rel_ms", ""),
        "first_any_query_rel_ms": sample.get("first_any_query_rel_ms", ""),
        "first_new_fill_query_rel_ms": sample.get("first_new_fill_query_rel_ms", ""),
        "first_new_fill_source": sample.get("first_new_fill_source", ""),
        "early_wakeup": _bool_text(sample.get("early_wakeup")) if "early_wakeup" in sample else "",
        "new_fill_query_before_baseline_due": _bool_text(sample.get("new_fill_query_before_due"))
        if "new_fill_query_before_due" in sample else "",
        "early_advance_ms": sample.get("early_advance_ms", ""),
        "t_peer_hint_sent_rel_ms": sample.get("t_peer_hint_sent_rel_ms", ""),
        "t_peer_post_rel_ms": sample.get("t_peer_post_rel_ms", ""),
        "t_journal_ack_seen_rel_ms": sample.get("t_journal_ack_seen_rel_ms", ""),
        "t_journal_handoff_seen_rel_ms": sample.get("t_journal_handoff_seen_rel_ms", ""),
        "t_journal_fill_seen_rel_ms": sample.get("t_journal_fill_seen_rel_ms", ""),
        "t_peer_receipt_logged_rel_ms": sample.get("t_peer_receipt_logged_rel_ms", ""),
        "t_order_observed_rel_ms": sample.get("t_status_after_fill_rel_ms", ""),
        "t_status_terminal_seen_rel_ms": sample.get("t_status_terminal_seen_rel_ms", ""),
        "t_strategy_rel_ms": "",
        "t_inventory_rel_ms": "",
        **{name: sample.get(name, "") for name in (
            "t_preview6_before_cancel_rel_ms", "t_inventory_observed_rel_ms", "t_preview6_observed_rel_ms", "t_sell_preview_rel_ms", "t_sell_post_rel_ms", "t_released_rel_ms")},
        "t_sellable_rel_ms": "",
        "t_worker_notify_rel_ms": "",
        "order_queries_after_t0": sample.get("order_queries_after_t0", ""),
        "trades_pages_after_t0": sample.get("trades_pages_after_t0", ""),
        "receipt_queries_after_t0": sample.get("receipt_queries_after_t0", ""),
        "hint_frames_sent": sample.get("hint_sent_count", ""),
        "hint_skips": sample.get("hint_skip_count", ""),
        "fill_applied_count": sample.get("fill_applied_count", ""),
        "order_filled_after": sample.get("order_filled_after", ""),
        "remaining_after": sample.get("remaining_after", ""),
        "order_state_after_cancel": sample.get("final_state", ""),
        **{key: sample.get(key, "") for key in (
            "order_state_after_fill", "funds_reserved_after_fill", "cancelable_after_fill",
            "funds_reserved_after_cancel", "cancelable_after_cancel", "t_peer_header_logged_rel_ms",
            "t_peer_cancel_rel_ms", "t_journal_terminal_seen_rel_ms", "t_submit_started_rel_ms",
            "t_submit_returned_rel_ms", "journal_seen_before_estimated_due",
            "t_trigger_rel_ms", "event_mono_spread_ms")},
        **{name: sample.get(name, "") for name in (
            "open_variant", "open_buy_order_id", "open_sell_order_id",
            "open_buy_venue_order_id", "open_sell_venue_order_id",
            "open_peer_posts", "open_peer_sell_posts", "open_peer_cancels",
            "open_fill_count", "open_principal", "open_fee",
            "t_open_buy_open_rel_ms", "t_open_sell_preview_rel_ms",
            "t_open_sell_submit_rel_ms", "t_open_sell_post_rel_ms",
            "t_open_sell_ack_rel_ms", "t_open_both_active_rel_ms",
            "t_open_oversell_preview_rel_ms", "t_open_oversell_rejected_rel_ms",
            "t_open_extra_preview_rel_ms", "t_open_extra_rejected_rel_ms",
            "t_open_sell_canceled_rel_ms", "t_open_inventory_restored_rel_ms",
            "t_open_buy_canceled_rel_ms", "t_open_final_rel_ms")},
        "order_reposts": sample.get("order_reposts", ""),
        "fill_duplicate_count": sample.get("fill_duplicate_count", ""),
        "h1_wakes": counters.get("wakes", ""),
        "h1_dispatches": counters.get("dispatches", ""),
        "h1_followups": counters.get("followups", ""),
        "h1_duplicates": counters.get("duplicates", ""),
        "h1_ambiguous": counters.get("ambiguous", ""),
        "h1_overflow": counters.get("overflow", ""),
        "h1_rate_limited": counters.get("rate_limited", ""),
        "h1_generation": counters.get("generation", ""),
        "missing_fields": ";".join(sample.get("missing_fields") or []),
        "evidence_path": sample.get("evidence_path", ""),
        "notes": sample.get("error") or _join_reasons(sample.get("failed_checks", [])),
    }


if __name__ == "__main__":
    sys.exit(main())
