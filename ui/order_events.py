"""Bounded reads of committed Paper order events, outside the trading process."""

from __future__ import annotations

from contextlib import contextmanager
from dataclasses import dataclass
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import sqlite3
from threading import Lock
from time import monotonic, time_ns
from typing import Any

from workspace_panel import mapping, objects

PAGE_LEN = 128
RECENT_ROWS = 80
REGISTRY_SIZE = 4 * 1024 * 1024
HEX = re.compile(r"[a-f0-9]{64}\Z")
QUERY_WATERMARK = """
    SELECT epoch, durable_prefix
    FROM myrmeon_journal.journal_streams
    WHERE stream_id = %s AND epoch >= %s AND durable_prefix > %s
    ORDER BY epoch LIMIT 1
"""
QUERY_EVENTS = """
    SELECT sequence, event_id, event_type,
           CASE WHEN payload->>'strategy_instance' = %s AND payload->>'logical_run' = %s
                THEN payload ELSE payload - 'payload' END,
           CAST(EXTRACT(EPOCH FROM recorded_at) * 1000000000 AS bigint)
    FROM myrmeon_journal.journal_events
    WHERE stream_id = %s AND epoch = %s AND sequence > %s AND sequence <= %s
    ORDER BY sequence LIMIT %s
"""
REPORT_EVENTS = frozenset({"ORDER_ACKNOWLEDGED", "FILL_APPLIED", "ORDER_TERMINAL",
                           "TRANSPORT_INSTALLED", "ORDER_SENT", "RESERVATION_RELEASED",
                           "RECONCILIATION_INSTALLED", "RECOVERY_OBSERVED"})


@dataclass(frozen=True)
class JournalCursor:
    epoch: int
    sequence: int
    event_id: str | None = None


@dataclass(frozen=True)
class TimelineScope:
    service: str
    registry: Path
    cache_path: Path
    scope: str
    stream: str
    run: str
    account: str
    venue: str
    product: str
    instrument: str
    strategy: str
    version: str
    manifest: str
    installation: str
    floor: JournalCursor

    @classmethod
    def provisioned(cls, mode: str, row: dict[str, Any], *, service: str | None = None,
                    registry: str | Path | None = None, cache: str | Path | None = None) -> TimelineScope | None:
        service = os.environ.get("MYRMEON_UI_PAPER_JOURNAL_SERVICE", "").strip() if service is None else service.strip()
        registry = os.environ.get("MYRMEON_UI_PAPER_ORDER_REGISTRY", "").strip() if registry is None else registry
        cache = os.environ.get("MYRMEON_UI_ORDER_CACHE_DIR", "").strip() if cache is None else cache
        bound = mapping(row.get("order_timeline"))
        market = mapping(row.get("execution_scope"))
        values = (
            bound.get("scope"), bound.get("stream_id"), bound.get("logical_run"), bound.get("account"),
            market.get("venue"), market.get("product"), market.get("instrument"),
            row.get("strategy_id"), row.get("strategy_version"), row.get("manifest_digest"), row.get("install_id"),
        )
        epoch, after = bound.get("epoch"), bound.get("after_sequence")
        if not (
            mode == "PAPER" and service and registry and cache
            and bound.get("schema") == "myrmeon-order-journal-scope/1"
            and all(isinstance(value, str) and value.strip() for value in values)
            and type(epoch) is int and epoch >= 0 and type(after) is int and after >= 0
            and re.fullmatch(r"[A-Za-z0-9_.-]{1,80}", service)
        ):
            return None
        return cls(service, Path(registry).resolve(), Path(cache).resolve() / "paper-orders-v4.sqlite3",
                   *values, JournalCursor(epoch, after))

    @property
    def key(self) -> str:
        values = (self.service, str(self.registry), self.scope, self.stream, self.run, self.account,
                  self.venue, self.product, self.instrument, self.strategy, self.version, self.manifest,
                  self.installation, self.floor.epoch, self.floor.sequence)
        return sha256(json.dumps(values, ensure_ascii=False).encode()).hexdigest()

    def current_installation(self) -> bool:
        try:
            with self.registry.open("rb") as handle:
                data = handle.read(REGISTRY_SIZE + 1)
            document = mapping(json.loads(data)) if len(data) <= REGISTRY_SIZE else {}
        except (OSError, ValueError):
            return False
        row = mapping(mapping(document.get("entries")).get(self.strategy))
        bound = mapping(row.get("order_timeline"))
        return (
            document.get("schema") == "myrmeon-paper-registry/1" and document.get("scope") == self.scope
            and self.stream == f'domain:{document.get("domain")}'
            and row.get("strategy_id") == self.strategy and row.get("strategy_version") == self.version
            and row.get("manifest_digest") == self.manifest and row.get("install_id") == self.installation
            and _matches(mapping(row.get("execution_scope")), self)
            and bound.get("schema") == "myrmeon-order-journal-scope/1"
            and (bound.get("scope"), bound.get("stream_id"), bound.get("logical_run"), bound.get("account"),
                 bound.get("epoch"), bound.get("after_sequence")) ==
                (self.scope, self.stream, self.run, self.account, self.floor.epoch, self.floor.sequence)
        )


@dataclass(frozen=True)
class OrderUpdate:
    sequence: int
    event_id: str
    action: str
    order_id: str
    source: str
    occurrence: int | None
    observed: int
    price: str | None = None
    quantity: str | None = None
    side: str | None = None
    native_id: str | None = None
    receive_time: int | None = None
    core_time: int | None = None
    journal_time: int | None = None
    time_source: str | None = None
    trade_id: str | None = None
    fee: str | None = None
    fee_unit: str | None = None


@dataclass(frozen=True)
class OrderTimeline:
    updates: tuple[OrderUpdate, ...]
    status: str
    earlier_rows: bool = False
    later_rows: bool = False
    unverified_order: bool = False
    first: tuple[int, int] | None = None
    last: tuple[int, int] | None = None


_refresh_lock = Lock()


class Projection:
    def __init__(self, database: sqlite3.Connection, key: str, observed: int):
        self.db = database
        self.key = key
        self.observed = observed
        self.journal_time: int | None = None
        self.unverified_order = False
        self.sequence = -1
        self.ordinal = 0

    def link(self, order: str) -> tuple[str, str | None] | None:
        return self.db.execute("SELECT decision, side FROM order_links WHERE scope=? AND order_id=?",
                               (self.key, order)).fetchone()

    def remember(self, order: str, decision: str, side: str | None = None) -> None:
        self.db.execute("INSERT INTO order_links VALUES (?, ?, ?, ?) ON CONFLICT DO NOTHING", (self.key, order, decision, side))

    def append(self, event: OrderUpdate) -> None:
        if event.sequence != self.sequence:
            self.sequence, self.ordinal = event.sequence, 0
        self.ordinal += 1
        self.db.execute("""
            INSERT INTO order_updates VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(scope, event_id, action, order_id) DO NOTHING
        """, (self.key, event.sequence, self.ordinal, event.event_id, event.action, event.order_id,
              event.source, event.occurrence, event.observed, event.price, event.quantity, event.side, event.native_id,
              event.receive_time, event.core_time, event.journal_time, event.time_source, event.trade_id,
              event.fee, event.fee_unit))


@contextmanager
def projection_database(path: Path, *, create: bool = False):
    if create:
        path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    db = sqlite3.connect(path.as_uri() + ("?mode=rwc" if create else "?mode=ro"), uri=True, timeout=.15)
    try:
        with db:
            if create:
                db.execute("PRAGMA journal_mode=WAL")
                db.executescript("""
                    CREATE TABLE IF NOT EXISTS scope_cursors (
                        scope TEXT PRIMARY KEY, epoch INTEGER, sequence INTEGER,
                        event_id TEXT, unverified_order INTEGER
                    ) WITHOUT ROWID;
                    CREATE TABLE IF NOT EXISTS order_links (
                        scope TEXT, order_id TEXT, decision TEXT, side TEXT,
                        PRIMARY KEY (scope, order_id)
                    ) WITHOUT ROWID;
                    CREATE TABLE IF NOT EXISTS order_updates (
                        scope TEXT, sequence INTEGER, ordinal INTEGER, event_id TEXT, action TEXT,
                        order_id TEXT, source TEXT, occurrence INTEGER, observed INTEGER,
                        price TEXT, quantity TEXT, side TEXT, native_id TEXT,
                        receive_time INTEGER, core_time INTEGER, journal_time INTEGER, time_source TEXT, trade_id TEXT,
                        fee TEXT, fee_unit TEXT,
                        PRIMARY KEY (scope, sequence, ordinal), UNIQUE (scope, event_id, action, order_id)
                    ) WITHOUT ROWID;
                    CREATE INDEX IF NOT EXISTS candle_fill_time ON order_updates(scope, occurrence, sequence, ordinal)
                        WHERE action IN ('FILL_APPLIED', 'PARTIAL_FILL');
                """)
            yield db
    finally:
        db.close()


def _text(value: Any) -> str | None:
    return value if isinstance(value, str) and len(value) <= 180 else None


def _matches(row: dict[str, Any], scope: TimelineScope) -> bool:
    return (row.get("venue"), row.get("product"), row.get("instrument")) == (
        scope.venue, scope.product, scope.instrument,
    )


def _record(
    scope: TimelineScope, projection: Projection, event_type: str, doc: dict[str, Any],
) -> None:
    if doc.get("strategy_instance") != scope.strategy or doc.get("logical_run") != scope.run:
        return
    body = mapping(doc.get("payload"))
    data = mapping(body.get("report"))
    action = event_type
    order = doc.get("order_ref")
    if event_type == "DECISION_ACCEPTED":
        proposal = mapping(body.get("original_proposal"))
        trigger = mapping(proposal.get("trigger_key"))
        decision = mapping(proposal.get("decision_key"))
        decision_id = body.get("decision_key")
        if not (
            trigger.get("mode") == "PAPER" and decision.get("strategy_id") == scope.strategy
            and decision.get("strategy_version") == scope.version
            and isinstance(decision_id, str) and HEX.fullmatch(decision_id)
        ):
            return
        for ref in objects(mapping(body.get("receipt")).get("order_refs")):
            ref_id = ref.get("logical_order_id")
            if (
                _matches(ref, scope) and ref.get("mode") == "PAPER" and ref.get("strategy_instance") == scope.strategy
                and ref.get("domain") == scope.stream.removeprefix("domain:")
                and isinstance(ref_id, str) and HEX.fullmatch(ref_id) and ref_id in (body.get("orders") or [])
            ):
                projection.remember(ref_id, decision_id, _text(ref.get("side")))
                _append(projection, doc, "ORDER_DECISION_ACCEPTED", ref_id, ref, {})
        for cancel in objects(body.get("cancellations")):
            target = cancel.get("target")
            if isinstance(target, str) and projection.link(target) and _matches(cancel, scope) and cancel.get("account") == scope.account:
                _append(projection, doc, "CANCEL_REQUESTED", target, body, {})
        return

    if event_type not in REPORT_EVENTS and event_type != "ORDER_INSTALLED":
        return
    link = projection.link(order) if isinstance(order, str) else None
    if link is None:
        projection.unverified_order = True
        return
    if event_type == "ORDER_INSTALLED" and (
        body.get("decision_key") != link[0] or not _matches(body, scope)
    ):
        projection.unverified_order = True
        return
    if data and (data.get("account") != scope.account or data.get("instrument") != scope.instrument
                 or data.get("venue") != scope.venue):
        projection.unverified_order = True
        return
    if event_type == "TRANSPORT_INSTALLED":
        action = _text(body.get("kind")) or event_type
    elif event_type == "ORDER_ACKNOWLEDGED" and data.get("kind") == "UNKNOWN":
        action = "ORDER_UNKNOWN"
    elif event_type == "ORDER_TERMINAL":
        action = {"CANCELED": "ORDER_CANCELED", "CANCELLED": "ORDER_CANCELED",
                  "FILLED": "ORDER_FILLED", "REJECTED": "ORDER_REJECTED", "EXPIRED": "ORDER_EXPIRED"}.get(
            body.get("state"), event_type,
        )
    elif event_type == "FILL_APPLIED" and body.get("kind") in ("PARTIALLY_FILLED", "PARTIAL_FILL"):
        action = "PARTIAL_FILL"
    _append(projection, doc, action, order, body, data, side=link[1])


def _append(
    projection: Projection, doc: dict[str, Any], action: str, order: str,
    body: dict[str, Any], report: dict[str, Any], *, side: str | None = None,
) -> None:
    provenance = _text(report.get("provenance"))
    fill = action in ("FILL_APPLIED", "PARTIAL_FILL")
    occurrence = report.get("trade_occurrence_ns" if fill else "order_transaction_ns")
    time_source = "venue" if type(occurrence) is int else None
    report_time = mapping(report.get("time")).get("ticks_ns")
    if time_source is None and type(report_time) is int:
        if provenance in ("sim-venue", "controlled-paper-venue-fixture", "venue:position-constraint", "venue:controlled-reject-canary"):
            occurrence, time_source = report_time, "simulated"
        elif provenance == ("binance:myTrades:trade-time" if fill else "binance:spot-full:order-transact-time"):
            occurrence, time_source = report_time, "venue"
    receive = report.get("received_at_ns")
    core = mapping(doc.get("logical_time")).get("ticks_ns")
    projection.append(OrderUpdate(
        doc["sequence"], doc["event_id"], action, order,
        provenance or _text(doc.get("provenance")) or "Journal",
        occurrence if type(occurrence) is int else None, projection.observed,
        _text(body.get("price")) or _text(report.get("price")),
        _text(body.get("qty")) or (_text(body.get("filled_qty")) if doc["type"] == "ORDER_TERMINAL" else None),
        side or _text(body.get("side")), _text(report.get("venue_order_id")),
        receive if type(receive) is int else None, core if type(core) is int else None,
        projection.journal_time, time_source, _text(report.get("native_trade_id")),
        (_text(body.get("fee")) or _text(report.get("fee"))) if fill else None,
        (_text(body.get("fee_asset")) or _text(report.get("fee_asset"))) if fill else None,
    ))


def _read_page(scope: TimelineScope, cursor: JournalCursor) -> tuple[int, list, bool] | None:
    import psycopg

    settings = "-c default_transaction_read_only=on -c statement_timeout=1400 -c lock_timeout=100"
    with psycopg.connect(service=scope.service, connect_timeout=2, options=settings,
                         application_name="myrmeon-order-workbench", client_encoding="UTF8") as conn:
        conn.execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        privileges = conn.execute("""
            SELECT has_table_privilege(current_user, 'myrmeon_journal.journal_events', 'INSERT,UPDATE,DELETE,TRUNCATE')
                OR has_table_privilege(current_user, 'myrmeon_journal.journal_streams', 'INSERT,UPDATE,DELETE,TRUNCATE')
        """).fetchone()
        if privileges != (False,):
            raise PermissionError("explicit SELECT-only Journal role required")
        if cursor.event_id is not None:
            anchor = conn.execute("""
                SELECT events.event_id FROM myrmeon_journal.journal_events AS events
                JOIN myrmeon_journal.journal_streams AS streams USING (stream_id, epoch)
                WHERE stream_id=%s AND epoch=%s AND sequence=%s AND streams.durable_prefix >= sequence
            """, (scope.stream, cursor.epoch, cursor.sequence)).fetchone()
            if anchor != (cursor.event_id,):
                return None

        watermark = conn.execute(QUERY_WATERMARK, (scope.stream, cursor.epoch, cursor.sequence)).fetchone()
        if not watermark:
            return cursor.epoch, [], False
        epoch, durable = watermark
        end = min(durable, cursor.sequence + PAGE_LEN)
        batch = conn.execute(QUERY_EVENTS, (scope.strategy, scope.run, scope.stream, epoch,
                                           cursor.sequence, end, PAGE_LEN)).fetchall()
        if not batch or batch[0][0] != cursor.sequence + 1 or batch[-1][0] != end:
            return None
        return epoch, batch, end < durable


def checkpoint(db: sqlite3.Connection, scope: TimelineScope) -> tuple[JournalCursor, bool]:
    stored = db.execute("SELECT epoch,sequence,event_id,unverified_order FROM scope_cursors WHERE scope=?",
                        (scope.key,)).fetchone()
    return (JournalCursor(*stored[:3]), bool(stored[3])) if stored else (scope.floor, False)


def advance(scope: TimelineScope) -> str:
    if not scope.current_installation():
        return "scope-unverified"
    try:
        with projection_database(scope.cache_path, create=True) as db:
            cursor, _ = checkpoint(db, scope)
    except (OSError, sqlite3.Error):
        return "cache-unavailable"
    try:
        result = _read_page(scope, cursor)
    except (ImportError, OSError, ValueError, RuntimeError):
        return "unavailable"
    except Exception as error:
        if type(error).__module__.startswith("psycopg"):
            return "unavailable"
        raise
    if not scope.current_installation():
        return "scope-unverified"
    if result is None:
        return "gap"
    epoch, batch, remaining = result
    for index, (seq, event_id, event_type, payload, _) in enumerate(batch, start=1):
        if not (
            seq == cursor.sequence + index and isinstance(event_id, str) and HEX.fullmatch(event_id)
            and isinstance(payload, dict) and payload.get("event_id") == event_id
            and payload.get("sequence") == seq and payload.get("stream_epoch") == epoch
            and payload.get("type") == event_type
            and payload.get("domain_id") == scope.stream.removeprefix("domain:")
        ):
            return "gap"
    if batch:
        try:
            with projection_database(scope.cache_path, create=True) as db:
                db.execute("BEGIN IMMEDIATE")
                committed, prior_unverified = checkpoint(db, scope)
                if committed != cursor:
                    return "catching-up"
                projection = Projection(db, scope.key, time_ns())
                for seq, event_id, event_type, doc, recorded in batch:
                    projection.journal_time = recorded
                    _record(scope, projection, event_type, doc)
                db.execute("INSERT OR REPLACE INTO scope_cursors VALUES (?, ?, ?, ?, ?)",
                           (scope.key, epoch, seq, event_id, prior_unverified or projection.unverified_order))
        except (OSError, sqlite3.Error):
            return "cache-unavailable"
    return "catching-up" if remaining else "current"


def refresh_order_history(scope: TimelineScope) -> str:
    if not _refresh_lock.acquire(blocking=False):
        return "busy"
    try:
        deadline = monotonic() + 1
        for _ in range(8):
            status = advance(scope)
            if status != "catching-up" or monotonic() >= deadline:
                return status
        return "catching-up"
    finally:
        _refresh_lock.release()


def order_timeline(scope: TimelineScope, position: tuple[str, tuple[int, int] | None], status: str) -> OrderTimeline:
    if not scope.current_installation():
        return OrderTimeline((), "scope-unverified")
    if status == "scope-unverified":
        return OrderTimeline((), status)
    try:
        with projection_database(scope.cache_path) as db:
            db.execute("BEGIN")
            return _projection_page(db, scope, position, status)
    except (OSError, sqlite3.Error):
        return OrderTimeline((), "cache-unavailable" if scope.cache_path.exists() else status)


def _projection_page(db, scope, position, status):
    direction, marker = position
    backward = direction in ("before", "latest")
    bound = "AND (sequence, ordinal) < (?, ?)" if direction == "before" else "AND (sequence, ordinal) > (?, ?)"
    order = "sequence DESC, ordinal DESC" if backward else "sequence, ordinal"
    key = scope.key
    query = """
        SELECT sequence, ordinal, event_id, action, order_id, source, occurrence, observed,
               price, quantity, side, native_id, receive_time, core_time, journal_time, time_source, trade_id, fee, fee_unit
        FROM order_updates
    """
    where = f"scope=? {bound}" if marker else "scope=?"
    rows = db.execute(f"{query} WHERE {where} ORDER BY {order} LIMIT ?", (key, *(marker or ()), RECENT_ROWS)).fetchall()
    if backward:
        rows.reverse()
    _, unverified = checkpoint(db, scope)
    if not rows:
        return OrderTimeline((), status, unverified_order=unverified)
    first, last = rows[0][:2], rows[-1][:2]
    earlier = db.execute("SELECT 1 FROM order_updates WHERE scope=? AND (sequence,ordinal)<(?,?) LIMIT 1",
                         (key, *first)).fetchone()
    later = db.execute("SELECT 1 FROM order_updates WHERE scope=? AND (sequence,ordinal)>(?,?) LIMIT 1",
                       (key, *last)).fetchone()
    events = tuple(OrderUpdate(row[0], *row[2:]) for row in rows)
    return OrderTimeline(events, status, bool(earlier), bool(later), unverified, first, last)


def candle_fills(scope: TimelineScope, start_ns: int, end_ns: int,
                 after: tuple[int, int, int] | None) -> list[tuple]:
    if not scope.current_installation() or not scope.cache_path.is_file():
        return []
    marker = after if after else (start_ns, -1, -1)
    with projection_database(scope.cache_path) as db:
        return db.execute("""
            SELECT occurrence, sequence, ordinal, event_id, order_id, price, quantity, side, trade_id, time_source
            FROM order_updates
            WHERE scope=? AND action IN ('FILL_APPLIED', 'PARTIAL_FILL') AND occurrence BETWEEN ? AND ?
              AND (occurrence, sequence, ordinal) > (?, ?, ?)
              AND side IN ('BUY', 'SELL') AND price IS NOT NULL AND quantity IS NOT NULL
              AND time_source IN ('venue', 'simulated')
            ORDER BY occurrence, sequence, ordinal LIMIT 401
        """, (scope.key, start_ns, end_ns, *marker)).fetchall()


def workbench_fills(scope: TimelineScope, start_ns: int, end_ns: int) -> tuple[list[tuple], bool]:
    """One bounded read from the local, verified projection, never from Journal."""
    if not scope.current_installation() or not scope.cache_path.is_file():
        return [], False
    cap = 800
    with projection_database(scope.cache_path) as db:
        rows = db.execute("""
            SELECT occurrence, event_id, order_id, price, quantity, side, trade_id, time_source, fee, fee_unit, action
            FROM order_updates
            WHERE scope=? AND action IN ('FILL_APPLIED', 'PARTIAL_FILL') AND occurrence BETWEEN ? AND ?
              AND side IN ('BUY', 'SELL') AND price IS NOT NULL AND quantity IS NOT NULL
              AND time_source IN ('venue', 'simulated')
            ORDER BY occurrence, sequence, ordinal LIMIT ?
        """, (scope.key, start_ns, end_ns, cap + 1)).fetchall()
    return rows[:cap], len(rows) <= cap
