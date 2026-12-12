"""Offline preflight and frozen-cohort regressions."""
from pathlib import Path
import sys
import unittest
from decimal import Decimal

import myrmeon_mcp_segments as segments
from myrmeon_mcp_schema import validate

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools/research/polymarket"))
import holdout


class PredictionCoverage(unittest.TestCase):
    def test_probe_requires_past_snapshot_and_common_bounds(self):
        validate(segments.SCHEMAS["select_prediction_segment"], dict(
            capture_id="test", segment_key="sample", warmup_start_ns=1, start_ns=2, end_ns=10,
            signal_ns=3, send_delay_ns=2, freshness_ns=0))
        bindings = [dict(channel="BOOK_SNAPSHOT", alias="book", freshness_ns=0),
                    dict(channel="TRADE", alias="print", freshness_ns=0)]
        quality = [dict(first_available_at_ns=1, last_available_at_ns=6, status="COMPLETE"),
                   dict(first_available_at_ns=7, last_available_at_ns=10, status="PARTIAL", continuity={"partial": 1})]
        probes = [dict(signal_ns=3, arrival_ns=3, execution_end_ns=6), dict(execution_end_ns=10)]
        def check():
            return segments.prediction_coverage(bindings, quality, probes, 1, 2, 10, 3, 5)
        result = check()
        self.assertIsNone(result["common"])
        self.assertIn("NO_COMMON_EXECUTION_INTERVAL", result["issues"])
        self.assertEqual(result["trade_identity"], "PARTIAL")
        self.assertEqual(result["points"]["arrival_ns"]["book"], "NO_FRESH_EXECUTION_BOOK")
        bindings[0]["freshness_ns"] = 2
        self.assertEqual(check()["points"]["arrival_ns"]["book"], "BOOK_VISIBLE")
        probes[0]["signal_ns"] = None
        self.assertEqual(check()["points"]["signal_ns"]["book"], "NO_VISIBLE_SNAPSHOT")

    def test_missing_observations_are_not_zero_returns(self):
        rules = dict(discovery=[0, 1], holdout=[1, 2000*holdout.SECOND],
                     max_age_ns=0, pullback=".05", minimum=".5")
        lock = holdout.freeze(rules)
        def event(t, **kwargs):
            at = 1 + t * holdout.SECOND
            return dict(occurred_at_ns=at, received_at_ns=at, available_at_ns=at, **kwargs)
        market = dict(id="m", open_ns=1, mode="snapshots", fee_rate=".01",
                      observations=[event(290, price=".6"), event(419, price=".6")],
                      books=[event(422, kind="snapshot", seq=1, continuity="COMPLETE", asks=[[".5", "5"]])])
        def scenario(delay=2):
            return holdout.evaluate(lock, [market])["scenarios"][f"all/7/fixed5/0/{delay}"]
        self.assertEqual(scenario()["status"], "NO_SIGNAL")
        market["observations"][1]["price"] = ".50"
        self.assertEqual(scenario()["status"], "UNKNOWN")
        self.assertEqual(scenario(10)["status"], "MISSING_DATA")
        self.assertEqual(scenario(10)["samples"], 0)
        self.assertIsNone(scenario(10)["net_realized"])
        market["min_qty"] = "10"
        self.assertEqual(scenario()["status"], "REJECTED")
        market["min_qty"] = "1"
        market["settlement"] = dict(available_at_ns=910*holdout.SECOND, payout="0", evidence="fixture")
        self.assertEqual(scenario()["status"], "LOSS")
        self.assertLess(scenario()["net_realized"], Decimal(0))
        market["observations"][1]["continuity"] = "PARTIAL"
        self.assertEqual(scenario()["status"], "MISSING_DATA")
        market.pop("observations")
        self.assertEqual(scenario()["status"], "MISSING_DATA")
