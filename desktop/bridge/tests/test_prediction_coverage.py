import unittest
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import workbench_bridge as bridge


class Coverage(unittest.TestCase):
    def test_warmup_and_delay(self):
        submit = dict(strategy_ref="a"*64, target_id="pm", initial_capital="100",
                      datasets=[dict(alias="book", dataset_id="pm", sha256="b"*64)],
                      send_delay_ns="250000000",
                      window=dict(start_ns="9", end_ns="15", warmup_start_ns="2"))
        parsed = bridge.submission_shape(submit)
        self.assertEqual(parsed["send_delay_ns"], 250_000_000)
        self.assertEqual(parsed["window"]["warmup_start_ns"], 2)
        submit["window"]["warmup_start_ns"] = "10"
        with self.assertRaises(bridge.BridgeFault):
            bridge.submission_shape(submit)

    def test_incomplete_and_unknown_have_priority(self):
        task = dict(state="SUCCEEDED", result_may_be_presented_as_complete=True)
        report = dict(orders=0, no_order=2, decisions=2, fills=0)
        self.assertEqual(bridge.study_outcome(task, report), "NO_SIGNAL")
        self.assertEqual(bridge.study_outcome(task, dict(report, rejected=1)), "REJECTED")
        task["result_may_be_presented_as_complete"] = False
        self.assertEqual(bridge.study_outcome(task, report), "MISSING_DATA")
        report["orders_log"] = [dict(venue_disposition="OUTCOME_UNKNOWN_AFTER_EXECUTION_COVERAGE")]
        self.assertEqual(bridge.study_outcome(task, report), "UNKNOWN")
        report["orders_log"] = [dict(venue_disposition="NO_FRESH_EXECUTION_BOOK")]
        self.assertEqual(bridge.study_outcome(task, report), "MISSING_DATA")
