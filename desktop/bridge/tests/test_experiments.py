"""Desktop contract checks using a temporary report root."""
import hashlib
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import workbench_bridge as bridge


class ResearchBridge(unittest.TestCase):
    def test_report_exact_ids_and_pinned_body(self):
        with tempfile.TemporaryDirectory() as temp, patch.dict(os.environ, MYRMEON_DATA_ROOT=temp):
            root = Path(temp) / "research-reports"
            root.mkdir()
            path = root / "study.md"
            ids = ["task-" + "a"*24, "task-" + "b"*24]
            for raw in ("[" + ", ".join(ids) + "]", "\n  - " + "\n  - ".join(ids)):
                path.write_text("---\ntask_ids: " + raw + "\n---\n# study", encoding="utf8")
                self.assertEqual(bridge.research_reports({})["reports"][0]["task_ids"], ids)
            pin = hashlib.sha256(path.read_bytes()).hexdigest()
            self.assertIn("study", bridge.research_report_md({"id": path.name, "sha256": pin})["markdown"])
            path.write_text("different", encoding="utf8")
            with self.assertRaisesRegex(bridge.BridgeFault, "REPORT_HASH_MISMATCH"):
                bridge.research_report_md({"id": path.name, "sha256": pin})
            with self.assertRaises(bridge.BridgeFault):
                bridge.research_report_md({"id": "../study.md"})

    def test_prediction_assets_and_js_timestamps(self):
        instrument = "pm." + "c"*64
        target = dict(target_id="sim", execution_scope=dict(venue="polymarket", product="PREDICTION_CLAIM",
                      instrument=instrument), base=instrument, quote="pUSD", capital="100", fee_bps=500,
                      prediction_settlement=dict(available_at_ns="1790000000020000001",
                                                 payout_per_share="1", evidence="test payout"))
        with patch.object(bridge, "researcher") as client:
            bridge.research_target_register(target)
            sent = client.return_value.request.call_args.args[1]
            self.assertEqual(sent["prediction_settlement"]["available_at_ns"], 1790000000020000001)
            self.assertEqual(sent["execution_scope"], target["execution_scope"])
            with self.assertRaises(bridge.BridgeFault):
                bridge.research_target_register({**target, "quote": "USD"})
            with self.assertRaises(bridge.BridgeFault):
                bridge.research_experiments({"action": "arbitrary", "input": {}})
            client.return_value.request.assert_called_once()

