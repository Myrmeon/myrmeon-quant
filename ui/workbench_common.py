"""Presentation primitives for the Myrmeon local workbench."""

from datetime import datetime, timedelta, timezone
from html import escape
import re
from typing import Any

import streamlit as st
from localization import tr
from obsidian.presentation import metric_html
from workspace_panel import ReadUnavailable


NA = "未提供"


def scalar(value: Any) -> str:
    if type(value) is bool:
        return tr("是" if value else "否")
    if isinstance(value, (int, float, str)) and str(value).strip():
        return str(value)
    return NA


def cell(value: Any) -> str:
    return escape(display(value))


def display(value: Any) -> str:
    rendered = scalar(value)
    return tr(NA) if rendered == NA else rendered


def side_label(value: Any) -> Any:
    return diagnostic(value, {"BUY": "买入", "SELL": "卖出"}) if value is not None else None


def time_ns(value: Any) -> str:
    if type(value) is not int or value < 946_684_800_000_000_000:
        return tr(NA)
    try:
        seconds, nanoseconds = divmod(value, 1_000_000_000)
        at = datetime(1970, 1, 1, tzinfo=timezone.utc) + timedelta(seconds=seconds)
        return f"{at:%Y-%m-%d %H:%M:%S}.{nanoseconds // 1_000_000:03d} UTC"
    except OverflowError:
        return tr(NA)


def read_table(headers: tuple[str, ...], rows: list[tuple[Any, ...]], empty: str = "当前范围暂无记录。",
               *, table_class: str = "") -> None:
    if not rows:
        st.caption(tr(empty))
        return
    heading = "".join(f"<th scope='col'>{escape(tr(label))}</th>" for label in headers)
    body = "".join("<tr>" + "".join(f"<td>{cell(v)}</td>" for v in row) + "</tr>" for row in rows)
    st.html(f'<div class="myrmeon-table {table_class}"><table><thead><tr>{heading}</tr></thead><tbody>{body}</tbody></table></div>')


def field_table(fields: list[tuple[str, Any]]) -> None:
    read_table(("字段", "读数"), [(tr(label), value) for label, value in fields])


def financial_metric(label: str, value: Any, unit: Any, scope: str) -> None:
    valid = scalar(unit) != NA and isinstance(value, str)
    try:
        markup = metric_html(
            label=tr(label), value=value if valid else None,
            unit=display(unit), scope=scope, unavailable_reason=tr("当前范围未提供已核实的读数。"),
        )
    except (TypeError, ValueError):
        markup = metric_html(
            label=tr(label), value=None, unit=display(unit), scope=scope,
            unavailable_reason=tr("当前范围未提供有效的金额读数。"),
        )
    st.html(markup)


def optional(pull, *, quiet: bool = False):
    try:
        return pull()
    except ReadUnavailable as error:
        if not quiet:
            st.caption(tr(str(error)))
        return None


def strategy_id(row: dict[str, Any]) -> str:
    return scalar(row.get("strategy_id"))


def strategy_key(row: dict[str, Any]) -> tuple[str, str]:
    return strategy_id(row), scalar(row.get("strategy_version"))


def selection(widget, label: str, options, *, key: str, retain_hidden: bool = False, **presentation):
    """Keep raw selection independent of translated labels and widget identity."""
    choices = tuple(options)
    saved_key = f"selection:{key}"
    previous = st.session_state.get(saved_key, choices[0])
    if previous not in choices:
        previous = choices[0]
    if saved_key not in st.session_state or not retain_hidden:
        st.session_state[saved_key] = previous

    language = st.session_state.get("workbench-language", "中文")
    widget_key = f"{key}-{language}"
    st.session_state[widget_key] = previous

    def remember() -> None:
        st.session_state[saved_key] = st.session_state[widget_key]

    return widget(tr(label), choices, key=widget_key, on_change=remember, **presentation)


def diagnostic(code: Any, labels: dict[str, str]) -> str:
    if not isinstance(code, str) or not re.fullmatch(r"[A-Za-z0-9_.:/-]{1,96}", code):
        return tr("未知")
    return tr(labels.get(code.upper(), code))


def t(zh: str, en: str) -> str:
    return en if st.session_state.get("workbench-language") == "English" else zh


def realized_performance_rows(data: dict[str, Any], historical_quote=None):
    unit = data.get("quote_asset") or historical_quote

    def amount(key):
        value = data.get(key)
        return f"{value} {unit}" if isinstance(value, str) and unit else value

    if data.get("pnl_schema") != "myrmeon-realized-performance/1":
        if data.get("realized_pnl") is None:
            return []
        return [(t("历史报告原值（盈亏口径未核实）", "Legacy reported P&L (unverified basis)"), amount("realized_pnl"))]
    rows = [
        (t("毛已实现损益", "Gross realized P&L"), amount("gross_realized_pnl")),
        (t("归属买入手续费", "Attributed buy fees"), amount("realized_buy_fees")),
        (t("归属卖出手续费", "Attributed sell fees"), amount("realized_sell_fees")),
        (t("归属手续费合计", "Total attributed fees"), amount("realized_fees")),
        (t("已结算资金费净收入", "Settled funding cash flow"), amount("funding_cashflow")),
        (t("净已实现损益", "Net realized P&L"), amount("net_realized_pnl")),
    ]
    paid = data.get("fees_paid_by_asset", [])
    if paid:
        rows.append((t("已入账成交费用（含未平仓）", "Posted trade fees (including open positions)"),
                     " · ".join(f"{row['amount']} {row['asset']}" for row in paid)))
    if data.get("unavailable_reasons"):
        rows.append((t("损益未确认原因", "Reason P&L is incomplete"), ", ".join(data["unavailable_reasons"])))
        pending = data.get("pending_fees_by_asset")
        if pending:
            rows.append((t("待结算成交回报费用", "Fees on unsettled fill reports"),
                         " · ".join(f"{row['amount']} {row['asset']}" for row in pending)))
        native = data.get("realized_fees_by_asset")
        if native:
            rows.append((t("归属费用原币金额", "Attributed fees in native units"),
                         " · ".join(f"{row['amount']} {row['asset']}" for row in native)))
    return rows
