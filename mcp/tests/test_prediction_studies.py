"""No network, real paths or market data."""

from decimal import Decimal as D
import json
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest import TestCase

import myrmeon_mcp_studies as api
from myrmeon_mcp_schema import validate
from myrmeon_mcp_rustbridge import BridgeError
from myrmeon_mcp_experiments import timeline

h = api.engine()


def market(t=1000, **options):
    return dict(
        dict(
            asset="coin",
            market=str(t),
            slot=t,
            up=1,
            fee=".05",
            close=t + 900,
            snap=[
                [280, 0.6, 0.7, 50, 0.3, 0.4, 50],
                [419, 0.5, 0.6, 50, 0.4, 0.5, 50],
                [421, 0.1, 0.2, 20, 0.6, 0.8, 5],
                [423, 0.4, 0.5, 6, 0.4, 0.5, 10],
                [451, 0.5, 0.6, 20, 0.3, 0.4, 10],
            ],
        ),
        **options
    )


def run(rows, **kw):
    lock = h.study_lock(kw, h.digest(rows))
    return h.evaluate_study(lock, rows, h.digest(rows))


class Studies(TestCase):
    def test_arrival_and_future(self):
        r = run([market()])
        x = r["rows"][0]
        self.assertEqual((x["target"], x["sample"], x["wait"]), (1422, 1423, 1))
        self.assertTrue(x["partial"])
        self.assertIsNone(x["exchange"])
        self.assertEqual(x["price"], D(".5"))
        self.assertEqual(x["fee"], D(".075"))
        self.assertEqual(r["scenarios"][1]["paired"]["n"], 1)
        self.assertEqual(run([market()], max_age=0)["rows"][0]["reason"], "STALE")
        bad = market()
        bad["snap"][-1] = dict(visible=450, received=451)
        with self.assertRaises(ValueError):
            run([bad])

    def test_source_integrity(self):
        with self.assertRaises(ValueError):
            run([market(), market()])
        with self.assertRaises(ValueError):
            run([market()], excluded=["1000"])
        with self.assertRaises(ValueError):
            run([market()], split=[0, 2000, 1000, 3000])
        with self.assertRaises(ValueError):
            run([market(), market(1500)], split=[0, 1200, 1400, 3000])
        r = market()
        r["snap"].reverse()
        with self.assertRaises(ValueError):
            run([r])
        r = market()
        r["snap"].append(r["snap"][-1])
        self.assertEqual(run([r])["audit"]["repeated_frame"], 1)
        r["snap"][-1] = [451, 0.3, 0.4, 1, 0.3, 0.4, 1]
        with self.assertRaises(ValueError):
            run([r])

    def test_gaps_depth_and_no_future_selection(self):
        a = market()
        a["snap"].pop()
        r = run([a])
        self.assertEqual(r["scenarios"][0]["paired"]["n"], 0)
        self.assertEqual(r["scenarios"][0]["estimated"], 1)
        self.assertEqual(r["scenarios"][1]["status"], "MISSING_DATA")
        self.assertEqual(run([market(gaps=[[421, 424]])])["rows"][0]["reason"], "GAP")
        a["snap"][-1][3] = 1
        self.assertEqual(run([a])["rows"][0]["reason"], "DEPTH")

    def test_cash_reserve_and_pending(self):
        r = run([market(), market(1100), market(2000, close=None)], reserve_cap=".10")
        self.assertEqual(r["rows"][1]["reason"], "PENDING_SETTLEMENT")
        s = r["scenarios"][0]
        self.assertEqual(s["locked"], D(".10"))
        self.assertEqual(s["unsettled"], 1)
        self.assertEqual(s["total_at_cost"], s["cash"] + s["locked"] + r["rows"][2]["spent"])

    def test_curves_and_proxy(self):
        r = run([market()], curves=["archive", dict(rate=".05", exponent=2)], delays=[2])
        self.assertEqual(r["rows"][1]["fee"], D(".01875"))
        r = run([market(trades=[[424, 1, 0.25, 8]])], evidence="TRADE_PROXY")
        self.assertEqual(r["rows"][0]["price"], D(".25"))
        self.assertEqual(r["evidence"], "TRADE_PROXY")
        self.assertEqual(run([market()], evidence="ARCHIVE_MID")["rows"][0]["price"], D(".45"))

    def test_freeze(self):
        lock = h.study_lock({}, "source")
        lock["rules"]["wait"] = 90
        with self.assertRaises(ValueError):
            h.evaluate_study(lock, [market()], "source")

    def test_register_once_and_filter(self):
        with TemporaryDirectory() as temp:
            root = Path(temp)
            product = SimpleNamespace(principal="owner", data_root=root, state=root / "owner")
            path = root / "research-reports/study-inputs/demo.json"
            path.parent.mkdir(parents=True)
            path.write_text(json.dumps([market(), market(1100)]))

            def call(action, **args):
                name = "read_event_study" if action == "events" else action + "_prediction_study"
                validate(api.SCHEMAS[name], args)
                return api.call(product, name, args, None)

            source = call("read")["inputs"][0]
            lock = call("freeze", **source)
            key = lock["run_id"]
            self.assertEqual(lock, call("freeze", **source))
            path.with_name("copy.json").write_bytes(path.read_bytes())
            self.assertEqual(lock, call("freeze", input_id="copy", sha256=source["sha256"]))
            path.write_text("[]")
            with self.assertRaises(BridgeError):
                call("run", run_id=key)
            path.write_text(json.dumps([market(), market(1100)]))
            result = call("run", run_id=key)
            args = dict(run_id=key, event_id="1000")
            graph = call("events", **args)
            self.assertEqual(graph["layers"][0]["points"], [[-140, .65], [-1, .55]])
            self.assertFalse(graph["layers"][1]["continuous"])
            self.assertEqual(graph["aggregate"]["total"], 2)
            self.assertEqual(graph["aggregate"]["usable"], 2)
            self.assertEqual([m["seconds"] for m in graph["marks"]], [2, 3])
            self.assertEqual(call("events", group="entered", **args)["aggregate"]["total"], 1)
            self.assertEqual(call("events", group="skipped", **args)["aggregate"]["total"], 1)
            self.assertEqual([v["sample"] for v in graph["variants"]], [3, 31])
            original = path.read_bytes()
            path.write_bytes(b"[]")
            changed = call("events", **args)
            self.assertEqual(changed["status"], "INPUT_CHANGED")
            self.assertEqual(changed["aggregate"]["usable"], 0)
            self.assertEqual([s["kind"] for s in changed["layers"]], ["REFERENCE"])
            path.write_bytes(original)
            with self.assertRaises(BridgeError):
                call("events", run_id=key, event_id="no such signal")
            self.assertEqual(result, call("run", run_id=key))
            frozen = call("read", run_id=key)
            self.assertEqual(frozen["entry_rule"]["signal"], "mid_pullback_v1")
            self.assertEqual(frozen["rows"][0]["observations"], [["280", "0.65"], ["419", "0.55"]])
            self.assertEqual(call("read", run_id=key, limit=1)["next_offset"], 1)
            self.assertEqual(call("read", run_id=key, reason="PENDING_SETTLEMENT")["matched"], 1)
            rows = timeline(product, dict(report_id=result["report"]["id"]), None)["experiments"]
            self.assertEqual([r["experiment_id"] for r in rows], [result["experiment_id"]])
            product.principal = "other"
            with self.assertRaises(BridgeError):
                call("read", run_id=key)
            product.principal = "owner"
            (root / "research-reports" / result["export"]["id"]).write_bytes(b"bad")
            with self.assertRaises(BridgeError):
                call("read", run_id=key)

    def test_bias_time_buckets_and_holdout(self):
        result = run([market(), market(2100)], split=[1000, 2000, 2100, 4000], segments=[[2000,3000]])
        self.assertEqual(result["audit"]["same_day_as_discovery"], 1)
        self.assertEqual(result["scenarios"][0]["periods"][0]["n"], 1)
        self.assertEqual(result["scenarios"][0]["timing"]["early"], 1)
        with self.assertRaises(ValueError):
            run([market(decision=421, side=1)], signal="provided_v1")

    def test_price_stress_and_unknown(self):
        r = run([market(close=None)], delays=[2], extras=["0","0.01"])
        self.assertEqual(r["rows"][1]["price"], D(".51"))
        self.assertEqual(r["rows"][1]["fee"], D(".07497"))
        self.assertEqual(r["scenarios"][0]["status"], "UNKNOWN")
        self.assertIsNone(r["scenarios"][0]["realized_subset"])

    def test_mapped_csv(self):
        columns = "condition timestamp bid ask size down_bid down_ask down_size".split()
        with TemporaryDirectory() as temp:
            table = Path(temp)/"quotes.csv"
            table.write_text(",".join(columns)+"\nc,1423000,.4,.5,6,.4,.5,6\n")
            spec = dict(markets=[dict(condition="c", slot=1000)],
                        columns=dict(zip(columns,columns)), units_per_second=1000)
            data = h.pack_study(spec,table)
            self.assertEqual(data[0]["snap"][0][0],423)
