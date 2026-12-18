"""Offline checks for shared research storage. No host-specific launch commands."""
import hashlib
import json
from pathlib import Path
from unittest import TestCase

import myrmeon_mcp_server as server
from myrmeon_mcp_policy import PolicyError
from myrmeon_mcp_schema import SchemaViolation, validate
import tempfile
from unittest.mock import patch
import myrmeon_rsi as rsi


class WorkspaceTests(TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = root = Path(temp.name).resolve()
        self.data = root / "data"
        rsi.initialize(self.data)
        settings = patch.multiple(
            server, STATE_DIR=root/"state", PRINCIPAL="test", GRANT_FILE=root/"grants.json",
            DATA_ROOT=self.data, AUDIT_LOG=root/"audit", FACADE=None, CONTROL_CONFIG=root/"control.json",
            LIFECYCLE_STATE_DIR=root/"strategies", RESEARCH_CATALOG=root/"catalog.json",
            BACKTEST_PRESETS=root/"presets.json")
        settings.start()
        self.addCleanup(settings.stop)
        self.grant("research", "data")
        self.api = server.facade()

    def grant(self, *scopes):
        selected = [capability for capability in ("research", "paper", "live_proposal") if capability in scopes]
        if "paper" in selected and "research" not in selected:
            selected.insert(0, "research")
        server.GRANT_FILE.write_text(json.dumps(dict(schema="myrmeon-mcp-grants/1",
            principal="test", grants=[dict(grant_id="ai-access", source="desktop-ai-access",
                                            scopes=selected, expires_at_ns=2**63-1)])))

    def session(self, **args):
        validate(server.SCHEMAS["get_session_context"], args)
        return server.dispatch_tool("get_session_context", args).structured_content

    def change(self, revision, action="activate", name="demo", **options):
        args = dict(objective_id=name, action=action, expected_revision=revision,
                    title="Independent study", **options)
        validate(server.SCHEMAS["update_research_objective"], args)
        return server.dispatch_tool("update_research_objective", args).structured_content

    def test_idle_read_and_permission(self):
        before = set(self.data.rglob("*"))
        self.assertEqual(self.session()["research_workspace_root"], str(self.data/"research-memory"/"work"))
        self.assertNotIn("research_workspace", self.session())
        self.assertEqual(set(self.data.rglob("*")), before)
        self.grant("data")
        with self.assertRaises(PolicyError):
            self.change(0)
        self.assertNotIn("research_workspace", self.session())
        self.assertNotIn("research_workspace_root", self.session())
        self.assertEqual(set(self.data.rglob("*")), before)

    def test_resume_and_rotate(self):
        a = self.change(0)["research_workspace"]
        run = a["local_run_id"]
        work = Path(a["work_dir"])
        report = Path(a["output_dir"]) / "report.md"
        self.assertEqual(report, self.data/"research-reports"/a["report_id"])
        self.assertEqual(work, Path(a["task_root"])/"runs"/run)
        report.write_text("keep")
        self.assertEqual(self.session()["research_workspace"], a)
        self.assertEqual(self.change(1, task_ids=["t"])["research_workspace"], a)
        self.assertFalse(self.change(1, new_run=True)["ok"])
        self.assertEqual(list(work.parent.iterdir()), [work])
        b = self.change(2, new_run=True)["research_workspace"]
        self.assertNotEqual(a["output_dir"], b["output_dir"])
        self.assertNotEqual(a["work_dir"], b["work_dir"])
        self.assertTrue(self.change(3, "pause")["ok"])
        self.assertFalse(self.change(4, name="other", resume_run_id=run)["ok"])
        self.assertEqual(self.change(4, resume_run_id=run)["research_workspace"], a)
        self.assertTrue(self.change(5, "complete")["ok"])
        self.assertNotIn("research_workspace", self.session())
        self.assertEqual(report.read_text(), "keep")

    def test_validation_and_damaged_manifest(self):
        with self.assertRaises(SchemaViolation):
            self.change(0, resume_run_id="../foo")
        self.assertFalse(self.change(0, name="bad.")["ok"])
        self.assertFalse(self.change(0, new_run=True, resume_run_id="a"*32)["ok"])
        ws = self.change(0)["research_workspace"]
        record = Path(ws["work_dir"]) / "run.json"
        record.write_text("{}")
        info = self.session()
        self.assertIn("RESEARCH_WORKSPACE_UNAVAILABLE", info["critical_alerts"])
        self.assertNotIn("research_workspace", info)
        self.assertFalse(self.change(1)["ok"])
        self.assertTrue(self.change(1,"cancel")["ok"])

    def test_pre_workspace_pointer(self):
        api = server.session_entry
        path = api.objective_file(self.api,api.workspace_id(self.data, server.GRANT_FILE.parent))
        path.parent.mkdir(exist_ok=True, parents=True)
        path.write_text(json.dumps(dict(revision=7, active=dict(
            objective_id="demo", title="history", task_ids=[], updated_at_ns=1))))
        self.assertNotIn("research_workspace", self.session())
        self.assertTrue(self.change(7)["research_workspace"]["work_dir"])

    def test_external_registration(self):
        ws = self.change(0)["research_workspace"]
        folder = Path(ws["output_dir"])
        def ref(name, content):
            path = folder / name
            path.write_bytes(content)
            return dict(id=path.relative_to(self.data/"research-reports").as_posix(),
                        sha256=hashlib.sha256(content).hexdigest())
        ref_report = ref("report.md", b"study")
        ref_data = ref("metrics.json", b"{}")
        args = dict(market="test",contract="test",direction="test",status="COMPLETE",
                    hypothesis="Verify artifact path",parameter_version="v1",
                    parameters=dict(local_run_id=ws["local_run_id"]),
                    window=dict(start_utc="2026-01-01T00:00:00Z",end_utc="2026-01-02T00:00:00Z"),
                    sources=[ref_data],execution="external",initial_capital="none",
                    fees="none",slippage="none",latency="none",sample_size=1,
                    metrics={},result="ok",report=ref_report,evidence=[ref_data],task_ids=[])
        self.assertEqual(ref_report["id"],ws["report_id"])
        for preview in (True, False):
            result = server.dispatch_tool("register_research_experiment",
                                          dict(args,preview=preview)).structured_content
            self.assertTrue(result["ok"],result)
            self.assertEqual(result["integrity"],dict(report="VERIFIED",evidence=["VERIFIED"]))
        self.assertEqual(result["experiment"]["parameters"]["local_run_id"],ws["local_run_id"])
