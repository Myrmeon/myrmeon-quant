"""python -m unittest discover -s ui -p test_market_capture.py -v"""
from copy import deepcopy
from hashlib import sha256
import json
from pathlib import Path
import tempfile
import unittest

import zstandard
from market_capture import Capture, CaptureError, configured_roots, discover, read_history


def fixture(root, identity="one", *, phase="ENDED", channels=None):
    rows = []
    for index, channel in enumerate(("INDIVIDUAL_TRADE", "QUOTE", "BOOK_SNAPSHOT", "TRADE"), 1):
        rows.append({"schema": "myrmeon-raw-market-event/1", "raw_session": "native-session-" + identity,
                     "raw_seq": index, "event": {"channel": channel, "binding": {"venue": "binance-spot", "instrument": "BTCUSDT"},
                     "occurrence": str(index), "source_sequence": index, "payload": {"price": "100"}}})
    content = b"".join((json.dumps(row) + "\n").encode() for row in rows)
    digest = sha256(content).hexdigest()
    path = root / f"raw-market-{identity}.jsonl.zst"
    path.write_bytes(zstandard.ZstdCompressor().compress(content))
    data = {"schema": "myrmeon-market-capture/1", "capture_id": identity, "archive_file": path.name,
            "phase": phase, "started_at_ns": 100, "last_received_at_ns": 200, "ended_at_ns": 300,
            "venue": "binance-spot", "instrument": "BTCUSDT", "channels": channels or {"INDIVIDUAL_TRADE": 1, "TRADE": 1, "BOOK_SNAPSHOT": 1, "QUOTE": 1},
            "archive": {"schema": "myrmeon-raw-archive-report/1", "session": "native-session-" + identity,
                        "content_sha256": digest, "complete": True, "integrity": "COMPLETE", "enqueued": 4, "written": 4, "failed": 0, "residual": 0,
                        "readback": {"schema": "myrmeon-raw-readback/1", "content_sha256": digest, "records": 4, "unique_records": 4,
                                     "duplicates": 0, "malformed": 0, "out_of_order": 0, "other_session_records": 0,
                                     "missing_newline_tail": False, "gap_ranges": []}}}
    manifest = root / f"capture-{identity}.json"
    manifest.write_text(json.dumps(data), encoding="utf-8")
    return Capture(manifest, data), rows


class CaptureTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.capture, self.rows = fixture(self.root)

    def test_live_counters_do_not_mix_aggregate_quote_and_individual(self):
        self.assertEqual(self.capture.individual_trades, 1)
        self.assertEqual(self.capture.aggregate_trades, 1)
        self.assertEqual(self.capture.book_records, 1)

    def test_stale_is_not_ended_and_cannot_open(self):
        self.capture.data["phase"] = "COLLECTING"
        self.assertEqual(self.capture.status(20_000_000_000), "STALE")
        self.assertFalse(self.capture.verified)
        with self.assertRaises(CaptureError):
            read_history(self.capture)

    def test_failed_even_with_complete_raw_is_not_viewable(self):
        self.capture.data["phase"] = "FAILED"
        self.assertFalse(self.capture.verified)
        self.assertEqual(self.capture.status(20_000_000_000), "FAILED")

    def test_ended_does_not_become_stale(self):
        self.assertEqual(self.capture.status(20_000_000_000), "ENDED")
        self.assertTrue(self.capture.verified)

    def test_real_history_pins_session_hash_and_channel(self):
        result = read_history(self.capture, channel="INDIVIDUAL_TRADE", limit=1)
        self.assertEqual(result["records"], 4)
        self.assertEqual(len(result["rows"]), 1)
        self.assertEqual(result["rows"][0]["raw_seq"], 1)
        self.assertEqual(result["raw_session"], "native-session-one")

    def test_manifest_claim_without_readback_is_not_verification(self):
        self.capture.data["archive"].pop("readback")
        self.assertFalse(self.capture.verified)

    def test_mutated_raw_is_rejected_even_if_size_and_count_equal(self):
        self.rows[0]["event"]["payload"]["price"] = "999"
        content = b"".join((json.dumps(row) + "\n").encode() for row in self.rows)
        self.capture.archive_path().write_bytes(zstandard.ZstdCompressor().compress(content))
        with self.assertRaisesRegex(CaptureError, "散列"):
            read_history(self.capture)

    def test_archive_from_another_capture_rejected(self):
        other, _ = fixture(self.root, "two")
        self.capture.archive_path().write_bytes(other.archive_path().read_bytes())
        with self.assertRaisesRegex(CaptureError, "会话"):
            read_history(self.capture)

    def test_market_identity_mismatch_rejected(self):
        self.capture.data["instrument"] = "ETHUSDT"
        with self.assertRaisesRegex(CaptureError, "来源"):
            read_history(self.capture)

    def test_malformed_json_object_is_reported_not_crash(self):
        self.capture.archive_path().write_bytes(zstandard.ZstdCompressor().compress(b"[]\n"))
        with self.assertRaisesRegex(CaptureError, "对象"):
            read_history(self.capture)

    def test_invalid_channel_type_is_reported_not_crash(self):
        self.rows[0]["event"]["channel"] = []
        content = b"".join((json.dumps(row) + "\n").encode() for row in self.rows)
        self.capture.archive_path().write_bytes(zstandard.ZstdCompressor().compress(content))
        with self.assertRaisesRegex(CaptureError, "频道"):
            read_history(self.capture)

    def test_archive_path_traversal_rejected(self):
        self.capture.data["archive_file"] = "../outside.jsonl.zst"
        with self.assertRaises(CaptureError):
            self.capture.archive_path()

    def test_multiple_sessions_preserved(self):
        fixture(self.root, "two")
        captures, errors = discover([self.root])
        self.assertEqual({item.id for item in captures}, {"one", "two"})
        self.assertEqual(errors, [])

    def test_malformed_manifest_does_not_hide_valid_session(self):
        (self.root / "capture-broken.json").write_text("{", encoding="utf-8")
        captures, errors = discover([self.root])
        self.assertEqual(len(captures), 1)
        self.assertEqual(len(errors), 1)

    def test_scan_is_bounded(self):
        (self.root / "nested").mkdir()
        fixture(self.root / "nested", "two")
        captures, errors = discover([self.root], max_directories=1)
        self.assertEqual(len(captures), 1)
        self.assertTrue(errors)

    def test_large_preview_does_not_claim_prefix_is_complete(self):
        with self.assertRaisesRegex(CaptureError, "上限"):
            read_history(self.capture, max_bytes=10)

    def test_numeric_strings_and_booleans_are_not_counters(self):
        self.capture.data["channels"] = {"INDIVIDUAL_TRADE": True, "BOOK_DELTA": "3"}
        self.assertIsNone(self.capture.individual_trades)
        self.assertIsNone(self.capture.book_records)

    def test_native_source_gaps_do_not_get_laundered_as_continuous(self):
        self.capture.data["source_gaps"] = 3
        self.assertTrue(self.capture.verified)  # archive integrity != source continuity
        self.assertEqual(self.capture.data["source_gaps"], 3)


class CaptureRootTests(unittest.TestCase):
    def test_explicit_roots_still_win(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            explicit = root / "explicit"
            storage = root / "storage.json"
            storage.write_text(json.dumps({"roots": {"raw": str(root / "from-storage")}}), encoding="utf-8")
            env = {"MYRMEON_UI_CAPTURE_ROOTS": str(explicit), "MYRMEON_STORAGE_CONFIG": str(storage),
                   "MYRMEON_DATA_ROOT": str(root)}
            self.assertEqual(configured_roots(env), [explicit.resolve()])

    def test_storage_raw_root_avoids_scanning_large_data_root(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            raw = root / "raw"
            raw.mkdir()
            storage = root / "storage.json"
            storage.write_text(json.dumps({"roots": {"raw": str(raw)}}), encoding="utf-8")
            env = {"MYRMEON_STORAGE_CONFIG": str(storage), "MYRMEON_DATA_ROOT": str(root)}
            self.assertEqual(configured_roots(env), [raw.resolve()])

    def test_default_raw_subdirectory_is_preferred(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            (root / "raw").mkdir()
            self.assertEqual(configured_roots({"MYRMEON_DATA_ROOT": str(root)}), [(root / "raw").resolve()])

    def test_data_root_fallback_is_preserved_when_no_raw_subdirectory(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            self.assertEqual(configured_roots({"MYRMEON_DATA_ROOT": str(root)}), [root.resolve()])


if __name__ == "__main__":
    unittest.main()
