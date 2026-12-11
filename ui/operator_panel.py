"""Explicit Paper STOP through the authenticated native Gateway control path."""

from dataclasses import dataclass
import json
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import Any
from uuid import uuid4

from workspace_panel import ReadUnavailable, STRATEGY_ID, Workspace, control_scope, mapping


@dataclass(frozen=True)
class StopAttempt:
    scope: str
    strategy: str
    install_id: str
    command_id: str
    stage: str = "UNKNOWN"


def start_stop(scope: str, strategy: str, install_id: str) -> StopAttempt:
    return StopAttempt(scope, strategy, install_id, f"ui-stop-{uuid4().hex}")


def dispatch_stop(workspace: Workspace, attempt: StopAttempt, *, run: dict[str, Any] | None = None) -> dict[str, Any]:
    path = workspace.config.operator_path
    if workspace.mode != "PAPER" or control_scope(path, workspace.mode) != attempt.scope:
        raise ReadUnavailable("操作者控制配置与所选 Paper 范围不符。")
    if not STRATEGY_ID.fullmatch(attempt.strategy):
        raise ReadUnavailable("所选 Paper 策略标识无效。")
    current = workspace.strategies()
    if not any(row.get("strategy_id") == attempt.strategy and
               row.get("install_id") == attempt.install_id for row in current):
        raise ReadUnavailable("当前策略部署已变化。请重新打开当前版本。")

    with TemporaryDirectory(prefix="myrmeon-stop-") as directory:
        request = None
        if run is not None:
            request = Path(directory) / "run.json"
            request.write_text(json.dumps(run), encoding="utf-8")
        result = workspace.bridge.control(
            path, "stop", strategy=attempt.strategy, command_id=attempt.command_id,
            reason="explicit local Myrmeon workspace STOP", request_path=request,
        )
    reply = mapping(result.get("reply"))
    if not result.get("ok") or reply.get("command_id") != attempt.command_id:
        return {"result": "UNKNOWN"}
    if reply.get("status") == "BLOCKED":
        return {"result": "BLOCKED"}
    if (reply.get("type"), reply.get("scope"), reply.get("strategy"), reply.get("mode")) != (
        "STOP_ACK", attempt.scope, attempt.strategy, "PAPER",
    ):
        return {"result": "UNKNOWN"}
    if reply.get("memory_gate_closed") is True and reply.get("strategy_stopped") is True:
        if reply.get("status") == "STOPPED" and reply.get("durable_ack") is True:
            return {"result": "STOPPED", "worker_stopped": reply.get("worker_stopped")}
        return {"result": "DEGRADED", "worker_stopped": reply.get("worker_stopped")}
    return {"result": "UNKNOWN"}
