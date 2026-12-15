"""Offline public series request and identity checks."""
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

from myrmeon_mcp_product import BridgeError, Product


class PublicSeries(unittest.TestCase):
    def test_retry_and_authority(self):
        with tempfile.TemporaryDirectory() as d, patch("subprocess.Popen") as launch:
            root = Path(d)
            (root/"myrmeon-strategy-worker.exe").touch()
            def client(name):
                return Product(None, root, SimpleNamespace(components_bin=root/"components.exe"), name, None)
            owner = client("owner")
            args = dict(command_id="example", seconds=15, spec={"schema":"interval-series/1","mode":"SHADOW"})
            def submit(**changes):
                return owner.call("run_interval_series", {**args, **changes}, None)
            run = submit()
            self.assertEqual(run, submit())
            for change in (dict(seconds=20), dict(spec=dict(args["spec"],mode="LIVE")),
                           dict(spec=dict(args["spec"],series_authority={}))):
                with self.assertRaises(BridgeError):
                    submit(**change)
            with self.assertRaises(BridgeError):
                client("other").call("read_interval_series",dict(run_id=run["run_id"]),None)
            launch.assert_called_once()


if __name__=="__main__":
    unittest.main()
