"""Checksum/alias/window/page-quality contracts without MCP or native services."""
import asyncio
from copy import deepcopy
import unittest
from unittest.mock import patch

import backtest_client as client
from test_candles import START, SECOND, trade

DIGEST = "a" * 64
SOURCE = "b" * 64
BINDING = trade()["binding"]
WINDOW = {"start_ns": START, "end_ns": START + 2 * SECOND}


def page(rows, after=None, *, quality=None, digest=SOURCE):
    return {"dataset_id": "exact", "source_digest": digest, "visibility_clock": "available_at_ns", "total_events": 2,
            "quality": quality or {"status": "COMPLETE", "alias": "ticks", "channel": "INDIVIDUAL_TRADE"},
            "archive_quality": {"integrity": "COMPLETE"}, "rows": rows, "next_offset": after}


class Pages:
    def __init__(self, values):
        self.values = list(values)
        self.calls = []

    async def call(self, tool, args):
        self.calls.append((tool, args))
        return deepcopy(self.values.pop(0))


class ChartPageTests(unittest.IsolatedAsyncioTestCase):
    async def test_each_page_pins_checksum_digest_binding_and_retains_gap(self):
        quality = {"status": "GAP", "alias": "ticks", "channel": "INDIVIDUAL_TRADE"}
        session = Pages([page([trade()], 1, quality=quality), page([trade(2, at=START + SECOND)], quality=quality)])
        result = await client.chart_window_result(session, "exact", WINDOW, 1000, DIGEST, channel="INDIVIDUAL_TRADE", binding=BINDING)
        self.assertEqual(result.quality["status"], "GAP")
        self.assertEqual(result.counts["visible_trades"], 2)
        self.assertTrue(all(args["expected_sha256"] == DIGEST for _, args in session.calls))
        self.assertEqual(result.source_ref["source_digest"], SOURCE)

    async def test_every_page_digest_is_checked(self):
        session = Pages([page([trade()], 1), page([trade(2)], digest="c" * 64)])
        with self.assertRaisesRegex(client.BacktestError, "DATASET_CHANGED"):
            await client.chart_window_result(session, "exact", WINDOW, 1000, channel="INDIVIDUAL_TRADE", binding=BINDING)

    async def test_quality_cannot_change_from_gap_to_complete_on_another_page(self):
        gap = {"status": "GAP", "alias": "ticks", "channel": "INDIVIDUAL_TRADE"}
        session = Pages([page([trade()], 1, quality=gap), page([trade(2)])])
        with self.assertRaisesRegex(client.BacktestError, "QUALITY_CHANGED"):
            await client.chart_window_result(session, "exact", WINDOW, 1000, channel="INDIVIDUAL_TRADE", binding=BINDING)

    async def test_missing_digest_or_quality_is_an_error_not_an_empty_success(self):
        for key, code in (("source_digest", "DIGEST_UNAVAILABLE"), ("quality", "QUALITY_UNAVAILABLE")):
            value = page([trade()])
            value.pop(key)
            with self.subTest(key=key), self.assertRaisesRegex(client.BacktestError, code):
                await client.chart_window_result(Pages([value]), "exact", WINDOW, 1000, channel="INDIVIDUAL_TRADE", binding=BINDING)

    async def test_cursor_cannot_skip_repeat_or_return_empty_more(self):
        for value in (page([trade()], 100), page([trade()], 0), page([], 1)):
            with self.assertRaisesRegex(client.BacktestError, "CURSOR_INVALID"):
                await client.chart_window_result(Pages([value]), "exact", WINDOW, 1000, channel="INDIVIDUAL_TRADE", binding=BINDING)

    async def test_history_is_available_clock_but_projection_is_source_clock(self):
        late = trade(at=START + SECOND, available=START + 51 * SECOND)
        old = trade(2, at=START - SECOND, available=START + SECOND)
        session = Pages([page([old, late])])
        result = await client.chart_window_result(session, "exact", {**WINDOW, "as_of_ns": START + 52 * SECOND}, 1000,
                                                  channel="INDIVIDUAL_TRADE", binding=BINDING)
        self.assertEqual(session.calls[0][1]["end_ns"], START + 52 * SECOND)
        self.assertEqual(result.counts["visible_trades"], 1)
        self.assertEqual(result.series.candles[0].opened_ms, (START + SECOND) // 1_000_000)
        self.assertEqual(result.window["end_ns"], WINDOW["end_ns"])

    async def test_v1_chart_window_trade_signature_is_compatible(self):
        row = trade(channel="TRADE")
        value = page([row], quality={"status": "COMPLETE", "channel": "TRADE"})
        series = await client.chart_window(Pages([value]), "exact", WINDOW, 60_000)
        self.assertEqual(series.candles[0].close, "100")

    async def test_wrong_market_or_alias_is_refused(self):
        row = trade()
        row["binding"]["alias"] = "same-symbol-other-source"
        with self.assertRaisesRegex(client.BacktestError, "BINDING_MISMATCH"):
            await client.chart_window_result(Pages([page([row])]), "exact", WINDOW, 1000,
                                               channel="INDIVIDUAL_TRADE", binding=BINDING)


class ReplaySourceTests(unittest.TestCase):
    def report(self, sources=None):
        return {"execution_scope": {key: BINDING[key] for key in ("venue", "product", "instrument")},
                "data_quality": {"sources": sources or [{"alias": "ticks", "channel": "INDIVIDUAL_TRADE", "input_sha256": DIGEST}]}}

    def run_with_session(self, report, session, **options):
        with patch.object(client, "run", side_effect=lambda callback, **_: asyncio.run(callback(session))):
            return client.replay_candles(report, WINDOW, 1000, detailed=True, **options)

    def test_exact_alias_market_and_checksum_not_same_symbol_fallback(self):
        dataset = {"dataset_id": "exact", "availability": "LOCAL_AVAILABLE", "binding": BINDING}
        wrong = {"dataset_id": "wrong", "availability": "LOCAL_AVAILABLE", "binding": {**BINDING, "alias": "another"}}
        session = Pages([{"datasets": [wrong, dataset]}, page([trade()]), page([trade()])])
        projected = self.run_with_session(self.report(), session)
        self.assertEqual(projected.source_ref["dataset_id"], "exact")
        for tool, args in session.calls[1:]:
            self.assertEqual(tool, "read_market_history")
            self.assertEqual(args["dataset_id"], "exact")
            self.assertEqual(args["expected_sha256"], DIGEST)

    def test_ambiguous_real_trade_inputs_require_explicit_source_choice(self):
        report = self.report([{"alias": "ticks", "channel": "INDIVIDUAL_TRADE", "input_sha256": DIGEST},
                              {"alias": "aggregate", "channel": "TRADE", "input_sha256": "d" * 64}])
        with self.assertRaises(client.BacktestError) as caught, patch.object(client, "run") as run:
            client.replay_candles(report, WINDOW)
        self.assertEqual(caught.exception.code, "MARKET_CHART_SOURCE_AMBIGUOUS")
        run.assert_not_called()
        dataset = {"dataset_id": "exact", "availability": "CACHE_PRESENT", "binding": BINDING}
        result = self.run_with_session(report, Pages([{"datasets": [dataset]}, page([trade()]), page([trade()])]), source_alias="ticks")
        self.assertEqual(result.source_ref["channel"], "INDIVIDUAL_TRADE")

    def test_report_checksum_conflict_does_not_fall_back_to_any_catalog_trade(self):
        report = self.report()
        report["research_window"] = {"sources": [{"source": "ticks", "input_sha256": "e" * 64}]}
        with self.assertRaisesRegex(client.BacktestError, "INPUT_IDENTITY_CONFLICT"):
            client.replay_sources(report)

    def test_legacy_report_without_trade_input_does_not_invent_candles_from_fills(self):
        report = self.report([{"alias": "book", "channel": "BOOK_SNAPSHOT", "input_sha256": DIGEST}])
        report["fills_log"] = [trade()]
        with patch.object(client, "run") as run:
            self.assertIsNone(client.replay_candles(report, WINDOW))
        run.assert_not_called()

    def test_unpinned_or_invalid_hash_source_is_refused(self):
        for source in ({"alias": "ticks", "channel": "TRADE"}, {"alias": "ticks", "channel": "TRADE", "input_sha256": "no"}):
            with self.assertRaisesRegex(client.BacktestError, "IDENTITY_UNAVAILABLE"):
                client.replay_sources(self.report([source]))

    def test_same_symbol_without_original_alias_is_unavailable(self):
        dataset = {"dataset_id": "wrong", "availability": "LOCAL_AVAILABLE", "binding": {**BINDING, "alias": "wrong"}}
        with self.assertRaisesRegex(client.BacktestError, "PINNED_SOURCE_UNAVAILABLE"):
            self.run_with_session(self.report(), Pages([{"datasets": [dataset]}]))


if __name__ == "__main__":
    unittest.main()
