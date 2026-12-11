"""Authorized run discovery and instance-bound projections for the workbench."""

from dataclasses import dataclass
from hashlib import sha256
import json
import os
from pathlib import Path
from typing import Any

from workspace_panel import MODES, PAGE_SIZE, STRATEGY_ID, VIEW_SECTIONS, ReadUnavailable, Workspace, WorkspaceConfig, control_scope, mapping


SOURCE_MANIFEST = "MYRMEON_UI_RUN_SOURCES"
INSTALL_FIELDS = ("strategy_version", "install_id", "manifest_digest")
MARKET_FIELDS = ("venue", "product", "instrument")
TIMELINE_FIELDS = ("schema", "scope", "account", "logical_run", "stream_id", "quote_asset")


def _env(name: str) -> str | None:
    return os.environ.get(name, "").strip() or None


@dataclass(frozen=True)
class RunSource:
    mode: str
    config: WorkspaceConfig
    label: str | None = None
    journal_service: str | None = None
    registry: Path | None = None
    cache_dir: Path | None = None

    @classmethod
    def default(cls, workspace: Workspace):
        path = _env("MYRMEON_UI_PAPER_ORDER_REGISTRY") if workspace.mode == "PAPER" else None
        cache = _env("MYRMEON_UI_ORDER_CACHE_DIR")
        return cls(workspace.mode, workspace.config, journal_service=_env("MYRMEON_UI_PAPER_JOURNAL_SERVICE"),
                   registry=Path(path).expanduser().resolve() if path else None,
                   cache_dir=Path(cache).expanduser().resolve() if cache else None)


def sources(workspace: Workspace) -> list[RunSource]:
    original = RunSource.default(workspace)
    by_path = {original.config.control_path: original} if original.config.control_path else {}
    configured = _env(SOURCE_MANIFEST)
    if not configured:
        return list(by_path.values()) or [original]
    try:
        manifest = Path(configured).expanduser().resolve()
        with manifest.open("rb") as handle:
            raw = handle.read(131_073)
        if len(raw) > 131_072:
            raise ValueError("run sources manifest exceeds size limit")
        document = mapping(json.loads(raw))
        rows = document.get("sources")
        if document.get("schema") != "myrmeon-workbench-runs/1" or not isinstance(rows, list) or len(rows) > 12:
            raise ValueError("invalid run sources schema or count")
        seen_paths = set()
        for row in rows:
            if not isinstance(row, dict) or row.get("mode") not in MODES:
                raise ValueError("invalid run source mode")
            if row["mode"] != workspace.mode:
                continue

            def field(name: str) -> str | None:
                value = row.get(name)
                if value is not None and (not isinstance(value, str) or not value.strip() or len(value) > 1024):
                    raise ValueError("invalid source field")
                return value

            def path(name: str) -> Path | None:
                value = field(name)
                return (manifest.parent / Path(value).expanduser()).resolve() if value else None

            control = path("control_config")
            if control is None:
                raise ValueError("missing control config")
            if control in seen_paths:
                raise ValueError("duplicate control config")
            seen_paths.add(control)
            by_path[control] = RunSource(
                workspace.mode, WorkspaceConfig(workspace.config.binary_dir, control, path("operator_config")),
                field("label"), field("journal_service"), path("order_registry"), path("order_cache_dir"),
            )
    except (OSError, ValueError, TypeError) as cause:
        raise ReadUnavailable("运行实例来源配置不可用。") from cause
    return list(by_path.values()) or [original]


@dataclass(frozen=True)
class RunInstance:
    source: RunSource
    scope: str
    row: dict[str, Any]
    archived: bool
    key: str
    binding: dict[str, Any] | None

    @property
    def strategy(self) -> str:
        return self.row["strategy_id"]

    @property
    def market(self) -> tuple[str | None, ...]:
        scope = mapping(self.row.get("execution_scope"))
        return tuple(scope.get(field) for field in MARKET_FIELDS)

    @property
    def run(self) -> str | None:
        return mapping(self.row.get("order_timeline")).get("logical_run")

    @classmethod
    def from_row(cls, source: RunSource, scope: str, row: dict[str, Any], archived: bool):
        tag = row.get("strategy_id")
        execution = mapping(row.get("execution_scope"))
        timeline = mapping(row.get("order_timeline"))
        if not isinstance(tag, str) or STRATEGY_ID.fullmatch(tag) is None:
            return None
        if not all(isinstance(row.get(field), str) and row[field] for field in INSTALL_FIELDS):
            return None
        if timeline and timeline.get("scope") != scope:
            return None
        binding = None
        if (all(isinstance(timeline.get(field), str) and timeline[field] for field in TIMELINE_FIELDS)
                and timeline["schema"] == "myrmeon-order-journal-scope/1"
                and all(type(timeline.get(field)) is int and timeline[field] >= 0 for field in ("epoch", "after_sequence"))
                and all(isinstance(execution.get(field), str) and execution[field] for field in MARKET_FIELDS)):
            binding = {field: row[field] for field in INSTALL_FIELDS}
            binding.update(order_timeline=timeline, execution_scope=execution)
        identity = [source.mode, str(source.config.control_path), scope, tag, *[row[field] for field in INSTALL_FIELDS],
                    execution, timeline]
        key = sha256(json.dumps(identity, sort_keys=True, separators=(",", ":")).encode()).hexdigest()
        return cls(source, scope, row, archived, key, binding)


def directory(workspace: Workspace | None = None) -> tuple[list[RunInstance], list[str]]:
    instances: dict[str, RunInstance] = {}
    unavailable: list[str] = []
    if workspace is None:
        configured = [source for mode in MODES for source in sources(Workspace(mode)) if source.config.control_path]
        if not configured:
            return [], ["尚未配置策略实例来源。"]
    else:
        configured = sources(workspace)
    for source in configured:
        reader = Workspace(source.mode, source.config)
        try:
            scope = control_scope(source.config.control_path, source.mode)
            current, historical = reader.strategy_directory()
        except ReadUnavailable as error:
            unavailable.append(str(error))
            continue
        for archived, rows in ((False, current), (True, historical)):
            for row in rows:
                instance = RunInstance.from_row(source, scope, row, archived)
                if instance is not None:
                    instances.setdefault(instance.key, instance)
    return sorted(instances.values(), key=lambda item: (item.archived, item.strategy, item.scope, item.key)), unavailable


class InstanceWorkspace(Workspace):
    """The selected run is verified atomically by native reads and the STOP dispatcher."""

    def __init__(self, instance: RunInstance):
        self.instance = instance
        self.instance_key = instance.key
        source = instance.source
        super().__init__(source.mode, source.config)
        self.market_units: tuple[str | None, str | None] = (None, None)
        self.timeline_options = {
            "service": source.journal_service or "",
            "registry": str(source.registry) if source.registry else "",
            "cache": str(source.cache_dir) if source.cache_dir else "",
        }

    def binding(self) -> dict[str, Any]:
        if self.instance.archived or self.instance.binding is None:
            raise ReadUnavailable("此运行实例没有可验证的当前数据边界。")
        return self.instance.binding

    def _bound_read(self, section: str, **fields: Any) -> dict[str, Any]:
        binding = self.binding()
        reply = self.request_view({"section": section, "strategy_id": self.instance.strategy, "run": binding, **fields})
        if (reply.get("run") != binding or (section != "market" and
                (reply.get("mode"), reply.get("strategy_id"), reply.get("section")) !=
                (self.mode, self.instance.strategy, section))):
            raise ReadUnavailable("控制服务未返回所选运行实例的读数。")
        return reply

    def verify(self) -> bool:
        reply = self._bound_read("binding")
        self.market_units = (reply.get("quantity_unit"), reply.get("price_unit"))
        return reply.get("exclusive_ledger") is True

    def view(self, section: str, strategy: str | None = None, offset: int = 0) -> dict[str, Any]:
        if section not in VIEW_SECTIONS or strategy != self.instance.strategy or type(offset) is not int or offset < 0:
            raise ValueError("invalid instance read")
        return self._bound_read(section, offset=offset, limit=PAGE_SIZE)

    def market_for(self, venue: str, product: str, instrument: str) -> dict[str, Any]:
        return self._bound_read("market", venue=venue, product=product, instrument=instrument)

    def learning_metrics(self, row: dict[str, Any]) -> list[dict[str, Any]]:
        self.verify()
        source = self.instance.source
        if source.registry is None or row != self.instance.row:
            return []
        return super().learning_metrics(row, registry=source.registry)
