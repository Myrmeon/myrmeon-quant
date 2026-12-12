"""Offline, explicitly external prediction experiments on point-in-time outcome books."""
import argparse
from collections import Counter
from decimal import Decimal, ROUND_DOWN, ROUND_UP
import hashlib
import heapq
import itertools
import json
from pathlib import Path
from statistics import median
import time

SECOND = 10**9
UNIT = Decimal("0.00000001")
ONE = Decimal(1)
ZERO = Decimal(0)


def digest(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True, separators=(",", ":"),
                                     allow_nan=False).encode()).hexdigest()


def freeze(rules):
    discovery, holdout = rules["discovery"], rules["holdout"]
    for start, end in (discovery, holdout):
        if not 0 <= start < end:
            raise ValueError("invalid UTC window")
    if max(discovery[0], holdout[0]) < min(discovery[1], holdout[1]):
        raise ValueError("discovery and holdout overlap")
    if not 0 < Decimal(rules["pullback"]) < 1 or not 0 < Decimal(rules["minimum"]) < 1:
        raise ValueError("invalid threshold")
    if type(rules["max_age_ns"]) is not int or rules["max_age_ns"] < 0:
        raise ValueError("book freshness must be non-negative nanoseconds")
    spec = {"rules": rules, "frozen_at_ns": time.time_ns(), "method": "visible-asks-v2",
            "implementation_sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest()}
    return {**spec, "commitment": digest(spec)}


def visible_at(event):
    at = event["available_at_ns"]
    if at < max(event["occurred_at_ns"], event["received_at_ns"]):
        raise ValueError("invalid visibility clock")
    return at


def from_history(market):
    """Accept rows from native read_market_history, for one outcome and one segment."""
    if "history" not in market:
        return market
    if market.get("mode") not in ("continuous", "snapshots"):
        return market
    rows = sorted(market["history"], key=lambda row: (visible_at(row), row["source_sequence"]))
    observations, books, incomplete = [], [], []
    last = previous_time = None
    for row in rows:
        binding = row["binding"]
        if (binding["instrument"] != market["instrument"] or binding["venue"] != "polymarket"
                or binding["product"] != "PREDICTION_CLAIM"):
            raise ValueError("outcome binding mismatch")
        clock = {key: row[key] for key in ("available_at_ns", "occurred_at_ns", "received_at_ns")}
        generation, seq = row["source_generation"], row["source_sequence"]
        if last is not None and last != (generation, seq - 1) and market["mode"] == "continuous":
            books.append({**clock, "kind": "gap"})
            incomplete.append((previous_time, visible_at(row)))
        last = generation, seq
        previous_time = visible_at(row)
        payload = row["payload"]
        if row["continuity"] != "COMPLETE":
            incomplete.append((previous_time, previous_time))
            if row["channel"] != "TRADE" or row["continuity"] != "PARTIAL":
                books.append({**clock, "kind": "gap"})
        elif row["channel"] == "TRADE":
            observations.append({**clock, "price": payload["price"]})
        elif row["channel"] in ("BOOK_SNAPSHOT", "BOOK_DELTA"):
            books.append({**clock, "seq": len(books), "continuity": "COMPLETE",
                          "kind": "snapshot" if payload["is_snapshot"] else "delta",
                          "asks": [[level["price"], level["qty"]] for level in payload["asks"]]})
    return {**market, "books": books, "observations": market.get("observations", observations),
            "incomplete_intervals": incomplete}


def signal(market, rules):
    # Prices express the hypothesis for this exact outcome. Endpoints are exclusive.
    prices = []
    for minute in (5, 7):
        end = market["open_ns"] + minute * 60 * SECOND
        if any(a < end and b >= end - 30 * SECOND for a, b in market.get("incomplete_intervals", [])):
            return "MISSING_SIGNAL"
        events = [event for event in market.get("observations", [])
                  if end - 30 * SECOND <= visible_at(event) < end]
        if any(event.get("continuity", "COMPLETE") != "COMPLETE" for event in events):
            return "MISSING_SIGNAL"
        sample = [Decimal(event["price"]) for event in events]
        if not sample:
            return "MISSING_SIGNAL"
        if not all(ZERO < price < ONE for price in sample):
            raise ValueError("invalid signal price")
        prices.append(median(sample))
    if not (Decimal(".55") <= prices[0] <= Decimal(".75") and
            Decimal(rules["minimum"]) <= prices[1] <= Decimal(".80") and
            prices[0] - prices[1] >= Decimal(rules["pullback"])):
        return "NO_SIGNAL"
    return None


def asks_at(market, arrival, max_age):
    book = None
    latest = None
    sequence = None
    for row in market["books"]:
        at = visible_at(row)
        if at > arrival:
            break
        if row["kind"] == "gap" or row.get("continuity") != "COMPLETE":
            book = None
            continue
        if row["kind"] == "snapshot":
            book = {}
        elif (row["kind"] != "delta" or book is None or row["seq"] != sequence + 1
              or market["mode"] != "continuous"):
            book = None
            continue
        latest, sequence = at, row["seq"]
        for price, size in row["asks"]:
            p, q = Decimal(price), Decimal(size)
            if not 0 < p < 1 or q < 0:
                raise ValueError("invalid ask")
            if q:
                book[p] = q
            else:
                book.pop(p, None)
    if (not book or arrival - latest > max_age
            or (market["mode"] == "snapshots" and arrival != latest)):
        return []
    return sorted(book.items())


def fill(asks, rate, budget, fixed, extra):
    paid = fee = qty = ZERO
    for price, size in asks:
        price = min(ONE, price + extra)
        cost = price + price * (1 - price) * rate
        take = min(size, (budget - paid - fee) / cost, 5 - qty if fixed else size)
        take = take.quantize(UNIT, rounding=ROUND_DOWN)
        if take <= 0:
            break
        paid += take * price
        fee += take * (cost - price)
        qty += take
    return qty, (paid + fee).quantize(UNIT, rounding=ROUND_UP), fee


def account(entries, fixed, extra, end, missing=0, no_signal=0):
    cash = high = Decimal("100")
    reserved = profit = fees = cost_basis = shares = drawdown = ZERO
    pending, curve, orders = [], [], []
    counts = Counter()
    wins = settled = 0

    def mark(at):
        nonlocal high, drawdown
        value = cash + reserved
        high = max(high, value)
        drawdown = max(drawdown, 1 - value / high)
        curve.append({"at_ns": at, "cash": cash, "committed_cost": reserved, "realized_equity": value})

    def settle(until):
        nonlocal cash, reserved, wins, settled, profit, cost_basis, shares
        while pending and pending[0][0] <= until:
            stamp, _, qty, cost, payout = heapq.heappop(pending)
            reserved -= cost
            cash += qty * payout
            profit += qty * payout - cost
            cost_basis += cost
            shares += qty
            wins += int(qty * payout > cost)
            settled += 1
            mark(stamp)

    for arrival, market, asks in entries:
        settle(arrival)
        budget = cash if fixed else cash * Decimal(".05")
        rate = Decimal(market["fee_rate"])
        if not 0 <= rate <= 1:
            raise ValueError("invalid fee rate")
        qty, cost, fee = fill(asks, rate, Decimal(5) + rate * 5 if fixed else budget, fixed, extra)
        if not asks:
            counts["NO_VISIBLE_BOOK"] += 1
            continue
        if not qty or cost > cash:
            counts["INSUFFICIENT_CASH"] += 1
            continue
        if cost > budget or qty < Decimal(market.get("min_qty", "0")) or cost - fee < Decimal(market.get("min_notional", "0")):
            counts["BELOW_MINIMUM_OR_CAP"] += 1
            continue
        cash -= cost
        reserved += cost
        fees += fee
        partial = qty < 5 if fixed else cost + UNIT < budget
        counts["PARTIAL" if partial else "FILLED"] += 1
        mark(arrival)
        orders.append({"market": market["id"], "arrival_ns": arrival, "qty": qty, "cost": cost, "fee": fee})
        payout = market.get("settlement")
        if payout and payout.get("evidence") and payout.get("available_at_ns") is not None:
            stamp = payout["available_at_ns"]
            amount = Decimal(payout["payout"])
            if stamp < market["open_ns"] + 900 * SECOND or not 0 <= amount <= 1:
                raise ValueError("settlement precedes expiry or payout invalid")
            heapq.heappush(pending, (stamp, market["id"], qty, cost, amount))
        else:
            counts["NO_CONFIRMED_PAYOUT"] += 1
    settle(end - 1)
    missing += counts["NO_VISIBLE_BOOK"]
    rejected = counts["INSUFFICIENT_CASH"] + counts["BELOW_MINIMUM_OR_CAP"]
    status = ("MISSING_DATA" if missing else "UNKNOWN" if len(orders) > settled else
              "LOSS" if profit < 0 else "PROFIT" if profit > 0 else "BREAKEVEN" if settled else
              "REJECTED" if rejected else "NO_SIGNAL" if no_signal else "UNKNOWN")
    return dict(samples=len(entries) - counts["NO_VISIBLE_BOOK"], filled=len(orders), settled=settled, wins=wins,
                status=status, missing_data=missing, no_signal=no_signal, rejected=rejected,
                unresolved=len(orders) - settled,
                win_rate=Decimal(wins) / settled if settled else None,
                binary_break_even=cost_basis / shares if shares else None,
                net_realized=profit if settled and not missing and settled == len(orders) else None,
                settled_subset_pnl=profit if settled else None, fees=fees,
                max_realized_drawdown=drawdown if settled and not missing and settled == len(orders) else None, cash=cash,
                committed_cost=reserved, counts=counts, curve=curve, orders=orders)


def evaluate(lock, markets):
    body = {k: v for k, v in lock.items() if k != "commitment"}
    if digest(body) != lock["commitment"] or body["implementation_sha256"] != freeze(body["rules"])["implementation_sha256"]:
        raise ValueError("post-freeze change; freeze a new revision")
    rules = body["rules"]
    start, end = rules["holdout"]
    if len({m["id"] for m in markets}) != len(markets):
        raise ValueError("duplicate market")
    accepted, excluded = [], Counter()
    for market in sorted(markets, key=lambda m: (m["open_ns"], m["id"])):
        if not start <= market["open_ns"] < end or market["open_ns"] + 900 * SECOND > end:
            excluded["OUTSIDE_HOLDOUT"] += 1
            continue
        if market.get("mode") not in ("continuous", "snapshots"):
            excluded["UNVERIFIED_BOOK"] += 1
            continue
        market = from_history(market)
        if not market.get("books"):
            excluded["NO_BOOK"] += 1
            continue
        if any(visible_at(b) < visible_at(a) for a, b in zip(market["books"], market["books"][1:])):
            raise ValueError("unordered visibility")
        identity = market.get("trade_identity")
        if (market.get("result_may_be_presented_as_complete") is False or identity == "PARTIAL"
                or isinstance(identity, dict) and identity.get("unverified")):
            excluded["INCOMPLETE_COVERAGE"] += 1
            continue
        reason = signal(market, rules)
        if reason:
            excluded[reason] += 1
        else:
            accepted.append(market)
    scenarios = {}
    missing = sum(excluded[k] for k in ("NO_BOOK", "UNVERIFIED_BOOK", "MISSING_SIGNAL", "INCOMPLETE_COVERAGE"))
    for delay in (2, 10):
        windows = {}
        for minute in (7, 8):
            rows = []
            for market in accepted:
                arrival = market["open_ns"] + (minute * 60 + delay) * SECOND
                rows.append((arrival, market, asks_at(market, arrival, rules["max_age_ns"])))
            windows[minute] = rows
        paired = {a[1]["id"] for a, b in zip(windows[7], windows[8]) if a[2] and b[2]}
        for minute, size, extra, cohort in itertools.product((7, 8), ("fixed5", "cash5pct"), ("0", "0.01"), ("all", "paired")):
            rows = [r for r in windows[minute] if cohort == "all" or r[1]["id"] in paired]
            excluded_pair = len(accepted) - len(rows) if cohort == "paired" else 0
            scenarios[f"{cohort}/{minute}/{size}/{extra}/{delay}"] = account(
                rows, size == "fixed5", Decimal(extra), end, missing + excluded_pair, excluded["NO_SIGNAL"])
    return {"source": "EXTERNAL", "freeze": lock, "input_sha256": digest(markets),
            "excluded": excluded, "scenarios": scenarios,
            "cohort_definition": "paired requires visible asks at both arrivals; all uses every eligible signal",
            "equity_basis": "settled cash plus unresolved cost, no unrealized return"}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["freeze", "evaluate"])
    parser.add_argument("rules_or_lock", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--markets", type=Path)
    args = parser.parse_args()
    document = json.loads(args.rules_or_lock.read_bytes())
    if args.action == "evaluate" and not args.markets:
        parser.error("evaluate requires --markets")
    result = freeze(document) if args.action == "freeze" else evaluate(document, json.loads(args.markets.read_bytes()))
    with args.output.open("x", encoding="utf-8") as stream:
        json.dump(result, stream, default=str, indent=2, allow_nan=False)

