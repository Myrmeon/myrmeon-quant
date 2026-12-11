"""Independent Streamlit capture page. Import and call render_market_capture()."""
from pathlib import Path

import streamlit as st

from market_capture import CaptureError, discover, history_cache_key, read_history
from candles import CHART_INTERVALS, TRADE_CHANNELS
from trade_workbench import WorkbenchMarket, render_trade_workbench
from workbench_common import selection, t, time_ns


LABELS = {
    "STARTING": ("正在启动", "Starting"),
    "COLLECTING": ("正在采集", "Collecting"),
    "INTERRUPTED": ("断流（原生质量事件）", "Interrupted (native gap)"),
    "STALE": ("断流 / 无新行情（尚未确认结束）", "No market progress (termination unconfirmed)"),
    "FINALIZING": ("采集已停止，正在校验归档", "Finalizing and verifying archive"),
    "ENDED": ("已结束", "Ended"),
    "FAILED": ("已结束（失败）", "Ended with failure"),
    "UNKNOWN": ("状态未确认", "State unconfirmed"),
}


def _history(capture) -> None:
    st.subheader(t("该次采集历史", "History of this capture"))
    st.caption(f"{capture.id} · {capture.data.get('venue')} · {capture.data.get('instrument')}")
    prefix = f"capture-history:{capture.key}"
    trade_channels = tuple(kind for kind in TRADE_CHANNELS if capture.channels.get(kind, 0))
    with st.container(key="capture-history-controls"):
        source, interval = st.columns((1.4, 2), gap="small")
        chart_channel = selection(source.selectbox, "图表频道 / Chart channel", trade_channels, key=prefix + ":channel",
            format_func=lambda kind: (t("逐笔成交", "Individual trades") if kind == "INDIVIDUAL_TRADE" else t("聚合/兼容成交", "Aggregate/legacy trades")) + " · " + kind) if trade_channels else None
        step_name = selection(interval.selectbox, "K 线周期 / Candle interval", ("auto", *CHART_INTERVALS), key=prefix + ":step",
                              format_func=lambda name: t("自动（按源时间）", "Auto (source time)") if name == "auto" else name)
        step = CHART_INTERVALS.get(step_name)
    with st.expander(t("源时间窗口与可见性", "Source-time window and visibility")):
        st.caption(t("起止按 occurred_at_ns（UTC）过滤；as-of 单独限制 available_at_ns。不用接收时间替代缺失源时间。留空为本次采集全部观察，as-of 默认为原生结束时刻。",
                     "Start/end filter occurred_at_ns (UTC); as-of independently bounds available_at_ns. Receipt time never replaces missing source time. Blank bounds use all observations; default as-of is native end time."))
        with st.form(prefix + ":window-form"):
            start = st.text_input(t("源时间开始（UTC 或纳秒）", "Source start (UTC or ns)"), key=prefix + ":start")
            end = st.text_input(t("源时间结束（UTC 或纳秒）", "Source end (UTC or ns)"), key=prefix + ":end")
            asof = st.text_input(t("可见性截止（UTC 或纳秒）", "Visibility as-of (UTC or ns)"), key=prefix + ":asof")
            apply = st.form_submit_button(t("应用时间窗口", "Apply time window"), key=prefix + ":apply")
        if apply:
            try:
                from research_panel import parse_time
                window = {key: parse_time(text) for key, text in (("start_ns", start), ("end_ns", end)) if text.strip()}
                cutoff = parse_time(asof) if asof.strip() else None
                if any(value < 0 for value in window.values()) or ("start_ns" in window and "end_ns" in window and window["start_ns"] > window["end_ns"]):
                    raise ValueError("invalid window")
                st.session_state[prefix + ":request"] = (window, cutoff)
            except (ValueError, OverflowError):
                st.warning(t("请核对 UTC 时区、源时间区间与可见性时刻。保留上次有效窗口。", "Check UTC offsets, source window and as-of. The last valid window is retained."))
    window, as_of = st.session_state.get(prefix + ":request", ({}, None))
    view = selection(st.segmented_control, "历史视图 / History view", ("candles", "records") if trade_channels else ("records",),
                     key=prefix + ":view", format_func=lambda name: t("K 线", "Candlesticks") if name == "candles" else t("记录", "Records"),
                     label_visibility="collapsed")
    try:
        args = {"chart_channel": chart_channel, "window": window, "step": step, "as_of_ns": as_of}
        cache_key = history_cache_key(capture, **args)
        cached = st.session_state.get("capture-history-cache")
        if not cached or cached[0] != cache_key:
            with st.spinner(t("正在回读并核对该次真实归档…", "Reading and verifying this archive…")):
                history = read_history(capture, **args)
            st.session_state["capture-history-cache"] = (cache_key, history)
        else:
            history = cached[1]
        st.success(t("已核对本次全档内容散列、会话、市场与原始序号。", "Verified the entire archive hash, session, market and raw sequence."))
        st.caption(t("记录最多预览前 200 条；K 线聚合本次选定窗口的全档逐笔，不是前 200 条。此归档不是已登记的回测数据集。",
                     "Records preview at most 200 rows. Candles aggregate all selected-window trades in the verified archive, not the first 200. This archive is not a registered backtest dataset."))
        projected = history["market_series"]
        if history.get("chart_error"):
            st.error(t("K 线不可用；归档记录仍可查看。", "Candles are unavailable; verified records remain accessible.") + " " + history["chart_error"])
        elif projected and projected.quality["status"] != "COMPLETE":
            st.warning(t("来源质量并非 COMPLETE；存储完整不代表行情连续。", "Source quality is not COMPLETE. Complete storage does not prove market continuity.") + " " + projected.quality["status"])
        if projected:
            observed = projected.window
            st.caption(t("真实源时间覆盖", "Observed source-time coverage") + f" · {time_ns(observed.get('observed_start_ns'))} — {time_ns(observed.get('observed_end_ns'))}")
            st.caption(t("首尾桶部分覆盖；空桶不补价、不补量，同时间戳无可信顺序时开/收未确认。", "Both edge buckets have partial coverage. Empty buckets are not filled; open/close order is unconfirmed without a trusted same-timestamp sequence."))
        if history.get("empty_reason") and not history.get("chart_error"):
            messages = {
                "NO_TRADE_CHANNEL": ("该归档没有逐笔/成交频道，可查看盘口或其他记录。", "No trade channel is present; book and other records remain available."),
                "MISSING_SOURCE_TIME": ("逐笔缺少源时间，不能用接收时间伪造 K 线。", "Trades lack source time; receipt time cannot manufacture candles."),
                "NO_VISIBLE_TRADES": ("所选 as-of 时刻尚不可见这些逐笔。", "No trades are visible at the selected as-of."),
            }
            st.info(t(*messages.get(history["empty_reason"], ("选定窗口没有可聚合逐笔；检查记录与质量。", "No aggregatable trades in this window; inspect records and quality."))))
        if view == "candles":
            binding = projected.source_ref.get("binding", {}) if projected else {}
            render_trade_workbench(key=f"capture-chart:{capture.key}:{chart_channel}",
                market=WorkbenchMarket(capture.data.get("venue", "—"), binding.get("product", "—"),
                    capture.data.get("instrument", "—"), "MARKET", capture.id),
                series=projected.series if projected else None, fills=(), market_only=True,
                quality=projected.quality if projected else {"status": "UNKNOWN"}, empty_reason=history.get("empty_reason"))
            st.caption(t("价格/数量单位：原生采集元数据未提供，未从标的名称推断。", "Price/quantity units: not supplied by native capture metadata; not inferred from the symbol."))
        else:
            rows = [{"raw_seq": row.get("raw_seq"), "channel": row.get("channel"),
                     "occurred_at": time_ns(row.get("occurred_at_ns")), "available_at": time_ns(row.get("available_at_ns")),
                     "occurrence": row.get("occurrence"), "source_sequence": row.get("source_sequence"),
                     "payload": row.get("payload", row.get("cut", row.get("detail"))), "continuity": row.get("continuity")} for row in history["rows"]]
            if rows:
                st.dataframe(rows, hide_index=True, width="stretch")
            else:
                st.info(t("该次归档没有可预览的标准化行情记录。", "This archive has no previewable normalized market records."))
        with st.expander(t("记录、绑定与质量（无论图表是否可用）", "Records, bindings and quality (also available without a chart)")):
            st.code(history["content_sha256"], language=None)
            st.write({"raw_session": history["raw_session"], "raw_records": history["records"], "channels": history["channels"]})
            st.json({"archive_and_feed": history["quality"], "series_quality": projected.quality if projected else None,
                     "counts": projected.counts if projected else None, "window": projected.window if projected else None,
                     "chart_error": history.get("chart_error"), "empty_reason": history.get("empty_reason")})
            st.json(history["bindings"])
            st.json(history["rows"])
    except (CaptureError, OSError) as error:
        st.error(t("归档核验失败，未发布已验证记录或图表。", "Archive verification failed; no verified records or chart were published.") + " " + str(error))
        with st.expander(t("原生清单质量（本次页面核验未通过）", "Native manifest quality (page verification failed)"), expanded=True):
            st.json({"archive": capture.data.get("archive"), "source_gaps": capture.data.get("source_gaps"),
                     "reconnects": capture.data.get("reconnects"), "error": capture.data.get("error")})


@st.fragment(run_every="4s")
def render_market_capture(roots: list[Path] | None = None) -> None:
    """Safe without strategies or service access; all polling is confined to this UI fragment."""
    st.header(t("行情采集", "Market capture"))
    st.caption(t("每 4 秒自动读取原生 Reader 状态；不依赖策略，不启动交易。",
                 "Native Reader observations refresh every 4 seconds, independently of strategies and trading."))
    captures, warnings = discover(roots)
    if warnings:
        with st.expander(t("部分采集来源不可用", "Some capture sources are unavailable")):
            for warning in warnings:
                st.warning(warning)
    if not captures:
        st.info(t("尚未发现采集。启动原生 Reader 后会自动出现，无需运行策略或手动刷新。",
                  "No captures found. A native Reader run appears automatically; no strategy or manual refresh is needed."))
        st.caption(t("来源：MYRMEON_UI_CAPTURE_ROOTS 指定的 raw 目录，未配置时使用外部数据根目录（有界扫描）。旧版 Reader 不提供运行中计数，请使用已重建版本。",
                     "Sources: raw directories in MYRMEON_UI_CAPTURE_ROOTS, otherwise a bounded scan of the external data root. Legacy Readers lack live counters; rebuild the Reader."))
        return
    for capture in captures[:100]:
        data, state = capture.data, capture.status()
        observation_key = f"capture-ui-silence-{capture.key}"
        if state == "STALE":
            st.session_state[observation_key] = True
        with st.container(border=True):
            st.subheader(f"{data.get('instrument', '—')} · {data.get('venue', '—')}")
            st.write(t(*LABELS[state]))
            st.caption(f"{capture.id} · {data.get('feed', '—')} · {t('开始', 'Started')}: {time_ns(data.get('started_at_ns'))}")
            trades, book, latest = st.columns(3)
            trades.metric(t("逐笔成交记录", "Individual trade records"), capture.individual_trades)
            book.metric(t("盘口记录", "Book records"), capture.book_records)
            latest.metric(t("最新行情时间 (UTC)", "Latest market time (UTC)"), time_ns(data.get("last_market_at_ns")))
            st.caption(t("计数为 Reader 实际接收的标准化记录，可能含重传；逐笔只计 INDIVIDUAL_TRADE，盘口只计 BOOK_SNAPSHOT / BOOK_DELTA，不含报价或聚合成交。",
                         "Counts are received normalized records, possibly including retransmissions. Individual trades exclude aggregate trades; book records exclude quotes."))
            st.caption(f"{t('聚合成交记录', 'Aggregate trade records')}: {capture.aggregate_trades} · "
                       f"{t('报价记录', 'Quote records')}: {capture.channels.get('QUOTE', 0)} · "
                       f"{t('原生缺口', 'Native gaps')}: {data.get('source_gaps', '—')} · "
                       f"{t('重连', 'Reconnects')}: {data.get('reconnects', '—')}")
            if data.get("mode") == "legacy":
                st.warning(t("历史夹具模式：CUT 不计入真实逐笔或盘口频道计数。", "Legacy fixture mode: CUT is not an individual trade or native book channel."))
            if state == "STALE":
                st.warning(t("超过 15 秒未收到行情。这是无进展观察，不是进程已正常结束的证明；强杀不会生成已验证历史按钮。",
                             "No market progress for 15 seconds. This does not prove a clean process exit; forced termination cannot produce verified history."))
            if st.session_state.get(observation_key) and state != "STALE":
                st.caption(t("本页面曾观察到超过 15 秒无行情进展；这是 UI 观察，不等同原生已确认的来源缺口。",
                             "This page previously observed over 15 seconds without market progress; this UI observation is not a native-confirmed source gap."))
            if data.get("source_gaps", 0):
                st.warning(t("该次采集存在来源缺口；归档完整仅证明收到的记录被完整保存，不代表行情连续。",
                             "Source gaps were observed. Archive integrity proves storage of received records, not continuous market coverage."))
            if data.get("error"):
                st.error(str(data["error"]))
            if capture.verified:
                st.success(t("该次归档已通过原生文件回读校验。", "Native file readback verified this archive."))
                if st.button(t("查看数据", "View data"), key=f"capture-open-{capture.key}"):
                    st.session_state["capture-history-selected"] = capture.key
            elif state == "ENDED":
                st.warning(t("已结束，但未提供完整归档校验证据，不能查看为已验证历史。", "Ended without complete archive verification evidence."))
            if st.session_state.get("capture-history-selected") == capture.key and capture.verified:
                _history(capture)
    if len(captures) > 100:
        st.caption(t("只显示最近 100 次采集，请缩小采集来源目录查看更早记录。", "Showing the latest 100 captures; narrow source directories for older captures."))
