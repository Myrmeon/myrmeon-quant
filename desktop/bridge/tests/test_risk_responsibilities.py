"""Offline desktop projection, without any account or trading process."""
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import workbench_bridge as bridge


class Obligations(unittest.TestCase):
    def test_stale_foreign_or_missing_observations_do_not_claim_clear(self):
        with tempfile.TemporaryDirectory() as root, patch.object(bridge, "_require_lane_reader", return_value="viewer"), patch.object(bridge.time, "time_ns", return_value=10_000_000_000):
            directory = Path(root)
            path = directory / "status.json"
            config = {"status_file": str(path)}
            self.assertIsNone(bridge._responsibility_snapshot(directory, config, "viewer"))
            def save(at):
                path.write_text(json.dumps({"responsibilities": {"schema":"myrmeon-responsibilities/1",
                    "as_of_ns":at, "orders_state":"CLEAR", "economic_state":"PENDING", "position_count":1,
                    "control_token":"excluded"}}),encoding="utf8")
            save(9_000_000_000)
            self.assertIsNone(bridge._responsibility_snapshot(directory, config, "other"))
            self.assertIsNone(bridge._responsibility_snapshot(directory.parent, config, "viewer"))
            view = bridge._responsibility_snapshot(directory, config, "viewer")
            self.assertTrue(view["fresh"])
            self.assertEqual((view["orders_state"], view["economic_state"]), ("CLEAR","PENDING"))
            self.assertNotIn("control_token", view)
            for stale in [1, 10_000_000_001]:
                save(stale)
                view = bridge._responsibility_snapshot(directory, config, "viewer")
                self.assertFalse(view["fresh"])
                self.assertNotIn("orders_state", view)
