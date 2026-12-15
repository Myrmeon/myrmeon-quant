import json
import unittest
from interval_summary import summarize


class TestShadowCosts(unittest.TestCase):
    def test_paper_resumed_before_start(self):
        expired = dict(type="paper_result", id="order", reason="RESTART_BEFORE_LOCAL_MATCH",
                       result=dict(state="EXPIRED_WITHOUT_MATCH", fills=[], shares="0", paid="0", fee="0"))
        rows = [expired, dict(type="start", mode="PAPER"), dict(type="end", mode="PAPER", paper={})]
        def report(log):
            return summarize(map(json.dumps, log), {}, mode="PAPER")
        self.assertEqual(report(rows)["paper"]["result_counts"], {"EXPIRED_WITHOUT_MATCH": 1})
        for bad in (rows[::2], [expired] + rows, rows[:2]):
            with self.assertRaises(ValueError):
                report(bad)
        expired["result"]["paid"] = "1"
        with self.assertRaises(ValueError):
            report(rows)

    def test_book_faults_do_not_count_stale_reference_as_book_error(self):
        rows = [dict(type="start", mode="SHADOW", outcome_aliases=["one", "two"]),
                dict(type="tick", status="BOOK_UNREADY", decision=dict(sources={
                    "one": {"error": "NO_ASK"}, "two": {"error": "NO_ASK"}, "ref": {"error": "STALE"}})),
                dict(type="end")]
        data = summarize(map(json.dumps, rows), {})
        self.assertEqual(data["unready_tick_errors"], {"NO_ASK": 1})
        self.assertEqual(set(data["unready_sources"]), {"one", "two"})

    def test_routes_are_not_event_counts(self):
        rows = [dict(type="start", mode="SHADOW"),
                dict(type="book_route", venue="polymarket", source="REST"),
                dict(type="snapshot_error"), dict(type="disconnect"),
                dict(type="archive", missing=2, frames=5, close_error="failed"),
                dict(type="end", book_selections={"REST": 3})]
        report = summarize(map(json.dumps, rows), {})
        self.assertEqual(report["book_route_events"], {"polymarket.REST": 1})
        self.assertEqual(report["book_selections"], {"REST": 3})
        self.assertEqual(report["feed_issues"], {"snapshot_error": 1, "disconnect": 1})
        self.assertEqual(report["book_archives"], {"files": 1, "missing": 2, "frames": 5, "close_errors": 1})

    def test_paper_receipts(self):
        rows = [{"type":"paper_open"}, {"type":"start","mode":"PAPER"},
                {"type":"paper_result","id":"a","result":{"state":"PARTIAL","paid":"1.20","fee":"0.02"}},
                {"type":"end","mode":"PAPER","paper":{"unsettled":1},"ticks":3}]
        data = summarize(map(json.dumps,rows), {}, mode="PAPER")
        self.assertEqual(data["paper"]["run_paid_including_fee"], "1.20")
        self.assertEqual(data["paper"]["run_fees"], "0.02")
        self.assertEqual(data["paper"]["run_settlements"], 0)
        self.assertEqual(data["ticks"], 3)
        with self.assertRaises(ValueError):
            summarize(map(json.dumps,rows[:-1]+rows[-2:]), {}, mode="PAPER")

    def test_same_signal_only(self):
        rows = [dict(type="start", mode="SHADOW")]
        for i in ("a", "b"):
            rows.append(dict(type="tick", status="SELECTED", decision=dict(
                timing=dict(sources=dict(y=dict(event_age_ns=None))),
                actions=[dict(intent_id=i, target="y")])))
            for delay, paid in [(100, "1"), (200, "1.2" if i == "a" else None)]:
                result = dict(state="FILLED", shares="2", paid=paid, fee="0.1") if paid else dict(state="UNKNOWN")
                rows.append(dict(type="shadow_execution", order=dict(id=i, instrument="token"),
                                 variant="control", basis="local", delay_ms=delay,
                                 cases=[dict(slippage_ticks=0, result=result)]))
        rows.append(dict(type="end"))
        report = summarize(map(json.dumps, rows), {})
        first, second = report["execution"]
        self.assertEqual(first["fee"], "0.2")
        self.assertEqual(second["paired_cost"]["paired_fills"], 1)
        self.assertEqual(second["paired_cost"]["baseline_only_fills"], 1)
        self.assertEqual(second["paired_cost"]["mean_paid_per_share_delta"], "0.1")
        self.assertIsNone(second["settled_only_pnl"])
        self.assertEqual(report["observed_row_coverage"]["y"]["event_age"], 0)


if __name__ == "__main__":
    unittest.main()
