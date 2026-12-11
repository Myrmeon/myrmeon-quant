"""Research workflows through the authenticated local MCP facade."""
from __future__ import annotations

from datetime import datetime, timezone
from decimal import Decimal
from hashlib import sha256
import re
import json

import altair as alt
import streamlit as st

import backtest_client as client
from backtest_panel import run_result
from backtest_setup import setup, submit_run
from localization import tr
from workbench_common import read_table, selection, t, time_ns
from workspace_panel import mapping, objects, research_enabled

SOURCE_IDENTITY = ("venue", "product", "instrument", "channel", "schema_version", "authorized_scope")
TASK_ID = re.compile(r"task-[0-9a-f]{24}\Z")
LOCAL = frozenset(("LOCAL_AVAILABLE", "CACHE_PRESENT"))


def report_error(error: client.BacktestError) -> None:
    messages = {
        "PERMISSION_DENIED": ("缺少有效 research + data 授权。请由操作者通过受支持的授权配置授予研究权限；本页面不会代签或扩大权限。", "An active research + data grant is required. Ask the operator to configure research authority through the supported setup; this page never issues or widens grants."),
        "GRANTS_STORE_MISSING": ("尚未配置操作者研究授权；需要 research + data。", "Operator research authorization is not configured; research + data is required."),
        "DATASET_UNREADABLE": ("所选数据集不可读取。", "A selected dataset could not be read."),
        "DATASET_DOWNLOAD_UNAVAILABLE": ("登记的下载源暂不可用。", "The registered download source is unavailable."),
        "BACKTEST_INPUT_CHANGED": ("数据身份已变化。刷新后检查覆盖范围。", "Input identity changed. Refresh and check coverage."),
        "BACKTEST_RESULT_UNAVAILABLE": ("该回测没有完整结果。", "This backtest has no complete result."),
        "VALIDATION_FAILED": ("策略版本未通过原生校验。", "Native validation rejected this strategy version."),
        "RESEARCH_TIMEOUT": ("本机研究服务响应超时。", "The local research service timed out."),
        "RESULT_NOT_READY": ("结果尚不可读。", "The result is not ready to read."),
    }
    message = messages.get(error.code, ("本机研究操作未返回可确认结果。", "The local research operation did not return a confirmed result."))
    st.warning(t(*message))
    if error.code:
        with st.expander(tr("诊断详情")):
            st.code(error.code + ("\n" + error.detail if error.detail else ""), language=None)


def research_data(refresh):
    key = "research-data-catalog"
    if refresh:
        st.session_state.pop(key, None)
    if key not in st.session_state:
        try:
            st.session_state[key] = client.request("list_datasets")
        except client.BacktestError as error:
            report_error(error)
            return {}
    return st.session_state[key]


def parse_time(text):
    value = text.strip()
    if value.isascii() and value.isdigit() and 17 <= len(value) <= 19:
        return int(value)
    date = datetime.fromisoformat(value.replace("Z", "+00:00"))
    if date.tzinfo is None:
        raise ValueError("zone required")
    delta = date.astimezone(timezone.utc) - datetime(1970, 1, 1, tzinfo=timezone.utc)
    return (delta.days * 86_400 + delta.seconds) * 1_000_000_000 + delta.microseconds * 1000


def iso_time(value):
    return str(value) if type(value) is int else ""


def availability(code):
    return t(*{
        "LOCAL_AVAILABLE": ("本机可用", "Available locally"),
        "CACHE_PRESENT": ("已缓存", "Cached"),
        "DOWNLOAD_AVAILABLE": ("可获取", "Download available"),
        "MISSING": ("缺失", "Missing"),
    }.get(code, ("未知", "Unknown")))


def compatible_datasets(binding, datasets):
    return [row for row in datasets if all(mapping(row.get("binding")).get(key) == binding.get(key) for key in SOURCE_IDENTITY)]


def new_backtest(catalog, data, go_to):
    if not setup(catalog, data, go_to, report_error):
        return
    versions = {row["strategy_ref"]: row for row in catalog.versions}
    ref = selection(st.selectbox, tr("策略版本"), versions, key="research-new-version",
                    format_func=lambda key: f"{versions[key]['strategy_id']} · {versions[key]['strategy_version']} · {key[:8]}")
    version = versions[ref]
    targets = {row["target_id"]: row for row in data["targets"] if row.get("execution_scope") == version.get("execution_scope")}
    if not targets:
        st.caption(t("此版本没有已登记的模拟场所。", "This version has no registered simulation target."))
        return
    target_id = selection(st.selectbox, t("模拟场所", "Simulation target"), targets, key=f"research-target:{ref}")
    target = targets[target_id]
    chosen = {}
    for binding in version.get("source_bindings", []):
        alias = binding["alias"]
        matches = compatible_datasets(binding, data.get("datasets", []))
        choices = {row["dataset_id"]: row for row in matches if row.get("availability") in LOCAL | {"DOWNLOAD_AVAILABLE"}}
        if not choices:
            st.warning(t(f"缺少本机输入 {alias}（{binding.get('channel')}）。在历史数据中检查可用来源。",
                         f"Local input {alias} ({binding.get('channel')}) is missing. Check available sources under Historical data."))
            return
        chosen[alias] = selection(st.selectbox, f"{alias} / {binding['channel']}", choices, key=f"research-input:{ref}:{alias}",
                                  format_func=lambda key: choices[key].get("label") or key)
    if not chosen:
        st.caption(t("此版本没有可查询的输入声明。", "This version has no queryable input declaration."))
        return
    matching = next((r for r in catalog.tasks.values() if r.get("research_window") and
                    (r.get("manifest_digest"), r.get("strategy_id")) == (version.get("manifest_digest"), version["strategy_id"])), {})
    previous = mapping(matching.get("research_window"))
    window_key = f"backtest-window:{ref}:{target_id}"
    if st.button(t("填入所选数据的共同区间", "Use selected data's common window"), key=window_key):
        try:
            quality = [mapping(client.request("get_dataset_quality", {"dataset_id": dataset}).get("quality"))
                       for dataset in chosen.values()]
            first = [row.get("first_available_at_ns") for row in quality]
            last = [row.get("last_available_at_ns") for row in quality]
            if not all(type(value) is int for value in first + last) or max(first) > min(last):
                raise client.BacktestError("DATASET_WINDOW_UNAVAILABLE")
            st.session_state[window_key + ":start"] = str(max(first))
            st.session_state[window_key + ":end"] = str(min(last))
        except client.BacktestError as error:
            report_error(error)
    with st.form(key=f"backtest-form:{ref}:{target_id}"):
        a, b, c = st.columns(3, gap="small")
        start = a.text_input(t("开始（UTC 或纳秒）", "Start (UTC or ns)"), value=iso_time(previous.get("start_ns")), key=window_key + ":start")
        end = b.text_input(t("结束（UTC 或纳秒）", "End (UTC or ns)"), value=iso_time(previous.get("end_ns")), key=window_key + ":end")
        amount = c.text_input(t("初始模拟资本", "Initial simulated capital") + f" ({target['quote']})", value=target["default_capital"], key=window_key + ":capital")
        st.caption(t("回测使用每个声明频道的已登记历史，以及模拟场所既有的撮合和费用规则。",
                     "The replay uses registered history for every declared channel and the target's existing match and fee rules."))
        if not st.form_submit_button(t("运行回测", "Run backtest"), type="primary"):
            return
    try:
        start_ns, end_ns = parse_time(start), parse_time(end)
        if start_ns < 0 or end_ns < start_ns or end_ns >= 2**63:
            raise ValueError("invalid time order")
        amount = amount.strip()
        if not re.fullmatch(r"[0-9]{1,18}(?:\.[0-9]{1,8})?", amount) or not 0 < Decimal(amount) <= Decimal(target["capital_cap"]):
            raise ValueError("invalid capital")
    except (ValueError, OverflowError):
        st.warning(t("核对起止时间、UTC 时区和模拟资本上限。",
                     "Check the start and end, UTC offset, and capital against the target's cap."))
        return
    with st.spinner(t("正在校验历史并提交研究任务", "Validating history and submitting the research task")):
        submit_run({
            "strategy_ref": ref, "target_id": target_id,
            "datasets": [{"alias": alias, "dataset_id": dataset} for alias, dataset in chosen.items()],
            "window": {"start_ns": start_ns, "end_ns": end_ns}, "initial_capital": amount,
        }, go_to, report_error)



def selected_backtests(catalog, go_to, status_text, market_text, refresh):
    left, right = st.columns([.82, 1.75], gap="medium")
    user_id = st.query_params.get("run")
    view = next(iter(catalog.tasks), None)
    with left:
        search = st.text_input(t("搜索回测", "Search backtests"), key="research-task-search").strip().casefold()
        tasks = [row for row in catalog.tasks.values()
                 if not search or any(search in str(row.get(name) or "").casefold() for name in
                                      ("task_id", "strategy_id", "strategy_version"))]
        if tasks:
            ids = tuple(task["task_id"] for task in tasks)
            table_key = ("research-rows-" + sha256("".join(ids).encode()).hexdigest()[:12]
                         + "-" + str(st.session_state.get("research-table-epoch", 0)))
            cell = st.dataframe([
                {t("运行", "Run"): row["task_id"][-8:],
                 t("版本", "Version"): row.get("strategy_version") or "—",
                 t("状态", "Status"): status_text(row["state"]),
                 t("日期 (UTC)", "Date (UTC)"): time_ns(row.get("created_at_ns"))[:10]}
                for row in tasks], on_select="rerun", selection_mode="single-row",
                hide_index=True, height=min(380, 36 + len(tasks) * 35), key=table_key)
            indices = cell.selection.rows
            view = ids[indices[0]] if indices else ids[0]
        else:
            st.caption(t("当前没有匹配的回测。", "No backtests match the current search."))
        with st.expander(t("按编号打开", "Open by ID")):
            with st.form("research-open-task"):
                exact = st.text_input(t("回测编号", "Backtest ID"), key="research-open-task-id")
                if st.form_submit_button(t("打开回测", "Open backtest")):
                    if TASK_ID.fullmatch(exact.strip()):
                        go_to("research", exact.strip())
                        st.rerun()
                    st.warning(t("请输入完整的回测编号。", "Enter the complete backtest ID."))
    if user_id and TASK_ID.fullmatch(user_id):
        requested = st.session_state.get("research-link-applied")
        if requested != user_id:
            st.session_state["research-link-applied"] = user_id
            st.session_state["research-link-manual"] = user_id
    remembered = st.session_state.get("research-link-manual")
    if tasks and indices and st.session_state.get("research-table-selection") != view:
        st.session_state["research-table-selection"] = view
        st.session_state["research-link-manual"] = view
        st.session_state["research-link-applied"] = view
        remembered = view
    selected = remembered or view
    if not selected:
        return
    st.session_state["active-run"] = selected
    st.session_state["last-query-run"] = selected
    if st.query_params.get("run") != selected:
        st.query_params["run"] = selected
    task = catalog.tasks.get(selected)
    with right:
        if task is None:
            try:
                task = client.get_task(selected)
            except client.BacktestError as error:
                report_error(error)
                return
            if task.get("task_type") != "BACKTEST":
                st.warning(t("此记录属于其他任务类型。", "This record is a different task type."))
                return
        scope = mapping(task.get("execution_scope"))
        st.subheader(" · ".join(str(value) for value in (task.get("strategy_id"), task.get("strategy_version")) if value)
                     or task["task_id"], anchor=False)
        st.caption(" · ".join((t("回测", "Backtest"),
            market_text(tuple(scope.get(k) for k in ("venue", "product", "instrument"))), task["task_id"][-8:])))
        st.button(t("在交易台查看成交", "View fills in Trading"), key="research-to-trading",
                  on_click=go_to, args=("trading", task["task_id"]))
        st.button(t("在策略中心查看", "View in Strategies"), key="research-to-strategies",
                  on_click=go_to, args=("strategies", task["task_id"]))
        run_result(task, refresh=refresh, view="research")


def comparison_page(catalog):
    done = {row["task_id"]: row for row in catalog.tasks.values() if row.get("state") == "SUCCEEDED"}
    if len(done) < 2:
        st.caption(t("至少需要两次已完成的回测。", "At least two completed backtests are required."))
        return
    chosen = st.multiselect(t("选择回测", "Select backtests"), list(done), max_selections=4,
                           format_func=lambda key: f"{done[key].get('strategy_id')} · {done[key].get('strategy_version')} · {key[-8:]}",
                           key="research-compare-selected")
    if len(chosen) < 2:
        return
    shelf = "research-comparison"
    if st.button(t("比较回测", "Compare runs"), type="primary", key="research-compare-run"):
        try:
            with st.spinner(t("正在读取已完成的报告", "Reading completed reports")):
                st.session_state[shelf] = (tuple(chosen), [client.comparison(key) for key in chosen])
        except client.BacktestError as error:
            report_error(error)
            return
    cached = st.session_state.get(shelf)
    if not cached or cached[0] != tuple(chosen):
        return
    comparisons = cached[1]
    signatures = set()
    missing_basis = False
    rows, series = [], []
    for task, data in comparisons:
        summary, window = mapping(data.get("equity_summary")), mapping(task.get("research_window"))
        inputs = objects(mapping(data.get("input")).get("datasets"))
        if not inputs:
            inputs = objects(mapping(data.get("data_quality")).get("sources"))
        def source_identity(row):
            pinned = str(row.get("path", "")).replace(chr(92), "/").rsplit("/", 1)[-1]
            digest = row.get("input_sha256") or row.get("sha256") or (pinned.partition(".")[0] if re.fullmatch(r"[0-9a-f]{64}\..+", pinned) else None)
            return (str(row.get("alias") or ""), str(digest or ""))
        source_ids = tuple(sorted(source_identity(row) for row in inputs))
        missing_basis |= not source_ids or any(not digest for _, digest in source_ids)
        signatures.add((tuple(sorted(window.items())), task.get("initial_capital"), task.get("manifest_digest"),
                        summary.get("quote_asset"), summary.get("valuation"), source_ids, task.get("preset_id"),
                        json.dumps(data.get("simulation_assumptions"),sort_keys=True), data.get("liquidity_model"),
                        tuple(mapping(data.get("effective_configuration")).get(k) for k in ("send_delay_ns","fill_visibility_ns"))))
        label = f"{task.get('strategy_version') or '—'} / {task['task_id'][-8:]}"
        pct = lambda value: None if value is None else f"{Decimal(value) * 100:.4f}%"
        rows.append((label, time_ns(window.get("start_ns")), time_ns(window.get("end_ns")), task.get("initial_capital"),
                     task.get("quote_asset"), pct(summary.get("return_fraction")), pct(summary.get("max_drawdown_fraction")),
                     data.get("fills"), summary.get("valuation")))
        opening = summary.get("opening_equity")
        if opening and Decimal(opening) > 0:
            for idx, point in enumerate(objects(data.get("equity_curve"))):
                amount = point.get("equity")
                series.append({"run": label, "observation": idx,
                               "equity": float(Decimal(amount) / Decimal(opening) * 100) if amount is not None else None})
    read_table((t("版本 / 运行", "Version / Run"), t("开始", "Start"), t("结束", "End"),
                t("初始资本", "Initial capital"), t("币种", "Asset"), t("净收益", "Net return"),
                t("最大回撤", "Max drawdown"), tr("成交"), t("估值口径", "Valuation")), rows)
    if len(signatures) != 1 or missing_basis:
        st.warning(t("两份报告的实验条件不同或未能完整核对。请结合各自条件解读。",
                     "Experiment conditions differ or could not be fully verified. Interpret each report in context."))
    if series:
        st.altair_chart(alt.Chart(alt.Data(values=series)).mark_line(invalid="break-paths-show-domains").encode(
            x=alt.X("observation:Q", title=t("估值观察顺序", "Valuation observation")),
            y=alt.Y("equity:Q", title=t("归一权益（起点 100）", "Normalized equity (start 100)"), scale=alt.Scale(zero=False)),
            color=alt.Color("run:N", title=t("回测", "Run"), scale=alt.Scale(range=["#f6aa36", "#64c9ef", "#b9a2fc", "#61d4a8"])),
            strokeDash=alt.StrokeDash("run:N", legend=None),
            tooltip=[alt.Tooltip("run:N", title=t("回测", "Run")),
                     alt.Tooltip("equity:Q", title=t("归一权益", "Normalized equity"), format=".4f")],
        ).properties(height=300), width="stretch")


def render_research(catalog, history, go_to, status_text, market_text, refresh):
    st.title(t("研究", "Research"), anchor=False)
    if not research_enabled():
        st.info(tr("尚未为工作台配置 MCP 研究主体和授权。"))
        return
    sections = (("回测记录", "Backtests"), ("对比", "Compare"), ("历史数据", "Historical data"))
    if st.session_state.get("pending-scope") == "research":
        st.session_state.pop("pending-scope", None)
        st.session_state["selection:research-section"] = sections[0]
    controls, action = st.columns([4, 1], vertical_alignment="center")
    chosen = selection(controls.segmented_control, t("研究视图", "Research section"), sections,
                       key="research-section", format_func=lambda row: t(*row), label_visibility="collapsed") or sections[0]
    opened = st.session_state.get("research-composer-open", False)
    def toggle_setup():
        st.session_state["research-composer-open"] = not opened
        if not opened:
            st.session_state["selection:research-section"] = sections[0]
    action.button(t("关闭新建回测", "Close setup") if opened else t("新建回测", "New backtest"),
                  on_click=toggle_setup, type="secondary" if opened else "primary", key="research-create")
    if not catalog.versions and not catalog.rows and not opened:
        data = research_data(refresh)
        if "datasets" in data and "targets" in data and not data["datasets"] and not data["targets"]:
            with st.container(border=True, key="research-first-project"):
                st.subheader(t("开始第一次研究", "Start your first research project"), anchor=False)
                st.write(t("当前项目没有策略、数据集、目标或运行。可从明确标注的包内合成示例开始，或上传自己的输入；不会创建交易权限。",
                           "This project has no strategies, datasets, targets or runs. Start with the labeled packaged synthetic example or upload your own inputs; no trading authority is created."))
                st.button(t("开始新建回测", "Create your first backtest"), key="research-first-create", type="primary", on_click=toggle_setup)
    if chosen[1] == "Historical data":
        history(research_data(refresh))
    elif chosen[1] == "Compare":
        comparison_page(catalog)
    else:
        if opened:
            new_backtest(catalog, research_data(refresh), go_to)
        selected_backtests(catalog, go_to, status_text, market_text, refresh)
