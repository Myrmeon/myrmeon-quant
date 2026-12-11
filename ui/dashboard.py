"""Myrmeon local Streamlit workbench."""

from dataclasses import dataclass
from hashlib import sha256
from hmac import compare_digest
from html import escape
import os
from base64 import b64encode
from pathlib import Path
import re
import sqlite3
from time import time_ns as clock_ns
from typing import Any

import streamlit as st

from candles import INTERVALS
from localization import tr
from obsidian.presentation import badge_html
from order_events import OrderTimeline, TimelineScope, order_timeline, refresh_order_history, workbench_fills
from run_instances import INSTALL_FIELDS, InstanceWorkspace, RunInstance, directory
from trade_workbench import WorkbenchEvent, WorkbenchFill, WorkbenchMarket, render_trade_workbench
from workbench_common import NA, diagnostic, display, field_table, financial_metric, optional, read_table, realized_performance_rows, scalar, selection, side_label, strategy_id, strategy_key, t, time_ns
from workspace_panel import (
    PAGE_SIZE, ReadUnavailable, Workspace, local_workbench, mapping, objects,
    research, research_enabled,
)

HERE = Path(__file__).resolve().parent
PAGES = {
    "trading": ("交易台", "Trading"),
    "capture": ("行情采集", "Market capture"),
    "strategies": ("策略中心", "Strategies"),
    "research": ("研究", "Research"),
    "portfolio": ("资产", "Portfolio"),
    "agents": ("代理", "Agents"),
    "settings": ("设置", "Settings"),
}
TASK_ID = re.compile(r"task-[0-9a-f]{24}\Z")
STATES = {"ACTIVE": "运行中", "INSTALLED": "已安装", "WORKER_READY": "Worker 就绪",
          "STOPPED": "已停止", "REJECTED": "已拒绝", "EXPIRED": "授权到期",
          "FILLED": "已成交", "CANCELED": "已撤单", "CANCELLED": "已撤单",
          "SUCCEEDED": "已完成", "PARTIALLY_FILLED": "部分成交", "PENDING": "待确认", "SUPERSEDED": "已替换", "UNKNOWN": "未知"}
MODE_LABELS = {"PAPER": "模拟交易", "LIVE": "实盘"}
ALL_RUNS = "all-runs"
NO_RUN = "no-run"


def available_attribution(instances: list[RunInstance]) -> dict[str, tuple[str, str]]:
    candidates = os.environ.get("MYRMEON_UI_ATTRIBUTION_TASK_IDS", "").split(",")
    ids = list(dict.fromkeys(item.strip() for item in candidates if TASK_ID.fullmatch(item.strip())))[:8]
    if not ids or not instances or not research_enabled():
        return {}
    responses = optional(lambda: research([("get_task", {"task_id": task_id}) for task_id in ids]), quiet=True)
    tasks = [mapping(result.get("task")) for result in responses or [] if isinstance(result, dict)]
    by_install = {}
    for instance in instances:
        key = (instance.source.mode, instance.strategy, *(instance.row[field] for field in INSTALL_FIELDS))
        by_install.setdefault(key, []).append(instance.key)
    matches = {}
    for task in tasks:
        if task.get("task_type") != "STRATEGY_PLAN":
            continue
        fields = (str(task.get("mode") or "").upper(), task.get("strategy_id"), *(task.get(field) for field in INSTALL_FIELDS))
        if not all(isinstance(field, str) for field in fields):
            continue
        install = by_install.get(fields, [])
        principal, task_id = task.get("principal"), task.get("task_id")
        if len(install) == 1 and isinstance(principal, str) and isinstance(task_id, str):
            matches.setdefault(install[0], set()).add((principal, task_id))
    return {key: next(iter(links)) for key, links in matches.items() if len(links) == 1}


def creator(row: dict[str, Any]) -> dict[str, Any]:
    attribution = mapping(row.get("creator_attribution"))
    if attribution.get("source") == "PARENT_APPROVAL" and all(
        isinstance(attribution.get(key), str) and attribution[key].strip()
        for key in ("display_name", "approved_by")
    ):
        return attribution
    return {}


def creator_label(row: dict[str, Any]) -> str:
    attribution = creator(row)
    return tr("{creator}（由 Parent 标注）", creator=attribution["display_name"]) if attribution else NA


@dataclass(frozen=True)
class StrategyRun:
    id: str
    version: tuple
    mode: str
    market: tuple
    status: str
    author: str | None = None



def status_text(code: str) -> str:
    special = {
        "QUEUED": ("排队中", "Queued"), "RUNNING": ("运行中", "Running"),
        "FAILED": ("失败", "Failed"), "REFUSED": ("已拒绝", "Refused"),
        "ABORTED": ("已中止", "Aborted"), "INTERRUPTED": ("已中断", "Interrupted"),
        "RECOVERING": ("恢复中", "Recovering"), "RECOVERY_BLOCKED": ("恢复受阻", "Recovery blocked"), "DEGRADED": ("部分确认", "Partially confirmed"),
        "BLOCKED": ("受阻", "Blocked"), "PAPER_CONTROL_READ_ONLY": ("只读权限", "Read-only permission"),
        "PENDING": ("待确认", "Pending"),
    }
    if code in special:
        return t(*special[code])
    return tr(STATES.get(code, code))


def mode_text(mode: str) -> str:
    return tr({**MODE_LABELS, "BACKTEST": "回测"}[mode])


def market_text(market: tuple) -> str:
    venue, product, instrument = market
    return " / ".join(str(value) for value in (instrument, venue, product) if value) or "—"


@dataclass
class RunCatalog:
    native: dict[str, RunInstance]
    tasks: dict[str, dict]
    versions: list[dict]
    rows: list[StrategyRun]


def run_catalog(refresh=False) -> RunCatalog:
    import backtest_client

    key = "product-run-catalog"
    if not refresh and key in st.session_state:
        catalog, messages = st.session_state[key]
    else:
        native, failures = optional(directory) or ([], [])
        versions, tasks = [], []
        messages = list(failures) if any(message != "尚未配置策略实例来源。" for message in failures) else []
        if research_enabled():
            try:
                versions, tasks = backtest_client.discovery()
            except backtest_client.BacktestError:
                messages.append("回测历史暂时无法读取。")

        def version(row):
            return tuple(row.get(field) or "" for field in ("strategy_id", "strategy_version", "manifest_digest"))

        rows = [
            StrategyRun(run.key, version(run.row), run.source.mode, run.market,
                        "SUPERSEDED" if run.archived else "STOPPED" if run.row.get("stopped")
                        else run.row.get("stage") or "UNKNOWN", creator(run.row).get("display_name"))
            for run in native
        ]
        for task in tasks:
            m = mapping(task.get("execution_scope"))
            rows.append(StrategyRun(task["task_id"], version(task), "BACKTEST",
                                    tuple(m.get(k) for k in ("venue", "product", "instrument")), task["state"]))
        catalog = RunCatalog({r.key: r for r in native}, {r["task_id"]: r for r in tasks}, versions, rows)
        st.session_state[key] = (catalog, messages)
    if messages:
        with st.expander(tr("部分运行来源不可用。")):
            for message in dict.fromkeys(messages):
                st.write(tr(message))
    return catalog


def go_to(page: str, run: str | None = None) -> None:
    st.query_params["page"] = page
    if run is not None:
        st.session_state["pending-scope"] = page
        st.session_state["active-run"] = run
        st.query_params["run"] = run
        if page == "research":
            st.session_state["research-link-manual"] = run
            st.session_state["research-link-applied"] = run
            st.session_state["research-table-selection"] = None
            st.session_state["research-table-epoch"] = st.session_state.get("research-table-epoch", 0) + 1


def open_new_backtest() -> None:
    st.session_state["research-composer-open"] = True
    st.session_state["selection:research-section"] = ("回测记录", "Backtests")
    go_to("research")


def remember_run(run: str) -> None:
    st.session_state["active-run"] = run
    if st.query_params.get("run") != run:
        st.query_params["run"] = run
    st.session_state["last-query-run"] = run


def priority(row: StrategyRun) -> int:
    if row.mode == "PAPER" and row.status == "ACTIVE":
        return 0
    if row.mode == "BACKTEST" and row.status == "SUCCEEDED":
        return 1
    return {"PAPER": 2, "BACKTEST": 3, "LIVE": 4}[row.mode]


def run_name(row: StrategyRun, catalog: RunCatalog) -> str:
    if row.id in catalog.native:
        run = catalog.native[row.id]
        return f"{mode_text(row.mode)} · {run.source.label or run.scope} · {(run.run or row.id)[:10]}"
    task = catalog.tasks[row.id]
    at = time_ns(task.get("created_at_ns"))
    stamp = at[:19] + " UTC" if len(at) > 19 else at
    return f"{mode_text(row.mode)} · {stamp} · {row.id[-6:]}"


def pick_run(catalog: RunCatalog, page: str, *, modes=None) -> StrategyRun | None:
    if not catalog.rows:
        st.info(tr("暂无可查看的策略或运行。"))
        return None
    current = st.session_state.get("active-run") or st.query_params.get("run")
    preferred = next((r for r in catalog.rows if r.id == current), None)
    if preferred is None:
        preferred = min(catalog.rows, key=priority)
    reset = st.session_state.get("pending-scope") == page
    if reset:
        st.session_state.pop("pending-scope", None)
    allowed = tuple(modes or (ALL_RUNS, "BACKTEST", "PAPER", "LIVE"))
    mode_key = f"selection:{page}-modes"
    st.session_state.setdefault(mode_key, preferred.mode if modes else ALL_RUNS)
    if reset:
        st.session_state[mode_key] = preferred.mode if modes else ALL_RUNS
    if page == "portfolio" and preferred.mode in allowed and st.session_state.get("last-portfolio-run") != current:
        st.session_state[mode_key] = preferred.mode
    with st.container(key="run-pickers"):
        market_column, strategy_column, run_column, mode_column = st.columns([1.07, 1.2, 1.5, .73], gap="small")
        mode = selection(mode_column.selectbox, t("运行模式", "Run mode"), allowed,
                         key=f"{page}-modes", format_func=lambda value: t("全部模式", "All modes") if value == ALL_RUNS else mode_text(value))
        rows = [r for r in catalog.rows if mode == ALL_RUNS or mode == r.mode]
        if not rows:
            st.caption(t("此模式暂无可见运行。", "No runs are visible in this mode."))
            return None
        if preferred not in rows:
            preferred = min(rows, key=priority)
        context = f"{page}:{mode}"
        market_key = f"{context}:market"
        if reset:
            st.session_state["selection:" + market_key] = preferred.market
        st.session_state.setdefault("selection:" + market_key, preferred.market)
        markets = list(dict.fromkeys(r.market for r in rows))
        market = selection(market_column.selectbox, t("标的 / 市场", "Symbol / Market"), markets,
                           key=market_key, format_func=market_text)
        rows = [r for r in rows if r.market == market]
        version_key = f"{context}:version"
        if reset:
            st.session_state["selection:" + version_key] = preferred.version
        st.session_state.setdefault("selection:" + version_key, preferred.version)
        versions = list(dict.fromkeys(r.version for r in rows))
        version = selection(strategy_column.selectbox, tr("策略版本"), versions, key=version_key,
                            format_func=lambda v: " · ".join(v[:2]) + (f" · {v[2][:8]}" if
                                                                  sum(x[:2] == v[:2] for x in versions) > 1 else ""))
        runs = {r.id: r for r in rows if r.version == version}
        id_key = f"{context}:run"
        if reset:
            st.session_state["selection:" + id_key] = preferred.id
        st.session_state.setdefault("selection:" + id_key, preferred.id)
        chosen = selection(run_column.selectbox, tr("运行记录"), runs, key=id_key,
                           format_func=lambda run: run_name(runs[run], catalog))
    remember_run(chosen)
    if page == "portfolio":
        st.session_state["last-portfolio-run"] = chosen
    return runs[chosen]


def run_strip(record: StrategyRun, extra="") -> None:
    venue, product, symbol = record.market
    critical = record.mode == "LIVE" or record.status in ("STOPPED", "REFUSED", "ABORTED", "REJECTED", "UNKNOWN", "EXPIRED", "RECOVERY_BLOCKED")
    tone = "red" if critical else "green" if record.status == "ACTIVE" else "neutral"
    market = "".join(f"<span>{escape(str(value))}</span>" for value in (venue, product) if value)
    symbol = escape(str(symbol or record.version[0]))
    mode = escape(mode_text(record.mode))
    st.html(f'<div class="run-strip"><strong>{symbol}</strong>{market}'
            f'<span class="run-mode" data-mode="{record.mode}">{mode}</span>'
            f'{badge_html(status_text(record.status), tone)}'
            f'<span class="run-note">{escape(extra)}</span></div>')


def verify_current(instance: RunInstance):
    if instance.archived:
        st.caption(tr("此实例已替换。目录保留历史安装记录；当前账本和订单轨迹不归属此实例。"))
        return None, False
    current = InstanceWorkspace(instance)
    exclusive = optional(current.verify)
    return (current, exclusive) if exclusive is not None else (None, False)


def current_status(current: InstanceWorkspace) -> dict:
    control = optional(current.status, quiet=True)
    if control is None:
        st.warning(tr("无法确认当前发送状态。"))
    elif control.get("gateway_stopped") is True:
        st.error(tr("发送已停止") + " · STOP")
    elif control.get("economic_restore_complete") is False:
        st.warning(tr("恢复中"))
    return control or {}


def status_risk(current: InstanceWorkspace) -> None:
    exceptions = optional(lambda: current.view("exceptions", current.instance.strategy), quiet=True)
    details = mapping(mapping(exceptions).get("data"))
    if details.get("strategy_stopped") is True and details.get("gateway_stopped") is not True:
        st.error(t("当前策略发送已停止", "Order sending is stopped for this strategy") + " · STOP")
    result = optional(lambda: current.view("performance", current.instance.strategy), quiet=True)
    metrics = mapping(mapping(mapping(result).get("data")).get("execution_metrics"))
    unknown = metrics.get("unknown_orders")
    if type(unknown) is int and unknown > 0:
        st.warning(t(f"{unknown} 笔订单责任未知（UNKNOWN）。", f"{unknown} orders have unresolved UNKNOWN status."))


def trading_page(refresh=False):
    from backtest_panel import run_result

    catalog = run_catalog(refresh)
    record = pick_run(catalog, "trading")
    if record is None:
        st.html('<div class="trading-empty">' + escape(t("选择一个已登记的运行后查看 K 线和成交。",
                                                        "Select a registered run to view candles and fills.")) + "</div>")
        st.button(t("前往研究 · 新建回测", "Go to Research · New backtest"), key="empty-trading-research",
                  type="primary", on_click=open_new_backtest)
        return
    run_strip(record, t("历史回放", "Historical replay") if record.mode == "BACKTEST" else t("本机记录", "Local observation"))
    if record.mode == "BACKTEST":
        return run_result(catalog.tasks[record.id], refresh=refresh, view="trading")
    instance = catalog.native[record.id]
    current, exclusive = verify_current(instance)
    if current is None:
        return
    live_updates = st.toggle(t("跟随本机数据", "Follow local data"), key=f"follow:{instance.key}")
    if live_updates:
        follow_native_market(current, instance.row, exclusive)
    else:
        current_status(current)
        if exclusive:
            status_risk(current)
        strategy_order_observations(current, instance.row, ledger_eligible=exclusive, refresh=refresh)
    if exclusive:
        trading_ledger(current)


def trading_ledger(current: InstanceWorkspace):
    key = f"trading-ledger-{current.instance_key}"
    left, right = st.columns([4, 1], vertical_alignment="center")
    labels = ("持仓", "订单", "历史")
    panel = selection(left.segmented_control, t("账务记录", "Ledger records"), labels,
                      key=key, format_func=lambda value: t("历史", "History") if value == "历史" else tr(value),
                      label_visibility="collapsed")
    opened = st.session_state.get(key + ":opened", False)
    right.button(t("收起面板", "Collapse panel") if opened else t("展开面板", "Expand panel"),
                 key=key + ":toggle", on_click=st.session_state.update, args=({key + ":opened": not opened},))
    if opened:
        if panel == "持仓":
            positions_view(current)
        elif panel in ("订单", "历史"):
            order_snapshot(current, section="orders" if panel == "订单" else "fills")


def run_overview(instance: RunInstance, attributed=None):
    row = instance.row
    field_table([("运行实例", instance.run), ("控制范围", instance.scope),
                 ("账户", mapping(row.get("order_timeline")).get("account")),
                 ("创建者", creator_label(row)), ("审批主体", creator(row).get("approved_by")),
                 ("管理主体", row.get("management_principal")), ("授权截止", time_ns(row.get("expires_at_ns"))),
                 ("MCP 提交者", attributed[0] if attributed else None), ("MCP 任务", attributed[1] if attributed else None)])
    with st.expander(tr("诊断详情")):
        field_table([("安装编号", row.get("install_id")), ("策略清单摘要", row.get("manifest_digest")),
                     ("Worker 会话", row.get("worker_session")), ("Worker 就绪", row.get("worker_ready")),
                     ("授权代次", row.get("generation"))])


def run_performance(current: InstanceWorkspace):
    report = optional(lambda: current.view("performance", current.instance.strategy))
    if report is None:
        return
    data = mapping(report.get("data"))
    metrics = mapping(data.get("execution_metrics"))
    st.caption(t("口径为当前运行的原生策略分账。", "Basis: the current run's native strategy ledger."))
    read_table((t("项目", "Metric"), t("读数", "Value")), [
        *realized_performance_rows(data),
        (tr("订单"), metrics.get("orders")), (tr("成交"), metrics.get("fills")),
        (tr("未决订单"), metrics.get("unresolved_orders")), (tr("UNKNOWN 订单"), metrics.get("unknown_orders")),
    ])


def run_model(current: InstanceWorkspace):
    metrics = optional(lambda: current.learning_metrics(current.instance.row))
    if metrics:
        st.caption(tr("来源为本机 Worker 已写入的轨迹，时间取记录逻辑时间。"))
    read_table(("实例", "模型版本", "最近损失", "本进程训练次数", "待处理标签", "记录时间"),
               [(metric.get("instance"), metric.get("model_version"), metric.get("last_loss"),
                 metric.get("fit_count_this_process"), metric.get("pending_labels"), time_ns(metric.get("as_of")))
                for metric in metrics or []], "此安装的轨迹尾部暂无学习记录。")


def strategies_page(refresh=False):
    from backtest_panel import run_result

    st.title(tr("策略中心"), anchor=False)
    catalog = run_catalog(refresh)
    if st.session_state.get("pending-scope") == "strategies":
        st.session_state.pop("pending-scope", None)
        st.session_state["strategy-search"] = ""
        for field in ("mode", "market", "status"):
            st.session_state[f"selection:strategy-table-{field}"] = ALL_RUNS
        st.session_state["strategy-table-epoch"] = st.session_state.get("strategy-table-epoch", 0) + 1
    table_epoch = st.session_state.get("strategy-table-epoch", 0)
    with st.container(key="strategy-filters"):
        search_col, mode_col, market_col, status_col = st.columns([1.65, .8, 1, .8], gap="small")
        query = search_col.text_input(t("搜索策略或创建者", "Search strategy or creator"), key="strategy-search").strip().casefold()
        mode = selection(mode_col.selectbox, t("运行模式", "Run mode"), (ALL_RUNS, "BACKTEST", "PAPER", "LIVE"),
                         key="strategy-table-mode", format_func=lambda v: t("全部模式", "All modes") if v == ALL_RUNS else mode_text(v))
        markets = tuple(sorted({r.market for r in catalog.rows}, key=market_text))
        market = selection(market_col.selectbox, tr("市场筛选"), (ALL_RUNS, *markets), key="strategy-table-market",
                           format_func=lambda v: tr("所有市场") if v == ALL_RUNS else market_text(v))
        codes = tuple(sorted({r.status for r in catalog.rows}))
        status = selection(status_col.selectbox, tr("状态筛选"), (ALL_RUNS, *codes), key="strategy-table-status",
                           format_func=lambda v: tr("所有状态") if v == ALL_RUNS else status_text(v))
    rows = [r for r in catalog.rows if (mode == ALL_RUNS or r.mode == mode)
            and (market == ALL_RUNS or r.market == market) and (status == ALL_RUNS or r.status == status)
            and (not query or query in " ".join([*r.version[:2], r.author or ""]).casefold())]
    table, detail = st.columns([1.9, 1.1], gap="medium")
    with table:
        if not rows:
            st.caption(t("当前筛选下没有运行。", "No runs match these filters."))
        else:
            selection_key = sha256("".join(r.id for r in rows).encode()).hexdigest()[:12]
            selection_event = st.dataframe([
                {t("策略", "Strategy"): r.version[0], t("版本", "Version"): r.version[1],
                 t("模式", "Mode"): mode_text(r.mode), t("状态", "Status"): status_text(r.status),
                 t("市场", "Market"): market_text(r.market), t("创建者", "Creator"): r.author or "—"}
                for r in rows], on_select="rerun", selection_mode="single-row", hide_index=True,
                height=min(440, 36 + len(rows) * 35), key=f"strategies-rows-{selection_key}-{table_epoch}")
        if catalog.versions:
            with st.expander(t("研究版本", "Research versions")):
                read_table((t("策略", "Strategy"), t("版本", "Version"), t("市场", "Market")),
                           [(row.get("strategy_id"), row.get("strategy_version"),
                             market_text(tuple(mapping(row.get("execution_scope")).get(k)
                                         for k in ("venue", "product", "instrument")))) for row in catalog.versions])
    if not rows:
        return
    with detail:
        index = selection_event.selection.rows
        selected = next((r for r in rows if r.id == st.session_state.get("active-run")), rows[0])
        if index:
            clicked = rows[index[0]]
            marker = (table_epoch, clicked.id)
            if st.session_state.get("strategy-table-selection") != marker:
                st.session_state["strategy-table-selection"] = marker
                selected = clicked
                remember_run(selected.id)
        st.subheader(" · ".join(selected.version[:2]), anchor=False)
        run_strip(selected)
        st.button(t("打开交易台", "Open in Trading"), key="strategy-to-trading",
                  on_click=go_to, args=("trading", selected.id))
        if selected.mode == "BACKTEST":
            st.button(t("查看回测结果", "Open backtest results"), key="strategy-to-research",
                      on_click=go_to, args=("research", selected.id))
        section = selection(st.segmented_control, t("策略详情", "Strategy details"),
                            (("概览", "Overview"), ("表现", "Performance"), ("模型", "Model"),
                             ("运行与版本", "Runs & versions")),
                            key="strategy-detail-section", format_func=lambda value: t(*value), label_visibility="collapsed")
        if section is None:
            section = ("概览", "Overview")
        if section[1] == "Runs & versions":
            read_table((t("版本", "Version"), t("模式", "Mode"), t("状态", "Status"), t("运行", "Run")),
                       [(x.version[1], mode_text(x.mode), status_text(x.status), run_name(x, catalog))
                        for x in catalog.rows if x.version[0] == selected.version[0]])
        elif selected.mode == "BACKTEST":
            if section[1] == "Overview":
                task = catalog.tasks[selected.id]
                window = mapping(task.get("research_window"))
                read_table((t("项目", "Field"), t("读数", "Value")), [
                    (t("运行", "Run"), selected.id), (t("开始", "Start"), time_ns(window.get("start_ns"))),
                    (t("结束", "End"), time_ns(window.get("end_ns"))), (t("初始资本", "Initial capital"),
                     " ".join(str(v) for v in (task.get("initial_capital"), task.get("quote_asset")) if v))])
            elif section[1] == "Performance":
                return run_result(catalog.tasks[selected.id], refresh=refresh, view="portfolio")
            else:
                st.caption(t("此记录未提供模型时间序列。", "This run has no model time series."))
        else:
            instance = catalog.native[selected.id]
            if section[1] == "Overview":
                run_overview(instance, available_attribution(list(catalog.native.values())).get(instance.key))
                paper_controls(instance)
            else:
                current, exclusive = verify_current(instance)
                if current and section[1] == "Model":
                    run_model(current)
                elif current and exclusive:
                    run_performance(current)
                elif current:
                    st.caption(tr("无法将当前账本归属到所选安装。"))


def paper_controls(instance: RunInstance):
    from operator_panel import dispatch_stop, start_stop

    if (instance.source.mode != "PAPER" or instance.archived or instance.binding is None
            or instance.source.config.operator_path is None):
        return
    key = f"paper-stop:{instance.key}"
    receipt = st.session_state.get(key)
    if receipt:
        result = receipt["result"]
        st.caption(t("最近的停止请求结果", "Last stop receipt") + f" · {status_text(result)}")
        if result in ("UNKNOWN", "DEGRADED"):
            st.caption(t("刷新并查看实际状态后再采取操作。", "Refresh to check the actual state before taking another action."))
            return
    if instance.row.get("stopped") is True or (receipt and receipt["result"] == "STOPPED"):
        return
    with st.expander(t("Paper 控制", "Paper controls")):
        st.caption(t("仅当前策略。停止会关闭其发送权限。",
                     "This stops order sending for the selected strategy."))
        confirmed = st.checkbox(t("确认停止此模拟运行", "Confirm stopping this Paper run"), key=key + ":confirm")
        if st.button(t("停止 Paper 运行", "Stop Paper run"), disabled=not confirmed, key=key + ":submit"):
            attempt = start_stop(instance.scope, instance.strategy, instance.row["install_id"])
            try:
                st.session_state[key] = dispatch_stop(InstanceWorkspace(instance), attempt, run=instance.binding)
                st.session_state.pop("product-run-catalog", None)
                st.rerun()
            except ReadUnavailable as error:
                st.warning(tr(str(error)))


def portfolio_page(refresh=False):
    from backtest_panel import run_result

    st.title(t("资产", "Portfolio"), anchor=False)
    catalog = run_catalog(refresh)
    record = pick_run(catalog, "portfolio", modes=("BACKTEST", "PAPER", "LIVE"))
    if record is None:
        return
    run_strip(record)
    if record.mode == "BACKTEST":
        return run_result(catalog.tasks[record.id], refresh=refresh, view="portfolio")
    current, exclusive = verify_current(catalog.native[record.id])
    if not current:
        return
    current_status(current)
    if exclusive:
        status_risk(current)
        instance_assets(current)
    else:
        st.caption(tr("无法将当前账本归属到所选安装。"))


def page_offset(key: str, report: dict[str, Any] | None) -> None:
    if not report:
        return
    current = st.session_state.get(key, 0)
    next_offset = report.get("next_offset")
    left, right, _ = st.columns((1, 1, 3))
    if left.button(tr("上一页"), disabled=current == 0, key=f"{key}:prev"):
        st.session_state[key] = max(0, current - PAGE_SIZE)
        st.rerun()
    if right.button(tr("下一页"), disabled=type(next_offset) is not int, key=f"{key}:next"):
        st.session_state[key] = next_offset
        st.rerun()
    st.caption(tr("账务版本 {revision} · 从第 {first} 条开始", revision=display(report.get("financial_revision")), first=current + 1))


def positions_view(workspace: InstanceWorkspace) -> None:
    key = f"{workspace.instance_key}:positions-offset"
    report = optional(lambda: workspace.view("positions", workspace.instance.strategy, st.session_state.get(key, 0)))
    if report:
        read_table(("市场", "标的", "资产", "数量", "现货成本", "永续开仓价", "保证金", t("仓位毛已实现损益", "Gross realized position P&L")),
                   [(r.get("product"), r.get("instrument"), r.get("asset"),
                     r.get("qty"), r.get("cost"), r.get("entry_price"), r.get("margin"), r.get("realized_pnl"))
                    for r in objects(report.get("data"))])
        page_offset(key, report)


def instance_assets(workspace: InstanceWorkspace) -> None:
    identity = workspace.instance.strategy
    venue, product, _ = workspace.instance.market
    summary = optional(lambda: workspace.view("assets", identity))
    data = mapping(mapping(summary).get("data"))
    risk = mapping(mapping(optional(lambda: workspace.view("risk", identity))).get("data"))
    if risk:
        st.caption(f"{t('风险域', 'Risk domain')}  {display(risk.get('risk_domain'))}   ·   "
                   f"{tr('账户')}  {display(risk.get('account'))}")
    balances, performance = st.columns([1.3, 1], gap="medium")
    with balances:
        st.subheader(t("策略分账余额", "Strategy ledger balances"), anchor=False)
        if summary:
            read_table(("资产", "可用", "已预留", "待结算负债"),
                       [(r.get("asset"), r.get("free"), r.get("reserved"), r.get("settlement_due"))
                        for r in objects(data.get("balances"))])
    with performance:
        st.subheader(t("表现与责任", "Performance and liabilities"), anchor=False)
        run_performance(workspace)
        fees = mapping(mapping(optional(lambda: workspace.view("fees", identity))).get("data"))
        if fees:
            read_table(("其他费用资产", "已发生费用"),
                       [(fees.get("quote_asset"), fees.get("quote_fees")),
                        *((row.get("asset"), row.get("amount")) for row in objects(fees.get("non_quote_fees")))])
    st.subheader(tr("持仓"), anchor=False)
    positions_view(workspace)
    with st.expander(t("来源与授权", "Source and authorization")):
        field_table([("账户", risk.get("account")), ("风险域", risk.get("risk_domain")),
                     ("场所", venue), ("市场", product),
                     (t("风险域授权上限", "Risk-domain cap"), risk.get("domain_cap")),
                     (t("报价资产", "Quote asset"), risk.get("quote_asset"))])
        allocations = objects(risk.get("configured_allocations"))
        if allocations:
            read_table(("配置分配资产", "金额"), [(row.get("asset"), row.get("amount")) for row in allocations])


ORDER_ACTION_LABELS = {
    "ORDER_DECISION_ACCEPTED": "Core 接受指令", "ORDER_INSTALLED": "订单已登记",
    "ORDER_SENT": "已发送", "WRITER_STARTED": "场所写入已开始",
    "HANDED_OFF": "订单已交付传输", "ACKNOWLEDGED": "传输受理",
    "PROVEN_NOT_SENT": "确认未发送", "POSSIBLY_SENT": "可能已发送",
    "WRITE_FAILED": "传输写入失败", "STOP_CLOSED": "停止请求关闭传输",
    "ORDER_ACKNOWLEDGED": "场所已受理", "ORDER_UNKNOWN": "订单状态未知",
    "FILL_APPLIED": "成交入账", "PARTIAL_FILL": "部分成交入账",
    "CANCEL_REQUESTED": "已记录撤单指令", "CANCEL_WRITER_STARTED": "撤单写入已开始",
    "CANCEL_HANDED_OFF": "撤单已交付传输", "CANCEL_POSSIBLY_SENT": "撤单可能已发送",
    "CANCEL_PROVEN_NOT_SENT": "确认撤单未发送", "ORDER_CANCELED": "场所已撤单",
    "ORDER_TERMINAL": "订单已终结", "ORDER_FILLED": "订单最终成交",
    "ORDER_REJECTED": "订单被拒", "ORDER_EXPIRED": "订单已过期",
    "RESERVATION_RELEASED": "已释放预留", "RECONCILIATION_INSTALLED": "对账事件入账",
    "RECOVERY_OBSERVED": "观察到恢复事件",
}


def _market_times(event, readers, venue, product, instrument, *, channel=None):
    matches = [source for source in readers if any(
        (binding.get("venue"), binding.get("product"), binding.get("instrument")) == (venue, product, instrument)
        and (channel is None or binding.get("channel") == channel)
        for binding in objects(source.get("bindings"))
    )]
    qualified = mapping(matches[0].get("qualification")) if len(matches) == 1 else {}
    physical = qualified.get("public_feed_adapter") is True
    occurred = event.get("occurred_at_ns")
    received = event.get("received_at_ns")
    # Public decoders use the physical receiving clock when the source omitted its own time.
    if physical and occurred == received:
        occurred = None
    return time_ns(occurred), time_ns(received if physical else None), time_ns(event.get("available_at_ns"))


def observation_instance_key(workspace: Workspace, row: dict[str, Any]) -> str:
    return str(getattr(workspace, "instance_key", None) or row.get("install_id") or strategy_key(row))


def observation_timeline(workspace: Workspace, row: dict[str, Any]) -> TimelineScope | None:
    options = getattr(workspace, "timeline_options", {})
    if getattr(workspace, "instance_key", None) and not options:
        return None
    return TimelineScope.provisioned(workspace.mode, row, **options)


def market_candles(
    workspace: Workspace, row: dict[str, Any], panel: str, scope: TimelineScope | None, status: str, *,
    snapshot=None, refresh: bool = False,
) -> None:
    import backtest_client
    venue, product, instrument = (mapping(row.get("execution_scope")).get(field)
                                  for field in ("venue", "product", "instrument"))
    if not all(isinstance(value, str) and value for value in (venue, product, instrument)):
        st.caption(tr("策略缺少可核实的市场标识。"))
        return
    intervals = {**INTERVALS, "5s": 5_000, "15s": 15_000}
    interval = selection(st.segmented_control, "K 线周期", tuple(intervals), key=f"{panel}:interval",
                         label_visibility="collapsed") or "1m"
    source_scope = {"venue": venue, "product": product, "instrument": instrument}
    facts = [fact for fact in objects(mapping(snapshot).get("facts"))
             if all(mapping(fact.get("binding")).get(k) == v for k, v in source_scope.items())]
    fact_times = [fact.get("available_at_ns") for fact in facts]
    trade = next((fact for fact in facts if fact.get("channel") == "TRADE"), {})
    binding = mapping(trade.get("binding"))
    source_scope.update({key: binding[key] for key in ("alias", "authorized_scope", "schema_version") if key in binding})
    end = max((value for value in fact_times if type(value) is int), default=None)
    cache = f"{panel}:{interval}:candles"
    old = st.session_state.get(cache)
    # Market feeds and the archive query are independent. A bounded observer never
    # rereads the whole chart when the known market boundary hasn't moved.
    if not old or refresh and (old[0] != end or clock_ns() - old[3] > 30_000_000_000):
        try:
            candle_series = backtest_client.local_market_candles(source_scope, end, intervals[interval]) if research_enabled() else None
            st.session_state[cache] = (end, candle_series, None, clock_ns())
        except backtest_client.BacktestError as error:
            retained = old[1] if old else None
            st.session_state[cache] = (end, retained, error.code, clock_ns())
    _, series, chart_error, _ = st.session_state[cache]
    if chart_error:
        st.warning(tr("本地行情记录暂不可读。"))
    if end is not None:
        if clock_ns() - end > 60_000_000_000:
            st.caption(t("最近一次观测（已超过 1 分钟）", "Last observation (older than 1 min)") + f"  {time_ns(end)}")
        else:
            st.caption(t("最近一次观测", "Last observation") + f"  {time_ns(end)}")
    if series and series.gaps:
        st.warning(tr("K 线缺口：{count} 段，图中以底色标出。", count=len(series.gaps)))

    quantity_unit, price_unit = getattr(workspace, "market_units", (None, None))
    price_unit = price_unit or mapping(row.get("order_timeline")).get("quote_asset")
    order_key = f"order-page-{scope.key}" if scope else None
    timeline = order_timeline(scope, st.session_state.get(order_key, ("latest", None)), status) if scope else None
    fills: dict[str, WorkbenchFill] = {}
    events, coverage = [], False
    if timeline:
        _order_timeline_status(timeline)
        confirmed = frozenset(("FILL_APPLIED", "PARTIAL_FILL"))
        for event in timeline.updates:
            at = event.occurrence if event.occurrence is not None else event.core_time
            state = tr(ORDER_ACTION_LABELS.get(event.action, event.action))
            events.append(WorkbenchEvent(
                id=f"{event.event_id}:{event.order_id}:{event.action}", order_id=event.order_id,
                time_ns=at, state=state, side=event.side, price=event.price, quantity=event.quantity,
                fee=event.fee, fee_unit=event.fee_unit, source=event.source,
                fill_id=event.event_id if event.action in confirmed else None,
            ))
            if event.action in confirmed and type(event.occurrence) is int:
                fills[event.event_id] = WorkbenchFill(
                    id=event.event_id, order_id=event.order_id, time_ns=event.occurrence,
                    side=event.side, price=event.price, quantity=event.quantity,
                    fee=event.fee, fee_unit=event.fee_unit, source=event.source, state=state,
                )
    if scope and series and series.candles:
        start, end_chart = series.candles[0].opened_ms, series.candles[-1].close_ms
        try:
            rows, coverage = workbench_fills(scope, start * 1_000_000, (end_chart + 1) * 1_000_000 - 1)
            for occurred, event_id, order, price, quantity, side, trade_id, provenance, fee, denom, action in rows:
                fills[event_id] = WorkbenchFill(
                    id=event_id, order_id=order, time_ns=occurred, side=side, price=price, quantity=quantity,
                    fee=fee, fee_unit=denom, source=tr("模拟成交" if provenance == "simulated" else "场所成交"),
                    state=tr(ORDER_ACTION_LABELS.get(action, action)), reference=trade_id,
                )
        except (OSError, ValueError, sqlite3.Error):
            st.caption(tr("本地成交标记暂不可读。"))
    run = getattr(getattr(workspace, "instance", None), "run", None) or row.get("install_id")
    instance = " · ".join(str(value) for value in (strategy_id(row), row.get("strategy_version"), run) if value)
    render_trade_workbench(
        key=panel, market=WorkbenchMarket(venue, product, instrument, workspace.mode,
              instance, price_unit, quantity_unit), series=series, fills=list(fills.values()), events=events,
        fill_coverage=coverage and status == "current",
    )
    if timeline:
        _order_page_buttons(timeline, order_key)
    if series and series.candles:
        with st.expander(t("图表数据范围", "Chart data coverage")):
            st.caption(f'{tr("来源")} · {series.source} · {interval} · UTC')
            st.caption(tr("已载范围 {start} 至 {end}", start=time_ns(series.candles[0].opened_ms * 1_000_000),
                          end=time_ns(series.candles[-1].close_ms * 1_000_000)))
            if series.candles[-1].close_ms >= series.as_of_ms:
                st.caption(tr("最右一根未收盘，数值以本次查询为准。"))


def order_market(workspace: Workspace, row: dict[str, Any], snapshot: dict[str, Any] | None) -> None:
    scope = mapping(row.get("execution_scope"))
    venue, product, instrument = (scope.get(key) for key in ("venue", "product", "instrument"))
    st.subheader(tr("盘口"))
    quote_asset = mapping(row.get("order_timeline")).get("quote_asset")
    if isinstance(quote_asset, str) and quote_asset:
        st.caption(f'{tr("报价资产")} · {quote_asset}')
    if not all(isinstance(v, str) and v for v in (venue, product, instrument)):
        st.caption(tr("策略缺少可核实的市场标识。"))
        return
    if snapshot is None:
        st.caption(tr("没有已读取的同标的行情。"))
        return
    readers = objects(snapshot.get("sources"))
    book = next((b for b in objects(snapshot.get("execution_books"))
                 if b.get("venue") == venue and b.get("instrument") == instrument), {})
    trade = next((event for event in objects(snapshot.get("facts"))
                  if event.get("channel") == "TRADE"
                  and tuple(mapping(event.get("binding")).get(key) for key in ("venue", "product", "instrument"))
                  == (venue, product, instrument)), {})
    if trade:
        source_at, received_at, available_at = _market_times(trade, readers, venue, product, instrument, channel="TRADE")
        field_table([("最新成交价", mapping(trade.get("payload")).get("price")),
                     ("来源", trade.get("provenance")),
                     ("行情源事件时间", source_at), ("Reader 物理接收时间", received_at), ("可用时间", available_at)])
    if not book:
        st.caption(tr("当前尚无可展示的执行盘口。"))
        return
    cut = mapping(book.get("cut_ref"))
    channel = "BOOK_SNAPSHOT" if str(cut.get("source_identity", "")).startswith("snapshot:") else "BOOK_DELTA"
    source_at, received_at, available_at = _market_times(cut, readers, venue, product, instrument, channel=channel)
    st.caption(tr("行情源事件时间") + " · " + source_at)
    with st.expander(tr("行情时间与来源")):
        field_table([("盘口参考成交价", book.get("last_price")), ("来源", "Reader / MarketCut"),
                     ("Reader 物理接收时间", received_at), ("可用时间", available_at), ("连接代次", cut.get("source_generation")),
                     ("盘口序号", cut.get("apply_sequence"))])
    bids, asks = st.columns(2)
    for title, key, column in (("买盘", "bids", bids), ("卖盘", "asks", asks)):
        with column:
            st.markdown(f"**{tr(title)}**")
            read_table(("价格", "数量"), [(level.get("price"), level.get("qty"))
                                          for level in objects(book.get(key))], table_class="market-depth")


def _order_timeline_status(timeline: OrderTimeline) -> None:
    messages = {
        "waiting": "等待首次有界 Journal 读取。",
        "scope-unverified": "策略安装范围已变化或登记文件不可用。请刷新并重新选择策略。",
        "gap": "Journal 序号或游标无法核实。已停在最后确认的位置。",
        "unavailable": "Journal 当前不可读。连接恢复后点击刷新，继续上次核实的位置。",
        "cache-unavailable": "本地订单索引不可读或无法写入，已暂停补读。",
        "busy": "另一个工作台标签正在读取订单。请稍后刷新。",
    }
    if timeline.status in messages:
        st.warning(tr(messages[timeline.status]))
    if timeline.status == "catching-up":
        st.caption(tr("本次已补读一批已提交事件。还有历史时，点击刷新继续。"))
    if timeline.unverified_order:
        st.caption(tr("部分订单事件缺少本安装的因果记录，归属未确认，未纳入轨迹。"))


def _order_page_buttons(timeline: OrderTimeline, key: str) -> None:
    if timeline.earlier_rows or timeline.later_rows:
        earlier, later, newest = st.columns(3)

        def select_page(direction: str, marker: tuple[int, int] | None) -> None:
            st.session_state[key] = (direction, marker)

        earlier.button(tr("较早事件"), key=key + "-earlier", disabled=not timeline.earlier_rows,
                       on_click=select_page, args=("before", timeline.first))
        later.button(tr("后续事件"), key=key + "-later", disabled=not timeline.later_rows,
                     on_click=select_page, args=("after", timeline.last))
        newest.button(tr("最近事件"), key=key + "-newest", on_click=select_page, args=("latest", None))


def show_order_updates(scope: TimelineScope, status: str) -> None:
    key = f"order-page-{scope.key}"
    timeline = order_timeline(scope, st.session_state.get(key, ("after", None)), status)
    _order_timeline_status(timeline)
    st.caption(tr("时间显示为 UTC，精确到毫秒。Journal 记录时间来自数据库，首次读到时间来自工作台。"))
    read_table(
        ("Journal 序号", "事件", "逻辑订单", "价格", "数量", "来源", "场所业务时间", "场所回报接收时间",
         "Core 逻辑时间", "Journal 记录时间", "首次读到时间"),
        [(event.sequence, tr(ORDER_ACTION_LABELS.get(event.action, event.action)), event.order_id[:12],
          event.price, event.quantity, event.source,
          f'{time_ns(event.occurrence)} · {tr("模拟场所")}' if event.time_source == "simulated" else time_ns(event.occurrence),
          time_ns(event.receive_time), time_ns(event.core_time), time_ns(event.journal_time), time_ns(event.observed))
         for event in timeline.updates],
        "当前范围暂无已提交的订单事件。", table_class="myrmeon-order-table",
    )
    _order_page_buttons(timeline, key)


@st.fragment(run_every="4s")
def follow_native_market(workspace: InstanceWorkspace, row: dict[str, Any], ledger_eligible: bool) -> None:
    current_status(workspace)
    if ledger_eligible:
        status_risk(workspace)
    strategy_order_observations(workspace, row, ledger_eligible=ledger_eligible, refresh=True)


def strategy_order_observations(workspace: Workspace, row: dict[str, Any], *, ledger_eligible: bool, refresh: bool = False) -> None:
    install = observation_instance_key(workspace, row)
    key = f"observation:{workspace.mode}:{install}"
    panel = f"strategy-market:{workspace.mode}:{install}"
    display = selection(st.segmented_control, "行情视图", ("K 线", "盘口"),
                        key=f"{panel}:view", format_func=tr, label_visibility="collapsed") or "K 线"
    scope = observation_timeline(workspace, row) if ledger_eligible else None
    if refresh or key not in st.session_state:
        execution = mapping(row.get("execution_scope"))
        market = tuple(execution.get(name) for name in ("venue", "product", "instrument"))
        snapshot = optional(lambda: workspace.market_for(*market)) if all(isinstance(x, str) and x for x in market) else None
        st.session_state[key] = (snapshot, refresh_order_history(scope) if scope else "waiting")
    snapshot, status = st.session_state[key]
    if display == "K 线":
        market_candles(workspace, row, panel, scope, status, snapshot=snapshot, refresh=refresh)
        return
    left, right = st.columns((1.4, 1), gap="medium")
    with left.container(border=True):
        order_market(workspace, row, snapshot)
    with right.container(border=True):
        st.subheader(tr("策略订单轨迹"))
        if scope is None:
            st.caption(tr("当前实例暂时无法读取订单历史。"))
            if ledger_eligible:
                order_snapshot(workspace, row)
            return
        st.caption(f'{scope.venue} · {scope.product} · {scope.instrument} · {scope.account}')
        st.caption(tr("刷新时按持久 Journal 顺序补读。首次读到时间由工作台记录。"))
        show_order_updates(scope, status)
        with st.expander(tr("订单与成交快照")):
            order_snapshot(workspace, row)


def order_snapshot(workspace: Workspace, row: dict[str, Any] | None = None, *, section=None) -> None:
    row = row or workspace.instance.row
    identity = strategy_id(row)
    prefix = f"{getattr(workspace, 'instance_key', row.get('install_id') or strategy_key(row))}:snapshot"
    requested = False
    if section is None:
        requested = st.button(tr("读取订单与成交快照"), key=f"{prefix}:read")
        if requested:
            st.session_state[f"{prefix}:enabled"] = True
        if not st.session_state.get(f"{prefix}:enabled"):
            return
        section_label = selection(
            st.radio, "记录", ("订单", "成交"), horizontal=True,
            label_visibility="collapsed", key=prefix + ":section", format_func=tr,
        )
        section = "orders" if section_label == "订单" else "fills"
    else:
        section_label = "订单" if section == "orders" else "成交"
    with st.container(border=True):
        st.subheader(tr(section_label))
        key = f"{prefix}:{section}:offset"
        offset = st.session_state.get(key, 0)
        cache = f"{key}:{offset}"
        if requested or cache not in st.session_state:
            st.session_state[cache] = optional(lambda: workspace.view(section, identity, offset))
        reply = st.session_state[cache]
        if not reply:
            return
        rows = objects(reply.get("data"))
        if section == "orders":
            read_table(("逻辑订单", "场所订单", "标的", "方向", "价格", "数量",
                        "累计成交", "预留资金", "执行状态"),
                       [(r.get("id"), r.get("venue_order_id"), r.get("instrument"), side_label(r.get("side")),
                         r.get("price"), r.get("qty"), r.get("filled_qty"), r.get("reserved_cash"),
                         tr(STATES.get(r.get("state"), NA)) if r.get("state") in STATES else r.get("state")) for r in rows])
        else:
            read_table(("逻辑订单", "场所订单", "原生成交", "标的", "价格", "成交量",
                        "费用", "费种", "场所发生时间"),
                       [(r.get("order_id"), r.get("venue_order_id"), r.get("native_trade_id"),
                         r.get("instrument"), r.get("price"), r.get("qty"), r.get("fee"),
                         r.get("fee_asset"), time_ns(r.get("trade_occurrence_ns"))) for r in rows])
        st.caption(tr("{mode} · 策略 {strategy} · 以原生状态与累计成交字段为准。", mode=tr(MODE_LABELS[workspace.mode]), strategy=identity))
        page_offset(key, reply)


def research_one(tool: str, args: dict[str, Any]) -> dict[str, Any] | None:
    def fetch():
        result = research([(tool, args)])[0]
        if isinstance(result, ReadUnavailable):
            raise result
        return result

    return optional(fetch)


def datasets_page(catalog):
    from backtest_client import BacktestError, request
    from research_panel import availability, report_error

    if catalog is None:
        return
    rows = objects(catalog.get("datasets"))
    if not rows:
        st.info(tr("当前可见范围内没有本地数据集。"))
        return
    datasets = {row["dataset_id"]: row for row in rows}
    chosen = selection(st.selectbox, "数据集", datasets, key="local-dataset",
                       format_func=lambda key: datasets[key].get("label") or key)
    dataset = datasets[chosen]
    binding = mapping(dataset.get("binding"))
    state = dataset.get("availability")
    st.caption(f"{availability(state)}  ·  {display(dataset.get('format'))}")
    if state == "DOWNLOAD_AVAILABLE":
        if st.button(t("获取此数据集", "Fetch this dataset"), key="catalog-fetch"):
            try:
                with st.spinner(t("正在获取已登记数据", "Fetching registered data")):
                    request("prepare_backtest_data", {"dataset_ids": [chosen]}, timeout=110)
                st.session_state.pop("research-data-catalog", None)
                st.rerun()
            except BacktestError as error:
                report_error(error)
        return
    if state not in ("LOCAL_AVAILABLE", "CACHE_PRESENT"):
        return
    st.caption(" · ".join(str(binding[k]) for k in ("instrument", "venue", "product", "channel") if binding.get(k)))
    cursor_key = f"dataset-page:{chosen}"
    offset = st.session_state.get(cursor_key, 0)
    result = research_one("read_market_history", {"dataset_id": chosen, "offset": offset, "limit": PAGE_SIZE})
    if result is None:
        return
    quality = mapping(result.get("quality"))
    oldest, newest = quality.get("first_available_at_ns"), quality.get("last_available_at_ns")
    if oldest is not None or newest is not None:
        st.caption(t("可观测覆盖", "Observed coverage") + f"  {time_ns(oldest)} — {time_ns(newest)}")
    events = objects(result.get("rows"))
    timestamps = ("场所事件时间", "可用时间")
    trade_rows = binding.get("channel") == "TRADE" and all(
        "price" in mapping(row.get("payload")) for row in events
    )
    headers = (*timestamps, "方向", "价格", "数量") if trade_rows else (*timestamps, "记录内容")
    records = []
    for row in events:
        payload = mapping(row.get("payload"))
        values = ((side_label(payload.get("side")), payload.get("price"), payload.get("qty"))
                  if trade_rows else (market_payload_summary(payload),))
        records.append((time_ns(row.get("occurred_at_ns")), time_ns(row.get("available_at_ns")), *values))
    read_table(headers, records)
    with st.expander(tr("本页完整记录")):
        st.json(events, expanded=False)
    with st.container(horizontal=True):
        st.button(tr("上一页"), key=cursor_key+":previous", disabled=not offset,
                  on_click=st.session_state.update, args=({cursor_key:max(0, offset-PAGE_SIZE)},))
        after = result.get("next_offset")
        st.button(tr("下一页"), key=cursor_key+":next", disabled=after is None,
                  on_click=st.session_state.update, args=({cursor_key:after},))
        st.caption(tr("已记录 {count} 条", count=result.get("total_events", 0)))
    with st.expander(tr("数据质量")):
        st.json(result.get("quality", {}), expanded=False)
        st.json(result.get("archive_quality", {}), expanded=False)


def market_payload_summary(payload):
    if "price" in payload:
        return " · ".join(display(payload[k]) for k in ("side", "price", "qty") if k in payload)
    sides = [(tr(label), payload.get(key)) for label, key in (("买盘", "bids"), ("卖盘", "asks"))]
    if any(isinstance(rows, list) for _, rows in sides):
        return " · ".join(f"{label} {len(rows)}" for label, rows in sides if isinstance(rows, list))
    return " · ".join(f"{k} {v}" for k, v in payload.items() if k != "kind" and isinstance(v, (str, int, float))) or display(payload.get("kind"))


def sign_out() -> None:
    language = st.session_state.get("workbench-language", "中文")
    st.session_state.clear()
    st.session_state["workbench-language"] = language


def unlock() -> bool:
    viewer_token = os.environ.get("MYRMEON_UI_VIEWER_TOKEN", "")
    if not viewer_token:
        # Use the actual listener setting, independent of client headers.
        if local_workbench():
            return True
        st.error(tr("免口令访问仅适用于本机监听地址。"))
        return False
    if len(viewer_token) < 32:
        st.error(tr("已配置的工作台访问口令须至少 32 个字符。"))
        return False
    token_hash = sha256(viewer_token.encode()).hexdigest()
    if st.session_state.get("viewer-auth") == token_hash:
        return True
    with st.form("viewer-auth-form", clear_on_submit=True):
        st.subheader(tr("进入本机工作台"))
        entered = st.text_input(tr("工作台访问口令"), type="password", key="viewer-auth-passphrase")
        if st.form_submit_button(tr("进入"), type="primary"):
            if compare_digest(entered.encode(), viewer_token.encode()):
                st.session_state["viewer-auth"] = token_hash
                st.rerun()
            st.warning(tr("口令未通过验证。"))
    return False



def set_workbench_language() -> None:
    """Only language/query preference changes; never submit a form or clear drafts."""
    value = st.session_state.get("workbench-language-switch")
    if value in ("中文", "English"):
        st.session_state["workbench-language"] = value
        st.query_params["lang"] = "en" if value == "English" else "zh"


def main() -> None:
    st.set_page_config(page_title="Myrmeon", layout="wide", initial_sidebar_state="collapsed")
    st.session_state.setdefault("workbench-language", "English" if st.query_params.get("lang") == "en" else "中文")
    styles = "\n".join((HERE / "obsidian" / file).read_text(encoding="utf-8")
                       for file in ("tokens.css", "layout.css", "terminal.css"))
    st.html(f"<style>{styles}</style>")
    page = st.query_params.get("page", "trading")
    if page not in PAGES:
        page = "trading"
    requested = st.query_params.get("run")
    if requested != st.session_state.get("last-query-run"):
        st.session_state["active-run"] = requested
        st.session_state["last-query-run"] = requested
        if requested:
            st.session_state["pending-scope"] = page
    ant = b64encode((HERE / "obsidian" / "myrmeon-ant.png").read_bytes()).decode("ascii")
    with st.container(key="terminal-header", horizontal=True, gap=None, vertical_alignment="center"):
        st.html(f'<div class="terminal-brand"><img width="30" height="30" src="data:image/png;base64,{ant}" alt="">'
                '<span>Myrmeon</span></div>')
        with st.container(key="terminal-navigation", horizontal=True, gap=None, vertical_alignment="center"):
            for name, label in PAGES.items():
                with st.container(key=f"nav-{name}" + ("-active" if name == page else ""), width="content"):
                    st.button(t(*label), key=f"terminal-page-{name}", on_click=go_to, args=(name,))
        with st.container(key="terminal-actions", horizontal=True, gap="xsmall", vertical_alignment="center", width="content"):
            logged_in = bool(st.session_state.get("viewer-auth"))
            st.segmented_control("语言 / Language", ("中文", "English"),
                default=st.session_state["workbench-language"], key="workbench-language-switch",
                on_change=set_workbench_language, label_visibility="collapsed", width="content",
                required=True)
            refresh = st.button(tr("刷新"), icon=":material/sync:", key="workbench-refresh", width=40,
                                help=tr("刷新当前页面"))
            if logged_in:
                st.button(tr("锁定工作台"), icon=":material/lock:", key="workbench-lock", width=40,
                          help=tr("锁定工作台"), on_click=sign_out)
    if not unlock():
        return
    with st.container(key=f"terminal-{page}"):
        if page == "trading":
            trading_page(refresh)
        elif page == "capture":
            from market_capture_panel import render_market_capture
            render_market_capture()
        elif page == "strategies":
            strategies_page(refresh)
        elif page == "research":
            from research_panel import render_research
            render_research(run_catalog(refresh), datasets_page, go_to, status_text, market_text, refresh)
        elif page == "portfolio":
            portfolio_page(refresh)
        elif page == "agents":
            from observatory_panel import agents_page
            agents_page(run_catalog(refresh), creator, available_attribution, status_text, mode_text)
        else:
            from observatory_panel import settings_page
            settings_page(status_text, mode_text)


if __name__ == "__main__":
    main()
