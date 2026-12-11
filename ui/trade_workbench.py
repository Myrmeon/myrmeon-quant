"""Shared read-only chart and execution workbench for an authorized strategy or run."""

from collections import defaultdict
from dataclasses import asdict, dataclass
from datetime import datetime, timezone
from decimal import Decimal, InvalidOperation, localcontext
from pathlib import Path
from typing import Sequence

import streamlit as st

from candles import CandleSeries


@dataclass(frozen=True)
class WorkbenchMarket:
    venue: str
    product: str
    instrument: str
    mode: str
    instance: str
    price_unit: str | None = None
    quantity_unit: str | None = None


@dataclass(frozen=True)
class WorkbenchFill:
    id: str
    order_id: str
    time_ns: int
    side: str
    price: str
    quantity: str
    fee: str | None = None
    fee_unit: str | None = None
    source: str | None = None
    state: str | None = None
    reference: str | None = None


@dataclass(frozen=True)
class WorkbenchEvent:
    id: str
    order_id: str
    time_ns: int | None
    state: str
    side: str | None = None
    price: str | None = None
    quantity: str | None = None
    fee: str | None = None
    fee_unit: str | None = None
    source: str | None = None
    fill_id: str | None = None


ASSETS = Path(__file__).resolve().parent / "trade_workbench_assets"
_workbench = st.components.v2.component(
    "myrmeon_trade_workbench",
    html='<div class="trade-workbench"></div>',
    css=(ASSETS / "workbench.css").read_text(encoding="utf-8"),
    js=(ASSETS / "workbench.js").read_text(encoding="utf-8"),
)


def _time_fields(time_ns: int | None) -> dict:
    if type(time_ns) is not int or not 946_684_800_000_000_000 <= time_ns <= 7_258_118_400_000_000_000:
        return {"time": None, "x": None}
    whole, fraction = divmod(time_ns, 1_000_000_000)
    dt = datetime.fromtimestamp(whole, timezone.utc)
    return {"time": f"{dt:%Y-%m-%d %H:%M:%S}.{fraction:09d} UTC", "x": time_ns // 1_000_000}


def _number(value: str) -> Decimal | None:
    if not isinstance(value, str) or not 1 <= len(value) <= 70:
        return None
    try:
        parsed = Decimal(value)
    except InvalidOperation:
        return None
    return parsed if parsed.is_finite() and Decimal("1e-30") <= parsed <= Decimal("1e30") else None


def _decimal_text(value: Decimal) -> str:
    plain = format(value, "f")
    return plain.rstrip("0").rstrip(".") if "." in plain else plain


def _trade_data(fills: Sequence[WorkbenchFill], complete: bool) -> tuple[list[dict], list[dict]]:
    records = []
    groups = defaultdict(list)
    seen = set()
    dated = (fill for fill in fills if type(fill.time_ns) is int and isinstance(fill.id, str))
    for fill in sorted(dated, key=lambda item: (item.time_ns, item.id)):
        price, quantity = _number(fill.price), _number(fill.quantity)
        time = _time_fields(fill.time_ns)
        if not fill.id or fill.id in seen or time["x"] is None or fill.side not in ("BUY", "SELL") or price is None or quantity is None:
            continue
        seen.add(fill.id)
        shown = {field: value for field, value in asdict(fill).items() if field != "time_ns"}
        records.append({**shown, **time})
        if complete and fill.order_id:
            groups[(fill.order_id, fill.side)].append((fill, price, quantity))
    aggregates = []
    with localcontext() as ctx:
        ctx.prec = 144
        for (order_id, side), group in groups.items():
            total = sum(quantity for _, _, quantity in group)
            value = sum(price * quantity for _, price, quantity in group)
            average = value / total
            approximate = average * total != value
            if approximate:
                with localcontext() as display:
                    display.prec = 18
                    average = +average
            first = group[0][0]
            aggregates.append({"id": f"{side}:{order_id}", "order_id": order_id, "side": side,
                **_time_fields(first.time_ns), "price": _decimal_text(average), "quantity": _decimal_text(total),
                "approximate": approximate, "fills": [fill.id for fill, _, _ in group]})
    return records, aggregates


def render_trade_workbench(
    *, key: str, market: WorkbenchMarket, series: CandleSeries | None,
    fills: Sequence[WorkbenchFill], events: Sequence[WorkbenchEvent] = (),
    fill_coverage: bool = True, language: str | None = None,
    market_only: bool = False, quality: dict | None = None, empty_reason: str | None = None,
) -> None:
    """Shared DOM/SVG; market-only mode never maps public trades to strategy fills."""
    if market_only and (fills or events):
        raise ValueError("MARKET_ONLY_MUST_NOT_CONTAIN_EXECUTIONS")
    trades, aggregates = _trade_data(fills, fill_coverage)
    native_events = [{**{field: value for field, value in asdict(event).items() if field != "time_ns"},
                      **_time_fields(event.time_ns)} for event in events]
    # User/venue-provided data travels only through the data channel and is rendered with textContent.
    _workbench(key=key, data={"layout_key": key, "market": asdict(market),
        "locale": language or ("en" if st.session_state.get("workbench-language") == "English" else "zh"),
        "series": asdict(series) if series else None, "fills": trades, "groups": aggregates,
        "events": native_events, "fill_coverage": fill_coverage,
        "market_only": market_only, "quality": quality or {}, "empty_reason": empty_reason})
