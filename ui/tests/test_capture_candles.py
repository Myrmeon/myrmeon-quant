"""Full verified-stream capture aggregation; all files are isolated fixtures."""
from copy import deepcopy
from hashlib import sha256
import json
from pathlib import Path
import tempfile
import unittest

import zstandard

from market_capture import Capture, CaptureError, history_cache_key, read_history
from test_candles import START, SECOND, trade


def archive(root, events, identity="synthetic-capture", *, feed_records=()):
    root.mkdir(parents=True, exist_ok=True)
    session = "isolated-session"
    raw = []
    for event in events:
        raw.append({"schema": "myrmeon-raw-market-event/1", "event": event})
    raw.extend(deepcopy(feed_records))
    for sequence, row in enumerate(raw, 1):
        row.update(raw_session=session, raw_seq=sequence)
    content = b"".join((json.dumps(row, separators=(",", ":")) + "\n").encode() for row in raw)
    checksum = sha256(content).hexdigest()
    path = root / f"raw-market-{identity}.jsonl.zst"
    path.write_bytes(zstandard.ZstdCompressor().compress(content))
    channels = {}
    for event in events:
        channels[event["channel"]] = channels.get(event["channel"], 0) + 1
    data = {"schema": "myrmeon-market-capture/1", "capture_id": identity, "archive_file": path.name,
            "venue": "binance-spot", "product": "SPOT", "instrument": "BTCUSDT", "mode": "wire", "phase": "ENDED",
            "started_at_ns": START, "ended_at_ns": START + 1000 * SECOND, "source_gaps": 0, "reconnects": 0,
            "channels": channels, "archive": {"schema": "myrmeon-raw-archive-report/1", "session": session,
            "content_sha256": checksum, "complete": True, "integrity": "COMPLETE", "enqueued": len(raw), "written": len(raw),
            "failed": 0, "residual": 0, "readback": {"schema": "myrmeon-raw-readback/1", "content_sha256": checksum,
            "records": len(raw), "unique_records": len(raw), "duplicates": 0, "malformed": 0, "out_of_order": 0,
            "other_session_records": 0, "missing_newline_tail": False, "gap_ranges": []}}}
    manifest = root / f"capture-{identity}.json"
    manifest.write_text(json.dumps(data), encoding="utf-8")
    return Capture(manifest, data), raw


class CaptureCandleTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="capture-candles-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)

    def test_row_201_and_beyond_affect_ohlc_but_preview_is_still_200(self):
        rows = [trade(index + 1, at=START + index * 100_000_000, price=str(100 + index % 5)) for index in range(350)]
        rows[200]["payload"]["price"] = "999"
        rows[349]["payload"].update(price="888", qty="9.9")
        capture, _ = archive(self.root, rows)
        history = read_history(capture, step=1000)
        projected = history["market_series"]
        self.assertEqual((history["records"], len(history["rows"])), (350, 200))
        self.assertEqual(projected.counts["visible_trades"], 350)
        self.assertEqual(len(projected.series.candles), 35)
        self.assertEqual(projected.series.candles[20].high, "999")
        self.assertEqual(projected.series.candles[-1].close, "888")
        self.assertTrue(history["verified"])

    def test_tail_hash_corruption_cannot_return_a_good_prefix_or_chart(self):
        rows = [trade(i + 1, at=START + i * 100_000_000) for i in range(250)]
        capture, raw = archive(self.root, rows)
        raw[-1]["event"]["payload"]["price"] = "999"
        content = b"".join((json.dumps(row, separators=(",", ":")) + "\n").encode() for row in raw)
        capture.archive_path().write_bytes(zstandard.ZstdCompressor().compress(content))
        with self.assertRaisesRegex(CaptureError, "散列"):
            read_history(capture, step=1000, limit=1)

    def test_tail_is_still_verified_after_an_aggregation_error(self):
        rows = [trade(i + 1, at=START + i * SECOND) for i in range(250)]
        capture, raw = archive(self.root, rows)
        raw[-1]["event"]["payload"]["price"] = "999"
        content = b"".join((json.dumps(row, separators=(",", ":")) + "\n").encode() for row in raw)
        capture.archive_path().write_bytes(zstandard.ZstdCompressor().compress(content))
        with self.assertRaisesRegex(CaptureError, "散列"):
            read_history(capture, max_identities=1)

    def test_channel_selection_and_cache_keys_do_not_mix_overlapping_feeds(self):
        capture, _ = archive(self.root, [trade(1, price="100"), trade(2, at=START + SECOND, price="101"),
                                       trade(1, price="9000", qty="20", channel="TRADE")])
        individual = read_history(capture, chart_channel="INDIVIDUAL_TRADE", step=60_000)
        aggregate = read_history(capture, chart_channel="TRADE", step=60_000)
        self.assertEqual(individual["market_series"].series.candles[0].high, "101")
        self.assertEqual(aggregate["market_series"].series.candles[0].high, "9000")
        self.assertNotEqual(history_cache_key(capture, chart_channel="INDIVIDUAL_TRADE"), history_cache_key(capture, chart_channel="TRADE"))

    def test_cache_pins_capture_directory_even_with_same_id_rawsession_and_checksum(self):
        a, _ = archive(self.root / "a", [trade()])
        b, _ = archive(self.root / "b", [trade()])
        self.assertEqual(a.data["archive"]["content_sha256"], b.data["archive"]["content_sha256"])
        self.assertNotEqual(history_cache_key(a), history_cache_key(b))
        self.assertEqual(read_history(a)["market_series"].source_ref["capture_directory"], str(a.path.parent.resolve()))
        self.assertEqual(read_history(b)["market_series"].source_ref["capture_directory"], str(b.path.parent.resolve()))

    def test_cache_identity_includes_window_step_visibility_binding_and_preview_filter(self):
        capture, _ = archive(self.root, [trade()])
        base = history_cache_key(capture)
        requests = ({"window": {"start_ns": START}}, {"step": 1000}, {"as_of_ns": START},
                    {"binding": trade()["binding"]}, {"channel": "BOOK_DELTA"}, {"limit": 1})
        for options in requests:
            self.assertNotEqual(base, history_cache_key(capture, **options))
        capture.data["reconnects"] = 1
        self.assertNotEqual(base, history_cache_key(capture))

    def test_feed_errors_and_reconnects_survive_even_when_not_trade_rows(self):
        capture, _ = archive(self.root, [trade()], feed_records=[
            {"schema": "myrmeon-raw-feed-error/1", "detail": "source interruption"},
            {"schema": "myrmeon-raw-feed-reconnect/1", "generation": 2, "reconnects": 1}])
        result = read_history(capture, channel="INDIVIDUAL_TRADE")
        self.assertEqual(len(result["rows"]), 1)
        self.assertEqual(result["quality"]["feed_errors"], 1)
        self.assertEqual(result["quality"]["feed_reconnect_records"], 1)
        self.assertEqual(result["market_series"].quality["status"], "GAP")
        self.assertEqual(result["market_series"].series.gaps, ())

    def test_book_gap_quality_affects_market_chart_without_making_book_a_trade(self):
        book = trade(900, channel="BOOK_DELTA")
        book.update(continuity="GAP", payload={"kind": "BOOK", "bids": [], "asks": []})
        capture, _ = archive(self.root, [trade(), book])
        result = read_history(capture)
        self.assertEqual(result["market_series"].counts["visible_trades"], 1)
        self.assertEqual(result["market_series"].quality["status"], "GAP")

    def test_source_window_is_separate_from_fifty_second_availability(self):
        rows = [trade(i + 1, at=START + i * SECOND, available=START + (50 + i) * SECOND) for i in range(10)]
        capture, _ = archive(self.root, rows)
        result = read_history(capture, window={"start_ns": START + 2 * SECOND, "end_ns": START + 7 * SECOND},
                              as_of_ns=START + 55 * SECOND, step=1000)["market_series"]
        self.assertEqual(result.counts["visible_trades"], 4)
        self.assertEqual(result.window["observed_start_ns"], START + 2 * SECOND)
        self.assertEqual(result.window["observed_end_ns"], START + 5 * SECOND)
        self.assertEqual([bar.opened_ms for bar in result.series.candles], [(START + i * SECOND) // 1_000_000 for i in range(2, 6)])

    def test_duplicate_economic_trade_in_new_generation_does_not_inflate_volume(self):
        a, b = trade(), trade(2, at=START + SECOND)
        repeated = deepcopy(a)
        repeated.update(source_generation=2, source_sequence=999, available_at_ns=START + 10 * SECOND)
        capture, _ = archive(self.root, [a, b, repeated])
        result = read_history(capture)["market_series"]
        self.assertEqual(result.counts["unique_identities"], 2)
        self.assertEqual(result.counts["duplicates"], 1)
        self.assertEqual(sum(bar.trades for bar in result.series.candles), 2)

    def test_identity_conflict_retains_verified_records_but_refuses_chart(self):
        capture, _ = archive(self.root, [trade(), trade(price="999")])
        result = read_history(capture)
        self.assertTrue(result["verified"])
        self.assertEqual(len(result["rows"]), 2)
        self.assertIsNone(result["market_series"])
        self.assertEqual(result["chart_error"], "MARKET_TRADE_IDENTITY_CONFLICT")

    def test_missing_source_time_is_explicit_and_records_are_available(self):
        row = trade()
        row["occurred_at_ns"] = None
        capture, _ = archive(self.root, [row])
        result = read_history(capture)
        self.assertEqual(result["empty_reason"], "MISSING_SOURCE_TIME")
        self.assertEqual(len(result["rows"]), 1)
        self.assertIsNone(result["market_series"].series)

    def test_book_only_has_records_and_explicit_no_trade_channel(self):
        book = trade(1, channel="BOOK_SNAPSHOT")
        book["payload"] = {"kind": "BOOK", "bids": [], "asks": []}
        capture, _ = archive(self.root, [book])
        result = read_history(capture)
        self.assertEqual(result["empty_reason"], "NO_TRADE_CHANNEL")
        self.assertIsNone(result["market_series"])
        self.assertEqual(len(result["rows"]), 1)

    def test_collecting_even_with_native_readback_cannot_publish_a_chart(self):
        capture, _ = archive(self.root, [trade()])
        capture.data["phase"] = "COLLECTING"
        with self.assertRaises(CaptureError):
            read_history(capture)

    def test_bar_and_identity_limits_are_explicit_chart_errors_not_prefixes(self):
        capture, _ = archive(self.root, [trade(i + 1, at=START + i * SECOND) for i in range(3)])
        for options, code in (({"step": 1000, "max_bars": 2}, "BAR_LIMIT_EXCEEDED"),
                              ({"max_identities": 2}, "IDENTITY_LIMIT_EXCEEDED")):
            result = read_history(capture, **options)
            self.assertTrue(result["verified"])
            self.assertIsNone(result["market_series"])
            self.assertIn(code, result["chart_error"])
            self.assertEqual(result["records"], 3)

    def test_manifest_source_gaps_or_reconnects_are_not_storage_completeness(self):
        capture, _ = archive(self.root, [trade()])
        capture.data.update(source_gaps=1, reconnects=2)
        result = read_history(capture)
        self.assertTrue(result["verified"])
        self.assertEqual(result["market_series"].quality["status"], "GAP")
        self.assertEqual(result["market_series"].series.gaps, ())

    def test_auto_source_time_interval_does_not_use_native_end_wall_time(self):
        capture, _ = archive(self.root, [trade(1), trade(2, at=START + 12 * SECOND)])
        result = read_history(capture)["market_series"]
        self.assertEqual(result.interval_ms, 1000)
        self.assertEqual(len(result.series.candles), 2)

    def test_preview_filter_does_not_limit_aggregation(self):
        capture, _ = archive(self.root, [trade(i + 1, at=START + i * SECOND) for i in range(3)])
        result = read_history(capture, channel="BOOK_DELTA", limit=1)
        self.assertEqual(result["rows"], [])
        self.assertEqual(result["market_series"].counts["visible_trades"], 3)


if __name__ == "__main__":
    unittest.main()
