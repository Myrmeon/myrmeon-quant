#!/usr/bin/env python3
"""Trusted local grant / approval policy for the Myrmeon management MCP facade.

Design invariants (auditable, enforced by construction):

* Grants and approvals are files owned by an **external operator / Parent** principal.
  This server only ever *reads* them. There is no code path here that writes a grant
  or an approval, therefore self-grant and self-approval are impossible, not merely
  refused.
* The principal is fixed by the operator environment (``MYRMEON_MCP_PRINCIPAL``); tool
  arguments can never carry a principal, scope or approval. A caller cannot widen its
  own authority.
* Each tool declares the exact scope set it requires. A scoped call requires an
  unexpired grant of the fixed principal containing **all** required scopes. The
  loopback workbench has local read access to its research catalog and Backtests.
* Write tools additionally need an existing approval matching
  ``(action, digest, scope)`` and unexpired. The digest is the deterministic
  validation digest produced by the real Rust validator for the exact request payload,
  so an approval for one manifest can never authorize a different one.

The ``execute_once`` scope also requires the exact operator-approved prepared-lane
binding. It does not imply the ability to authorize a new contract.
"""

from __future__ import annotations

import hashlib
import json
import time
from pathlib import Path
from typing import Any

SCOPES = ("research", "data", "deploy", "capital", "control", "execute_once", "capital_use", "capital_manage", "risk_select")
CAPITAL_SCOPES = frozenset({"capital_use", "capital_manage", "risk_select"})

GRANT_SCHEMA = "myrmeon-mcp-grants/1"
APPROVAL_SCHEMA = "myrmeon-mcp-approvals/1"

# Task detail and activity also check task type before applying local read access.
WORKBENCH_RESEARCH_READS = frozenset({"list_research_experiments", "read_research_experiment",
                                      "read_interval_series", "read_prediction_study", "read_event_study", "list_prediction_segments", "list_datasets", "get_dataset_quality", "read_market_history",
                                      "list_backtest_versions", "list_backtest_runs", "read_backtest_result"})
WORKBENCH_READS = WORKBENCH_RESEARCH_READS | {"get_task", "get_local_activity", "get_storage_usage"}
# These are exposed UI actions, not a grant: the facade still calls _authorize.
WORKBENCH_RESEARCH_ACTIONS = frozenset({"freeze_prediction_study", "run_prediction_study", "record_prediction_books", "select_prediction_segment",
                                      "register_research_experiment", "submit_backtest", "prepare_backtest_data", "compose_strategy",
                                      "prepare_backtest_example", "register_backtest_dataset",
                                      "register_backtest_target", "get_strategy_language"})
WORKBENCH_TOOLS = WORKBENCH_READS | WORKBENCH_RESEARCH_ACTIONS


class PolicyError(Exception):
    """A named authorization failure. Never carries secret values."""

    def __init__(self, code: str, detail: str = ""):
        super().__init__(f"{code}: {detail}" if detail else code)
        self.code = code
        self.detail = detail


def sha256_text(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8", "replace")).hexdigest()


def load_json_store(path: Path, schema: str, what: str) -> dict[str, Any]:
    """Load a small operator-owned JSON store with a strict schema tag."""
    try:
        raw = path.read_text(encoding="utf-8-sig")
    except FileNotFoundError as exc:
        raise PolicyError(f"{what.upper()}_STORE_MISSING", f"{path}") from exc
    except OSError as exc:
        raise PolicyError(f"{what.upper()}_STORE_UNREADABLE", f"{path}: {exc}") from exc
    try:
        document = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise PolicyError(f"{what.upper()}_STORE_INVALID", f"{path}: {exc}") from exc
    if not isinstance(document, dict):
        raise PolicyError(f"{what.upper()}_STORE_INVALID", f"{path}: not a JSON object")
    if document.get("schema") != schema:
        raise PolicyError(
            f"{what.upper()}_STORE_INVALID",
            f"{path}: schema must be {schema}",
        )
    return document


class GrantStore:
    """Read-only view of the operator-issued grants for one fixed principal."""

    def __init__(self, path: Path, principal: str, now_ns: int | None = None):
        self.path = path
        self.principal = principal
        self._now_ns = now_ns
        self._document: dict[str, Any] | None = None
        self._error: PolicyError | None = None

    def _load(self) -> dict[str, Any]:
        try:
            document = load_json_store(self.path, GRANT_SCHEMA, "grants")
            store_principal = document.get("principal")
            if not isinstance(store_principal, str) or not store_principal:
                raise PolicyError("GRANTS_STORE_INVALID", "missing principal")
            if store_principal != self.principal:
                raise PolicyError(
                    "GRANT_PRINCIPAL_MISMATCH",
                    f"server principal {self.principal!r} has no grants in {self.path}",
                )
            grants = document.get("grants")
            if not isinstance(grants, list):
                raise PolicyError("GRANTS_STORE_INVALID", "grants must be an array")
            for grant in grants:
                if not isinstance(grant, dict):
                    raise PolicyError("GRANTS_STORE_INVALID", "grant is not an object")
                grant_id = grant.get("grant_id")
                if not isinstance(grant_id, str) or not grant_id:
                    raise PolicyError("GRANTS_STORE_INVALID", "grant_id is required")
                scopes = grant.get("scopes")
                if not isinstance(scopes, list) or any(
                    not isinstance(scope, str) or scope not in SCOPES for scope in scopes
                ):
                    raise PolicyError(
                        "GRANTS_STORE_INVALID",
                        f"grant {grant_id} declares an unknown scope",
                    )
                if type(grant.get("expires_at_ns")) is not int:
                    raise PolicyError(
                        "GRANTS_STORE_INVALID",
                        f"grant {grant_id} must declare expires_at_ns",
                    )
                if CAPITAL_SCOPES.intersection(scopes):
                    binding = grant.get("capital_grant")
                    if (not isinstance(binding, dict) or set(binding) != {"lane", "grant_id", "grant_generation", "task_id"}
                            or any(not isinstance(binding[key], str) or not binding[key] for key in ("lane", "grant_id", "task_id"))
                            or type(binding["grant_generation"]) is not int or binding["grant_generation"] <= 0):
                        raise PolicyError("GRANTS_STORE_INVALID", f"grant {grant_id} must bind an exact capital lane, grant and task")
            self._document = document
            return document
        except PolicyError as error:
            self._error = error
            raise

    def granted_scopes(self) -> list[str]:
        """Union of scopes from unexpired grants of the fixed principal."""
        document = self._load()
        now = self._now_ns if self._now_ns is not None else time.time_ns()
        scopes: set[str] = set()
        for grant in document["grants"]:
            if int(grant["expires_at_ns"]) <= now:
                continue
            scopes.update(grant["scopes"])
        return [scope for scope in SCOPES if scope in scopes]

    def capital_grants(self) -> list[dict[str, Any]]:
        document = self._load()
        now = self._now_ns if self._now_ns is not None else time.time_ns()
        return [{**grant["capital_grant"], "scopes": sorted(CAPITAL_SCOPES.intersection(grant["scopes"])),
                 "expires_at_ns": grant["expires_at_ns"]}
                for grant in document["grants"] if grant["expires_at_ns"] > now and CAPITAL_SCOPES.intersection(grant["scopes"])]

    def authorize(self, required_scopes: tuple[str, ...], *, execution: dict[str, str] | None = None,
                  capital_grant: dict[str, Any] | None = None) -> dict[str, Any]:
        """Return the authorizing grant, or raise a named PERMISSION_DENIED."""
        document = self._load()
        now = self._now_ns if self._now_ns is not None else time.time_ns()
        granted = sorted(set(self.granted_scopes()))
        for grant in document["grants"]:
            if int(grant["expires_at_ns"]) <= now:
                continue
            if "execute_once" in required_scopes and (execution is None or grant.get("single_contract") != execution):
                continue
            if CAPITAL_SCOPES.intersection(required_scopes) and (capital_grant is None or grant.get("capital_grant") != capital_grant):
                continue
            if all(scope in grant["scopes"] for scope in required_scopes):
                return {
                    "grant_id": grant["grant_id"],
                    "scopes": grant["scopes"],
                    "expires_at_ns": grant["expires_at_ns"],
                    "granted_scopes": granted,
                }
        if "execute_once" in required_scopes:
            detail = "No unexpired execute_once grant covers this prepared lane and contract"
        elif CAPITAL_SCOPES.intersection(required_scopes):
            detail = f"No unexpired {', '.join(required_scopes)} scope covers this capital lane, grant, generation and task"
        else:
            detail = f"principal {self.principal!r} lacks required scopes {list(required_scopes)!r}; granted {granted!r}"
        raise PolicyError("PERMISSION_DENIED", detail)


class ApprovalStore:
    """Read-only view of external Parent/operator approvals."""

    def __init__(self, path: Path | None, now_ns: int | None = None):
        self.path = path
        self._now_ns = now_ns
        self._document: dict[str, Any] | None = None
        self._error: PolicyError | None = None

    def _load(self) -> dict[str, Any]:
        if self.path is None:
            self._error = PolicyError(
                "APPROVAL_STORE_NOT_CONFIGURED",
                "no trusted approval store is configured for this server",
            )
            raise self._error
        try:
            document = load_json_store(self.path, APPROVAL_SCHEMA, "approval")
            approvals = document.get("approvals")
            if not isinstance(approvals, list):
                raise PolicyError(
                    "APPROVAL_STORE_INVALID", "approvals must be an array"
                )
            self._document = document
            return document
        except PolicyError as error:
            self._error = error
            raise

    def verify(
        self, approval_ref: str, action: str, digest: str, required_scope: str
    ) -> dict[str, Any]:
        """Verify an approval binds exactly (action, digest, scope) and is unexpired."""
        document = self._load()
        now = self._now_ns if self._now_ns is not None else time.time_ns()
        for entry in document["approvals"]:
            if not isinstance(entry, dict):
                raise PolicyError("APPROVAL_STORE_INVALID", "approval is not an object")
            if entry.get("approval_ref") != approval_ref:
                continue
            if entry.get("used") is True:
                raise PolicyError("APPROVAL_ALREADY_USED", "external approval verification failed")
            expires = entry.get("expires_at_ns")
            if not isinstance(expires, int):
                raise PolicyError(
                    "APPROVAL_STORE_INVALID", "approval must declare expires_at_ns"
                )
            if expires <= now:
                raise PolicyError("APPROVAL_EXPIRED", "external approval verification failed")
            if entry.get("action") != action:
                raise PolicyError("APPROVAL_ACTION_MISMATCH", "external approval verification failed")
            if entry.get("digest") != digest:
                raise PolicyError("APPROVAL_DIGEST_MISMATCH", "external approval verification failed")
            if entry.get("scope") != required_scope:
                raise PolicyError("APPROVAL_SCOPE_MISMATCH", "external approval verification failed")
            if entry.get("approved_by") in (None, "", "self", "mcp"):
                raise PolicyError(
                    "APPROVAL_NOT_EXTERNAL",
                    "approval must carry an external Parent/operator approved_by",
                )
            return {
                "approval_ref_sha256_prefix": sha256_text(approval_ref)[:16],
                "action": action,
                "scope": required_scope,
                "digest": digest,
                "approved_by": entry.get("approved_by"),
                "expires_at_ns": expires,
            }
        raise PolicyError("APPROVAL_UNKNOWN", "external approval verification failed")


#: The exact scopes each v2 tool requires. This table is the machine-readable
#: permission matrix exported to evidence and asserted by the SDK probe.
TOOL_SCOPES: dict[str, tuple[str, ...]] = {
    # research
    "list_components": ("research",),
    "validate_strategy_manifest": ("research", "data"),
    # data
    "list_market_sources": ("data",),
    # deploy (write: requires an external approval bound to the validation digest)
    "submit_strategy_plan": ("deploy",),
    # research/backtest (write: durable task creation, no order path)
    "submit_backtest": ("research", "data"),
    "cancel_backtest": ("research", "data"),
    # read task state
    "get_task": ("control",),
    # control
    "status": ("control",),
    "system_status": ("control",),
    "request_stop": ("control",),
    "request_recovery": ("control",),
}

#: Tools that mutate something and therefore require a caller idempotency key.
WRITE_TOOLS = ("submit_strategy_plan", "submit_backtest", "cancel_backtest", "request_stop", "request_recovery")

#: Tools whose side effect is a durable management task (safe to resolve from the task
#: record after a crash); control commands are not safely retryable.
TASK_EFFECT_TOOLS = ("submit_strategy_plan", "submit_backtest")
CONTROL_EFFECT_TOOLS = ("request_stop", "request_recovery")

#: Tools that require a trusted external approval and the scope that approval must name.
APPROVAL_REQUIRED: dict[str, str] = {
    "submit_strategy_plan": "deploy",
}

#: Scope that owns each task type (used by get_task authorization).
TASK_OWNER_SCOPE = {
    "STRATEGY_PLAN": "deploy",
    "BACKTEST": "research",
}
