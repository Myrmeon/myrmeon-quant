#!/usr/bin/env python3
"""I08 scoped strategy lifecycle: fixture-level trusted-chain tests.

These tests exercise the management client against a *fixture trusted control service*
that implements the exact protocol the Rust chain must provide
(``myrmeon-strategy-control/1``). They prove the client-side state machine, binding and
fail-closed semantics without editing the Rust service (whose Rust-side merge is tracked
separately in the source development history).

Covered: plan/validate/approve -> install -> worker-ready -> active -> stop, explicit
stage distinction, artifact/version/generation binding, idempotent command replay,
durable restart query, no self-approval/self-grant path, no inherited positions and
named rejection pass-through. The real candidate's current myrmeon-control lacks the
lifecycle actions, so the same client also has a fail-closed test for that state.
"""

from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path

from myrmeon_mcp_lifecycle import (
    CONTROL_PROTOCOL_VERSION,
    STAGE_ACTIVE,
    STAGE_APPROVED,
    STAGE_INSTALLED,
    STAGE_PLAN_RECORDED,
    STAGE_REJECTED,
    STAGE_VALIDATED,
    STAGE_WORKER_READY,
    LifecycleClient,
    LifecycleError,
    StrategyRegistry,
    build_install_spec,
    lifecycle_flags,
    required_protocol_document,
    stages_reached,
)

MANIFEST_DIGEST = "a" * 64
PLAN_DIGEST = "b" * 64
VERSION = "1.0.0"
STRATEGY = "i08-fixture-strategy"


def make_request():
    return {
        "manifest": {
            "strategy_id": STRATEGY,
            "strategy_version": VERSION,
            "artifact_digest": "c" * 64,
            "state_schema_version": "myrmeon-plan-state/1",
            "order_deadline_ns": 750_000_000,
            "calculation_plan": {
                "schema": "myrmeon-calculation-plan/1",
                "plan_id": "p1",
                "instances": [
                    {
                        "instance_id": "ema",
                        "component_id": "ema.standard",
                        "semantic_version": "1",
                    },
                    {
                        "instance_id": "spread",
                        "component_id": "spread",
                        "semantic_version": "1",
                    },
                    {
                        "instance_id": "ema-2",
                        "component_id": "ema.standard",
                        "semantic_version": "1",
                    },
                ],
            },
        },
        "execution_scope": {"venue": "sim", "instrument": "BTCUSDT", "product": "SPOT"},
        "source_bindings": [
            {
                "alias": "spot-book",
                "venue": "sim",
                "product": "SPOT",
                "instrument": "BTCUSDT",
                "channel": "BOOK_SNAPSHOT",
                "authorized_scope": "data:spot:read",
            }
        ],
    }


def make_validation():
    return {
        "ok": True,
        "deterministic": True,
        "validation_digest": "d" * 32,
        "request_sha256": "e" * 64,
        "digests": {
            "values": [
                {"name": "manifest", "sha256": MANIFEST_DIGEST},
                {"name": "component_plan", "sha256": PLAN_DIGEST},
            ]
        },
        "checks": [],
        "counts": {},
        "validator": {},
    }


APPROVAL = {
    "approved_by": "parent-operator-A",
    "approval_ref": "parent-approval-i08-0001",
    "approval_ref_sha256_prefix": "f" * 16,
}
GRANT = {"grant_id": "grant-i08-0001"}
STATUS = {"auth_generation": 7, "mode": "PAPER"}


class FixtureControlService:
    """Fixture of the trusted strategy-control protocol (fixture-level, not the service)."""

    def __init__(self):
        self.supported = True
        self.installed = False
        self.worker_ready = False
        self.active = False
        self.stopped = False
        self.generation = 7
        self.manifest_digest = None
        self.strategy_id = None
        self.reject_install = None
        self.reject_activate = None
        self.reply_manifest_override = None
        self.install_effects = 0
        self.activation_effects = 0
        self.install_receipts: dict[str, dict] = {}
        self.activation_receipts: dict[str, dict] = {}
        self.stop_dispatch = 0
        self.last_install_request = None
        self.last_activation_request = None

    # -- transport -----------------------------------------------------------

    def handle(self, action, approval=None, **kwargs):
        if not self.supported:
            return {
                "ok": False,
                "reply": None,
                "exit_code": 2,
                "stderr": f"unknown action {action}",
                "duration_ms": 1,
            }
        if action == "strategy-status":
            return self._ok(self._status())
        if action == "install-strategy":
            return self._dispatch_install(kwargs)
        if action == "activate-strategy":
            return self._dispatch_activate(approval, kwargs)
        if action == "stop":
            self.stop_dispatch += 1
            if not self.installed:
                return self._blocked("UNKNOWN_STRATEGY")
            self.stopped = True
            self.active = False
            return self._ok(
                {
                    "status": "STOPPED",
                    "stage": "STOPPED",
                    "strategy": kwargs.get("strategy"),
                    "strategy_stopped": True,
                    "reason": kwargs.get("reason") or "operator scoped stop",
                }
            )
        return self._blocked("INVALID_INSTALL_REQUEST")

    def _ok(self, payload):
        return {"ok": True, "reply": payload, "exit_code": 0, "stderr": "", "duration_ms": 1}

    def _blocked(self, reason):
        return self._ok(
            {"status": "BLOCKED", "reason": reason, "detail": "fixture rejection"}
        )

    def _status(self):
        entries = []
        if self.installed:
            entries.append(
                {
                    "strategy_id": self.strategy_id,
                    "stage": self._stage(),
                    "worker_ready": self.worker_ready,
                    "active": self.active,
                    "generation": self.generation,
                    "manifest_digest": self.reply_manifest_override
                    or self.manifest_digest,
                    "install_id": "inst-0001",
                    "no_inherited_positions": True,
                    "production_execution": False,
                }
            )
        return {"status": "OK", "strategies": entries, "protocol": CONTROL_PROTOCOL_VERSION}

    def _stage(self):
        if self.stopped:
            return "STOPPED"
        if self.active:
            return STAGE_ACTIVE
        if self.worker_ready:
            return STAGE_WORKER_READY
        if self.installed:
            return STAGE_INSTALLED
        return STAGE_APPROVED

    def _dispatch_install(self, kwargs):
        request_path = kwargs.get("request_path")
        command_id = kwargs.get("command_id")
        if command_id in self.install_receipts:
            # A replay returns the original result and never repeats the effect.
            self.install_receipts[command_id]["_replayed"] = True
            return self._ok(self.install_receipts[command_id])
        if self.reject_install:
            return self._blocked(self.reject_install)
        document = json.loads(Path(request_path).read_text(encoding="utf-8"))
        self.last_install_request = document
        if document.get("control_protocol") != CONTROL_PROTOCOL_VERSION:
            return self._blocked("CONTROL_PROTOCOL_VERSION_MISMATCH")
        if document.get("no_inherited_positions") is not True:
            return self._blocked("INHERITED_POSITIONS_FORBIDDEN")
        if document.get("production_execution") is not False:
            return self._blocked("LIVE_EXECUTION_FORBIDDEN")
        if document.get("expected_auth_generation") != self.generation:
            return self._blocked("GENERATION_STALE")
        self.installed = True
        self.strategy_id = document["strategy_id"]
        self.manifest_digest = document["manifest_digest"]
        self.install_effects += 1
        reply = {
            "status": "INSTALLED",
            "stage": "INSTALLED",
            "strategy_id": self.strategy_id,
            "strategy_version": document["strategy_version"],
            "manifest_digest": self.reply_manifest_override or self.manifest_digest,
            "install_id": "inst-0001",
            "generation": self.generation,
            "worker_ready": False,
            "active": False,
        }
        self.install_receipts[command_id] = reply
        return self._ok(reply)

    def _dispatch_activate(self, approval, kwargs):
        request_path = kwargs.get("request_path")
        command_id = kwargs.get("command_id")
        if command_id in self.activation_receipts:
            self.activation_receipts[command_id]["_replayed"] = True
            return self._ok(self.activation_receipts[command_id])
        if self.reject_activate:
            return self._blocked(self.reject_activate)
        document = json.loads(Path(request_path).read_text(encoding="utf-8"))
        self.last_activation_request = document
        if not self.installed:
            return self._blocked("STRATEGY_NOT_INSTALLED")
        if not self.worker_ready:
            return self._blocked("STRATEGY_NOT_READY")
        if kwargs.get("expected_generation") != self.generation:
            return self._blocked("GENERATION_STALE")
        if document.get("manifest_digest") != self.manifest_digest:
            return self._blocked("MANIFEST_DIGEST_MISMATCH")
        self.active = True
        self.activation_effects += 1
        reply = {
            "status": "ACTIVE",
            "stage": "ACTIVE",
            "strategy_id": self.strategy_id,
            "manifest_digest": self.manifest_digest,
            "generation": self.generation,
            "worker_ready": True,
            "active": True,
        }
        self.activation_receipts[command_id] = reply
        return self._ok(reply)


class FakeBridge:
    def __init__(self, service: FixtureControlService):
        self.service = service

    def control(self, config_path, action, approval_ref=None, **kwargs):
        return self.service.handle(action, approval=approval_ref, **kwargs)


class LifecycleClientTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.service = FixtureControlService()
        self.client = LifecycleClient(FakeBridge(self.service), self.root / "control.json")
        self.spec = build_install_spec(
            request=make_request(),
            validation=make_validation(),
            approval=APPROVAL,
            trusted_status=STATUS,
            grant=GRANT,
            lifecycle_command_id="lifecycle:task-1:install",
        )

    def tearDown(self):
        self.tmp.cleanup()

    def _install(self):
        request_path = self.root / "install.json"
        request_path.write_text(json.dumps(self.spec.to_control_request()), encoding="utf-8")
        return self.client.install(self.spec, request_path)

    def _activate(self, command_id="lifecycle:task-1:activate"):
        request_path = self.root / "activate.json"
        request_path.write_text(
            json.dumps(self.spec.activation_request(self.service.generation, command_id)),
            encoding="utf-8",
        )
        return self.client.activate(
            self.spec,
            install_generation=self.service.generation,
            approval_ref=APPROVAL["approval_ref"],
            activation_request_path=request_path,
            lifecycle_command_id=command_id,
        )

    # -- unsupported chain (real candidate today) ---------------------------

    def test_missing_lifecycle_actions_fail_closed(self):
        self.service.supported = False
        self.assertFalse(self.client.supported())
        with self.assertRaises(LifecycleError) as raised:
            self._install()
        self.assertEqual(raised.exception.code, "LIFECYCLE_CONTROL_UNSUPPORTED")
        document = required_protocol_document()
        self.assertEqual(document["protocol"], CONTROL_PROTOCOL_VERSION)
        self.assertIn("install-strategy", document["control_actions"])
        self.assertIn("activate-strategy", document["control_actions"])
        self.assertIn("strategy-status", document["control_actions"])

    # -- happy path ----------------------------------------------------------

    def test_install_worker_ready_activate_stop(self):
        self.assertTrue(self.client.supported())
        installed = self._install()
        self.assertTrue(installed.supported)
        self.assertEqual(installed.status, "INSTALLED")
        self.assertEqual(installed.install_id, "inst-0001")
        self.assertEqual(installed.generation, 7)
        self.assertEqual(installed.manifest_digest, MANIFEST_DIGEST)
        self.assertEqual(self.service.install_effects, 1)
        # The real install request binds the exact artifact identity, the trusted
        # generation and the authorization, and explicitly carries no inherited positions.
        body = self.service.last_install_request
        self.assertEqual(body["control_protocol"], CONTROL_PROTOCOL_VERSION)
        self.assertEqual(body["strategy_id"], STRATEGY)
        self.assertEqual(body["strategy_version"], VERSION)
        self.assertEqual(body["manifest_digest"], MANIFEST_DIGEST)
        self.assertEqual(body["plan_digest"], PLAN_DIGEST)
        self.assertEqual(body["state_schema_version"], "myrmeon-plan-state/1")
        self.assertEqual(body["expected_auth_generation"], 7)
        self.assertEqual(body["declared_order_deadline_ns"], 750_000_000)
        self.assertEqual(
            body["component_versions"],
            [
                {"component_id": "ema.standard", "semantic_version": "1"},
                {"component_id": "spread", "semantic_version": "1"},
            ],
        )
        self.assertEqual(
            body["data_authorization"][0]["authorized_scope"], "data:spot:read"
        )
        self.assertEqual(body["execution_authorization"]["product"], "SPOT")
        self.assertTrue(body["no_inherited_positions"])
        self.assertFalse(body["production_execution"])
        self.assertNotIn('"approval_ref"', json.dumps(body))

        self.assertEqual(self.client.query(STRATEGY)["strategies"][0]["stage"], STAGE_INSTALLED)
        # The supervisor-side Worker becomes ready; the service observes it.
        self.service.worker_ready = True
        self.assertEqual(
            self.client.query(STRATEGY)["strategies"][0]["stage"], STAGE_WORKER_READY
        )
        activated = self._activate()
        self.assertIsNone(activated.error_code)
        self.assertEqual(activated.status, "ACTIVE")
        self.assertTrue(activated.active)
        self.assertEqual(self.service.activation_effects, 1)
        self.assertNotIn('"approval_ref"', json.dumps(self.service.last_activation_request))

        stopped = self.client.stop(STRATEGY, "operator scoped stop")
        self.assertIsNone(stopped.error_code)
        self.assertTrue(stopped.stopped)
        self.assertEqual(self.service.stop_dispatch, 1)

    def test_replayed_lifecycle_command_returns_original_result(self):
        self._install()
        first_effects = self.service.install_effects
        replay = self._install()
        self.assertEqual(replay.install_id, "inst-0001")
        self.assertEqual(
            self.service.install_effects, first_effects, "replay must not repeat the effect"
        )
        self.assertTrue(self.service.install_receipts[self.spec.lifecycle_command_id].get("_replayed"))

    # -- named rejections ----------------------------------------------------

    def test_service_rejection_is_passed_through(self):
        self.service.reject_install = "MANIFEST_DIGEST_MISMATCH"
        outcome = self._install()
        self.assertEqual(outcome.error_code, "MANIFEST_DIGEST_MISMATCH")
        self.assertIsNotNone(outcome.rejection)
        self.assertFalse(self.service.installed)

    def test_activation_before_worker_ready_is_rejected(self):
        self._install()
        outcome = self._activate()
        self.assertEqual(outcome.error_code, "STRATEGY_NOT_READY")
        self.assertFalse(self.service.active)

    def test_generation_stale_is_rejected(self):
        self.service.generation = 8
        outcome = self._install()
        self.assertEqual(outcome.error_code, "GENERATION_STALE")

    def test_service_reply_bound_to_other_manifest_is_refused(self):
        self.service.reply_manifest_override = "9" * 64
        request_path = self.root / "install.json"
        request_path.write_text(json.dumps(self.spec.to_control_request()), encoding="utf-8")
        with self.assertRaises(LifecycleError) as raised:
            self.client.install(self.spec, request_path)
        self.assertEqual(raised.exception.code, "SERVICE_BINDING_MISMATCH")

    def test_control_transport_failure_is_not_mistaken_for_unsupported(self):
        class FailingBridge:
            def control(self, *args, **kwargs):
                return {
                    "ok": False,
                    "reply": None,
                    "exit_code": 1,
                    "stderr": "control failed: control connect: connection refused",
                    "duration_ms": 1,
                }

        client = LifecycleClient(FailingBridge(), self.root / "control.json")
        request_path = self.root / "install.json"
        request_path.write_text(json.dumps(self.spec.to_control_request()), encoding="utf-8")
        with self.assertRaises(LifecycleError) as raised:
            client.install(self.spec, request_path)
        self.assertEqual(raised.exception.code, "LIFECYCLE_CONTROL_FAILED")


class InstallSpecBindingTest(unittest.TestCase):
    def setUp(self):
        self.base = dict(
            request=make_request(),
            validation=make_validation(),
            approval=APPROVAL,
            trusted_status=STATUS,
            grant=GRANT,
            lifecycle_command_id="lifecycle:task-1:install",
        )

    def _spec(self, **overrides):
        arguments = {**self.base, **overrides}
        return build_install_spec(**arguments)

    def test_stage_distinctions(self):
        flags = lifecycle_flags({"stage": STAGE_PLAN_RECORDED})
        self.assertTrue(flags["plan_recorded"])
        self.assertFalse(flags["validated"])
        self.assertFalse(flags["installed"])
        flags = lifecycle_flags({"stage": STAGE_APPROVED})
        self.assertTrue(flags["approved"])
        self.assertFalse(flags["installed"])
        flags = lifecycle_flags({"stage": STAGE_INSTALLED})
        self.assertTrue(flags["installed"])
        self.assertFalse(flags["worker_ready"])
        self.assertFalse(flags["active"])
        flags = lifecycle_flags({"stage": STAGE_ACTIVE})
        self.assertTrue(flags["worker_ready"])
        self.assertTrue(flags["active"])
        self.assertFalse(flags["rejected"])
        flags = lifecycle_flags({"stage": STAGE_REJECTED})
        self.assertTrue(flags["rejected"])
        self.assertFalse(flags["installed"])
        self.assertEqual(stages_reached(STAGE_REJECTED), [])
        self.assertEqual(stages_reached(STAGE_ACTIVE)[-1], STAGE_ACTIVE)

    def test_unvalidated_plan_is_refused(self):
        validation = {**make_validation(), "ok": False}
        with self.assertRaises(LifecycleError) as raised:
            build_install_spec(**{**self.base, "validation": validation})
        self.assertEqual(raised.exception.code, "PLAN_NOT_VALIDATED")

    def test_missing_manifest_digest_is_refused(self):
        validation = {**make_validation(), "digests": {"values": []}}
        with self.assertRaises(LifecycleError) as raised:
            build_install_spec(**{**self.base, "validation": validation})
        self.assertEqual(raised.exception.code, "MANIFEST_DIGEST_MISSING")

    def test_missing_generation_is_refused(self):
        with self.assertRaises(LifecycleError) as raised:
            build_install_spec(**{**self.base, "trusted_status": {}})
        self.assertEqual(raised.exception.code, "GENERATION_UNKNOWN")

    def test_missing_execution_scope_is_refused(self):
        request = make_request()
        request.pop("execution_scope")
        with self.assertRaises(LifecycleError) as raised:
            build_install_spec(**{**self.base, "request": request})
        self.assertEqual(raised.exception.code, "EXECUTION_SCOPE_REQUIRED")

    def test_missing_data_authorization_scope_is_refused(self):
        request = make_request()
        request["source_bindings"][0].pop("authorized_scope")
        with self.assertRaises(LifecycleError) as raised:
            build_install_spec(**{**self.base, "request": request})
        self.assertEqual(raised.exception.code, "DATA_AUTHORIZATION_MISSING")

    def test_bad_component_identity_is_refused(self):
        request = make_request()
        request["manifest"]["calculation_plan"]["instances"][0].pop("semantic_version")
        with self.assertRaises(LifecycleError) as raised:
            build_install_spec(**{**self.base, "request": request})
        self.assertEqual(raised.exception.code, "COMPONENT_SET_INVALID")

    def test_invalid_declared_deadline_is_refused(self):
        request = make_request()
        request["manifest"]["order_deadline_ns"] = 0
        with self.assertRaises(LifecycleError) as raised:
            build_install_spec(**{**self.base, "request": request})
        self.assertEqual(raised.exception.code, "DEADLINE_INVALID")

    def test_spec_digest_binds_the_full_request(self):
        one = self._spec()
        other = self._spec(
            request={**make_request(), "execution_scope": {"venue": "sim", "instrument": "ETHUSDT", "product": "SPOT"}}
        )
        self.assertNotEqual(one.digest(), other.digest())


class StrategyRegistryTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)

    def tearDown(self):
        self.tmp.cleanup()

    def test_restart_query_returns_durable_stage_and_history(self):
        registry = StrategyRegistry(self.root)
        record = registry.upsert(
            {
                "strategy_id": STRATEGY,
                "strategy_version": VERSION,
                "manifest_digest": MANIFEST_DIGEST,
                "stage": STAGE_VALIDATED,
                "components": [{"component_id": "spread", "semantic_version": "1"}],
                "data_authorization": [{"alias": "spot-book"}],
            }
        )
        record = registry.mark_stage(
            {**record, "strategy_id": STRATEGY},
            STAGE_INSTALLED,
            detail="trusted service confirmed install",
            extra={"install_id": "inst-0001", "generation": 7},
        )
        # A brand-new registry instance (server restart) reads the same durable state.
        restarted = StrategyRegistry(self.root)
        loaded = restarted.get(STRATEGY)
        self.assertEqual(loaded["stage"], STAGE_INSTALLED)
        self.assertEqual(loaded["install_id"], "inst-0001")
        self.assertEqual(loaded["generation"], 7)
        self.assertEqual(
            [entry["stage"] for entry in loaded["stage_history"]],
            [STAGE_VALIDATED, STAGE_INSTALLED],
        )
        self.assertTrue(loaded["no_inherited_positions"])
        self.assertFalse(loaded["production_execution"])
        self.assertEqual(len(restarted.list()), 1)


if __name__ == "__main__":
    unittest.main()
