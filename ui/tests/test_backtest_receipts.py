"""Receipt-only failures resolve UI pending state; uncertainty never resubmits."""
from __future__ import annotations

import inspect
from types import SimpleNamespace
from unittest import TestCase, main
from unittest.mock import Mock, patch

import myrmeon_mcp_policy
import backtest_client as client
import backtest_setup as setup

COMMAND = "ui-replay-test"


class BacktestReceiptUiTests(TestCase):
    def result(self, **changes):
        return {"tasks": [], "backtest_receipt": {"tool": "submit_backtest", "command_id": COMMAND,
            "ok": False, "task_id": None, "effect_state": "VALIDATION_REJECTED", "error": "INVALID_CONFIG",
            "detail": "native reason", "rejected_before_task": True, **changes}}

    def test_explicit_rejection_preserves_real_error_and_command(self):
        self.assertEqual(setup.rejected_receipt(self.result(), COMMAND),
            {"command_id": COMMAND, "error": "INVALID_CONFIG", "detail": "native reason"})

    def test_unknown_or_mismatched_receipt_stays_pending(self):
        for changes in ({"command_id": "other"}, {"tool": "submit_strategy_plan"}, {"ok": True},
                        {"rejected_before_task": False}, {"effect_state": "UNCERTAIN_EFFECT"},
                        {"task_id": "task-" + "a" * 24}):
            self.assertIsNone(setup.rejected_receipt(self.result(**changes), COMMAND))
        self.assertIsNone(setup.rejected_receipt({"tasks": []}, COMMAND))

    def test_poll_rejection_clears_pending_and_persists_diagnostic(self):
        state = {"backtest:submit": COMMAND}
        with patch.object(setup, "st", session_state=state) as ui, patch.object(client, "request", return_value=self.result()) as request, patch.object(client, "submit") as submit:
            inspect.unwrap(setup.pending_receipt)(Mock(), Mock())
        request.assert_called_once_with("get_local_activity", {"command_id": COMMAND}, timeout=12)
        self.assertNotIn("backtest:submit", state)
        self.assertEqual(state["backtest:last-rejection"]["error"], "INVALID_CONFIG")
        ui.rerun.assert_called_once()
        submit.assert_not_called()

    def test_poll_unknown_does_not_unlock_or_resubmit(self):
        state = {"backtest:submit": COMMAND}
        with patch.object(setup, "st", session_state=state) as ui, patch.object(client, "request", return_value={"tasks": []}), patch.object(client, "submit") as submit:
            inspect.unwrap(setup.pending_receipt)(Mock(), Mock())
        self.assertEqual(state["backtest:submit"], COMMAND)
        self.assertNotIn("backtest:last-rejection", state)
        ui.rerun.assert_not_called()
        submit.assert_not_called()

    def test_next_setup_renders_durable_failure(self):
        state = {"backtest:last-rejection": setup.rejected_receipt(self.result(), COMMAND)}
        report = Mock()
        with patch.object(setup, "st", session_state=state) as ui, patch.object(setup, "t", side_effect=lambda zh, en: en):
            # Mode selection uses stable internal IDs, not translated display labels.
            ui.radio.return_value = "example"
            ui.button.return_value = False
            setup.setup(SimpleNamespace(versions=[]), {}, Mock(), report)
        self.assertEqual(report.call_args.args[0].code, "INVALID_CONFIG")
        self.assertEqual(report.call_args.args[0].detail, "native reason")


if __name__ == "__main__":
    main()
