"""Verify the synthetic three-way Replay example and the Python callback contract."""
import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Event
import unittest

EXAMPLE = Path(__file__).resolve().parents[1] / "examples" / "custom-strategy"
sys.path.insert(0, str(EXAMPLE))
import run as demo
import myrmeon_strategy as sdk
from myrmeon_export import export_native


class CustomStrategy(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory(prefix="myrmeon strategy test ")
        self.addCleanup(temp.cleanup)
        self.directory = Path(temp.name)
        self.config = self.directory / "config.json"
        self.out = self.directory / "report.json"

    def run_callback(self, callback, **options):
        demo.write_book(self.directory)
        digest = options.pop("digest", sdk.source_sha256(callback))
        demo.write_config(self.config, demo.custom_rules("PYTHON", digest))
        return sdk.run_replay(self.replay, self.config, self.out, on_event=callback,
                              name=demo.NAME, version=demo.VERSION, **options)

    def test_three_routes(self):
        reports = demo.run_three(self.replay, self.directory)
        reference = reports["declarative"]
        self.assertEqual(set(reports), {"declarative", "rust", "python"})
        for route, report in reports.items():
            with self.subTest(route=route):
                self.assertEqual(report["fills"], 2)
                self.assertEqual([(r["at_ns"], r["side"], r["qty"], r["price"]) for r in report["fills_log"]],
                                 [(110, "BUY", "1", "101"), (140, "SELL", "1", "105")])
                self.assertEqual(demo.balances(report), {"BTC": "0", "USDT": "504"})
                for key in ("fills_log", "ledger", "ledger_digest"):
                    self.assertEqual(report[key], reference[key])

    def test_native_export_preserves_decisions_and_needs_no_python_driver(self):
        callback = self.run_callback(demo.on_event)
        source = EXAMPLE / "inventory_target.py"
        rules = demo.custom_rules("PYTHON",sdk.source_sha256(demo.on_event))
        native = export_native(source, rules)
        self.assertNotIn("PYTHON",json.dumps(native))
        self.assertNotIn("STRATEGY_OUTPUT",json.dumps(native))
        demo.write_config(self.config,native)
        report = self.directory / "native.json"
        subprocess.run([self.replay,"--config",self.config,"--out",report],check=True,
                       timeout=30,stdout=subprocess.DEVNULL)
        replay=json.loads(report.read_bytes())
        for k in ("fills_log","ledger","ledger_digest"):
            self.assertEqual(callback[k],replay[k])
        with self.assertRaises(ValueError):
            export_native(source,demo.custom_rules("PYTHON","0"*64))
        invalid = self.directory / "unsupported.py"
        invalid.write_bytes(source.read_bytes()+b"\nraise AssertionError()\n")
        with self.assertRaises(ValueError):
            export_native(invalid,demo.custom_rules("PYTHON",hashlib.sha256(invalid.read_bytes()).hexdigest()))

    def test_source_identity(self):
        raw = (EXAMPLE / "inventory_target.py").read_bytes()
        self.assertEqual(sdk.source_sha256(demo.on_event), hashlib.sha256(raw).hexdigest())

        def unexpected(frame):
            self.fail("callback ran with a different source digest")

        with self.assertRaisesRegex(ValueError, "source_sha256"):
            self.run_callback(unexpected, digest=sdk.source_sha256(demo.on_event))
        with self.assertRaises(TypeError):
            sdk.source_sha256(len)

    def test_check_every_request_before_dispatch(self):
        identity = dict(name=demo.NAME, version=demo.VERSION, source_sha256=sdk.source_sha256(demo.on_event))
        step = dict(identity, schema="myrmeon-strategy-step/1", id="abc", time_ns="123", inputs={"bid": "100"})

        def unexpected(frame):
            self.fail("invalid step reached the callback")

        for key, value in (("schema", "unknown"), ("credentials", {}), ("id", ""), ("time_ns", 0), ("name", "wrong"),
                           ("version", 2), ("version", True), ("source_sha256", "1" * 64), ("inputs", {"bid": 1.0})):
            with self.subTest(key=key), self.assertRaises(ValueError):
                sdk._reply({**step, key: value}, identity, {"target"}, unexpected)

    def test_unavailable_value_produces_no_trades(self):
        times = []

        def unavailable(frame):
            self.assertEqual(set(frame), {"schema", "name", "version", "source_sha256", "id", "time_ns", "inputs"})
            self.assertEqual(set(frame["inputs"]), {"bid", "position", "entry", "exit", "size"})
            times.append(int(frame["time_ns"]))
            return {"target": None}

        report = self.run_callback(unavailable)
        self.assertEqual(times, [100, 110, 120, 130, 140, 150] * 2)
        self.assertEqual(report["fills"], 0)
        self.assertEqual(demo.balances(report)["USDT"], "500")

    def test_invalid_outputs(self):
        for result in (None, {}, {"other": "1"}, {"target": 1.0}, {"target": "NaN"},
                       {"target": "0.000000001"}, {"target": "1", "extra": "0"}):
            with self.subTest(result=result), self.assertRaisesRegex(ValueError, "outputs"):
                self.run_callback(lambda frame: result)

    def test_callback_error_and_timeout(self):
        def error(frame):
            raise RuntimeError("callback failed")

        with self.assertRaisesRegex(RuntimeError, "callback failed"):
            self.run_callback(error)

        release = Event()

        def blocked(frame):
            release.wait(5)
            return {"target": None}

        try:
            with self.assertRaises(TimeoutError):
                self.run_callback(blocked, timeout=0.5)
        finally:
            release.set()

    def test_python_requires_explicit_driver(self):
        demo.write_book(self.directory)
        demo.write_config(self.config, demo.custom_rules("PYTHON", sdk.source_sha256(demo.on_event)))
        result = subprocess.run([self.replay, "--config", self.config, "--out", self.out],
                                stdin=subprocess.DEVNULL, capture_output=True, timeout=10)
        self.assertNotEqual(result.returncode, 0, result.stdout)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--replay", type=Path, required=True, help="Path to myrmeon-replay")
    CustomStrategy.replay = parser.parse_args().replay.resolve(strict=True)
    unittest.main(argv=[sys.argv[0]], verbosity=2)
