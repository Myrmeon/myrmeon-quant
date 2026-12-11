"""Focused checks for the capital MCP tool and its exact preflight round trip."""
import json
from pathlib import Path
import runpy
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

import myrmeon_mcp_server as server
from myrmeon_mcp_schema import SchemaViolation, validate


class CapitalToolTests(unittest.TestCase):
    def test_operator_grant_cli_requires_explicit_timezone(self):
        cli = runpy.run_path(str(Path(__file__).resolve().parents[2] / "release/runtime/Myrmeon.py"))
        capital = cli["capital_command"]
        with TemporaryDirectory() as folder, patch.dict(capital.__globals__, {"native": Mock(return_value={"status": "OK"})}):
            root = Path(folder)
            expiry = "2026-12-27T12:00:00-05:00"
            request = {"command_id": "grant-one", "grant_generation": 1, "principal_limit": "300", "expires_at": expiry}
            document = {"batch_id": "budget", "asset_limits": {"USDT": "500"}, "lanes": [{"lane": str(root), "request": request}]}
            file = root / "review.json"
            file.write_text(json.dumps(document), encoding="utf-8")
            args = SimpleNamespace(capital_action="grant", input=str(file))
            self.assertEqual(capital(args)["status"], "OK")
            native = capital.__globals__["native"]
            self.assertEqual(native.call_args.args, ("myrmeon-control", "capital", "grant"))
            native_request = native.call_args.kwargs["request"]["lanes"][0]
            self.assertEqual(Path(native_request["service_config"]), root.resolve() / "service.json")
            self.assertEqual(native_request["request"]["expires_at_ms"], 1798390800000)
            self.assertEqual(native_request["request"]["grant_id"], "budget")
            request["expires_at"] = "2026-12-27T12:00:00"
            file.write_text(json.dumps(document), encoding="utf-8")
            with self.assertRaises(ValueError):
                capital(args)
            self.assertEqual(native.call_count, 1)

    def test_preflight_to_managed_single_contract_preserves_exact_body(self):
        scope = {"venue": "binance", "product": "SPOT", "instrument": "BTCUSDT"}
        context = {"grant_id": "budget", "grant_generation": 1}
        arguments = {**context, "command_id": "submit-one", "contract_id": "contract-one", "generation": 1,
                     "allocation_id": "alloc-one", "expires_at_ms": 1_800_000_000_000, "kind": "SINGLE_EXECUTION",
                     "execution_id": "execution-one", "strategy_request": {"schema": "myrmeon-manifest-validation-request/1",
                       "execution_scope": scope, "manifest": {"strategy_id": "strategy-one", "token": "inline field"},
                       "program": {"rules": []}}}
        validate(server.SCHEMAS["capital_preflight_contract"], arguments)
        capability = {"schema": "myrmeon-capital-capability/1", "principal": server.PRINCIPAL,
                      "timeline": "lane-one", "task_id": "task-one"}
        with TemporaryDirectory() as folder, patch.object(server, "read_json", return_value=capability), \
                patch.object(server, "_env_opt_path", return_value=Path("capability.json")), \
                patch.object(server, "_audit"):
            instance = Mock(principal_state=Path(folder))
            instance._run_validation.return_value = {"ok": True, "digests": {"values": [
                {"name": "manifest", "sha256": "a" * 64}, {"name": "program", "sha256": "b" * 64}]}}
            frames = []

            def control(config, action, request_path, capability_path):
                self.assertEqual(action, "capital")
                self.assertEqual(config, capability_path)
                frames.append(json.loads(request_path.read_text(encoding="utf-8")))
                return {"reply": {"status": "PREFLIGHTED" if len(frames) == 1 else "DURABLE"}}

            instance.bridge.control.side_effect = control
            reviewed = server._dispatch(instance, "capital_preflight_contract", arguments).structured_content
            exact = reviewed["activation_arguments"]
            validate(server.SCHEMAS["submit_single_contract"], exact)
            submitted = server._dispatch(instance, "submit_single_contract", exact).structured_content
            self.assertEqual(submitted["status"], "DURABLE")
            self.assertEqual(frames[0]["command"], frames[1])
            self.assertEqual(instance.grants.authorize.call_count, 2)
            instance.grants.authorize.assert_called_with(("capital_use",), capital_grant={"lane": "lane-one", "task_id": "task-one", **context})

    def test_legacy_single_schema_remains_available_and_mixed_form_fails(self):
        schema = server.SCHEMAS["submit_single_contract"]
        original = {"execution_id": "same-id", "manifest_digest": "0" * 64, "program_digest": "1" * 64}
        validate(schema, original)
        for extra in ({"grant_id": "new-grant"}, {"principal": "spoof"}, {"action": "AUTHORIZE"}):
            with self.assertRaises(SchemaViolation):
                validate(schema, {**original, **extra})
