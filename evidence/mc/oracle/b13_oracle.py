#!/usr/bin/env python3
"""Independent b13 differential oracle for the MC-W3 component runtime.

This runner is the *oracle side* of the supp/ MC-03 differential requirement. It is
faithful extraction, not a re-invention:

* L1 book feature arithmetic is copied from b13 ``feature pipeline module (pipeline.py)``
  (``_book_values``, ``_exact_add``, ``_exact_subtract``, ``_deterministic_divide``,
  ``_arithmetic_context``), including the ROUND_HALF_EVEN + traps decimal context.
* The rule truth semantics are copied from b13 ``research rule specification (spec.py)``
  (``TruthValue``, ``_expression_fields``, ``_evaluate_validated``, strong Kleene
  ``all``/``any``/``not``/``compare`` with comparator set lt/lte/eq/gte/gt).
* The approved active-scope target feature set is b13
  ``features/composite.py::TARGET_FEATURE_SPEC`` = frozen-replay-l1/1 with
  feature_names best_bid, best_ask, mid, spread and depth_levels=1.
* The rule AST fixtures are real b13 strategy trigger shapes (parity.py,
  low_probability.py, wallet_copy.py, no_trade.py), plus compositions of the same
  approved node kinds only.
* New component math that has no b13 implementation (`ema.standard@1`,
  `legacy_n_ema@1`, `spread_ratio@1`) is *declared candidate semantics* per MC-03 and
  is implemented here with exact integer arithmetic at the declared 1e-8 /
  ROUND_HALF_EVEN precision, so the Rust implementation is compared against an
  independent implementation of the same written contract instead of "looks similar".

Outputs ``expected.json`` consumed byte-for-byte-numerically by
``native/myrmeon-c-runtime/tests/mc_differential.rs``.
"""

from __future__ import annotations

import hashlib
import json
import sys
from decimal import (
    MAX_EMAX,
    MIN_EMIN,
    ROUND_HALF_EVEN,
    Context,
    Decimal,
    DivisionByZero,
    InvalidOperation,
    Overflow,
    localcontext,
)
from pathlib import Path

SCALE = 100_000_000

# ---------------------------------------------------------------------------
# b13 pipeline.py exact book-feature arithmetic (copied semantics)
# ---------------------------------------------------------------------------


def _arithmetic_context(precision: int) -> Context:
    return Context(
        prec=precision,
        rounding=ROUND_HALF_EVEN,
        Emin=MIN_EMIN,
        Emax=MAX_EMAX,
        capitals=1,
        clamp=0,
        flags=[],
        traps=[InvalidOperation, DivisionByZero, Overflow],
    )


def _addition_precision(left: Decimal, right: Decimal) -> int:
    left_tuple = left.as_tuple()
    right_tuple = right.as_tuple()
    assert isinstance(left_tuple.exponent, int)
    assert isinstance(right_tuple.exponent, int)
    common_exponent = min(left_tuple.exponent, right_tuple.exponent)
    left_width = len(left_tuple.digits) + left_tuple.exponent - common_exponent
    right_width = len(right_tuple.digits) + right_tuple.exponent - common_exponent
    return max(left_width, right_width) + 1


def _exact_add(left: Decimal, right: Decimal) -> Decimal:
    if left.is_zero():
        return right
    if right.is_zero():
        return left
    with localcontext(_arithmetic_context(_addition_precision(left, right))):
        return left + right


def _exact_subtract(left: Decimal, right: Decimal) -> Decimal:
    if right.is_zero():
        return left
    if left.is_zero():
        return right.copy_negate()
    with localcontext(_arithmetic_context(_addition_precision(left, right))):
        return left - right


def _deterministic_divide(left: Decimal, right: Decimal) -> Decimal:
    precision = max(28, len(left.as_tuple().digits) + len(right.as_tuple().digits) + 16)
    with localcontext(_arithmetic_context(precision)):
        return left / right


def _book_values(best_bid, best_ask, feature_names):
    mid = (
        _deterministic_divide(_exact_add(best_bid, best_ask), Decimal("2"))
        if best_bid is not None and best_ask is not None
        else None
    )
    spread = (
        _exact_subtract(best_ask, best_bid)
        if best_bid is not None and best_ask is not None
        else None
    )
    available = {"best_bid": best_bid, "best_ask": best_ask, "mid": mid, "spread": spread}
    unknown = set(feature_names) - set(available)
    if unknown:
        raise ValueError(f"unknown feature names: {sorted(unknown)}")
    return {name: available[name] for name in feature_names}


# ---------------------------------------------------------------------------
# b13 spec.py strong Kleene truth (copied semantics)
# ---------------------------------------------------------------------------

TRUE = "TRUE"
FALSE = "FALSE"
UNKNOWN = "UNKNOWN"
ALLOWED_FIELDS = frozenset(
    {
        "best_bid",
        "best_ask",
        "mid",
        "spread",
        "imbalance",
        "available_depth",
        "predicted_probability",
        "market_probability",
        "wallet_delay_seconds",
    }
)
COMPARATORS = frozenset({"lt", "lte", "eq", "gte", "gt"})


def _expression_fields(node, allowed_fields):
    pending = [(node, 1)]
    count = 0
    referenced = set()
    while pending:
        current, depth = pending.pop()
        count += 1
        if depth > 32 or count > 1024:
            raise ValueError("expression exceeds depth or node budget")
        if type(current) is not dict:
            raise ValueError("expression node must be an object")
        kind = current.get("kind")
        if type(kind) is not str:
            raise ValueError("expression kind must be an approved string")
        if kind == "compare":
            if set(current) != {"kind", "field", "operator", "value"}:
                raise ValueError("compare node has unknown or missing fields")
            if current["field"] not in allowed_fields:
                raise ValueError("expression field is not approved")
            if current["operator"] not in COMPARATORS:
                raise ValueError("expression operator is not approved")
            _parse_decimal(current["value"])
            referenced.add(current["field"])
        elif kind in {"all", "any"}:
            if set(current) != {"kind", "children"} or type(current["children"]) is not list:
                raise ValueError(f"{kind} node requires only a children array")
            pending.extend((child, depth + 1) for child in current["children"])
        elif kind == "not":
            if set(current) != {"kind", "child"}:
                raise ValueError("not node requires only one child")
            pending.append((current["child"], depth + 1))
        else:
            raise ValueError(f"expression kind {kind!r} is not approved")
    return frozenset(referenced)


def _parse_decimal(value) -> Decimal:
    if type(value) not in {str, int}:
        raise ValueError("numeric literals must be exact strings or integers")
    result = Decimal(str(value))
    if not result.is_finite():
        raise ValueError("decimal literal must be finite")
    return result


def _evaluate_validated(node, values):
    kind = node["kind"]
    if kind in {"all", "any"}:
        results = tuple(_evaluate_validated(child, values) for child in node["children"])
        decisive = FALSE if kind == "all" else TRUE
        if decisive in results:
            return decisive
        if UNKNOWN in results:
            return UNKNOWN
        return TRUE if kind == "all" else FALSE
    if kind == "not":
        result = _evaluate_validated(node["child"], values)
        return {TRUE: FALSE, FALSE: TRUE, UNKNOWN: UNKNOWN}[result]
    actual = values.get(node["field"])
    if actual is None:
        return UNKNOWN
    expected = _parse_decimal(node["value"])
    operations = {
        "lt": actual < expected,
        "lte": actual <= expected,
        "eq": actual == expected,
        "gte": actual >= expected,
        "gt": actual > expected,
    }
    return TRUE if operations[node["operator"]] else FALSE


def evaluate_expression_truth(node, values):
    fields = _expression_fields(node, ALLOWED_FIELDS)
    for name in fields:
        value = values.get(name)
        if value is not None and (type(value) is not Decimal or not value.is_finite()):
            raise ValueError(f"feature {name!r} must be a finite Decimal or None")
    return _evaluate_validated(node, values)


# ---------------------------------------------------------------------------
# Declared candidate component semantics (MC-03, exact integer arithmetic)
# ---------------------------------------------------------------------------


def div_round_half_even(numerator: int, denominator: int) -> int:
    """int128 round-half-even division (Python // floors, so handle signs explicitly)."""
    if denominator <= 0:
        raise ValueError("non-positive denominator")
    sign = -1 if (numerator < 0) != (denominator < 0) else 1
    q, r = divmod(abs(numerator), abs(denominator))
    if 2 * r > abs(denominator):
        q += 1
    elif 2 * r == abs(denominator):
        if q % 2 != 0:
            q += 1
    return sign * q


def to_raw(value: Decimal) -> int:
    scaled = value * SCALE
    integral = scaled.to_integral_value(rounding=ROUND_HALF_EVEN)
    if integral != scaled:
        raise ValueError(f"value {value} is outside the declared 1e-8 precision domain")
    return int(integral)


def to_raw_declared(value: Decimal) -> int:
    """Convert to the candidate's DECLARED 1e-8 output precision (ROUND_HALF_EVEN).

    b13 keeps exact decimal values; the candidate declares 8 output digits, so for the
    differential this documents the declared rounding instead of pretending both are the
    same full-precision decimal.
    """
    return int((value * SCALE).to_integral_value(rounding=ROUND_HALF_EVEN))


def from_raw(raw: int) -> Decimal:
    return Decimal(raw) / SCALE


def canonical(raw: int) -> str:
    return f"{from_raw(raw):.8f}"


class StandardEma:
    """ema.standard@1: alpha = 2/(N+1), first sample seeds, READY after N samples."""

    def __init__(self, period: int):
        if period < 1:
            raise ValueError("period must be positive")
        self.period = period
        self.value = None
        self.samples = 0

    def update(self, price_raw: int):
        if self.value is None:
            self.value = price_raw
            self.samples = 1
        else:
            scaled = (price_raw - self.value) * 2
            step = div_round_half_even(scaled, self.period + 1)
            self.value = self.value + step
            self.samples += 1
        ready = self.samples >= self.period
        return {
            "state": "READY" if ready else "NOT_READY",
            "numeric": canonical(self.value) if ready else None,
            "samples": self.samples,
        }


class LegacyNEma:
    """legacy_n_ema@1: old candidate prev + (price - prev)/N with truncation toward 0."""

    def __init__(self, period: int):
        if period < 1:
            raise ValueError("period must be positive")
        self.period = period
        self.previous = 0
        self.samples = 0

    def update(self, price_raw: int):
        delta = price_raw - self.previous
        quotient = abs(delta) // self.period
        if delta < 0:
            quotient = -quotient
        self.previous = self.previous + quotient
        self.samples += 1
        return {
            "state": "READY",
            "numeric": canonical(self.previous),
            "samples": self.samples,
        }


def spread_raw(bid_raw: int, ask_raw: int) -> int:
    return ask_raw - bid_raw


def spread_ratio_raw(bid_raw: int, ask_raw: int) -> int:
    mid = div_round_half_even(bid_raw + ask_raw, 2)
    if mid <= 0:
        raise ValueError("non-positive mid")
    return div_round_half_even((ask_raw - bid_raw) * SCALE, mid)


def mid_raw(bid_raw: int, ask_raw: int) -> int:
    return div_round_half_even(bid_raw + ask_raw, 2)


# ---------------------------------------------------------------------------
# Fixtures
# ---------------------------------------------------------------------------

# b13 active-scope target feature names (features/composite.py TARGET_FEATURE_SPEC).
TARGET_FEATURE_NAMES = ("best_bid", "best_ask", "mid", "spread")

BOOKS = [
    {"book_id": "b1", "best_bid": "100.00000000", "best_ask": "100.50000000"},
    {"book_id": "b2", "best_bid": "99.50000000", "best_ask": "100.40000000"},
    # Deliberately odd 1e-8 raw sum: b13 keeps the exact 9-decimal mid; the candidate's
    # declared 1e-8 precision rounds half-even. Recorded separately, never hidden.
    {"book_id": "b3", "best_bid": "100.00000001", "best_ask": "100.00000002"},
    # Missing one side: b13 returns None for the unavailable derived values.
    {"book_id": "b4", "best_bid": "99.90000000", "best_ask": None},
]

TRADES = ["100.00000000", "102.00000000", "104.00000000", "106.00000000"]
FUNDING = ["0.00010000", "-0.00002000"]

# Real b13 trigger shapes (fields/operators are from b13 spec.ALLOWED_FIELDS /
# spec.COMPARATORS / actual strategy trigger_ast definitions).
RULES = [
    {
        "rule_id": "b13.parity.best_ask_lt_1",
        "source": "b13 parity strategy module (parity.py) trigger_ast",
        "ast": {"kind": "compare", "field": "best_ask", "operator": "lt", "value": "1"},
    },
    {
        "rule_id": "b13.low_probability.best_ask_lte_budget",
        "source": "b13 low_probability strategy module (low_probability.py) trigger_ast (maximum_executable_ask)",
        "ast": {"kind": "compare", "field": "best_ask", "operator": "lte", "value": "100.40000000"},
    },
    {
        "rule_id": "b13.no_trade.impossible_ask",
        "source": "b13 no_trade strategy module (no_trade.py) trigger_ast (best_ask lt 0)",
        "ast": {"kind": "compare", "field": "best_ask", "operator": "lt", "value": "0"},
    },
    {
        "rule_id": "b13.wallet_copy.missing_wallet_delay",
        "source": "b13 wallet_copy strategy module (wallet_copy.py) trigger_ast (wallet_delay_seconds eq declared delay)",
        "ast": {
            "kind": "compare",
            "field": "wallet_delay_seconds",
            "operator": "eq",
            "value": "30",
        },
    },
    {
        "rule_id": "mc.composition.all_any_not",
        "source": "composition of approved b13 spec.py node kinds/fields/operators",
        "ast": {
            "kind": "all",
            "children": [
                {"kind": "compare", "field": "spread", "operator": "lte", "value": "1"},
                {
                    "kind": "any",
                    "children": [
                        {"kind": "compare", "field": "best_bid", "operator": "gt", "value": "99.6"},
                        {
                            "kind": "not",
                            "child": {
                                "kind": "compare",
                                "field": "best_ask",
                                "operator": "gt",
                                "value": "500",
                            },
                        },
                    ],
                },
            ],
        },
    },
]


def sha256_text(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def main() -> int:
    script_path = Path(__file__).resolve()
    fixtures = {"books": BOOKS, "trades": TRADES, "funding": FUNDING, "rules": RULES}
    fixtures_bytes = json.dumps(fixtures, sort_keys=True, separators=(",", ":")).encode("utf-8")
    fixtures_sha = hashlib.sha256(fixtures_bytes).hexdigest()

    b13_books = []
    declared_books = []
    kleene = []
    for book in BOOKS:
        best_bid = Decimal(book["best_bid"]) if book["best_bid"] is not None else None
        best_ask = Decimal(book["best_ask"]) if book["best_ask"] is not None else None
        values = _book_values(best_bid, best_ask, TARGET_FEATURE_NAMES)
        b13_books.append(
            {
                "book_id": book["book_id"],
                "values": {name: (None if value is None else str(value)) for name, value in values.items()},
                "mid_exact": None if values["mid"] is None else str(values["mid"]),
            }
        )
        declared_books.append(
            {
                "book_id": book["book_id"],
                "declared_precision": {
                    name: (None if value is None else canonical(to_raw_declared(value)))
                    for name, value in values.items()
                },
                "raw": {
                    name: (None if value is None else to_raw_declared(value))
                    for name, value in values.items()
                },
            }
        )
        truths = {}
        for rule in RULES:
            truth = evaluate_expression_truth(rule["ast"], dict(values))
            truths[rule["rule_id"]] = truth
        kleene.append({"book_id": book["book_id"], "truths": truths})

    standard = StandardEma(3)
    legacy = LegacyNEma(3)
    standard_trajectory = []
    legacy_trajectory = []
    for index, trade in enumerate(TRADES, start=1):
        price_raw = to_raw(Decimal(trade))
        standard_trajectory.append(
            {"sequence": index, "price": canonical(price_raw), **standard.update(price_raw)}
        )
        legacy_trajectory.append(
            {"sequence": index, "price": canonical(price_raw), **legacy.update(price_raw)}
        )

    spread_ratio = []
    for book in BOOKS:
        if book["best_bid"] is None or book["best_ask"] is None:
            spread_ratio.append({"book_id": book["book_id"], "ratio": None, "mid": None})
            continue
        bid_raw = to_raw(Decimal(book["best_bid"]))
        ask_raw = to_raw(Decimal(book["best_ask"]))
        spread_ratio.append(
            {
                "book_id": book["book_id"],
                "spread": canonical(spread_raw(bid_raw, ask_raw)),
                "mid": canonical(mid_raw(bid_raw, ask_raw)),
                "ratio": canonical(spread_ratio_raw(bid_raw, ask_raw)),
            }
        )

    document = {
        "schema": "myrmeon-mc-b13-oracle/1",
        "generated_by": "evidence/mc/oracle/b13_oracle.py",
        "python": sys.version.split()[0],
        "source_anchors": {
            "book_features": "b13 feature pipeline module (pipeline.py):63-132 (_book_values/_exact_*)",
            "target_features": "b13 composite features module (composite.py):25-27 (TARGET_FEATURE_SPEC frozen-replay-l1/1)",
            "kleene_rules": "b13 research rule specification (spec.py):93-229 (TruthValue/_evaluate_validated)",
            "rule_asts": "b13 parity, low_probability, no_trade and wallet_copy strategy modules trigger_ast",
            "legacy_ema": "candidate V2.1 NativeProgramEngine::update_ema (legacy_n_ema@1 contract)",
            "declared_components": "supplement MC-03: alpha=2/(N+1), first valid sample, READY after N; 1e-8 ROUND_HALF_EVEN",
        },
        "fixtures_sha256": fixtures_sha,
        "fixtures": fixtures,
        "b13_l1_features": b13_books,
        "declared_precision_features": declared_books,
        "b13_kleene": kleene,
        "component_trajectories": {
            "ema_standard_period_3": standard_trajectory,
            "legacy_n_ema_period_3": legacy_trajectory,
            "spread_ratio": spread_ratio,
            "funding_rate_raw": [to_raw(Decimal(rate)) for rate in FUNDING],
        },
        "notes": [
            "b13 mid for book b3 is the exact 9-decimal value because the raw 1e-8 sum is odd;",
            "the candidate declares 8-digit output rounding (ROUND_HALF_EVEN) so the differential",
            "compares declared_precision_features and records mid_exact separately.",
        ],
    }
    document_text = json.dumps(document, indent=2, sort_keys=True) + "\n"
    output = script_path.parent / "expected.json"
    output.write_text(document_text, encoding="utf-8")
    digest = sha256_text(document_text)
    print(f"wrote {output}")
    print(f"sha256 {digest}")
    print(f"fixtures_sha256 {fixtures_sha}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
