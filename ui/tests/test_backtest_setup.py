"""UI state-machine tests, independent of Streamlit server and native services."""
from __future__ import annotations

import asyncio
from concurrent.futures import Future
from types import SimpleNamespace
import unittest
from unittest.mock import AsyncMock, Mock, patch

# Load the selected policy before workspace_panel configures its MCP import path.
import myrmeon_mcp_policy
import backtest_client as client
import backtest_setup as setup
import backtest_panel as panel

TASK = "task-" + "a" * 24


class BacktestSetupTests(unittest.TestCase):
    def setUp(self):
        self.state = {}
        self.ui = patch.object(setup, "st", session_state=self.state)
        self.st = self.ui.start()
        self.addCleanup(self.ui.stop)
        self.lang = patch.object(setup, "t", side_effect=lambda zh, en: en)
        self.lang.start()
        self.addCleanup(self.lang.stop)

    def test_empty_project_still_offers_one_click_example(self):
        self.st.radio.return_value = "example"
        self.st.button.return_value = True
        inputs = {"strategy_ref": "b" * 64, "target_id": "example"}
        with patch.object(client, "request", return_value={"submit": inputs}) as call, patch.object(setup, "submit_run") as submit:
            self.assertFalse(setup.setup(SimpleNamespace(versions=[]), {"datasets": [], "targets": []}, Mock(), Mock()))
        call.assert_called_once_with("prepare_backtest_example", timeout=120)
        self.assertEqual(submit.call_args.args[0], inputs)

    def test_missing_grant_does_not_submit(self):
        self.st.radio.return_value = "example"
        self.st.button.return_value = True
        error = client.BacktestError("PERMISSION_DENIED", "research,data required")
        report = Mock()
        with patch.object(client, "request", side_effect=error), patch.object(setup, "submit_run") as submit:
            setup.setup(SimpleNamespace(versions=[]), {}, Mock(), report)
        submit.assert_not_called()
        report.assert_called_once_with(error)
        self.assertNotIn("backtest:submit", self.state)

    def test_pending_submission_never_enables_duplicate(self):
        self.state["backtest:submit"] = "ui-replay-original"
        with patch.object(setup, "pending_receipt") as poll:
            self.assertFalse(setup.setup(SimpleNamespace(versions=[]), {}, Mock(), Mock()))
        poll.assert_called_once()
        self.st.radio.assert_not_called()
        self.st.button.assert_not_called()

    def test_unknown_receipt_keeps_command_id_without_retry(self):
        with patch.object(client, "submit", side_effect=client.BacktestError("RESEARCH_TIMEOUT")) as submit:
            setup.submit_run({"target_id": "example"}, Mock(), Mock())
        self.assertEqual(submit.call_count, 1)
        self.assertEqual(self.state["backtest:submit"], submit.call_args.args[0]["command_id"])

    def test_refusal_clears_pending_but_service_uncertainty_preserves_it(self):
        for code, retained in (("VALIDATION_FAILED", False), ("PERMISSION_DENIED", False), ("BACKTEST_SERVICE_UNAVAILABLE", True)):
            with patch.object(client, "submit", side_effect=client.BacktestError(code)):
                setup.submit_run({}, Mock(), Mock())
            self.assertEqual("backtest:submit" in self.state, retained)

    def test_acceptance_preserves_exact_run_id_and_invalidates_catalog(self):
        self.state.update({"backtest:submit": "cmd", "product-run-catalog": "old", "research-data-catalog": "old"})
        navigate = Mock()
        setup.accepted({"task": {"task_id": TASK}}, navigate)
        navigate.assert_called_once_with("research", TASK)
        self.assertFalse(self.state["research-composer-open"])
        self.assertNotIn("backtest:submit", self.state)
        self.assertNotIn("product-run-catalog", self.state)
        self.st.rerun.assert_called_once()

    def test_invalid_receipt_does_not_lose_command_identity(self):
        self.state["backtest:submit"] = "cmd"
        with self.assertRaisesRegex(client.BacktestError, "MCP_REPLY_INVALID"):
            setup.accepted({"task": {"task_id": "wrong"}}, Mock())
        self.assertEqual(self.state["backtest:submit"], "cmd")

    def test_submit_returns_supervisor_receipt_without_holding_stdio(self):
        with patch.object(client, "request", return_value={"task": {"task_id": TASK}}) as call:
            self.assertEqual(client.submit({"command_id": "cmd"})["task"]["task_id"], TASK)
        call.assert_called_once_with("submit_backtest", {"command_id": "cmd"}, timeout=120)

    def test_native_failure_detail_survives_mcp_client(self):
        remote = Mock(call_tool=AsyncMock(return_value=SimpleNamespace(
            is_error=True, structured_content={"ok": False, "error": "VALIDATION_FAILED", "errors": ["unknown action"]})))
        with self.assertRaises(client.BacktestError) as caught:
            asyncio.run(client.BacktestSession(remote).call("compose_strategy", {}))
        self.assertIn("unknown action", caught.exception.detail)

    def test_terminal_failure_is_not_hidden_by_missing_report(self):
        task = {"task_id": TASK, "task_type": "BACKTEST", "state": "REFUSED", "outcome_reason": "MISSING_BOOK"}
        with patch.object(client, "get_task", return_value=task), patch.object(client, "result", side_effect=client.BacktestError("RESULT_NOT_READY")):
            loaded, report, chart = panel._load(TASK, {})
        self.assertEqual(loaded["outcome_reason"], "MISSING_BOOK")
        self.assertEqual(loaded["report_read_error"], "RESULT_NOT_READY")
        self.assertIsNone(report)

    def test_active_run_does_not_claim_report(self):
        task = {"task_id": TASK, "task_type": "BACKTEST", "state": "RUNNING"}
        with patch.object(client, "get_task", return_value=task), patch.object(client, "result") as result:
            self.assertEqual(panel._load(TASK, {}), (task, None, None))
        result.assert_not_called()

    def test_identity_mismatch_refuses_other_run(self):
        with patch.object(client, "get_task", return_value={"task_type": "BACKTEST", "strategy_id": "other"}):
            with self.assertRaisesRegex(client.BacktestError, "BACKTEST_TASK_IDENTITY_MISMATCH"):
                panel._load(TASK, {"strategy_id": "expected"})

    def test_transient_poll_error_retries_automatically(self):
        state = {"load_error": client.BacktestError("RESEARCH_UNAVAILABLE"), "checked": 0}
        with patch.object(panel, "st"), patch.object(panel, "monotonic", return_value=5), patch.object(panel, "_show_error"), patch.object(panel, "_start") as start:
            panel._progress(state)
        start.assert_called_once_with(state)


if __name__ == "__main__":
    unittest.main()
