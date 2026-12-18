#!/usr/bin/env python3
"""Scoped strategy lifecycle for the Myrmeon management MCP facade (I08).

The facade only ever *requests* a strategy lifecycle through the trusted management
control chain. It never creates approval/authorization material, never spawns the
trusted service/workers, never executes strategy code and never touches the economic
ledger. Every lifecycle step is a bounded JSON control command dispatched through the
real ``myrmeon-control`` binary; the authoritative decision (install / worker-ready /
activate / stop) stays in the Rust Trading Service.

Stages (each one is durable; a later stage never implies an earlier one):

    PLAN_RECORDED -> VALIDATED -> APPROVED -> INSTALL_REQUESTED -> INSTALLED
                  -> WORKER_READY -> ACTIVE
                  -> REJECTED / STOPPED

* ``PLAN_RECORDED``: durable MCP task exists. Nothing was deployed.
* ``VALIDATED``: the real Rust validator accepted the exact request (validation digest).
* ``APPROVED``: an external Parent/operator approval bound to that exact validation
  digest was verified (the MCP never mints approvals).
* ``INSTALL_REQUESTED``: a bounded install request was dispatched to the trusted control
  chain. The service can still reject it.
* ``INSTALLED``: the trusted service durably registered the artifact identity
  (manifest/artifact/plan digest, strategy id+version, component versions, state schema,
  data/execution authorization, auth generation). No Worker has necessarily connected.
* ``WORKER_READY``: the service observed a real Worker session installed for exactly this
  artifact/manifest digest and generation.
* ``ACTIVE``: the service activated the strategy for its already-authorized execution
  scope (still Paper/controlled only in this candidate).
* ``REJECTED``: the trusted service rejected the install/activation with a named reason.
* ``STOPPED``: scoped strategy STOP confirmed with durable revocation.

Idempotency: every lifecycle control command gets a deterministic command id derived
from the durable MCP task id and the lifecycle step, so a replay after a crash is a
re-dispatch of the *same* command (the service's durable control ledger returns the
original result) rather than a new side effect. The MCP command ledger additionally
never re-runs an already-completed plan command.

The current candidate's ``myrmeon-control`` binary only implements ``status|stop|recover``.
Until the Rust-side merge the
client fails closed with ``LIFECYCLE_CONTROL_UNSUPPORTED``; the plan is durably recorded
as VALIDATED and the external approval is NOT consumed, so the deployment can be retried
after the merge without minting a second approval.
"""

from __future__ import annotations

import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from myrmeon_mcp_ledger import atomic_write_text, canonical_json, read_json, sha256_text

#: Versioned control-protocol contract this client expects from the trusted chain.
CONTROL_PROTOCOL_VERSION = "myrmeon-strategy-control/1"
LIFECYCLE_SCHEMA = "myrmeon-mcp-strategy-lifecycle/1"
STRATEGY_RECORD_SCHEMA = "myrmeon-mcp-strategy-record/1"

STAGE_PLAN_RECORDED = "PLAN_RECORDED"
STAGE_VALIDATED = "VALIDATED"
STAGE_APPROVED = "APPROVED"
STAGE_INSTALL_REQUESTED = "INSTALL_REQUESTED"
STAGE_INSTALLED = "INSTALLED"
STAGE_WORKER_READY = "WORKER_READY"
STAGE_ACTIVE = "ACTIVE"
STAGE_REJECTED = "REJECTED"
STAGE_STOPPED = "STOPPED"

STAGE_ORDER = (
    STAGE_PLAN_RECORDED,
    STAGE_VALIDATED,
    STAGE_APPROVED,
    STAGE_INSTALL_REQUESTED,
    STAGE_INSTALLED,
    STAGE_WORKER_READY,
    STAGE_ACTIVE,
)
TERMINAL_STAGES = frozenset((STAGE_REJECTED, STAGE_STOPPED))

#: The control actions the trusted chain must implement (merge spec).
REQUIRED_CONTROL_ACTIONS = (
    "install-strategy",
    "activate-strategy",
    "strategy-status",
    "stop (with --strategy tag)",
)

#: Trusted-service rejection reason codes the client understands (pass-through).
SERVICE_REJECTION_CODES = frozenset(
    (
        "NOT_AUTHORIZED_STRATEGY",
        "APPROVAL_REQUIRED",
        "APPROVAL_REJECTED",
        "APPROVAL_ALREADY_USED",
        "MANIFEST_DIGEST_MISMATCH",
        "STRATEGY_VERSION_MISMATCH",
        "STATE_SCHEMA_MISMATCH",
        "COMPONENT_SET_MISMATCH",
        "UNAUTHORIZED_DATA_SCOPE",
        "UNAUTHORIZED_EXECUTION_SCOPE",
        "DEADLINE_EXCEEDS_AUTHORIZATION",
        "GENERATION_STALE",
        "GENERATION_MISMATCH",
        "IDEMPOTENCY_CONFLICT",
        "ALREADY_INSTALLED",
        "INSTALL_STATE_CONFLICT",
        "INVALID_INSTALL_REQUEST",
        "INVALID_STRATEGY_TAG",
        "UNKNOWN_STRATEGY",
        "STRATEGY_NOT_INSTALLED",
        "STRATEGY_NOT_READY",
        "STRATEGY_ALREADY_ACTIVE",
        "STRATEGY_STOPPED",
        "LIVE_EXECUTION_FORBIDDEN",
        "INHERITED_POSITIONS_FORBIDDEN",
        "CONTROL_PROTOCOL_VERSION_MISMATCH",
    )
)


class LifecycleError(Exception):
    """A named lifecycle failure. Never carries secrets or approval values."""

    def __init__(self, code: str, detail: str = "", *, stage: str = ""):
        super().__init__(f"{code}: {detail}" if detail else code)
        self.code = code
        self.detail = detail
        self.stage = stage


def _normalize(options: dict[str, Any], path: tuple[str, ...]) -> Any:
    value: Any = options
    for key in path:
        if not isinstance(value, dict):
            return None
        value = value.get(key)
    return value


@dataclass
class StrategyInstallSpec:
    """The exact artifact/authorization identity one install request binds.

    Everything here is copied from facts produced by the real trusted chain: the Rust
    validator result, the external approval store and the trusted control status reply.
    The facade never invents component versions, generations or authorizations.
    """

    strategy_id: str
    strategy_version: str
    manifest_digest: str
    plan_digest: str | None
    artifact_digest: str | None
    state_schema_version: str
    validation_digest: str
    request_sha256: str
    component_versions: list[dict[str, str]]
    data_authorization: list[dict[str, str]]
    execution_authorization: dict[str, Any]
    declared_order_deadline_ns: int | None
    authorization_ref_sha256_prefix: str
    approval_ref_sha256_prefix: str
    auth_generation: int
    lifecycle_command_id: str = ""
    expected_control_protocol: str = CONTROL_PROTOCOL_VERSION
    activate_on_worker_ready: bool = True

    def to_control_request(self) -> dict[str, Any]:
        """Bounded JSON request document handed to the trusted control client."""
        document: dict[str, Any] = {
            "schema": "myrmeon-strategy-install-request/1",
            "control_protocol": CONTROL_PROTOCOL_VERSION,
            "lifecycle_command_id": self.lifecycle_command_id,
            "strategy_id": self.strategy_id,
            "strategy_version": self.strategy_version,
            "manifest_digest": self.manifest_digest,
            "plan_digest": self.plan_digest,
            "artifact_digest": self.artifact_digest,
            "state_schema_version": self.state_schema_version,
            "validation_digest": self.validation_digest,
            "request_sha256": self.request_sha256,
            "component_versions": self.component_versions,
            "data_authorization": self.data_authorization,
            "execution_authorization": self.execution_authorization,
            "authorization_ref_sha256_prefix": self.authorization_ref_sha256_prefix,
            "approval_ref_sha256_prefix": self.approval_ref_sha256_prefix,
            "expected_auth_generation": self.auth_generation,
            "activate_on_worker_ready": self.activate_on_worker_ready,
            "no_inherited_positions": True,
            "production_execution": False,
        }
        if self.declared_order_deadline_ns is not None:
            document["declared_order_deadline_ns"] = self.declared_order_deadline_ns
        return document

    def activation_request(self, generation: int, lifecycle_command_id: str) -> dict[str, Any]:
        """Bounded activation request: identity + generation + one-shot command id."""
        return {
            "schema": "myrmeon-strategy-activate-request/1",
            "control_protocol": CONTROL_PROTOCOL_VERSION,
            "lifecycle_command_id": lifecycle_command_id,
            "strategy_id": self.strategy_id,
            "strategy_version": self.strategy_version,
            "manifest_digest": self.manifest_digest,
            "expected_auth_generation": generation,
            "no_inherited_positions": True,
            "production_execution": False,
        }

    def to_json(self) -> dict[str, Any]:
        return self.to_control_request()

    def digest(self) -> str:
        return sha256_text(canonical_json(self.to_control_request()))


def _digest_from_validation(validation: dict[str, Any], name: str) -> str | None:
    values = _normalize(validation, ("digests", "values"))
    if not isinstance(values, list):
        return None
    for entry in values:
        if isinstance(entry, dict) and entry.get("name") == name:
            value = entry.get("sha256")
            return value if isinstance(value, str) else None
    return None


def build_install_spec(
    *,
    request: dict[str, Any],
    validation: dict[str, Any],
    approval: dict[str, Any],
    trusted_status: dict[str, Any],
    grant: dict[str, Any],
    lifecycle_command_id: str,
) -> StrategyInstallSpec:
    """Bind the exact validated artifact + authorization into one install spec.

    Raises ``LifecycleError`` when any identity fact is missing/ambiguous - the client
    never fills a gap with a default.
    """
    manifest = request.get("manifest")
    if not isinstance(manifest, dict):
        raise LifecycleError("MANIFEST_MISSING", "request carries no manifest object")
    strategy_id = manifest.get("strategy_id")
    strategy_version = manifest.get("strategy_version")
    if not isinstance(strategy_id, str) or not strategy_id:
        raise LifecycleError("STRATEGY_ID_MISSING", "manifest carries no strategy_id")
    if not isinstance(strategy_version, str) or not strategy_version:
        raise LifecycleError(
            "STRATEGY_VERSION_MISSING", "manifest carries no strategy_version"
        )
    if not validation.get("ok") or validation.get("deterministic") is not True:
        raise LifecycleError(
            "PLAN_NOT_VALIDATED", "only a deterministic Rust validation may be installed"
        )
    validation_digest = validation.get("validation_digest")
    if not isinstance(validation_digest, str) or not validation_digest:
        raise LifecycleError(
            "VALIDATION_DIGEST_MISSING", "validator produced no validation digest"
        )
    manifest_digest = _digest_from_validation(validation, "manifest")
    if not manifest_digest:
        raise LifecycleError(
            "MANIFEST_DIGEST_MISSING", "validator produced no manifest digest"
        )
    plan_digest = _digest_from_validation(validation, "component_plan")
    state_schema_version = manifest.get("state_schema_version")
    if not isinstance(state_schema_version, str) or not state_schema_version:
        raise LifecycleError(
            "STATE_SCHEMA_MISSING", "manifest carries no state_schema_version"
        )

    generation = trusted_status.get("auth_generation")
    if not isinstance(generation, int) or generation < 0:
        raise LifecycleError(
            "GENERATION_UNKNOWN",
            "trusted control status did not report an auth generation; refusing to "
            "install an unbounded strategy",
        )

    execution_scope = request.get("execution_scope")
    if not isinstance(execution_scope, dict):
        raise LifecycleError(
            "EXECUTION_SCOPE_REQUIRED",
            "an install requires the approved execution scope (venue/instrument/product)",
        )
    for key in ("venue", "instrument", "product"):
        if not isinstance(execution_scope.get(key), str) or not execution_scope[key]:
            raise LifecycleError(
                "EXECUTION_SCOPE_INCOMPLETE", f"execution_scope.{key} is required"
            )
    if execution_scope["product"] not in ("SPOT", "PERP", "PREDICTION_CLAIM"):
        raise LifecycleError("EXECUTION_SCOPE_INVALID", "unknown execution product")

    plan = manifest.get("calculation_plan")
    components: list[dict[str, str]] = []
    if isinstance(plan, dict):
        instances = plan.get("instances")
        if isinstance(instances, list):
            seen: set[tuple[str, str]] = set()
            for instance in instances:
                if not isinstance(instance, dict):
                    raise LifecycleError(
                        "COMPONENT_SET_INVALID", "calculation plan instance is not an object"
                    )
                component_id = instance.get("component_id")
                semantic_version = instance.get("semantic_version")
                if not isinstance(component_id, str) or not isinstance(
                    semantic_version, str
                ):
                    raise LifecycleError(
                        "COMPONENT_SET_INVALID",
                        "calculation plan instance has no component id/version",
                    )
                key = (component_id, semantic_version)
                if key not in seen:
                    seen.add(key)
                    components.append(
                        {
                            "component_id": component_id,
                            "semantic_version": semantic_version,
                        }
                    )
            components.sort(key=lambda entry: (entry["component_id"], entry["semantic_version"]))

    data_authorization: list[dict[str, str]] = []
    bindings = request.get("source_bindings", manifest.get("source_bindings"))
    if isinstance(bindings, list):
        for binding in bindings:
            if not isinstance(binding, dict):
                raise LifecycleError(
                    "DATA_AUTHORIZATION_INVALID", "source binding is not an object"
                )
            authorized_scope = binding.get("authorized_scope")
            if not isinstance(authorized_scope, str) or not authorized_scope:
                raise LifecycleError(
                    "DATA_AUTHORIZATION_MISSING",
                    "each declared source binding must carry its approved data scope",
                )
            data_authorization.append(
                {
                    "alias": str(binding.get("alias", "")),
                    "venue": str(binding.get("venue", "")),
                    "product": str(binding.get("product", "")),
                    "instrument": str(binding.get("instrument", "")),
                    "channel": str(binding.get("channel", "")),
                    "authorized_scope": authorized_scope,
                }
            )

    declared_deadline = manifest.get("order_deadline_ns")
    if declared_deadline is not None and not isinstance(declared_deadline, int):
        raise LifecycleError(
            "DEADLINE_INVALID", "manifest order_deadline_ns must be an integer"
        )
    if isinstance(declared_deadline, int) and declared_deadline <= 0:
        raise LifecycleError("DEADLINE_INVALID", "manifest order_deadline_ns must be > 0")

    authorization_ref = approval.get("approved_by")
    if not isinstance(authorization_ref, str) or not authorization_ref:
        raise LifecycleError(
            "AUTHORIZATION_REF_MISSING", "the external approval carries no external authorizer"
        )
    grant_id = grant.get("grant_id")
    if not isinstance(grant_id, str) or not grant_id:
        raise LifecycleError("GRANT_MISSING", "no external grant authorized this deployment")

    return StrategyInstallSpec(
        strategy_id=strategy_id,
        strategy_version=strategy_version,
        manifest_digest=manifest_digest,
        plan_digest=plan_digest,
        artifact_digest=manifest.get("artifact_digest")
        if isinstance(manifest.get("artifact_digest"), str)
        else None,
        state_schema_version=state_schema_version,
        validation_digest=validation_digest,
        request_sha256=validation.get("request_sha256") or "",
        component_versions=components,
        data_authorization=data_authorization,
        execution_authorization={
            "venue": execution_scope["venue"],
            "instrument": execution_scope["instrument"],
            "product": execution_scope["product"],
            "max_order_deadline_ns": declared_deadline,
        },
        declared_order_deadline_ns=declared_deadline,
        authorization_ref_sha256_prefix=sha256_text(grant_id)[:16],
        approval_ref_sha256_prefix=approval["approval_ref_sha256_prefix"],
        auth_generation=generation,
        lifecycle_command_id=lifecycle_command_id,
    )


class StrategyRegistry:
    """Durable per-strategy lifecycle records under the management state directory.

    The registry is a *management record* of requested/observed lifecycle stages. It is
    never the authority: the trusted service reply is. It makes a restart query return
    the last known stage and the exact artifact identity that was requested.
    """

    def __init__(self, root: Path, now_ns=None):
        self.root = root
        self._now = now_ns or (lambda: time.time_ns())

    def _path(self, strategy_id: str) -> Path:
        return self.root / f"{sha256_text(strategy_id)[:32]}.json"

    def get(self, strategy_id: str) -> dict[str, Any] | None:
        record = read_json(self._path(strategy_id)) if strategy_id else None
        if record is not None and record.get("schema") != STRATEGY_RECORD_SCHEMA:
            return None
        return record

    def list(self) -> list[dict[str, Any]]:
        records: list[dict[str, Any]] = []
        try:
            paths = sorted(self.root.glob("*.json"))
        except OSError:
            return records
        for path in paths:
            record = read_json(path)
            if record is not None and record.get("schema") == STRATEGY_RECORD_SCHEMA:
                records.append(record)
        return records

    def upsert(self, record: dict[str, Any]) -> dict[str, Any]:
        strategy_id = record.get("strategy_id")
        if not isinstance(strategy_id, str) or not strategy_id:
            raise LifecycleError("STRATEGY_ID_MISSING", "strategy record needs an id")
        existing = self.get(strategy_id) or {}
        stage_history = existing.get("stage_history") if isinstance(existing, dict) else None
        merged = {
            "schema": STRATEGY_RECORD_SCHEMA,
            "strategy_id": strategy_id,
            "stage": record.get("stage", existing.get("stage", STAGE_PLAN_RECORDED)),
            "created_at_ns": existing.get("created_at_ns", self._now()),
            "updated_at_ns": self._now(),
            "no_inherited_positions": True,
            "production_execution": False,
            **existing,
            **record,
        }
        new_stage = record.get("stage")
        if new_stage:
            historical = list(stage_history) if isinstance(stage_history, list) else []
            if not historical or historical[-1].get("stage") != new_stage:
                historical.append(
                    {
                        "stage": new_stage,
                        "at_ns": self._now(),
                        "detail": record.get("detail", ""),
                    }
                )
            merged["stage_history"] = historical[-32:]
        atomic_write_text(self._path(strategy_id), canonical_json(merged))
        return merged

    def mark_stage(
        self,
        record: dict[str, Any],
        stage: str,
        *,
        detail: str = "",
        extra: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        update = {"stage": stage, "detail": detail}
        if extra:
            update.update(extra)
        merged = {**record, **update}
        return self.upsert(merged)


@dataclass
class LifecycleOutcome:
    """Normalized result of one trusted-chain lifecycle interaction."""

    supported: bool
    reply: dict[str, Any] | None = None
    status: str = ""
    detail: str = ""
    stage: str | None = None
    error_code: str | None = None
    install_id: str | None = None
    generation: int | None = None
    manifest_digest: str | None = None
    worker_ready: bool = False
    active: bool = False
    stopped: bool = False
    rejection: dict[str, Any] | None = None

    def to_json(self) -> dict[str, Any]:
        return {
            "supported": self.supported,
            "status": self.status,
            "detail": self.detail,
            "stage": self.stage,
            "error_code": self.error_code,
            "install_id": self.install_id,
            "generation": self.generation,
            "manifest_digest": self.manifest_digest,
            "worker_ready": self.worker_ready,
            "active": self.active,
            "stopped": self.stopped,
            "rejection": self.rejection,
            "protocol": CONTROL_PROTOCOL_VERSION,
        }


def _control_failure_reply(reply: dict[str, Any]) -> tuple[str, str, dict[str, Any] | None]:
    """Classify a trusted CONTROL_RESULT-shaped reply."""
    status = str(reply.get("status", "")).upper()
    reason = str(reply.get("reason", "") or reply.get("error", "") or status)
    rejection = None
    if status in ("BLOCKED", "REJECTED", "REFUSED", "DEGRADED"):
        code = reason if reason in SERVICE_REJECTION_CODES else "SERVICE_REJECTED"
        rejection = {"status": status, "reason": reason}
        return code, reason, rejection
    if status == "ERROR":
        return "SERVICE_ERROR", reason, {"status": status, "reason": reason}
    return "", "", None


class LifecycleClient:
    """Client for the trusted strategy-control chain (extended ``myrmeon-control``)."""

    def __init__(self, bridge, control_config: Path, timeout_ms: int = 30_000):
        self.bridge = bridge
        self.control_config = control_config
        self.timeout_ms = timeout_ms

    # -- low level -----------------------------------------------------------

    def _dispatch(
        self,
        action: str,
        *,
        strategy: str | None = None,
        request_path: Path | None = None,
        expected_generation: int | None = None,
        approval_ref: str | None = None,
        reason: str | None = None,
        lifecycle_command_id: str | None = None,
    ) -> dict[str, Any]:
        return self.bridge.control(
            self.control_config,
            action,
            approval_ref,
            strategy=strategy,
            request_path=request_path,
            expected_generation=expected_generation,
            reason=reason,
            command_id=lifecycle_command_id,
        )

    @staticmethod
    def _unsupported(reply: dict[str, Any], action: str) -> bool:
        """True when the installed trusted client has no such lifecycle action at all.

        The current candidate's ``myrmeon-control`` parses a fixed action list: a lifecycle
        action/argument is an argv error (exit 2, no JSON reply). That is a protocol gap,
        not a service rejection, and it must fail closed with a precise requirement.
        """
        if isinstance(reply.get("reply"), dict):
            return False
        stderr = str(reply.get("stderr", "")).lower()
        if "unknown action" in stderr or "unknown argument" in stderr:
            return True
        return reply.get("exit_code") == 2

    def _normalize_reply(
        self, reply: dict[str, Any], action: str, expected_manifest_digest: str | None = None
    ) -> LifecycleOutcome:
        if self._unsupported(reply, action):
            raise LifecycleError(
                "LIFECYCLE_CONTROL_UNSUPPORTED",
                "the trusted myrmeon-control binary does not implement the scoped strategy "
                f"lifecycle action {action!r}; required protocol {CONTROL_PROTOCOL_VERSION} "
                f"actions {list(REQUIRED_CONTROL_ACTIONS)} must be merged into the Rust "
                "control chain before any install/activate/stop can be claimed",
            )
        raw_reply = reply.get("reply")
        if not isinstance(raw_reply, dict):
            raise LifecycleError(
                "LIFECYCLE_CONTROL_FAILED",
                f"{action} control dispatch produced no JSON reply (exit {reply.get('exit_code')}, "
                f"stderr {str(reply.get('stderr', ''))[:300]})",
            )
        status = str(raw_reply.get("status", "")).upper()
        detail = str(raw_reply.get("detail", "") or raw_reply.get("reason", ""))
        code, reason, rejection = _control_failure_reply(raw_reply)
        if code:
            return LifecycleOutcome(
                supported=True,
                reply=raw_reply,
                status=status,
                detail=reason,
                error_code=code,
                rejection=rejection,
            )
        reported_manifest = raw_reply.get("manifest_digest")
        if (
            expected_manifest_digest is not None
            and isinstance(reported_manifest, str)
            and reported_manifest != expected_manifest_digest
        ):
            raise LifecycleError(
                "SERVICE_BINDING_MISMATCH",
                "trusted service reply is bound to a different manifest digest",
            )
        reported_generation = raw_reply.get("generation", raw_reply.get("auth_generation"))
        generation = reported_generation if isinstance(reported_generation, int) else None
        return LifecycleOutcome(
            supported=True,
            reply=raw_reply,
            status=status,
            detail=detail,
            stage=str(raw_reply.get("stage", "") or status).upper() or None,
            install_id=raw_reply.get("install_id")
            if isinstance(raw_reply.get("install_id"), str)
            else None,
            generation=generation,
            manifest_digest=reported_manifest if isinstance(reported_manifest, str) else None,
            worker_ready=bool(raw_reply.get("worker_ready", False)),
            active=bool(raw_reply.get("active", False)),
            stopped=bool(raw_reply.get("strategy_stopped", raw_reply.get("stopped", False))),
        )

    # -- read-only -----------------------------------------------------------

    def query(self, strategy: str | None = None) -> dict[str, Any]:
        reply = self._dispatch("strategy-status", strategy=strategy)
        if self._unsupported(reply, "strategy-status"):
            raise LifecycleError(
                "LIFECYCLE_CONTROL_UNSUPPORTED",
                "trusted myrmeon-control does not implement strategy-status; required "
                f"protocol {CONTROL_PROTOCOL_VERSION}",
            )
        raw = reply.get("reply")
        if not isinstance(raw, dict):
            raise LifecycleError(
                "LIFECYCLE_STATUS_FAILED",
                f"strategy-status produced no JSON reply (exit {reply.get('exit_code')})",
            )
        if raw.get("status") in ("REJECTED", "BLOCKED", "DEGRADED"):
            raise LifecycleError("LIFECYCLE_STATUS_FAILED", str(raw.get("reason", "rejected")))
        return raw

    def supported(self) -> bool:
        try:
            self.query()
            return True
        except LifecycleError as error:
            if error.code == "LIFECYCLE_CONTROL_UNSUPPORTED":
                return False
            if error.code == "LIFECYCLE_STATUS_FAILED":
                return False
            # A BLOCKED/REJECTED read-only reply still proves the action is implemented.
            if error.code == "SERVICE_REJECTED":
                return True
            raise

    # -- lifecycle steps -----------------------------------------------------

    def install(self, spec: StrategyInstallSpec, request_path: Path, approval_ref: str | None = None) -> LifecycleOutcome:
        reply = self._dispatch(
            "install-strategy",
            approval_ref=approval_ref,
            request_path=request_path,
            lifecycle_command_id=spec.lifecycle_command_id,
        )
        outcome = self._normalize_reply(reply, "install-strategy", spec.manifest_digest)
        if outcome.error_code is None and outcome.status not in (
            "INSTALLED",
            "WORKER_READY",
            "ACTIVE",
        ):
            outcome.error_code = "SERVICE_REJECTED"
            outcome.rejection = {
                "status": outcome.status or "UNKNOWN",
                "reason": outcome.detail or "unexpected install status",
            }
        return outcome

    def activate(
        self,
        spec: StrategyInstallSpec,
        *,
        install_generation: int | None,
        approval_ref: str | None,
        activation_request_path: Path | None = None,
        lifecycle_command_id: str | None = None,
    ) -> LifecycleOutcome:
        reply = self._dispatch(
            "activate-strategy",
            strategy=spec.strategy_id,
            expected_generation=install_generation,
            approval_ref=approval_ref,
            request_path=activation_request_path,
            lifecycle_command_id=lifecycle_command_id,
        )
        outcome = self._normalize_reply(reply, "activate-strategy", spec.manifest_digest)
        if outcome.error_code is None and (outcome.status != "ACTIVE" or not outcome.active):
            outcome.error_code = "SERVICE_REJECTED"
            outcome.rejection = {
                "status": outcome.status or "UNKNOWN",
                "reason": outcome.detail or "unexpected activation status",
            }
        return outcome

    def stop(self, strategy: str, reason: str) -> LifecycleOutcome:
        reply = self._dispatch("stop", strategy=strategy, reason=reason)
        outcome = self._normalize_reply(reply, "stop")
        if outcome.error_code is None and not outcome.stopped:
            outcome.error_code = "SERVICE_REJECTED"
            outcome.rejection = {
                "status": outcome.status or "UNKNOWN",
                "reason": outcome.detail or "the service did not confirm a scoped STOP",
            }
        return outcome


# --------------------------------------------------------------------------------------
# Stage/state reconciliation helpers used by the facade and its tests
# --------------------------------------------------------------------------------------


def stages_reached(stage: str) -> list[str]:
    if stage == STAGE_REJECTED:
        return []
    if stage == STAGE_STOPPED:
        return list(STAGE_ORDER)
    try:
        index = STAGE_ORDER.index(stage)
    except ValueError:
        return []
    return list(STAGE_ORDER[: index + 1])


def lifecycle_flags(record: dict[str, Any] | None) -> dict[str, Any]:
    """Explicit stage distinction; no later flag is ever inferred from a later command."""
    record = record or {}
    stage = record.get("stage") or STAGE_PLAN_RECORDED
    reached = stages_reached(stage)
    return {
        "stage": stage,
        "stages_reached": reached,
        "plan_recorded": STAGE_PLAN_RECORDED in reached or bool(record),
        "validated": STAGE_VALIDATED in reached,
        "approved": STAGE_APPROVED in reached,
        "install_requested": STAGE_INSTALL_REQUESTED in reached,
        "installed": STAGE_INSTALLED in reached,
        "worker_ready": stage in (STAGE_WORKER_READY, STAGE_ACTIVE),
        "active": stage == STAGE_ACTIVE,
        "rejected": stage == STAGE_REJECTED,
        "stopped": stage == STAGE_STOPPED,
        "production_execution": False,
        "no_inherited_positions": bool(record.get("no_inherited_positions", True)),
        "controllable": bool(record.get("strategy_id")),
        "approval_used_sha256": record.get("approval_used_sha256"),
        "protocol": CONTROL_PROTOCOL_VERSION,
    }


def required_protocol_document() -> dict[str, Any]:
    """The exact merge contract the Rust trusted chain must implement."""
    return {
        "schema": "myrmeon-strategy-control-requirements/1",
        "protocol": CONTROL_PROTOCOL_VERSION,
        "control_actions": list(REQUIRED_CONTROL_ACTIONS),
        "control_client_arguments": [
            "--action install-strategy --request <bounded-json> --command-id <lifecycle id>",
            "--action activate-strategy --strategy <id> --expected-generation <n> --request <bounded-json> --command-id <lifecycle id>",
            "--action strategy-status [--strategy <id>]",
            "--action stop --strategy <id> --reason <text> (existing STOP command + tag)",
        ],
        "expected_result_fields": [
            "status (INSTALLED|WORKER_READY|ACTIVE|STOPPED|BLOCKED|REJECTED|DEGRADED)",
            "strategy_id",
            "manifest_digest",
            "strategy_version",
            "generation",
            "stage",
            "worker_ready",
            "active",
            "install_id",
            "reason (named rejection code)",
        ],
        "authority": (
            "the Rust Trading Service owns approval/authorization verification, durable "
            "install registry, worker-ready observation, activation and scoped STOP; the "
            "MCP facade never installs, activates or stops by itself"
        ),
        "idempotency": (
            "control command_id is durable and one-shot: a replayed command returns the "
            "original CONTROL_RESULT and never executes a second lifecycle side effect"
        ),
        "candidate_status": "AVAILABLE_ON_CONFIGURED_PAPER_LANES",
    }
