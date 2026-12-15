"""Summarize one complete interval-series SHADOW JSONL stream.

Run with Python 3.12. Optional --payouts takes a JSON mapping from instrument
to confirmed payout per share ("0" or "1") for retrospective analysis only.
Never infer settlement from the final price. No network or account access.
"""
import argparse
from collections import Counter, defaultdict
from decimal import Decimal
import json
from pathlib import Path


def percentiles(values):
    data = sorted(values)
    return dict(n=len(data), max_ms=data[-1]/1_000_000, **{
        f"p{q}_ms": data[(len(data) * q - 1) // 100] / 1_000_000
        for q in (50, 95, 99)
    }) if data else {"n": 0}


def summarize(lines, payouts, *, mode="SHADOW"):
    if not isinstance(payouts, dict) or any(v not in ("0", "1") for v in payouts.values()):
        raise ValueError("expected confirmed binary payouts as strings by instrument")
    samples = defaultdict(list)
    signals = {}
    seen = set()
    cases = defaultdict(Counter)
    net = defaultdict(Decimal)
    totals = defaultdict(Counter)
    paired = defaultdict(dict)
    all_sources = set()
    unavailable = Counter()
    by_source = defaultdict(Counter)
    paper_states = Counter()
    paper_paid = paper_fees = Decimal(0)
    paper_ids = set()
    settlements = 0
    status = Counter()
    opened = started = ended = False
    windows = []
    references = {}
    gaps = Counter()
    routes, issues, archives = Counter(), Counter(), Counter()
    for line in lines:
        r = json.loads(line)
        kind = r["type"]
        if mode=="PAPER" and not opened and not started and kind=="paper_open":
            opened=True
            continue
        # Paper restores one pending reservation by expiring it before start.
        resumed = (mode == "PAPER" and not opened and not started and kind == "paper_result"
                   and r.get("reason") == "RESTART_BEFORE_LOCAL_MATCH")
        if resumed:
            result = r.get("result") or {}
            if (result.get("state") != "EXPIRED_WITHOUT_MATCH" or result.get("fills") != []
                    or any(Decimal(result[k]) != 0 for k in ("paid", "shares", "fee"))):
                raise ValueError("unexpected pre-start Paper match")
            opened = True
        if ended or (not started and kind != "start" and not resumed):
            raise ValueError("use a single complete run")
        if kind == "start":
            if started or r["mode"] != mode:
                raise ValueError(f"expected one {mode} run")
            started = True
            outcomes = set(r.get("outcome_aliases", []))
        elif kind == "end":
            ended = True
            references = r.get("reference_counts", {})
            end = r
        elif kind == "book_route":
            routes[f"{r['venue']}.{r['source']}"] += 1
        elif kind in ("snapshot_error", "disconnect", "book_gap", "metadata_pending", "market_blocked"):
            issues[kind] += 1
        elif kind == "archive":
            archives["files"] += 1
            if r.get("integrity") in ("COMPLETE","GAPS","UNVERIFIED"):
                archives[r["integrity"]] += 1
            archives["frames"] += r["frames"]
            archives["missing"] += r["missing"]
            archives["close_errors"] += int(r.get("close_error") is not None)
        elif kind == "paper_result":
            if mode != "PAPER" or r["id"] in paper_ids:
                raise ValueError("unexpected or repeated Paper result")
            paper_ids.add(r["id"])
            match = r.get("result") or {}
            state = match.get("state", r.get("reason", "UNKNOWN"))
            paper_states[state] += 1
            if state in ("FILLED", "PARTIAL"):
                paper_paid += Decimal(match["paid"])
                paper_fees += Decimal(match["fee"])
        elif kind == "paper_settled":
            settlements += 1
        elif kind == "window_summary":
            windows.append(r)
        elif kind == "reference_gap":
            gaps.update(r.get("sources", []))
        elif kind == "tick":
            status[r["status"]] += 1
            d = r["decision"] or {}
            if r["status"] == "BOOK_UNREADY":
                reasons = set()
                for name, item in d.get("sources", {}).items():
                    if outcomes and name not in outcomes:
                        continue
                    if item.get("error"):
                        by_source[name][item["error"]] += 1
                        reasons.add(item["error"])
                unavailable["+".join(sorted(reasons)) or "UNCLASSIFIED"] += 1
            timing = d.get("timing", {})
            for key in ("strategy_calculation_latency_ns", "decision_processing_ns"):
                if key in timing:
                    samples[key[:-3]].append(timing[key])
            for src, point in timing.get("sources", {}).items():
                all_sources.add(src)
                for key in ("event_age_ns", "local_age_ns", "engine_processing_latency_ns", "feed_latency_ns"):
                    if point.get(key) is not None:
                        samples[f"{src}.{key[:-3]}"].append(point[key])
            for pair in timing.get("pairs", []):
                samples[f"{pair['left']}.{pair['right']}.skew"].append(pair["cross_source_time_skew_ns"])
            for variant, actions in {"control": d.get("actions", []), **d.get("comparisons", {})}.items():
                for action in actions:
                    identity = action["intent_id"]
                    if not identity:
                        continue
                    if identity in signals:
                        raise ValueError("duplicate intent")
                    signals[identity] = variant
                    point = timing["sources"][action["target"]]
                    if point.get("event_age_ns") is not None:
                        samples[f"{variant}.signal_target_age"].append(point["event_age_ns"])
        elif kind == "shadow_execution":
            order = r["order"]
            if signals.get(order["id"]) != r["variant"]:
                raise ValueError("unknown signal or variant")
            for case in r["cases"]:
                key = (r["variant"], r["basis"], r["delay_ms"], case["slippage_ticks"])
                identity = (order["id"], *key)
                if identity in seen:
                    raise ValueError("duplicate simulation")
                seen.add(identity)
                result = case["result"]
                counts = cases[key]
                counts[result["state"]] += 1
                if result["state"] in ("FILLED", "PARTIAL"):
                    shares = Decimal(result["shares"])
                    paid = Decimal(result["paid"])
                    fee = Decimal(result["fee"])
                    if not all(x.is_finite() for x in (shares, paid, fee)) or shares <= 0 or not 0 <= fee <= paid:
                        raise ValueError("invalid execution amounts")
                    totals[key].update({"shares": shares, "paid": paid, "fee": fee})
                    paired[key][order["id"]] = paid / shares
                    payout = payouts.get(order["instrument"])
                    if payout is None:
                        counts["UNSETTLED"] += 1
                    else:
                        pnl = Decimal(result["shares"]) * Decimal(payout) - Decimal(result["paid"])
                        counts["SETTLED"] += 1
                        counts["PROFITABLE"] += int(pnl > 0)
                        net[key] += pnl
    if not ended:
        raise ValueError("truncated stream")
    # Compare only identical signals, holding the observation basis and slip fixed.
    baseline = {}
    for variant, basis, delay, slip in sorted(cases):
        baseline.setdefault((variant, basis, slip), delay)
    def comparison(k):
        variant, basis, delay, slip = k
        first = baseline[variant, basis, slip]
        ref = paired[variant, basis, first, slip]
        current = paired[k]
        common = sorted(ref.keys() & current.keys())
        delta = sum((current[i] - ref[i] for i in common), Decimal(0))
        return dict(baseline_delay_ms=first, paired_fills=len(common),
                    baseline_only_fills=len(ref)-len(common), current_only_fills=len(current)-len(common),
                    mean_paid_per_share_delta=str(delta / len(common)) if common else None)
    ticks = sum(status.values())
    coverage = {src: {metric: len(samples.get(f"{src}.{metric}", [])) / ticks
                      for metric in ("event_age", "local_age", "feed_latency", "engine_processing_latency")}
                for src in sorted(all_sources) if ticks}
    paper = {}
    if mode == "PAPER":
        if end.get("mode") != mode or not isinstance(end.get("paper"), dict):
            raise ValueError("missing simulated wallet summary")
        paper = {"paper": dict(end["paper"], result_counts=paper_states,
                              run_paid_including_fee=str(paper_paid), run_fees=str(paper_fees),
                              run_settlements=settlements), "book_events": end.get("book_events")}
    return {**paper, "book_selections": end.get("book_selections", {}), "book_route_events": routes,
            "unready_scope": "outcomes" if outcomes else "all_inputs", "unready_tick_errors": unavailable, "unready_sources": dict(by_source),
            "feed_issues": issues, "book_archives": archives, "observed_row_coverage": coverage, "windows": windows, "reference_counts": references, "reference_gaps": gaps,
            "observed_tick_rows": status, "ticks": end.get("ticks", sum(status.values())) if mode=="PAPER" else status, "intents": Counter(signals.values()),
            "timing": {k: percentiles(v) for k, v in samples.items()},
            "execution": [dict(variant=k[0], basis=k[1], delay_ms=k[2],
                               slippage_ticks=k[3], counts=counts,
                               filled_shares=str(totals[k]["shares"]), paid_including_fee=str(totals[k]["paid"]),
                               fee=str(totals[k]["fee"]), paired_cost=comparison(k),
                               settled_only_pnl=str(net[k]) if counts["SETTLED"] else None)
                          for k, counts in sorted(cases.items())]}


def run_public(binary, folder, seconds):
    import subprocess
    folder = Path(folder)
    result = {"status":"FAILED"}
    try:
        stream = folder/"stream.jsonl"
        with stream.open("xb") as output:
            proc = subprocess.run([binary, "--interval-series", str(folder/"spec.json"),
                                   str(folder/"archive"), seconds], stdout=output, check=False)
        result["exit_code"] = proc.returncode
        if proc.returncode == 0:
            with stream.open(encoding="utf-8") as lines:
                mode = json.loads((folder/"spec.json").read_text(encoding="utf-8"))["mode"]
                report = summarize(lines, {}, mode=mode)
            result.update(status="COMPLETED", summary=report)
    finally:
        part = folder/"result.tmp"
        part.write_text(json.dumps(result), encoding="utf-8")
        part.replace(folder/"result.json")


if __name__ == "__main__":
    import sys
    if sys.argv[1:2] == ["--run-public"]:
        run_public(*sys.argv[2:])
        sys.exit(0)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("stream", type=Path)
    parser.add_argument("--payouts", type=Path)
    parser.add_argument("--paper", action="store_true")
    args = parser.parse_args()
    evidence = json.loads(args.payouts.read_text(encoding="utf-8")) if args.payouts else {}
    with args.stream.open(encoding="utf-8-sig") as source:
        print(json.dumps(summarize(source, evidence, mode="PAPER" if args.paper else "SHADOW"), indent=2))
