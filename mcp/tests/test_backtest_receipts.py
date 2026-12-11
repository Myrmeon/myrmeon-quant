"""Read-only receipt recovery remains in the principal's Backtest namespace."""
from __future__ import annotations

from unittest import TestCase, main
from unittest.mock import MagicMock, Mock, patch
from contextlib import nullcontext
from pathlib import Path
import os
import runpy

import myrmeon_mcp_server as server
from myrmeon_mcp_policy import PolicyError


class BacktestReceiptTests(TestCase):
    def instance(self, receipt, *, local=True, research=True):
        obj = Mock(local_workbench=local)
        def authorize(name, required=None):
            if required == ("deploy",) or required == ("research", "data") and not research:
                raise PolicyError("PERMISSION_DENIED")
            return {"granted_scopes": ["research", "data"] if research else [], "expires_at_ns": 123}
        obj._authorize.side_effect = authorize
        obj.ledger.iter_tasks.return_value = []
        obj.ledger.find_by_command.return_value = receipt
        obj.ledger.backtest_service_online.return_value = False
        return obj

    def receipt(self, **changes):
        return {"tool": "submit_backtest", "command_id": "ui-replay-test", "ok": False,
                "task_id": None, "effect_state": "VALIDATION_REJECTED", "error": "INVALID_CONFIG",
                "detail": "native validation rejected an unknown field", "approval_ref_sha256": "private",
                "payload_digest": "internal", "request": {"secret": "never project"}, **changes}

    def call(self, obj, command="ui-replay-test"):
        return server._dispatch(obj, "get_local_activity", {} if command is None else {"command_id": command}).structured_content

    def test_durable_rejection_without_task_is_exposed(self):
        obj = self.instance(self.receipt())
        response = self.call(obj)
        receipt = response["backtest_receipt"]
        self.assertTrue(response["ok"])
        self.assertEqual(response["tasks"], [])
        self.assertTrue(receipt["rejected_before_task"])
        self.assertEqual(receipt["error"], "INVALID_CONFIG")
        self.assertIn("unknown field", receipt["detail"])
        obj.ledger.find_by_command.assert_called_once_with("submit_backtest", "ui-replay-test")
        self.assertFalse({"request", "approval_ref_sha256", "payload_digest"} & receipt.keys())

    def test_service_failure_before_queue_is_explicit(self):
        response = self.call(self.instance(self.receipt(effect_state="SERVICE_UNAVAILABLE", error="BACKTEST_SERVICE_UNAVAILABLE")))
        self.assertTrue(response["backtest_receipt"]["rejected_before_task"])

    def test_unknown_effect_never_claims_safe_rejection(self):
        response = self.call(self.instance(self.receipt(effect_state="UNCERTAIN_EFFECT", error="UNSAFE_RETRY_REFUSED")))
        self.assertFalse(response["backtest_receipt"]["rejected_before_task"])

    def test_task_or_success_receipt_never_claims_before_task_rejection(self):
        for changes in ({"task_id": "task-" + "a" * 24}, {"ok": True}, {"ok": None}):
            response = self.call(self.instance(self.receipt(**changes)))
            self.assertFalse(response["backtest_receipt"]["rejected_before_task"])

    def test_wrong_namespace_or_command_is_not_exposed(self):
        for changes in ({"tool": "submit_strategy_plan"}, {"command_id": "other"}):
            self.assertIsNone(self.call(self.instance(self.receipt(**changes)))["backtest_receipt"])

    def test_no_command_does_not_scan_receipts(self):
        obj = self.instance(self.receipt())
        self.assertIsNone(self.call(obj, None)["backtest_receipt"])
        obj.ledger.find_by_command.assert_not_called()

    def test_local_read_survives_expired_research_grant_without_mutation(self):
        obj = self.instance(self.receipt(), research=False)
        response = self.call(obj)
        self.assertFalse(response["backtest_permitted"])
        self.assertTrue(response["backtest_receipt"]["rejected_before_task"])
        obj.product.call.assert_not_called()
        obj.ledger.commit.assert_not_called()

    def test_nonlocal_without_research_cannot_read_backtest_receipt(self):
        obj = self.instance(self.receipt(), local=False, research=False)
        self.assertIsNone(self.call(obj)["backtest_receipt"])
        obj.ledger.find_by_command.assert_not_called()

    def test_detail_is_bounded(self):
        response = self.call(self.instance(self.receipt(detail="x" * 1000)))
        self.assertEqual(len(response["backtest_receipt"]["detail"]), 500)


class SupervisorPathTests(TestCase):
    def test_supervisor_defaults_beside_selected_replay(self):
        replay = str(Path("isolated") / ("myrmeon-replay" + server.EXE_SUFFIX))
        with patch.dict(os.environ, {"MYRMEON_MCP_REPLAY_BIN": replay, "MYRMEON_MCP_SUPERVISOR_BIN": ""}):
            module = runpy.run_path(server.__file__, run_name="supervisor_path_test")
        self.assertEqual(module["SUPERVISOR_BIN"], Path(replay).parent / ("myrmeon-supervisor" + server.EXE_SUFFIX))

    def test_explicit_supervisor_override_is_respected(self):
        selected = str(Path("other") / ("selected-supervisor" + server.EXE_SUFFIX))
        with patch.dict(os.environ, {"MYRMEON_MCP_SUPERVISOR_BIN": selected}):
            module = runpy.run_path(server.__file__, run_name="supervisor_path_test")
        self.assertEqual(module["SUPERVISOR_BIN"], Path(selected))

    def test_windows_launch_uses_configured_supervisor_without_process(self):
        instance = Mock(principal_state=MagicMock())
        instance.ledger.backtest_service_online.side_effect = [False, False, True]
        selected = Path("configured-supervisor.exe")
        with patch.object(server, "SUPERVISOR_BIN", selected), patch.object(server.os, "name", "nt"), \
             patch.object(server, "file_lock", return_value=nullcontext()), patch.object(server, "read_json", return_value={}), \
             patch.object(server, "pid_alive", return_value=False), patch.object(server, "atomic_write_text"), \
             patch.object(server, "start_windows_supervisor", return_value=123) as launch:
            server.ManagementFacade._ensure_backtest_service(instance)
        self.assertEqual(launch.call_args.args[0][0], selected)


if __name__ == "__main__":
    main()
