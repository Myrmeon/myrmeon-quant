#!/usr/bin/env python3
"""Unit tests for the durable side-effect-aware command ledger / task store."""

from __future__ import annotations

import json
import sys
import tempfile
import unittest
from pathlib import Path

MCP_DIR = Path(__file__).resolve().parent.parent
if str(MCP_DIR) not in sys.path:
    sys.path.insert(0, str(MCP_DIR))

from myrmeon_mcp_ledger import (  # noqa: E402
    EFFECT_CONTROL,
    EFFECT_TASK,
    DurableLedger,
)


class SharedReadTest(unittest.TestCase):
    def test_crt_busy_read_retries_only_within_existing_deadline(self):
        from unittest.mock import Mock, patch
        import errno
        import myrmeon_mcp_ledger as ledger
        busy = PermissionError(errno.EACCES, "busy")
        path = Mock()
        path.read_text.side_effect = [busy, '{"ok":true}']
        with patch.object(ledger.os, "name", "nt"), patch.object(ledger.time, "sleep") as wait:
            self.assertEqual(ledger.read_json(path), {"ok": True})
            wait.assert_called_once()
            with self.assertRaises(PermissionError):
                ledger._shared_file_io(Mock(side_effect=busy))
            with patch.object(ledger.time, "monotonic", side_effect=[10, 11]):
                with self.assertRaises(PermissionError):
                    ledger.read_json(Mock(read_text=Mock(side_effect=busy)))


class LedgerTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="myrmeon-ledger-test-")
        self.root = Path(self.tmp.name) / "state"
        self.effect_counter = Path(self.tmp.name) / "effects.txt"

    def tearDown(self):
        self.tmp.cleanup()

    def ledger(self, **kwargs) -> DurableLedger:
        return DurableLedger(self.root, initiator="test", **kwargs)

    def effect(self, key: str) -> dict:
        """Simulate a side effect; its count proves re-execution."""
        count = 0
        if self.effect_counter.exists():
            count = int(self.effect_counter.read_text())
        self.effect_counter.write_text(str(count + 1))
        return {"effect_count": count + 1}

    def test_replay_returns_original_receipt_and_never_reexecutes(self):
        ledger = self.ledger()
        digest = ledger.payload_digest({"a": 1})
        begin = ledger.begin("t", "cmd-0001", digest, EFFECT_CONTROL)
        self.assertEqual(begin.status, "PROCEED")
        self.effect("cmd-0001")
        ledger.commit("t", "cmd-0001", digest, effect_kind=EFFECT_CONTROL,
                      effect_state="DISPATCHED", ok=True, extra={"reply": "ok"})
        begin = ledger.begin("t", "cmd-0001", digest, EFFECT_CONTROL)
        self.assertEqual(begin.status, "REPLAY")
        self.assertTrue(begin.receipt["ok"])
        self.assertEqual(self.effect_counter.read_text(), "1")

    def test_same_command_id_different_payload_conflicts(self):
        ledger = self.ledger()
        digest_one = ledger.payload_digest({"a": 1})
        digest_two = ledger.payload_digest({"a": 2})
        self.assertEqual(
            ledger.begin("t", "cmd-0002", digest_one, EFFECT_CONTROL).status, "PROCEED"
        )
        ledger.commit("t", "cmd-0002", digest_one, effect_kind=EFFECT_CONTROL,
                      effect_state="DISPATCHED", ok=True)
        conflict = ledger.begin("t", "cmd-0002", digest_two, EFFECT_CONTROL)
        self.assertEqual(conflict.status, "CONFLICT")

    def test_restart_finds_receipt_without_reexecution(self):
        first = self.ledger()
        digest = first.payload_digest({"restart": True})
        first.begin("t", "cmd-restart", digest, EFFECT_CONTROL)
        self.effect("cmd-restart")
        first.commit("t", "cmd-restart", digest, effect_kind=EFFECT_CONTROL,
                     effect_state="DISPATCHED", ok=True)
        second = self.ledger()
        replay = second.begin("t", "cmd-restart", digest, EFFECT_CONTROL)
        self.assertEqual(replay.status, "REPLAY")
        self.assertEqual(self.effect_counter.read_text(), "1")

    def test_cache_eviction_and_compaction_cannot_cause_reexecution(self):
        ledger = self.ledger(max_active=16)
        digests = {}
        for index in range(64):
            command_id = f"cmd-bulk-{index:04d}"
            digest = ledger.payload_digest({"index": index})
            digests[command_id] = digest
            begin = ledger.begin("t", command_id, digest, EFFECT_CONTROL)
            self.assertEqual(begin.status, "PROCEED")
            self.effect(command_id)
            ledger.commit("t", command_id, digest, effect_kind=EFFECT_CONTROL,
                          effect_state="DISPATCHED", ok=True)
        status = ledger.status()
        self.assertGreater(status["archive_chunks"], 0)
        self.assertLessEqual(status["active_receipts"], 16)
        # More than the 256-entry cache limit is not needed here; the point is that the
        # first receipt is no longer in the active directory/cache but is still found.
        replay = ledger.begin("t", "cmd-bulk-0000", digests["cmd-bulk-0000"], EFFECT_CONTROL)
        self.assertEqual(replay.status, "REPLAY")
        self.assertTrue(replay.receipt.get("archived"))
        self.assertEqual(self.effect_counter.read_text(), "64")
        # A brand-new ledger instance (restart) also sees the archived receipt.
        restarted = self.ledger(max_active=16)
        replay = restarted.begin(
            "t", "cmd-bulk-0000", digests["cmd-bulk-0000"], EFFECT_CONTROL
        )
        self.assertEqual(replay.status, "REPLAY")
        self.assertEqual(self.effect_counter.read_text(), "64")

    def test_task_effect_recovery_finalizes_without_reexecution(self):
        ledger = self.ledger()
        digest = ledger.payload_digest({"plan": "p1"})
        key = ledger.command_key("submit_strategy_plan", "cmd-plan-1")
        task_id = ledger.deterministic_task_id(key, digest)
        begin = ledger.begin("submit_strategy_plan", "cmd-plan-1", digest, EFFECT_TASK, task_id)
        self.assertEqual(begin.status, "PROCEED")
        ledger.create_task(
            {"task_id": task_id, "task_type": "STRATEGY_PLAN", "state": "ACCEPTED"}
        )
        restarted = self.ledger()
        recovered = restarted.begin(
            "submit_strategy_plan", "cmd-plan-1", digest, EFFECT_TASK, task_id
        )
        self.assertEqual(recovered.status, "RECOVERED")
        self.assertTrue(recovered.receipt["recovered_after_restart"])
        self.assertEqual(recovered.receipt["task_id"], task_id)
        self.assertEqual(self.effect_counter.exists(), False)

    def test_task_effect_without_task_record_is_safe_to_proceed(self):
        ledger = self.ledger()
        digest = ledger.payload_digest({"plan": "p2"})
        key = ledger.command_key("submit_backtest", "cmd-bt-2")
        task_id = ledger.deterministic_task_id(key, digest)
        ledger.begin("submit_backtest", "cmd-bt-2", digest, EFFECT_TASK, task_id)
        # No task record was created before the "crash": no side effect happened.
        restarted = self.ledger()
        begin = restarted.begin("submit_backtest", "cmd-bt-2", digest, EFFECT_TASK, task_id)
        self.assertEqual(begin.status, "PROCEED")

    def test_control_intent_without_receipt_is_never_retried(self):
        ledger = self.ledger()
        digest = ledger.payload_digest({"stop": True})
        ledger.begin("request_stop", "cmd-stop-1", digest, EFFECT_CONTROL)
        restarted = self.ledger()
        begin = restarted.begin("request_stop", "cmd-stop-1", digest, EFFECT_CONTROL)
        self.assertEqual(begin.status, "UNCERTAIN")
        self.assertEqual(begin.receipt["error"], "UNSAFE_RETRY_REFUSED")
        again = restarted.begin("request_stop", "cmd-stop-1", digest, EFFECT_CONTROL)
        self.assertEqual(again.status, "REPLAY")
        self.assertEqual(again.receipt["error"], "UNSAFE_RETRY_REFUSED")

    def test_approval_reuse_detection(self):
        ledger = self.ledger()
        digest = ledger.payload_digest({"plan": "p3"})
        ledger.begin("submit_strategy_plan", "cmd-a", digest, EFFECT_TASK, None)
        ledger.commit("submit_strategy_plan", "cmd-a", digest, effect_kind=EFFECT_TASK,
                      effect_state="ACCEPTED", ok=True, task_id=None,
                      approval_ref_sha256="deadbeef")
        self.assertIsNotNone(ledger.approval_already_used("deadbeef"))
        self.assertIsNone(ledger.approval_already_used("cafebabe"))

    def test_running_task_recovery(self):
        ledger = self.ledger()
        # A real COMPLETE outcome -> SUCCEEDED.
        complete_result = Path(self.tmp.name) / "complete.json"
        complete_result.write_text(
            json.dumps(
                {
                    "deterministic": True,
                    "runs": 3,
                    "outcome": {"status": "COMPLETE", "reason": "NONE"},
                    "data_quality": {"result_may_be_presented_as_complete": True},
                }
            )
        )
        # A deterministic-but-ABORTED report must never be recovered as success.
        aborted_result = Path(self.tmp.name) / "aborted.json"
        aborted_result.write_text(
            json.dumps(
                {
                    "deterministic": True,
                    "runs": 1,
                    "outcome": {
                        "status": "ABORTED",
                        "reason": "EVENT_LIMIT",
                        "aborted_runs": [{"run": 0, "reason": "EVENT_LIMIT"}],
                    },
                    "input": {"consumed_events": 10},
                }
            )
        )
        # A legacy report with only `deterministic` cannot prove completion.
        legacy_result = Path(self.tmp.name) / "legacy.json"
        legacy_result.write_text(json.dumps({"deterministic": True, "runs": 3}))
        ledger.create_task(
            {
                "task_id": "task-" + "a" * 24,
                "task_type": "BACKTEST",
                "state": "RUNNING",
                "pid": 999_999_999,
                "result_path": str(complete_result),
            }
        )
        ledger.create_task(
            {
                "task_id": "task-" + "d" * 24,
                "task_type": "BACKTEST",
                "state": "RUNNING",
                "pid": 999_999_999,
                "result_path": str(aborted_result),
            }
        )
        ledger.create_task(
            {
                "task_id": "task-" + "e" * 24,
                "task_type": "BACKTEST",
                "state": "RUNNING",
                "pid": 999_999_999,
                "result_path": str(legacy_result),
            }
        )
        # No result -> INTERRUPTED
        ledger.create_task(
            {
                "task_id": "task-" + "b" * 24,
                "task_type": "BACKTEST",
                "state": "RUNNING",
                "pid": 999_999_999,
                "result_path": str(Path(self.tmp.name) / "missing.json"),
            }
        )
        startup = self.ledger().recover()
        self.assertEqual(startup["interrupted_tasks"], 1)
        succeeded = ledger.get_task("task-" + "a" * 24)
        aborted = ledger.get_task("task-" + "d" * 24)
        legacy = ledger.get_task("task-" + "e" * 24)
        interrupted = ledger.get_task("task-" + "b" * 24)
        self.assertEqual(succeeded["state"], "SUCCEEDED")
        self.assertTrue(succeeded["complete"])
        self.assertEqual(aborted["state"], "ABORTED")
        self.assertTrue(aborted["aborted"])
        self.assertFalse(aborted["complete"])
        self.assertEqual(aborted["result"]["outcome"]["status"], "ABORTED")
        self.assertEqual(legacy["state"], "FAILED")
        self.assertFalse(legacy["complete"])
        self.assertEqual(interrupted["state"], "INTERRUPTED")

    def test_prune_archive_keeps_retained_effects(self):
        ledger = self.ledger(max_active=16)
        task_id = "task-" + "c" * 24
        for index in range(40):
            command_id = f"cmd-prune-{index:04d}"
            digest = ledger.payload_digest({"index": index})
            key = ledger.command_key("t", command_id)
            ledger.begin("t", command_id, digest, EFFECT_TASK, None)
            ledger.create_task({"task_id": task_id, "task_type": "BACKTEST", "state": "SUCCEEDED"})
            ledger.commit(
                "t",
                command_id,
                digest,
                effect_kind=EFFECT_TASK,
                effect_state="SUCCEEDED",
                ok=True,
                task_id=task_id if index == 0 else None,
            )
        ledger.prune_archive(older_than_ns=2**63)
        # A chunk containing the retained task effect must not be purged.
        self.assertGreaterEqual(ledger.status()["archive_chunks"], 1)

    def test_task_id_is_deterministic_and_create_is_idempotent(self):
        ledger = self.ledger()
        digest = ledger.payload_digest({"x": 1})
        key = ledger.command_key("submit_backtest", "cmd-det")
        first = ledger.deterministic_task_id(key, digest)
        second = DurableLedger(self.root).deterministic_task_id(key, digest)
        self.assertEqual(first, second)
        task = {"task_id": first, "task_type": "BACKTEST", "state": "QUEUED"}
        one = ledger.create_task(task)
        two = ledger.create_task(task)
        self.assertEqual(one["created_at_ns"], two["created_at_ns"])


if __name__ == "__main__":
    unittest.main()
