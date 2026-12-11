"""Run identity navigation checks without any MCP connection or user state."""
import unittest
from types import SimpleNamespace
from unittest.mock import patch

import dashboard


class RunNavigationTests(unittest.TestCase):
    def setUp(self):
        self.state = {"research-link-manual": "task-old", "research-link-applied": "task-old",
                      "research-table-selection": "task-old", "research-table-epoch": 3}
        self.query = {"page": "trading", "run": "task-old"}
        self.ui = SimpleNamespace(session_state=self.state, query_params=self.query)
        self.mock = patch.object(dashboard, "st", self.ui)
        self.mock.start()
        self.addCleanup(self.mock.stop)

    def test_explicit_research_link_replaces_old_table_selection(self):
        dashboard.go_to("research", "task-new")
        self.assertEqual(self.query, {"page": "research", "run": "task-new"})
        self.assertEqual(self.state["active-run"], "task-new")
        self.assertEqual(self.state["research-link-manual"], "task-new")
        self.assertEqual(self.state["research-link-applied"], "task-new")
        self.assertIsNone(self.state["research-table-selection"])
        self.assertEqual(self.state["research-table-epoch"], 4)

    def test_explicit_same_id_link_still_clears_stale_selection(self):
        dashboard.go_to("research", "task-old")
        self.assertIsNone(self.state["research-table-selection"])
        self.assertEqual(self.state["research-table-epoch"], 4)
        self.assertEqual(self.state["pending-scope"], "research")

    def test_new_backtest_is_available_without_any_runs(self):
        self.state.clear()
        dashboard.open_new_backtest()
        self.assertEqual(self.query["page"], "research")
        self.assertTrue(self.state["research-composer-open"])
        self.assertEqual(self.state["selection:research-section"], ("回测记录", "Backtests"))

    def test_selection_updates_session_and_url_as_one_identity(self):
        dashboard.remember_run("task-selected")
        self.assertEqual(self.query["run"], "task-selected")
        self.assertEqual(self.state["active-run"], "task-selected")
        self.assertEqual(self.state["last-query-run"], "task-selected")

    def test_strategy_link_requests_scope_reset(self):
        dashboard.go_to("strategies", "task-new")
        self.assertEqual(self.state["pending-scope"], "strategies")
        self.assertEqual(self.state["active-run"], "task-new")
        self.assertEqual(self.query["run"], "task-new")


if __name__ == "__main__":
    unittest.main()
