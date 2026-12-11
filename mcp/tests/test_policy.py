#!/usr/bin/env python3
"""Unit tests for the trusted grant / approval policy of the management MCP facade."""

from __future__ import annotations

import json
import sys
import tempfile
import unittest
from pathlib import Path

MCP_DIR = Path(__file__).resolve().parent.parent
if str(MCP_DIR) not in sys.path:
    sys.path.insert(0, str(MCP_DIR))

from myrmeon_mcp_policy import (  # noqa: E402
    APPROVAL_SCHEMA,
    GRANT_SCHEMA,
    ApprovalStore,
    GrantStore,
    PolicyError,
)

NOT_EXPIRED = 4_102_444_800_000_000_000
EXPIRED = 1_000


def write_store(directory: Path, name: str, document: dict) -> Path:
    path = directory / name
    path.write_text(json.dumps(document), encoding="utf-8")
    return path


class GrantStoreTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="myrmeon-policy-test-")
        self.directory = Path(self.tmp.name)

    def tearDown(self):
        self.tmp.cleanup()

    def store(self, grants, principal="probe-principal", document_principal=None) -> GrantStore:
        document = {
            "schema": GRANT_SCHEMA,
            "principal": document_principal or principal,
            "grants": grants,
        }
        return GrantStore(
            write_store(self.directory, "grants.json", document),
            principal,
            now_ns=2_000,
        )

    def test_full_grant_authorizes_each_scope(self):
        store = self.store(
            [{"grant_id": "g1", "scopes": ["research", "data", "deploy", "capital", "control"],
              "expires_at_ns": NOT_EXPIRED}]
        )
        self.assertEqual(
            store.granted_scopes(), ["research", "data", "deploy", "capital", "control"]
        )
        grant = store.authorize(("deploy", "capital"))
        self.assertEqual(grant["grant_id"], "g1")

    def test_missing_scope_is_a_named_denial(self):
        store = self.store(
            [{"grant_id": "g1", "scopes": ["research"], "expires_at_ns": NOT_EXPIRED}]
        )
        with self.assertRaises(PolicyError) as raised:
            store.authorize(("research", "data"))
        self.assertEqual(raised.exception.code, "PERMISSION_DENIED")

    def test_expired_grant_is_not_authority(self):
        store = self.store(
            [{"grant_id": "g1", "scopes": ["research"], "expires_at_ns": EXPIRED}]
        )
        self.assertEqual(store.granted_scopes(), [])
        with self.assertRaises(PolicyError):
            store.authorize(("research",))

    def test_principal_mismatch_denies(self):
        store = self.store(
            [{"grant_id": "g1", "scopes": ["research"], "expires_at_ns": NOT_EXPIRED}],
            principal="probe-principal",
            document_principal="someone-else",
        )
        with self.assertRaises(PolicyError) as raised:
            store.authorize(("research",))
        self.assertEqual(raised.exception.code, "GRANT_PRINCIPAL_MISMATCH")

    def test_missing_store_denies(self):
        store = GrantStore(self.directory / "nope.json", "probe-principal")
        with self.assertRaises(PolicyError) as raised:
            store.authorize(("research",))
        self.assertEqual(raised.exception.code, "GRANTS_STORE_MISSING")

    def test_unknown_scope_in_store_is_invalid(self):
        store = self.store(
            [{"grant_id": "g1", "scopes": ["root"], "expires_at_ns": NOT_EXPIRED}]
        )
        with self.assertRaises(PolicyError) as raised:
            store.granted_scopes()
        self.assertEqual(raised.exception.code, "GRANTS_STORE_INVALID")

    def test_capital_scopes_are_action_and_lane_grant_generation_bound(self):
        context = {"lane": "lane-one", "grant_id": "budget", "grant_generation": 1, "task_id": "task-one"}
        store = self.store([
            {"grant_id": "use", "scopes": ["capital_use"], "expires_at_ns": NOT_EXPIRED, "capital_grant": context},
            {"grant_id": "legacy", "scopes": ["capital"], "expires_at_ns": NOT_EXPIRED},
            {"grant_id": "manage", "scopes": ["capital_manage"], "expires_at_ns": NOT_EXPIRED,
             "capital_grant": {**context, "lane": "lane-two"}},
        ])
        self.assertEqual(store.authorize(("capital_use",), capital_grant=context)["grant_id"], "use")
        for scope, attempt in (("capital_manage", context), ("capital_use", {**context, "grant_generation": 2}),
                               ("capital_use", {**context, "grant_id": "other"}),
                               ("capital_use", {**context, "task_id": "task-two"}), ("capital_use", None)):
            with self.subTest(scope=scope, attempt=attempt), self.assertRaises(PolicyError):
                store.authorize((scope,), capital_grant=attempt)

    def test_capital_scope_requires_an_exact_binding_in_the_trusted_file(self):
        store = self.store([{"grant_id": "unbound", "scopes": ["capital_manage"], "expires_at_ns": NOT_EXPIRED}])
        with self.assertRaises(PolicyError) as raised:
            store.granted_scopes()
        self.assertEqual(raised.exception.code, "GRANTS_STORE_INVALID")


class ApprovalStoreTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="myrmeon-approval-test-")
        self.directory = Path(self.tmp.name)

    def tearDown(self):
        self.tmp.cleanup()

    def store(self, approvals) -> ApprovalStore:
        document = {"schema": APPROVAL_SCHEMA, "approvals": approvals}
        path = write_store(self.directory, "approvals.json", document)
        return ApprovalStore(path, now_ns=2_000)

    def approval(self, **overrides) -> dict:
        entry = {
            "approval_ref": "apr-probe-0001",
            "action": "submit_strategy_plan",
            "digest": "d" * 64,
            "scope": "deploy",
            "approved_by": "parent-operator",
            "expires_at_ns": NOT_EXPIRED,
        }
        entry.update(overrides)
        return entry

    def test_valid_approval_binds_action_digest_scope(self):
        store = self.store([self.approval()])
        verified = store.verify(
            "apr-probe-0001", "submit_strategy_plan", "d" * 64, "deploy"
        )
        self.assertEqual(verified["approved_by"], "parent-operator")
        self.assertNotIn("approval_ref", verified)  # only presence/digest prefix is kept

    def test_unknown_approval(self):
        store = self.store([self.approval()])
        with self.assertRaises(PolicyError) as raised:
            store.verify("apr-unknown", "submit_strategy_plan", "d" * 64, "deploy")
        self.assertEqual(raised.exception.code, "APPROVAL_UNKNOWN")

    def test_expired_approval(self):
        store = self.store([self.approval(expires_at_ns=EXPIRED)])
        with self.assertRaises(PolicyError) as raised:
            store.verify("apr-probe-0001", "submit_strategy_plan", "d" * 64, "deploy")
        self.assertEqual(raised.exception.code, "APPROVAL_EXPIRED")

    def test_digest_mismatch(self):
        store = self.store([self.approval()])
        with self.assertRaises(PolicyError) as raised:
            store.verify("apr-probe-0001", "submit_strategy_plan", "e" * 64, "deploy")
        self.assertEqual(raised.exception.code, "APPROVAL_DIGEST_MISMATCH")

    def test_action_and_scope_mismatch(self):
        store = self.store([self.approval()])
        with self.assertRaises(PolicyError) as raised:
            store.verify("apr-probe-0001", "request_stop", "d" * 64, "deploy")
        self.assertEqual(raised.exception.code, "APPROVAL_ACTION_MISMATCH")
        with self.assertRaises(PolicyError) as raised:
            store.verify("apr-probe-0001", "submit_strategy_plan", "d" * 64, "capital")
        self.assertEqual(raised.exception.code, "APPROVAL_SCOPE_MISMATCH")

    def test_self_approval_is_not_authority(self):
        store = self.store([self.approval(approved_by="self")])
        with self.assertRaises(PolicyError) as raised:
            store.verify("apr-probe-0001", "submit_strategy_plan", "d" * 64, "deploy")
        self.assertEqual(raised.exception.code, "APPROVAL_NOT_EXTERNAL")

    def test_used_approval_is_rejected(self):
        store = self.store([self.approval(used=True)])
        with self.assertRaises(PolicyError) as raised:
            store.verify("apr-probe-0001", "submit_strategy_plan", "d" * 64, "deploy")
        self.assertEqual(raised.exception.code, "APPROVAL_ALREADY_USED")

    def test_unconfigured_store(self):
        store = ApprovalStore(None)
        with self.assertRaises(PolicyError) as raised:
            store.verify("apr-probe-0001", "submit_strategy_plan", "d" * 64, "deploy")
        self.assertEqual(raised.exception.code, "APPROVAL_STORE_NOT_CONFIGURED")


if __name__ == "__main__":
    unittest.main()
