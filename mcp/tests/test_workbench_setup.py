"""Scoped setup tests; no native process, network, user grant or installation writes."""
from __future__ import annotations

import base64
import hashlib
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import Mock, patch

from myrmeon_mcp_ledger import canonical_json
from myrmeon_mcp_product import Product
from myrmeon_mcp_rustbridge import BridgeError
from myrmeon_mcp_schema import SchemaViolation, validate
import myrmeon_mcp_workbench as wb


class WorkbenchSetupTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="workbench-setup-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.catalog = self.root / "catalog.json"
        self.original = '{"schema":"myrmeon-research-catalog/1","datasets":[],"targets":[]}'
        self.catalog.write_text(self.original, encoding="utf-8")
        self.bridge = Mock()
        self.bridge.run_json.return_value = {"json": {"quality": {"status": "COMPLETE"}}}
        self.product = Product(self.catalog, self.root / "principal-a", self.bridge, "a", self.root / "control.json")
        self.target = {"target_id": "spot", "execution_scope": {"venue": "sim", "product": "SPOT", "instrument": "BTCUSDT"},
                       "base": "BTC", "quote": "USDT", "capital": "500", "fee_bps": 0}
        self.binding = {"schema": "myrmeon-source-binding/1", "alias": "book", **self.target["execution_scope"],
                        "channel": "BOOK_SNAPSHOT", "schema_version": "synthetic-spot/1", "required_fields": ["best_bid", "best_ask"],
                        "required_depth": 1, "freshness_ns": 0, "authorized_scope": "data:controlled:read"}
        self.upload = {"dataset_id": "book", "binding": self.binding, "format": "SYNTHETIC_SPOT_BOOK_JSONL",
                       "provenance": "CONTROLLED_SYNTHETIC", "rules_version": "synthetic-spot/1",
                       "content_base64": base64.b64encode(b'{"ts_ns":1}\n').decode()}

    def test_target_registration_is_idempotent_and_isolated(self):
        wb.register_target(self.product, self.target)
        wb.register_target(self.product, self.target)
        self.assertEqual(len(self.product._catalog()["targets"]), 1)
        self.assertEqual(self.catalog.read_text(encoding="utf-8"), self.original)
        other = Product(self.catalog, self.root / "principal-b", self.bridge, "b", self.root / "control.json")
        self.assertEqual(other._catalog()["targets"], [])
        self.assertFalse((self.root / "grants.json").exists())

    def test_registration_conflict_never_overwrites(self):
        wb.register_target(self.product, self.target)
        with self.assertRaisesRegex(BridgeError, "REGISTRATION_CONFLICT"):
            wb.register_target(self.product, {**self.target, "capital": "501"})
        self.assertEqual(self.product._find("targets", "spot")["allocation"]["amount"], "500")

    def test_operator_registration_is_not_overwritten(self):
        self.catalog.write_text(json.dumps({"schema": "myrmeon-research-catalog/1", "datasets": [], "targets": [{"id": "spot"}]}))
        with self.assertRaisesRegex(BridgeError, "REGISTRATION_CONFLICT"):
            wb.register_target(self.product, self.target)

    def test_invalid_target_and_unsupported_product(self):
        for changes in ({"capital": "0"}, {"base": "USDT"}, {"execution_scope": {**self.target["execution_scope"], "product": "PERP"}}):
            with self.assertRaises(BridgeError):
                wb.register_target(self.product, {**self.target, **changes})
        self.assertEqual(self.product._catalog()["targets"], [])

    def test_upload_decoded_before_catalog_registration_and_sealed(self):
        info = wb.register_dataset(self.product, self.upload)
        row = self.product._find("datasets", "book")
        self.assertEqual(info["sha256"], hashlib.sha256(b'{"ts_ns":1}\n').hexdigest())
        self.assertEqual(Path(row["path"]).read_bytes(), b'{"ts_ns":1}\n')
        self.assertTrue(Path(row["path"]).is_relative_to(self.product.state))
        self.bridge.run_json.assert_called_once()
        Path(row["path"]).write_bytes(b"changed")
        with self.assertRaisesRegex(BridgeError, "DATASET_SEAL_MISMATCH"):
            self.product._available_source(row)

    def test_bad_native_input_is_not_discoverable(self):
        self.bridge.run_json.side_effect = BridgeError("HISTORY_INVALID", "native reason")
        with self.assertRaisesRegex(BridgeError, "HISTORY_INVALID"):
            wb.register_dataset(self.product, self.upload)
        self.assertEqual(self.product._catalog()["datasets"], [])

    def test_upload_limits_and_base64(self):
        for value in ("!", "", base64.b64encode(b"a" * (wb.MAX_UPLOAD + 1)).decode()):
            with self.assertRaisesRegex(BridgeError, "DATASET_UPLOAD_INVALID"):
                wb.register_dataset(self.product, {**self.upload, "content_base64": value})
        self.assertEqual(self.product._catalog()["datasets"], [])

    def test_schema_rejects_paths_principals_and_authority(self):
        validate(wb.SCHEMAS["register_backtest_dataset"], self.upload)
        validate(wb.SCHEMAS["register_backtest_target"], self.target)
        for key in ("path", "download", "principal", "approval_ref", "grants"):
            with self.assertRaises(SchemaViolation):
                validate(wb.SCHEMAS["register_backtest_dataset"], {**self.upload, key: "x"})
        with self.assertRaises(SchemaViolation):
            validate(wb.SCHEMAS["register_backtest_target"], {**self.target, "target_id": "../escape"})

    def test_example_uses_native_composition_and_returns_pinned_submit(self):
        original_call = self.product.call
        request = {"manifest": {"strategy_id": "workbench-example", "strategy_version": "v1"}}
        def call(name, args, ledger):
            if name == "compose_strategy":
                self.assertEqual(args["program"]["rules"][0]["action"]["kind"], "TARGET_POSITION_IOC")
                self.assertEqual(args["source_bindings"][0]["authorized_scope"], "data:controlled:read")
                return {"ok": True, "request": request}
            return original_call(name, args, ledger)
        with patch.object(self.product, "call", side_effect=call):
            result = wb.prepare_example_v1(self.product, Mock())
            again = wb.prepare_example_v1(self.product, Mock())
        self.assertEqual(result, again)
        submit = result["submit"]
        self.assertEqual(submit["strategy_ref"], hashlib.sha256(canonical_json(request).encode()).hexdigest())
        self.assertEqual(submit["window"]["end_ns"] - submit["window"]["start_ns"], 2_000_000_000)
        self.assertEqual(submit["datasets"][0]["sha256"], self.product._find("datasets", "workbench-example-book-v1")["sha256"])
        self.assertNotIn("command_id", submit)
        self.assertFalse((self.product.state / "tasks").exists())

    def test_v2_immutable_independent_trade_input_and_both_source_bindings(self):
        requests = []
        def compose(name, args, ledger):
            self.assertEqual(name, "compose_strategy")
            requests.append(args)
            return {"ok": True, "request": {"manifest": args}}
        with patch.object(self.product, "call", side_effect=compose):
            old = wb.prepare_example_v1(self.product, Mock())
            before = {path: path.read_bytes() for path in self.product.state.rglob("*") if path.is_file()}
            new = wb.prepare_example(self.product, Mock())
            again = wb.prepare_example(self.product, Mock())
        self.assertEqual(new, again)
        self.assertNotEqual(old["strategy_ref"], new["strategy_ref"])
        self.assertTrue(all(path.read_bytes() == content for path, content in before.items()))
        self.assertEqual(self.catalog.read_text(encoding="utf-8"), self.original)
        self.assertEqual(len(self.product._catalog()["datasets"]), 3)
        self.assertEqual(len(self.product._catalog()["targets"]), 1)
        self.assertEqual(new["submit"]["target_id"], old["submit"]["target_id"])
        self.assertEqual({row["alias"] for row in new["submit"]["datasets"]}, {"book", "trades"})
        self.assertEqual(requests[-1]["strategy_version"], "v2")
        self.assertEqual(requests[-1]["decision_triggers"], ["BOOK_SNAPSHOT"])
        self.assertEqual([row["channel"] for row in requests[-1]["source_bindings"]], ["BOOK_SNAPSHOT", "INDIVIDUAL_TRADE"])
        item = self.product._find("datasets", "workbench-example-trades-v2")
        self.assertEqual(item["feed"]["format"], "NORMALIZED_MARKET_EVENT_JSONL")
        self.assertEqual(item["feed"]["provenance"], "CONTROLLED_SYNTHETIC")
        rows = [json.loads(line) for line in Path(item["path"]).read_text(encoding="utf-8").splitlines()]
        self.assertEqual(len(rows), 144)
        first = rows[0]["occurred_at_ns"]
        self.assertEqual(first % 60_000_000_000, 0)
        self.assertEqual(new["submit"]["window"], {"start_ns": first, "end_ns": first + 715_000_000_000})
        self.assertEqual(len({row["occurred_at_ns"] // 60_000_000_000 for row in rows}), 12)
        self.assertTrue(all(row["occurred_at_ns"] == first + index * 5_000_000_000 for index, row in enumerate(rows)))
        for row in rows:
            self.assertEqual(row["digest"], wb.sha256_text(canonical_json({key: value for key, value in row.items() if key not in ("digest", "logical_time")})))
        self.assertGreater(len({row["payload"]["price"] for row in rows}), 12)
        self.assertEqual(len({row["payload"]["qty"] for row in rows}), 7)
        books = [json.loads(line) for line in Path(self.product._find("datasets", "workbench-example-book-v2")["path"]).read_text().splitlines()]
        self.assertEqual(len(books), 145)
        self.assertEqual(books[0]["ts_ns"], first - 1)
        self.assertEqual(books[-1]["ts_ns"], first + 715_000_000_000 + 1)
        self.assertFalse({row["ts_ns"] for row in books} & {row["available_at_ns"] for row in rows})
        self.assertEqual([row["bids"][0]["price"] for row in books[1:3]], ["99", "111"])
        self.assertTrue(all(row["bids"][0]["price"] == "109" for row in books[3:]))
        self.assertFalse((self.product.state / "tasks").exists())

    def test_v2_conflicting_registration_is_refused_without_overwrite(self):
        conflict = {**self.upload, "dataset_id": "workbench-example-book-v2"}
        wb.register_dataset(self.product, conflict)
        item = self.product._find("datasets", conflict["dataset_id"])
        original = Path(item["path"]).read_bytes()
        with self.assertRaisesRegex(BridgeError, "REGISTRATION_CONFLICT"):
            wb.prepare_example(self.product, Mock())
        self.assertEqual(Path(item["path"]).read_bytes(), original)

    def test_facade_requires_existing_grants_for_every_setup_action(self):
        import myrmeon_mcp_server as server
        from myrmeon_mcp_policy import PolicyError
        for name in (*wb.SCHEMAS, "compose_strategy"):
            instance = Mock(local_workbench=True)
            instance._authorize.side_effect = PolicyError("PERMISSION_DENIED", "missing research/data")
            with self.assertRaises(PolicyError):
                server._dispatch(instance, name, {})
            instance._authorize.assert_called_once_with(name)
            instance.product.call.assert_not_called()


if __name__ == "__main__":
    unittest.main()
