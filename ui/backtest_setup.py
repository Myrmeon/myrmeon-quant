"""User-driven Backtest setup. No credentials, grants or operator files are edited."""
from __future__ import annotations

import base64
import json
from uuid import uuid4

import streamlit as st

import backtest_client as client
from workbench_common import selection, t
from workspace_panel import mapping

MAX_UPLOAD = 512 * 1024


def invalidate_catalog():
    for key in ("research-data-catalog", "product-run-catalog"):
        st.session_state.pop(key, None)


def accepted(report, go_to):
    import re
    task = mapping(report.get("task"))
    identity = task.get("task_id")
    if not isinstance(identity, str) or not re.fullmatch(r"task-[0-9a-f]{24}", identity):
        raise client.BacktestError("MCP_REPLY_INVALID")
    st.session_state.pop("backtest:submit", None)
    invalidate_catalog()
    st.session_state["research-composer-open"] = False
    go_to("research", identity)
    st.rerun()


def submit_run(arguments, go_to, report_error):
    st.session_state.pop("backtest:last-rejection", None)
    command = f"ui-replay-{uuid4().hex}"
    st.session_state["backtest:submit"] = command
    try:
        accepted(client.submit({**arguments, "command_id": command}), go_to)
    except client.BacktestError as error:
        if error.code not in ("RESEARCH_TIMEOUT", "RESEARCH_UNAVAILABLE", "MCP_REPLY_INVALID", "UNSAFE_RETRY_REFUSED",
                              "BACKTEST_SERVICE_UNAVAILABLE"):
            st.session_state.pop("backtest:submit", None)
        report_error(error)
        if "backtest:submit" in st.session_state:
            st.warning(t("提交状态未知，自动核实原请求；不会重复提交。", "Submission is uncertain. Checking the original request automatically; not resubmitting."))
            # Mount the receipt polling fragment immediately, without another user action.
            st.rerun()


def rejected_receipt(result, command):
    receipt = mapping(result.get("backtest_receipt"))
    if (receipt.get("tool") == "submit_backtest" and receipt.get("command_id") == command
            and receipt.get("ok") is False and not receipt.get("task_id")
            and receipt.get("rejected_before_task") is True
            and receipt.get("effect_state") in ("VALIDATION_REJECTED", "VALIDATION_UNAVAILABLE", "SERVICE_UNAVAILABLE")):
        return {"command_id": command, "error": str(receipt.get("error") or receipt["effect_state"]),
                "detail": str(receipt.get("detail") or "")[:500]}
    return None


@st.fragment(run_every="4s")
def pending_receipt(go_to, report_error):
    command = st.session_state.get("backtest:submit")
    if not command:
        return
    st.info(t("正在核实原提交，避免产生重复回测。", "Checking the original submission to avoid duplicate runs."))
    st.code(command, language=None)
    try:
        result = client.request("get_local_activity", {"command_id": command}, timeout=12)
        task = next((row for row in result.get("tasks", []) if row.get("task_type") == "BACKTEST"), None)
        if task:
            accepted({"task": task}, go_to)
        rejection = rejected_receipt(result, command)
        if rejection:
            st.session_state["backtest:last-rejection"] = rejection
            st.session_state.pop("backtest:submit", None)
            st.rerun()
        st.caption(t("尚无可见任务。保留此命令 ID；请勿另行重复运行。", "No visible task yet. Keep this command ID; do not submit a duplicate."))
    except client.BacktestError as error:
        report_error(error)


def _changed():
    invalidate_catalog()
    st.rerun()


def _json_object(text):
    value = json.loads(text)
    if not isinstance(value, dict):
        raise ValueError("Expected a JSON object")
    return value


def dataset_editor(report_error):
    with st.expander(t("1 · 登记数据集", "1 · Register a dataset")):
        st.caption(t("上传副本保存到当前研究主体；不读取任意服务端路径、不替换现有数据。大文件请由操作者登记后在目录中选择。",
                     "Uploads are copied into this research principal's state. No arbitrary server paths or existing data are read/replaced. For large files, select an operator-registered dataset."))
        with st.form("research-register-dataset"):
            identity = st.text_input(t("新数据集 ID", "New dataset ID"), value="my-book-v1", key="dataset-draft-id")
            file = st.file_uploader(t("历史文件（最多 512 KiB）", "History file (up to 512 KiB)"), type=["jsonl", "json", "parquet", "zip"], key="dataset-draft-upload")
            format_name = st.selectbox(t("数据格式", "Data format"), ["SYNTHETIC_SPOT_BOOK_JSONL", "SYNTHETIC_SPOT_OBSERVATION_JSONL",
                "NORMALIZED_MARKET_EVENT_JSONL", "NORMALIZED_MARKET_EVENT_PARQUET", "BINANCE_TRADES_ZIP", "BINANCE_AGG_TRADES_ZIP"], key="dataset-draft-format")
            provenance = st.text_input(t("来源说明（合成输入必须明示）", "Provenance (label synthetic inputs explicitly)"), value="USER_PROVIDED", key="dataset-draft-provenance")
            rules = st.text_input(t("数据规则版本", "Data rules version"), value="operator-declared/1", key="dataset-draft-rules")
            source = st.text_area(t("源绑定 JSON（与实际文件一致）", "Source binding JSON (must match the file)"), height=250,
                value=json.dumps({"schema": "myrmeon-source-binding/1", "alias": "book", "venue": "sim", "product": "SPOT",
                    "instrument": "BTCUSDT", "channel": "BOOK_SNAPSHOT", "schema_version": "synthetic-spot/1",
                    "required_fields": ["best_bid", "best_ask"], "required_depth": 1, "freshness_ns": 0,
                    "authorized_scope": "data:controlled:read"}, indent=2), key="dataset-draft-binding")
            pressed = st.form_submit_button(t("校验并登记数据", "Validate and register data"))
        if pressed:
            try:
                if file is None or not 0 < file.size <= MAX_UPLOAD:
                    raise ValueError("Upload a file containing 1–524288 bytes")
                client.request("register_backtest_dataset", {"dataset_id": identity.strip(), "binding": _json_object(source),
                    "format": format_name, "provenance": provenance.strip(), "rules_version": rules.strip(),
                    "content_base64": base64.b64encode(file.getvalue()).decode()}, timeout=120)
            except (ValueError, TypeError) as error:
                st.warning(str(error))
            except client.BacktestError as error:
                report_error(error)
            else:
                _changed()


def strategy_editor(data, report_error):
    with st.expander(t("2 · 登记自定义策略", "2 · Compose a custom strategy")):
        choices = {row["dataset_id"]: row for row in data.get("datasets", [])}
        if not choices:
            st.info(t("先选择或登记一个数据集，以其真实源绑定开始编写策略。", "Select or register a dataset first to start from its actual source binding."))
            return
        dataset = selection(st.selectbox, t("策略输入模板", "Strategy input template"), choices, key="compose-dataset")
        binding = choices[dataset]["binding"]
        st.caption(t("填写策略名称与版本，编辑规则；示例规则不下单。可在 JSON 内添加多个已登记源和计算组件。原生校验成功后才进入策略目录。",
                     "Name and version the strategy, then edit its rules. The template places no orders. Add registered sources and components in JSON; only native-validated compositions enter the catalog."))
        if st.button(t("查看策略语言与组件规则", "View strategy language and component rules"), key="compose-language"):
            try:
                st.json(client.request("get_strategy_language"))
            except client.BacktestError as error:
                report_error(error)
        template = {"strategy_id": "my-strategy", "strategy_version": "v1",
            "execution_scope": {key: binding[key] for key in ("venue", "product", "instrument")},
            "source_bindings": [binding], "component_plan": {"plan_id": "raw-only", "instances": [], "edges": [], "max_nodes": 8, "max_depth": 4},
            "decision_triggers": [binding["channel"]], "order_deadline_ns": 2_000_000_000,
            "program": {"schema": "myrmeon-strategy-ir/1", "rules": [{"id": "observe", "when": {"kind": "ALWAYS"}, "action": {"kind": "NO_ORDER"}}]}}
        with st.form("research-compose:" + dataset):
            text = st.text_area(t("策略定义 JSON", "Strategy definition JSON"), value=json.dumps(template, indent=2), height=360, key="strategy-draft:" + dataset)
            pressed = st.form_submit_button(t("原生校验并保存策略", "Validate natively and save strategy"))
        if pressed:
            try:
                result = client.request("compose_strategy", _json_object(text), timeout=120)
                if result.get("ok") is not True:
                    raise client.BacktestError("VALIDATION_FAILED", json.dumps(result.get("errors", result))[:500])
            except (ValueError, TypeError) as error:
                st.warning(str(error))
            except client.BacktestError as error:
                report_error(error)
            else:
                _changed()


def target_editor(data, report_error):
    with st.expander(t("3 · 登记模拟目标", "3 · Register a simulation target")):
        st.caption(t("此编辑器只建立隔离 SPOT 回测目标，不连接账户、不授予发送权限。其他产品请选用操作者登记的目标。",
                     "This editor creates isolated SPOT Backtest targets only; no account connection or sending authority. Select operator-registered targets for other products."))
        with st.form("research-register-target"):
            identity = st.text_input(t("新目标 ID", "New target ID"), value="my-spot-v1", key="target-draft-id")
            venue = st.text_input(t("场所（须与策略一致）", "Venue (must match strategy)"), value="sim", key="target-draft-venue")
            instrument = st.text_input(t("标的", "Instrument"), value="BTCUSDT", key="target-draft-instrument")
            a, b = st.columns(2)
            base = a.text_input(t("基础资产", "Base asset"), value="BTC", key="target-draft-base")
            quote = b.text_input(t("报价资产", "Quote asset"), value="USDT", key="target-draft-quote")
            capital = st.text_input(t("模拟资本上限", "Simulated capital cap"), value="500", key="target-draft-capital")
            fee = st.number_input(t("吃单费率（基点）", "Taker fee (bps)"), min_value=0, max_value=10000, value=10, step=1, key="target-draft-fee")
            delay = st.number_input(t("订单到达延迟（纳秒）", "Order arrival delay (ns)"), min_value=0, value=2000000, step=1000, key="target-draft-delay")
            visibility = st.number_input(t("成交回报延迟（纳秒）", "Fill visibility delay (ns)"), min_value=0, value=1000000, step=1000, key="target-draft-visibility")
            pressed = st.form_submit_button(t("登记模拟目标", "Register simulation target"))
        if pressed:
            try:
                client.request("register_backtest_target", {"target_id": identity.strip(),
                    "execution_scope": {"venue": venue.strip(), "product": "SPOT", "instrument": instrument.strip()},
                    "base": base.strip(), "quote": quote.strip(), "capital": capital.strip(), "fee_bps": fee,
                    "send_delay_ns": delay, "fill_visibility_ns": visibility})
            except client.BacktestError as error:
                report_error(error)
            else:
                _changed()


def setup(catalog, data, go_to, report_error):
    """Return True to render the existing custom selection/submission form."""
    rejected = st.session_state.get("backtest:last-rejection")
    if rejected:
        report_error(client.BacktestError(rejected["error"], rejected["detail"]))
        st.caption(t("原提交已明确拒绝，未创建任务：", "Original submission was explicitly rejected before task creation: ") + rejected["command_id"])
    if st.session_state.get("backtest:submit"):
        pending_receipt(go_to, report_error)
        return False
    # Mode values are stable internal IDs, never translated display strings.
    mode_key = "backtest-setup-mode"
    old_mode = st.session_state.get(mode_key)
    if old_mode in ("自定义回测", "Custom backtest"):
        st.session_state[mode_key] = "custom"
    elif old_mode in ("包内合成示例", "Packaged synthetic example"):
        st.session_state[mode_key] = "example"
    mode = st.radio(t("回测方式", "Backtest setup"), ("example", "custom"), horizontal=True, key=mode_key,
        format_func=lambda value: t("包内合成示例", "Packaged synthetic example") if value == "example" else t("自定义回测", "Custom backtest"))
    if mode == "example":
        st.info(t("本机合成 BTC/USDT 盘口示例：500 USDT 模拟资本、零费用、零撮合延迟；买入后平仓。不是历史市场证据，不使用真实资金。",
                  "Local synthetic BTC/USDT book example: 500 simulated USDT, zero fees and match delay; opens then closes a position. Not historical market evidence; no real funds."))
        st.caption(t("v2：独立盘口 + 144 条标准化逐笔，每 5 秒一条；12 个 UTC 分钟桶，实际观测 11 分 55 秒。K 线来自逐笔输入，不从两笔模拟成交生成。首尾桶均标示部分覆盖。",
                     "v2: independent book + 144 normalized individual trades, every 5 s across 12 UTC minute buckets (11 min 55 s observed). Candles use trade inputs, not the two simulated fills. Both edge buckets show partial coverage."))
        st.caption(t("点击将登记示例输入并提交后台回测；需要当前主体已有 research + data 授权，不会创建或扩大授权。",
                     "Click to register the example inputs and submit a background replay. Existing research + data authority is required; no grant is created or widened."))
        if st.button(t("一键运行合成示例", "Run synthetic example"), type="primary", key="run-packaged-example"):
            try:
                with st.spinner(t("正在准备合成输入并进行原生校验", "Preparing synthetic inputs and validating natively")):
                    prepared = client.request("prepare_backtest_example", timeout=120)
                invalidate_catalog()
                submit_run(prepared["submit"], go_to, report_error)
            except client.BacktestError as error:
                report_error(error)
        return False
    st.caption(t("依次选择或登记数据集、策略和模拟目标，再核对时间与资本。已有登记不会被覆盖。",
                 "Select or register data, a strategy and a simulation target, then review the window and capital. Existing registrations are never overwritten."))
    dataset_editor(report_error)
    strategy_editor(data, report_error)
    target_editor(data, report_error)
    if not catalog.versions:
        st.info(t("还没有已校验策略，请完成第 2 步。", "No validated strategy yet; complete step 2."))
        return False
    if not data.get("targets"):
        st.info(t("还没有模拟目标，请完成第 3 步。", "No simulation target yet; complete step 3."))
        return False
    return True
