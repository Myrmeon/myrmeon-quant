"""Paper activation lifecycle with actual disk intents and receipts."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from myrmeon_mcp_ledger import EFFECT_CONTROL, EFFECT_TASK, DurableLedger, sha256_text
from myrmeon_mcp_product import Product
from myrmeon_mcp_rustbridge import BridgeError

TOOL = "request_paper_activation"
PRINCIPAL = "fixture-operator"
APPROVAL = "controlled-install-grant"
TASK = {
    "task_id": "task-" + "a" * 24,
    "task_type": "STRATEGY_PLAN",
    "principal": PRINCIPAL,
    "state": "SUCCEEDED",
    "strategy_id": "fixture-strategy",
    "strategy_version": "1.0.0",
    "manifest_digest": "b" * 64,
    "install_id": "fixture-install",
}
CURRENT = {
    **{key: TASK[key] for key in ("strategy_id", "strategy_version", "manifest_digest", "install_id")},
    "stage": "WORKER_READY",
    "worker_ready": True,
    "generation": 7,
    "approval_hash": sha256_text(APPROVAL),
}
ACTIVE = {"status": "ACTIVE", "active": True, "generation": 7, "installation": {"ready": True}}
ARGUMENTS = {"task_id": TASK["task_id"], "command_id": "resume-fixture", "approval_ref": APPROVAL}


class ControlledNative:
    def __init__(self, root, *, crash=False, timeout=False, fail_on_call=False):
        self.root = root
        self.crash = crash
        self.timeout = timeout
        self.fail_on_call = fail_on_call
        self.before_reply = None
        self.actions = []

    def control(self, config, action, approval=None, **request):
        assert not self.fail_on_call, f"duplicate unexpectedly consulted native {action}"
        self.actions.append(action)
        if action == "strategy-status":
            return {"ok": True, "reply": {"status": "OK", "strategies": [CURRENT]}}
        assert action == "activate-strategy", action
        assert approval == APPROVAL
        assert request["expected_generation"] == 7
        document = json.loads(Path(request["request_path"]).read_text(encoding="utf-8"))
        assert document["strategy_id"] == TASK["strategy_id"]
        assert document["strategy_version"] == TASK["strategy_version"]
        assert document["manifest_digest"] == TASK["manifest_digest"]
        assert document["no_inherited_positions"] is True
        assert document["production_execution"] is False
        assert document["expected_auth_generation"] == 7
        assert document["lifecycle_command_id"] == request["command_id"]
        key = DurableLedger.command_key(TOOL, ARGUMENTS["command_id"])
        intent_path = self.root / "durable" / "intents" / (key + ".json")
        intent = json.loads(intent_path.read_text(encoding="utf-8"))
        assert intent["effect_kind"] == EFFECT_CONTROL
        assert not intent.get("approval_ref_sha256")
        with (self.root / "native-attempts.log").open("a", encoding="utf-8") as output:
            output.write(request["command_id"] + "\n")
            output.flush()
            os.fsync(output.fileno())
        if self.before_reply is not None:
            self.before_reply()
        if self.crash:
            os._exit(73)
        if self.timeout:
            return {"ok": False, "reply": None, "exit_code": None}
        return {"ok": True, "reply": ACTIVE}


def product(root, bridge):
    return Product(root / "catalog.json", root, bridge, PRINCIPAL, root / "control.json")


class PaperActivationReceiptTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="myrmeon-task13-activation-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.ledger = DurableLedger(self.root / "durable", initiator=PRINCIPAL)
        self.ledger.create_task(TASK)
        self.install_receipt = self.ledger.commit(
            "submit_strategy_plan", "original-install", "c" * 64,
            effect_kind=EFFECT_TASK, effect_state="ACCEPTED", ok=True,
            task_id=TASK["task_id"], approval_ref_sha256=sha256_text(APPROVAL),
        )
        self.native = ControlledNative(self.root)
        self.product = product(self.root, self.native)

    def restarted(self):
        ledger = DurableLedger(self.root / "durable", initiator=PRINCIPAL)
        native = ControlledNative(self.root, fail_on_call=True)
        return ledger, product(self.root, native)

    def assert_error(self, product_instance, ledger, code, arguments=ARGUMENTS):
        with self.assertRaises(BridgeError) as raised:
            product_instance.call(TOOL, arguments, ledger)
        self.assertEqual(raised.exception.code, code)

    def assert_attempts(self, count):
        path = self.root / "native-attempts.log"
        actual = path.read_text(encoding="utf-8").splitlines() if path.is_file() else []
        self.assertEqual(len(actual), count)

    def assert_install_grant(self, ledger):
        original = ledger.approval_already_used(sha256_text(APPROVAL))
        self.assertEqual(original["key"], self.install_receipt["key"])
        self.assertEqual(original["tool"], "submit_strategy_plan")

    def test_exact_success_replay_from_disk_keeps_original_shape_and_grant(self):
        first = self.product.call(TOOL, ARGUMENTS, self.ledger)
        self.assertEqual(first, {"task_id": TASK["task_id"], "command_id": ARGUMENTS["command_id"], "current": ACTIVE})
        self.assertEqual(self.native.actions, ["strategy-status", "activate-strategy"])
        ledger, facade = self.restarted()
        self.assertEqual(facade.call(TOOL, ARGUMENTS, ledger), first)
        receipt = ledger.find_by_command(TOOL, ARGUMENTS["command_id"])
        self.assertEqual(receipt["effect_kind"], EFFECT_CONTROL)
        self.assertIsNone(receipt["approval_ref_sha256"])
        self.assert_install_grant(ledger)
        self.assert_attempts(1)

    def test_same_command_different_approval_conflicts_without_native_call(self):
        self.product.call(TOOL, ARGUMENTS, self.ledger)
        ledger, facade = self.restarted()
        self.assert_error(facade, ledger, "IDEMPOTENCY_CONFLICT", {**ARGUMENTS, "approval_ref": "changed-install-grant"})
        self.assert_attempts(1)
        self.assert_install_grant(ledger)

    def test_duplicate_while_intent_live_does_not_enter_native(self):
        self.native.before_reply = lambda: self.assert_error(self.product, self.ledger, "COMMAND_IN_FLIGHT")
        self.assertEqual(self.product.call(TOOL, ARGUMENTS, self.ledger)["current"], ACTIVE)
        self.assertEqual(self.native.actions, ["strategy-status", "activate-strategy"])
        self.assert_attempts(1)

    def test_process_restart_after_dispatch_never_reissues_unknown_activation(self):
        crashed = subprocess.run([sys.executable, "-B", __file__, "--crash-activation", str(self.root)],
                                 capture_output=True, timeout=20)
        self.assertEqual(crashed.returncode, 73, crashed.stderr.decode(errors="replace"))
        self.assertIsNone(self.ledger.find_by_command(TOOL, ARGUMENTS["command_id"]))
        self.assert_attempts(1)
        ledger, facade = self.restarted()
        self.assertEqual(ledger.recover()["uncertain_control_intents"], 1)
        for _ in range(2):
            self.assert_error(facade, ledger, "UNSAFE_RETRY_REFUSED")
        self.assertEqual(ledger.find_by_command(TOOL, ARGUMENTS["command_id"])["effect_state"], "UNCERTAIN_EFFECT")
        self.assert_install_grant(ledger)
        self.assert_attempts(1)

    def test_wrong_existing_grant_cannot_dispatch_and_refusal_replays(self):
        wrong = {**ARGUMENTS, "approval_ref": "unrelated-install-grant"}
        self.assert_error(self.product, self.ledger, "APPROVAL_MISMATCH", wrong)
        self.assertEqual(self.native.actions, ["strategy-status"])
        ledger, facade = self.restarted()
        self.assert_error(facade, ledger, "APPROVAL_MISMATCH", wrong)
        self.assert_install_grant(ledger)
        self.assert_attempts(0)

    def test_missing_native_reply_is_durable_uncertainty_without_resend(self):
        self.native.timeout = True
        self.assert_error(self.product, self.ledger, "ACTIVATION_REFUSED")
        ledger, facade = self.restarted()
        self.assert_error(facade, ledger, "UNSAFE_RETRY_REFUSED")
        self.assert_attempts(1)

    def test_paper_capability_activation_reuses_install_approval_without_approval_ref(self):
        self.ledger.update_task(TASK["task_id"], paper_approval_ref=APPROVAL)
        result = self.product.call(TOOL, {"task_id": TASK["task_id"], "command_id": "resume-fixture"}, self.ledger)
        self.assertEqual(result["current"]["status"], "ACTIVE")
        self.assert_attempts(1)


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "--crash-activation":
        root = Path(sys.argv[2])
        ledger = DurableLedger(root / "durable", initiator=PRINCIPAL)
        product(root, ControlledNative(root, crash=True)).call(TOOL, ARGUMENTS, ledger)
        raise AssertionError("controlled process did not crash at dispatch")
    unittest.main()
