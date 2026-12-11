"""Read durable, principal-scoped replay results."""
from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
from decimal import Decimal
import json
from time import monotonic

import streamlit as st

import backtest_client as research
from candles import INTERVALS
from localization import tr
from workbench_common import read_table, realized_performance_rows, selection, time_ns
from workspace_panel import mapping, objects


ACTIVE_STATES = {"QUEUED", "RUNNING"}
REPORT_STATES = {"SUCCEEDED", "ABORTED", "REFUSED"}


def _t(zh, en):
    return en if st.session_state.get("workbench-language") == "English" else zh


@st.cache_resource
def _executor():
    return ThreadPoolExecutor(max_workers=3, thread_name_prefix="myrmeon-backtest")


def _time_text(value):
    seconds, fraction = divmod(value, 1_000_000_000)
    at = datetime.fromtimestamp(seconds, timezone.utc)
    return f"{at:%Y-%m-%dT%H:%M:%S}.{fraction:09d}Z"


def _show_error(error):
    st.error(_t("回测记录暂时无法读取。", "The backtest record is temporarily unavailable."))
    with st.expander(tr("诊断详情")):
        st.code(error.code + ("\n" + error.detail if error.detail else ""), language=None)


def _load(task_id, identity, chart=False, step=None, source_alias=None):
    task = research.get_task(task_id)
    if task["task_type"] != "BACKTEST":
        raise research.BacktestError("BACKTEST_TASK_REQUIRED")
    if any(value and task.get(field) != value for field, value in identity.items()):
        raise research.BacktestError("BACKTEST_TASK_IDENTITY_MISMATCH")
    if task["state"] not in REPORT_STATES:
        return task, None, None
    try:
        report = research.result(task_id)
    except research.BacktestError as error:
        # Retain the actual terminal task/reason even if its report is absent or corrupt.
        return {**task, "report_read_error": error.code + (": " + error.detail if error.detail else "")}, None, None
    scope, window = report.get("execution_scope"), task.get("research_window")
    series = None
    if chart and scope and window:
        try:
            projected = research.replay_candles(report, window, step, source_alias=source_alias, detailed=True)
            if projected:
                series = projected.series
                report["chart_series_quality"] = projected.quality
                report["chart_series_counts"] = projected.counts
                report["chart_source_ref"] = projected.source_ref
                report["chart_source_window"] = projected.window
                report["chart_empty_reason"] = projected.empty_reason
            else:
                report["chart_empty_reason"] = "NO_TRADE_CHANNEL"
        except research.BacktestError as error:
            report["chart_error"] = error.code
    return task, report, series


def _percent(value):
    return "—" if value is None else f"{Decimal(value) * 100:.4f}%"


def _execution_report(task_id, report, series):
    from trade_workbench import WorkbenchEvent, WorkbenchFill, WorkbenchMarket, render_trade_workbench

    scope = report.get("execution_scope")
    orders = report.get("orders_log")
    fills = report.get("fills_log")
    if scope is None or orders is None or fills is None:
        st.info(_t("这份报告没有逐笔执行视图。", "This report has no execution-level view."))
        return
    fees = {}
    for row in fills:
        asset = row["fee_asset"]
        fees[asset] = fees.get(asset, Decimal(0)) + Decimal(row["fee"])
    events = []
    for order in orders:
        identity = order["logical_order_id"]
        events.append(WorkbenchEvent(id=f"{identity}:approved", order_id=identity,
            time_ns=order["created_at_ns"], state="APPROVED", side=order["side"], price=order["limit_price"],
            quantity=order.get("qty"), source="BACKTEST_REPLAY"))
        reported_at = order.get("venue_observed_at_ns")
        if reported_at is not None:
            events.append(WorkbenchEvent(id=f"{identity}:report", order_id=identity,
                time_ns=reported_at, state=order["state"], side=order["side"],
                price=order["limit_price"], quantity=order["filled_qty"], source="BACKTEST_REPLAY"))
    workbench_fills = [WorkbenchFill(id=f"{row['logical_order_id']}:{row['native_trade_id']}", order_id=row["logical_order_id"],
        time_ns=row["at_ns"], side=row["side"], price=row["price"], quantity=row["qty"],
        fee=row["fee"], fee_unit=row["fee_asset"], source=row.get("source"), state="FILL", reference=row["native_trade_id"])
        for row in fills]
    # The chart uses execution time. The strategy's order history uses receipt visibility.
    events.extend(WorkbenchEvent(id=f"fill:{row.id}", order_id=row.order_id,
        time_ns=raw.get("visible_at_ns", row.time_ns), state="FILL",
        side=row.side, price=row.price, quantity=row.quantity, fee=row.fee, fee_unit=row.fee_unit,
        source=row.source, fill_id=row.id) for row, raw in zip(workbench_fills, fills))
    if report.get("chart_error"):
        st.warning(_t("本地行情记录暂不可用，仍可查看逐笔成交。", "Local market records are unavailable. Fills are available below."))
    quality = report.get("chart_series_quality") or {}
    if quality.get("status") not in (None, "COMPLETE"):
        st.warning(_t("市场图源质量并非 COMPLETE；成交与行情来源分开展示。", "Market source quality is not COMPLETE; executions and market history are shown separately.") + " " + quality["status"])
    if report.get("chart_error"):
        st.caption(str(report["chart_error"]))
    render_trade_workbench(key=f"replay-{task_id}", market=WorkbenchMarket(
        venue=scope["venue"], product=scope["product"], instrument=scope["instrument"], mode="BACKTEST",
        instance=task_id, price_unit=scope.get("quote"), quantity_unit=scope.get("base")),
        series=series, fills=workbench_fills, events=events, quality=quality, empty_reason=report.get("chart_empty_reason"))
    with st.expander(_t("成交明细与数据来源", "Execution details and sources")):
        st.caption(_t("K 线按回测输入中已记录的市场成交汇总；买卖标记来自模拟成交。",
                      "Candles summarize recorded market trades from the replay inputs. Markers show simulated fills."))
        if report.get("chart_source_ref") or report.get("chart_error") or report.get("chart_empty_reason"):
            st.json({"source": report.get("chart_source_ref"), "source_time_window": report.get("chart_source_window"),
                     "quality": quality, "counts": report.get("chart_series_counts"),
                     "chart_error": report.get("chart_error"), "empty_reason": report.get("chart_empty_reason")})
        if fees:
            st.write(_t("成交手续费", "Fill fees"), " · ".join(f"{amount:f} {asset}" for asset, amount in sorted(fees.items())))
        st.download_button(_t("下载完整订单及逐笔成交", "Download all orders and fills"),
            json.dumps({"task_id": task_id, "report_sha256": report["report_sha256"], "execution_scope": scope,
                        "orders": orders, "fills": fills}, ensure_ascii=False, indent=2),
            file_name=f"{task_id}-executions.json", mime="application/json")



def _ledger_book(task, report):
    strategy = task.get("strategy_id") or report.get("strategy_id")
    ledger = mapping(report.get("ledger"))
    return next((row for row in objects(ledger.get("strategies"))
                 if strategy in (row.get("strategy"), row.get("strategy_id"), row.get("id"))), {})


def trading_snapshot(task, report):
    def mark(value):
        return value if value in ("BUY", "SELL") else None

    key = f"{task['task_id']}:replay-ledger"
    parts = (("持仓", "Positions"), ("订单", "Orders"), ("历史", "History"))
    left, right = st.columns((4, 1), vertical_alignment="center")
    chosen = selection(left.segmented_control, _t("回测账务记录", "Replay ledger"),
                       parts, key=key, format_func=lambda part: _t(*part),
                       label_visibility="collapsed") or parts[0]
    opened = st.session_state.get(key + ":open", False)
    right.button(_t("收起面板", "Collapse panel") if opened else _t("展开面板", "Expand panel"),
                 key=key + ":toggle", on_click=st.session_state.update, args=({key + ":open": not opened},))
    if not opened:
        return
    if chosen[1] == "Positions":
        portfolio_balances(task, report)
        return
    orders = chosen[1] == "Orders"
    rows = list(reversed(objects(report.get("orders_log" if orders else "fills_log"))))
    page_size = 250
    page = rows
    if len(rows) > page_size:
        number = st.number_input(_t("页码", "Page"), min_value=1, max_value=(len(rows) + page_size - 1) // page_size,
                                 step=1, key=f"{key}:{chosen[1]}:page")
        start = (number - 1) * page_size
        page = rows[start:start + page_size]
        st.caption(f"{start + 1}–{start + len(page)} / {len(rows)}")
    st.dataframe([
        {
            _t("时间", "Time"): time_ns(row.get("venue_observed_at_ns" if orders else "at_ns")),
            _t("方向", "Side"): _t("买入", "Buy") if mark(row.get("side")) == "BUY" else
                              _t("卖出", "Sell") if mark(row.get("side")) == "SELL" else None,
            _t("价格", "Price"): row.get("limit_price" if orders else "price"),
            _t("数量", "Quantity"): row.get("qty"),
            _t("状态 / 手续费", "Status / Fee"): row.get("state") if orders else
            " ".join(str(value) for value in (row.get("fee"), row.get("fee_asset")) if value is not None),
            _t("订单编号", "Order ID"): row.get("logical_order_id"),
        } for row in page], hide_index=True, height=min(380, 37 + len(rows) * 35))


def portfolio_balances(task, report):
    book = _ledger_book(task, report)
    assets = objects(book.get("balances"))
    if not assets:
        assets = objects(mapping(report.get("ledger")).get("totals"))
    if assets:
        st.subheader(_t("回测结余", "Replay closing balances"), anchor=False)
        st.caption(_t("此回测独立模拟账本。", "This replay's isolated simulated ledger."))
        read_table((_t("资产", "Asset"), _t("可用", "Available"), _t("预留", "Reserved"),
                    _t("待结算", "Settlement due")),
                   [(row.get("asset"), row.get("free"), row.get("reserved"), row.get("settlement_due"))
                    for row in assets])
    lots = objects(book.get("lots")) or objects(book.get("positions"))
    if lots:
        st.subheader(_t("期末持仓", "Closing positions"), anchor=False)
        read_table((_t("标的", "Instrument"), _t("数量", "Quantity"), _t("成本", "Cost")),
                   [(row.get("asset") or row.get("instrument"), row.get("qty"), row.get("cost")) for row in lots])
    if not assets and not lots:
        st.caption(_t("该回测未提供可归属的期末结余。", "This replay did not report attributable closing balances."))


def equity_report(task, report):
    summary = mapping(report.get("equity_summary"))
    if not summary:
        rows = realized_performance_rows(_ledger_book(task, report), task.get("quote_asset"))
        if rows:
            read_table((_t("项目", "Field"), _t("读数", "Value")), rows)
        st.caption(_t("该报告没有权益估值序列。", "This report has no equity valuation series."))
        return
    asset = summary.get("quote_asset")
    def amount(value):
        return "—" if value is None or not asset else f"{value} {asset}"
    stats = [
        (_t("期初权益", "Opening equity"), amount(summary.get("opening_equity"))),
        (_t("期末权益", "Closing equity"), amount(summary.get("closing_equity"))),
        (_t("净收益率", "Net return"), _percent(summary.get("return_fraction"))),
        (_t("最大回撤", "Max drawdown"), _percent(summary.get("max_drawdown_fraction"))),
    ]
    for cell, (label, value) in zip(st.columns(4, gap="small"), stats):
        cell.metric(label, value)
    if summary.get("unvalued_observations"):
        st.warning(_t("部分观察点缺少可核实估值，曲线保留空缺。",
                      "Some observations lack a verifiable valuation. The curve retains those gaps."))
    points = report.get("equity_curve", [])
    if points:
        import altair as alt

        points = [{"UTC": _time_text(point["at_ns"]),
                   "equity": float(Decimal(point["equity"])) if point["equity"] is not None else None,
                   "exact": point["equity"], "sequence": idx} for idx, point in enumerate(points)]
        chart = alt.Chart(alt.Data(values=points)).mark_line(
            color="#f6aa36", strokeWidth=2, point=len(points) < 40, invalid="break-paths-show-domains"
        ).encode(
            x=alt.X("sequence:Q", title=_t("估值观察顺序", "Valuation observation")),
            y=alt.Y("equity:Q", title=f"{_t('权益', 'Equity')} ({asset})", scale=alt.Scale(zero=False)),
            tooltip=[alt.Tooltip("UTC:N", title=_t("时间 (UTC)", "Time (UTC)")),
                     alt.Tooltip("exact:N", title=_t("权益", "Equity"))])
        st.altair_chart(chart.properties(height=275), width="stretch")

    counts = [
        (_t("成交笔数", "Fill count"), report.get("fills")),
        *realized_performance_rows(_ledger_book(task, report), asset),
    ]
    read_table((_t("项目", "Field"), _t("读数", "Value")), counts)


def _render_report(task, report, series, view):
    st.caption(_t("运行 ID：", "Run ID: ") + task["task_id"] + " · " + str(task.get("state", "UNKNOWN")))
    progress = task.get("progress")
    if progress:
        st.write(_t("后台进度", "Background progress"), progress)
    if task.get("report_read_error"):
        st.warning(_t("运行已结束，但报告暂不可读；不能将其作为完整结果展示。", "Run ended but its report cannot be read; no complete result can be presented."))
        st.code(task["report_read_error"], language=None)
    if not task.get("result_may_be_presented_as_complete"):
        state = task["state"]
        if state in ACTIVE_STATES:
            st.info(_t("回测正在排队。", "Backtest is queued.") if state == "QUEUED" else
                    _t("回测正在处理历史输入。", "Backtest is processing historical inputs."))
        else:
            if task.get("outcome_status")=="COMPLETE":
                st.warning(_t("回测已结束，数据覆盖或质量不足以支持完整区间结论。", "Run finished with limited data coverage or quality."))
            else:
                st.warning(_t("这次回测没有完整结果。", "This backtest did not complete."))
            reason = task.get("outcome_reason") or task.get("detail") or state
            with st.expander(tr("诊断详情")):
                st.code(str(reason)[:500], language=None)
    if not report:
        return
    if view == "trading":
        _execution_report(task["task_id"], report, series)
        trading_snapshot(task, report)
    else:
        equity_report(task, report)
        if view == "portfolio":
            portfolio_balances(task, report)
    with st.expander(_t("统计口径与数据覆盖", "Method and data coverage")):
        summary, window = mapping(report.get("equity_summary")), mapping(task.get("research_window"))
        scope = mapping(report.get("research_window"))
        window = mapping(scope.get("requested")) or window
        actual = mapping(scope.get("execution"))
        warmup = mapping(scope.get("warmup"))
        settings = mapping(report.get("effective_configuration"))
        assumptions = mapping(report.get("simulation_assumptions"))
        read_table((_t("项目", "Field"), _t("读数", "Value")), [
            (_t("请求开始", "Requested start"), time_ns(window.get("start_ns"))),
            (_t("请求结束", "Requested end"), time_ns(window.get("end_ns"))),
            (_t("预热事件数", "Warmup events"), warmup.get("events")),
            (_t("实际处理首条", "First execution observation"), time_ns(actual.get("first_available_at_ns"))),
            (_t("实际处理末条", "Last execution observation"), time_ns(actual.get("last_available_at_ns"))),
            (_t("模拟吃单费率（基点）", "Simulated taker fee (bps)"), assumptions.get("fee_bps")),
            (_t("订单到达延迟（纳秒）", "Order arrival delay (ns)"), settings.get("send_delay_ns")),
            (_t("成交回报延迟（纳秒）", "Fill visibility delay (ns)"), settings.get("fill_visibility_ns")),
            (_t("撮合模型", "Execution model"), report.get("execution_model")),
            (_t("估值口径", "Valuation"), summary.get("valuation")),
            (_t("已估值观察数", "Valuation observations"), summary.get("observations")),
            (_t("报告摘要", "Report digest"), report.get("report_sha256")),
        ])
        quality = mapping(report.get("data_quality"))
        read_table((_t("声明来源", "Declared source"), _t("频道", "Channel"), _t("可用范围起点", "Available from"),
                    _t("可用范围终点", "Available through"), _t("状态", "Status")),
                   [(row.get("alias"), row.get("channel"), time_ns(row.get("first_available_at_ns")),
                     time_ns(row.get("last_available_at_ns")), row.get("status"))
                    for row in objects(quality.get("sources"))])


def _start(state):
    state["load"] = _executor().submit(_load, state["id"], state["identity"], state["view"] == "trading", state["step"], state.get("source_alias"))


def _progress(state):
    future = state.get("load")
    if future is not None and future.done():
        state.pop("load")
        was_terminal = bool(state.get("result") and state["result"][0]["state"] not in ACTIVE_STATES)
        state["checked"] = monotonic()
        try:
            state["result"] = future.result()
            state["checked"] = monotonic()
            state.pop("load_error", None)
        except research.BacktestError as error:
            state["load_error"] = error
        if state.get("result") and state["result"][0]["state"] not in ACTIVE_STATES and not was_terminal:
            st.session_state.pop("product-run-catalog", None)
            st.rerun()
    if state.get("load_error"):
        _show_error(state["load_error"])
    elif state.get("result"):
        _render_report(*state["result"], state["view"])
    else:
        st.info(_t("正在读取运行记录。", "Reading run records."))
    retry = state.get("load_error") or state.get("result") and (
        state["result"][0]["state"] in ACTIVE_STATES or state["result"][0].get("report_read_error"))
    if retry and not state.get("load") and monotonic() - state.get("checked", 0) >= 4:
        _start(state)


@st.fragment(run_every="2s")
def _poll(state):
    _progress(state)


def run_result(task, refresh=False, view="trading"):
    task_id = task["task_id"]
    identity = {field: task.get(field) for field in ("strategy_id", "strategy_version", "manifest_digest")}
    step = None
    if view == "trading":
        window = mapping(task.get("research_window"))
        if type(window.get("start_ns")) is int and type(window.get("end_ns")) is int:
            span = max(0, (window["end_ns"] - window["start_ns"]) // 1_000_000)
            intervals = {"1s": 1000, "5s": 5000, "15s": 15_000, **INTERVALS}
            labels = ("auto", *(name for name, millis in intervals.items() if span // millis <= 480))
            interval = selection(st.segmented_control, _t("K 线周期", "Candle interval"), labels,
                                 key=f"{task_id}:chart-step", format_func=lambda name: _t("自动", "Auto") if name == "auto" else name,
                                 label_visibility="collapsed")
            step = intervals.get(interval)
    key = f"viewed-replay:{view}"
    state = st.session_state.get(key, {})
    source_alias = None
    previous_report = state.get("result", (None, None, None))[1] if state.get("id") == task_id else None
    if view == "trading" and previous_report:
        try:
            sources = research.replay_sources(previous_report)
        except research.BacktestError:
            sources = []
        if len(sources) > 1:
            names = {source["alias"]: source for source in sources}
            source_alias = selection(st.selectbox, _t("市场图表来源", "Market chart source"), (None, *names),
                key=f"{task_id}:chart-source", format_func=lambda alias: _t("请选择一个来源（不混加重叠频道）", "Choose one source (overlapping channels are never combined)") if alias is None else f"{alias} · {names[alias]['channel']} · {names[alias]['sha256'][:12]}")
        elif sources:
            st.caption(_t("市场图源", "Market chart source") + f" · {sources[0]['alias']} · {sources[0]['channel']} · {sources[0]['sha256'][:12]}")
    if (state.get("id"), state.get("step"), state.get("source_alias"), state.get("identity")) != (task_id, step, source_alias, identity):
        state = {"id": task_id, "identity": identity, "view": view, "step": step, "source_alias": source_alias}
        st.session_state[key] = state
    if not state.get("load") and (refresh or not any(k in state for k in ("result", "load_error"))):
        _start(state)
    if state.get("load") or state.get("load_error") or state.get("result") and (
            state["result"][0]["state"] in ACTIVE_STATES or state["result"][0].get("report_read_error")):
        _poll(state)
    else:
        _progress(state)
