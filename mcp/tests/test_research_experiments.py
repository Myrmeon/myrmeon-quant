"""Offline proofs for the experiment journal, prediction segments and holdout tool."""
from copy import deepcopy
from decimal import Decimal
import hashlib
import json
from pathlib import Path
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

import myrmeon_mcp_experiments as exp
import myrmeon_mcp_segments as segments
import myrmeon_mcp_workbench as wb
from myrmeon_mcp_rustbridge import BridgeError
from myrmeon_mcp_schema import validate, SchemaViolation

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools/research/polymarket"))
import holdout
import replay_segments


class Experiments(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        self.product = SimpleNamespace(state=root / "alice", data_root=root, principal="alice")
        self.report = root / "research-reports/topic/a.md"
        self.report.parent.mkdir(parents=True)
        self.report.write_bytes(b"analysis")
        ref = {"id": "topic/a.md", "sha256": hashlib.sha256(b"analysis").hexdigest()}
        self.ledger = Mock()
        self.ledger.iter_tasks.return_value = []
        self.row = dict(market="prediction", contract="C", direction="Up", hypothesis="test",
                        parameter_version="v1", parameters={"threshold": "0.5"}, status="COMPLETE",
                        window={"start_utc": "2026-01-01T00:00:00Z", "end_utc": "2026-01-02T00:00:00Z"},
                        sources=[ref], execution="estimates", fees="included", slippage="unknown", latency="unknown",
                        initial_capital="100", metrics={"ending": "93"}, result="93", sample_size=3,
                        report=ref, evidence=[ref], task_ids=[])

    def register(self, **args):
        row = {**self.row, **args}
        validate(exp.SCHEMAS["register_research_experiment"], row)
        return exp.register(self.product, row, self.ledger)["experiment"]

    def test_immutable_preview_retry_links_and_ownership(self):
        self.register(preview=True)
        self.assertFalse(self.product.state.exists())
        first = self.register()
        self.assertEqual(first, self.register())
        second = self.register(parent_id=first["experiment_id"], parameters={"threshold": ".6"})
        self.assertEqual(second["lineage_id"], first["experiment_id"])
        self.assertNotEqual(first["parameter_sha256"], second["parameter_sha256"])
        self.assertEqual(exp.load(self.product, first["experiment_id"]), first)
        other = SimpleNamespace(principal="bob", state=self.product.state.parent / "bob")
        with self.assertRaises(BridgeError):
            exp.load(other, first["experiment_id"])
        self.ledger.get_task.return_value = {"principal": "bob", "task_type": "BACKTEST"}
        with self.assertRaises(BridgeError):
            self.register(task_ids=["task-111"])
        self.ledger.get_task.return_value["principal"] = "alice"
        self.register(task_ids=["task-111"])
        self.assertFalse(exp.timeline(self.product, {"task_id": "task-11"}, self.ledger)["experiments"])
        self.ledger.create_task.assert_not_called()

    def test_cursor_ties_more_than_fifty_and_filters(self):
        with patch.object(exp.time, "time_ns", return_value=100):
            keys = {self.register(status="SKIPPED", parameters={"n": n})["experiment_id"] for n in range(53)}
        self.ledger.iter_tasks.return_value = [
            dict(principal=name, task_type="BACKTEST", task_id=f"task-{name}", state="SUCCEEDED", created_at_ns=100)
            for name in ("alice", "bob")]
        query = {"source": "ALL", "limit": 13}
        seen = []
        while True:
            result = exp.timeline(self.product, query, self.ledger)
            seen.extend(r.get("experiment_id") or r["task_id"] for r in result["experiments"])
            if not result["before"]:
                break
            query["before"] = result["before"]
        self.assertEqual(seen, sorted(keys | {"task-alice"}, reverse=True))

    def test_pins_missing_traversal_and_invalid_dates(self):
        for path in ("../report.md", "/report.md", "a\\b.md", "C:/x.md", "x.md:stream"):
            with self.assertRaises(BridgeError):
                self.register(report={**self.row["report"], "id": path})
        with self.assertRaises(BridgeError):
            self.register(window={**self.row["window"], "start_utc": "2026-01-01"})
        row = self.register()
        self.report.write_bytes(b"different")
        self.assertEqual(exp.integrity(self.product, row)["report"], "HASH_MISMATCH")
        with self.assertRaises(BridgeError):
            self.register(status="FAILED")
        self.report.unlink()
        self.assertEqual(exp.integrity(self.product, row)["report"], "MISSING")

    def test_segment_scope_and_payout(self):
        with self.assertRaises(SchemaViolation):
            validate(segments.SCHEMAS["record_prediction_books"],
                     dict(capture_id="../escape", market="btc-15m", seconds=1, ws="other"))
        with self.assertRaises(BridgeError):
            segments.select(self.product, self.product.state, {"status": "PARTIAL"}, [])
        scope = {"venue": "polymarket", "product": "PREDICTION_CLAIM", "instrument": "pm." + "a"*64}
        target = dict(target_id="book", execution_scope=scope, base=scope["instrument"], quote="pUSD",
                      fee_bps=500, capital="100")
        with self.assertRaises(BridgeError):
            wb.register_target(self.product, {**target, "base": "other"})
        for evidence in ("", "  "):
            with self.assertRaises(BridgeError):
                wb.register_target(self.product, {**target, "prediction_settlement": {
                    "available_at_ns": 100, "payout_per_share": "1", "evidence": evidence}})

    def test_rolling_windows_use_new_market_and_stop_at_deadline(self):
        folder = self.product.state
        folder.mkdir()
        for asset in ("btc", "eth"):
            args = dict(capture_id="bounded", market=asset + "-15m", seconds=30, outcome="Up")
            (folder / "request.json").write_text(json.dumps(args), encoding="utf8")
            clock = [890]
            def advance(seconds):
                clock[0] += seconds
            def resolve(host, route, params):
                return {"id": str(int(clock[0])), "slug": route.split("/")[-1]}, {}
            with (patch.object(segments.time, "time", side_effect=lambda: clock[0]),
                  patch.object(segments.time, "sleep", side_effect=advance),
                  patch("myrmeon_mcp_polymarket.read_public", side_effect=resolve) as public,
                  patch.object(segments.subprocess, "run", return_value=SimpleNamespace(returncode=0)) as reader):
                segments.record(folder, folder)
                self.assertEqual([call.args[1].split("/")[-1] for call in public.call_args_list],
                                 [asset + "-updown-15m-0", asset + "-updown-15m-900"])
                self.assertEqual([c.args[0][-2] for c in reader.call_args_list], ["890", "900"])
                self.assertEqual(clock[0], 920)
                self.assertEqual(len(segments.status(folder)["windows"]), 2)

    def test_native_archive_gap_requires_new_snapshot(self):
        rows = []
        for seq, channel in enumerate(["BOOK_SNAPSHOT", "disconnect", "BOOK_DELTA", "BOOK_SNAPSHOT"], 1):
            event = dict(channel=channel, source_generation=1, source_sequence=seq, occurrence=str(seq),
                         available_at_ns=seq, binding={}, rules_version="1", provenance="test", continuity="COMPLETE",
                         payload={"asks": [dict(price=".6", qty="2")], "bids": [dict(price=".4", qty="2")]})
            row = dict(raw_seq=seq, raw_session="capture", event=event,
                       schema="disconnect" if seq == 2 else replay_segments.EVENT)
            rows.append(json.dumps(row).encode())
        report = dict(first_seq=1, session="capture", readback={"content_sha256": hashlib.sha256(b"".join(rows)).hexdigest()})
        with patch.object(replay_segments, "records", return_value=rows):
            spans, excluded, _ = replay_segments.scan(None, report, 1)
        self.assertEqual([s["first_raw_seq"] for s in spans], [1, 4])
        self.assertEqual(excluded[-1]["reason"], "WAITING_FOR_COMPLETE_SNAPSHOT")


def event(second, **values):
    stamp = second * holdout.SECOND
    return dict(occurred_at_ns=stamp, received_at_ns=stamp, available_at_ns=stamp, **values)


class Validation(unittest.TestCase):
    def setUp(self):
        self.rules = dict(discovery=[2000*holdout.SECOND, 3000*holdout.SECOND], holdout=[0, 2000*holdout.SECOND],
                          max_age_ns=15*holdout.SECOND, pullback="0.05", minimum="0.5")
        self.market = dict(id="m1", open_ns=0, mode="continuous", fee_rate="0.05",
                           observations=[event(290, price=".65"), event(419, price=".55")],
                           books=[event(t, kind="snapshot", seq=i, continuity="COMPLETE", asks=[[".55", "2"], [".56", "1"]])
                                  for i, t in enumerate([422, 482])],
                           settlement={"available_at_ns": 910*holdout.SECOND, "payout": "1", "evidence": "controlled"})

    def test_freeze_visibility_gaps_and_partial_depth(self):
        with self.assertRaises(ValueError):
            holdout.freeze({**self.rules, "holdout": [0, 2001*holdout.SECOND]})
        lock = holdout.freeze(deepcopy(self.rules))
        lock["rules"]["minimum"] = ".1"
        with self.assertRaises(ValueError):
            holdout.evaluate(lock, [self.market])
        lock = holdout.freeze(self.rules)
        results = holdout.evaluate(lock, [self.market])["scenarios"]
        self.assertEqual(len(results), 32)
        base = results["all/7/fixed5/0/2"]
        self.assertEqual(base["counts"]["PARTIAL"], 1)
        self.assertGreater(base["cash"], results["all/7/fixed5/0.01/2"]["cash"])
        self.assertEqual(base["cash"], Decimal(100) + base["net_realized"])
        self.market["books"].insert(1, event(425, kind="gap"))
        results = holdout.evaluate(lock, [self.market])["scenarios"]
        self.assertEqual(results["all/7/fixed5/0/10"]["counts"]["NO_VISIBLE_BOOK"], 1)
        self.assertEqual(results["paired/8/fixed5/0/10"]["samples"], 0)
        self.market["observations"][1]["available_at_ns"] = 421*holdout.SECOND
        self.assertEqual(holdout.signal(self.market, self.rules), "MISSING_SIGNAL")

    def test_no_unconfirmed_profit_or_duplicated_cash(self):
        del self.market["settlement"]
        asks = [(Decimal(".5"), Decimal(100))]
        rows = [(n, {**self.market, "id": str(n)}, asks) for n in range(50)]
        report = holdout.account(rows, True, Decimal(0), 100)
        self.assertGreater(report["counts"]["INSUFFICIENT_CASH"], 0)
        self.assertEqual(report["cash"] + report["committed_cost"], 100)
        self.assertEqual(report["settled"], 0)
        self.assertIsNone(report["win_rate"])
        self.assertLessEqual(holdout.account(rows[:1], False, Decimal(0), 100)["committed_cost"], 5)

