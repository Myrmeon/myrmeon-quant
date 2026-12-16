import { useEffect, useMemo, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import {
  laneHistory, laneInstallations, laneLiveHistory, laneStrategy, laneVersions, lanesList,
  type LaneRecord, type LaneRow, type LaneSection, type SavedInstallation,
} from "../../api";
import { t, type Language } from "../../i18n";
import { useAutoQuery, useRefreshVisible } from "../../refresh";
import { FillsChart, LaneReport, Metric } from "./LaneReport";
import { PaperOperations } from "./PaperOperations";

type Mode = "PAPER" | "LIVE";

const PAPER_SECTIONS: LaneSection[] = ["performance", "positions", "orders", "fills", "decisions"];
const LIVE_SECTIONS: LaneSection[] = ["performance", "positions", "orders", "fills", "decisions"];

function money(value: unknown, digits = 2): string {
  const parsed = Number(value);
  if (!Number.isFinite(parsed)) return "—";
  return parsed.toLocaleString(undefined, { maximumFractionDigits: digits });
}

function rowData(data: unknown): Record<string, unknown> | null {
  return data && typeof data === "object" && !Array.isArray(data) ? data as Record<string, unknown> : null;
}

function arrayData(data: unknown): Record<string, unknown>[] {
  return Array.isArray(data) ? data.filter((row) => row && typeof row === "object") as Record<string, unknown>[] : [];
}

function stageLabel(stage: string | null | undefined, language: Language): { text: string; running: boolean } {
  if (!stage) return { text: "", running: false };
  const running = ["ACTIVE", "WORKER_READY", "RUNNING"].includes(stage);
  if (running) return { text: t(language, "laneRunning"), running: true };
  if (["STOPPED", "INSTALLED", "WORKER_READY", "STOPPING"].includes(stage)) return { text: t(language, "laneStopped"), running: false };
  return { text: stage, running: false };
}

function ResponsibilityView({ lane, language, failed }: { lane: LaneRow; language: Language; failed: boolean }) {
  const row = lane.responsibilities;
  const zh = language === "zh";
  const [, refresh] = useState(0);
  useEffect(() => {
    if (!row?.fresh) return;
    const timer = setTimeout(() => refresh(n => n + 1), Math.max(0, row.as_of_ms + 3001 - Date.now()));
    return () => clearTimeout(timer);
  }, [row]);
  if (!row) return null;
  const time = new Date(row.as_of_ms).toLocaleTimeString();
  if (failed || !row.fresh || Date.now() - row.as_of_ms > 3000 || Date.now() < row.as_of_ms)
    return <p className="readonly-strip">{zh ? "责任状态未知 · 上次核对 " : "Obligations unknown · Last observed "}{time}</p>;
  const flag = (v: boolean | null | undefined) => v == null ? "—" : v ? (zh ? "是" : "Yes") : (zh ? "否" : "No");
  const state = (v?: string) => zh ? (v === "CLEAR" ? "已核清" : v === "PENDING" ? "待处理" : "未知") : v ?? "UNKNOWN";
  return <details className="readonly-strip">
    <summary>{zh ? "停止发送 " : "Sending stopped "}{flag(row.sending_stopped)}
      {" · "}{zh ? "停机持久确认 " : "STOP durable "}{flag(row.stop_durable)}
      {" · "}{zh ? "订单 " : "Orders "}{state(row.orders_state)}
      {" · "}{zh ? "经济责任 " : "Obligations "}{state(row.economic_state)}
      {" · "}{zh ? "持仓 " : "Positions "}{row.position_count}
      {" · UNKNOWN "}{row.unknown_count}{" · "}{time}</summary>
    <p>{zh ? "停机不会撤单或平仓。先核对挂单、成交、账本及持久化进度，再按授权恢复。" :
      "STOP leaves orders and positions intact. Reconcile obligations and confirm the durable prefix before authorized recovery."}</p>
    <pre style={{ maxHeight: 320, overflow: "auto", whiteSpace: "pre-wrap" }}>{JSON.stringify(row, null, 2)}</pre>
  </details>;
}

export function TradingRecords({ language, mode }: { language: Language; mode: Mode }) {
  const [selectedLaneId, setSelectedLaneId] = useState<string | null>(null);
  const [selectedInstallId, setSelectedInstallId] = useState<string | null>(null);
  const [currentStrategy, setCurrentStrategy] = useState<string | null>(null);
  const [search, setSearch] = useState("");
  const [selectedSection, setSelectedSection] = useState<LaneSection>("performance");
  const [pageOffsets, setPageOffsets] = useState([0]);

  // Lane list only polls while this lane view is mounted (paper/live tab). The record
  // sections below join the same scope: manual refresh and the timer refresh the whole
  // visible lane view, and leaving the tab stops both.
  const lanesAuto = useAutoQuery(true);
  const viewAuto = useAutoQuery(true);
  const refreshVisible = useRefreshVisible();
  const lanes = useQuery({
    queryKey: ["lanes"], queryFn: lanesList, retry: false, ...lanesAuto,
  });
  const laneRows = (lanes.data?.lanes ?? []).filter((lane) => lane.mode === mode);
  const filteredLanes = useMemo(() => {
    const needle = search.trim().toLowerCase();
    if (!needle) return laneRows;
    return laneRows.filter((lane) => [lane.lane_id, ...lane.strategies, lane.venue, lane.product, lane.instrument]
      .some((value) => String(value ?? "").toLowerCase().includes(needle)));
  }, [laneRows, search]);
  const activeLane: LaneRow | null = laneRows.find((lane) => lane.lane_id === selectedLaneId) ?? laneRows[0] ?? null;

  const installationsQuery = useQuery({
    queryKey: ["lane-installations", activeLane?.lane_id],
    queryFn: () => laneInstallations(activeLane?.lane_id as string),
    enabled: Boolean(activeLane) && mode === "PAPER",
    retry: false,
    ...viewAuto,
  });
  const installations: SavedInstallation[] = mode === "PAPER" ? installationsQuery.data?.installations ?? [] : [];
  const installation = mode !== "PAPER" || currentStrategy ? undefined
    : installations.find((row) => row.install_id === selectedInstallId) ?? installations[0];
  const versionStrategy = currentStrategy ?? activeLane?.strategies[0] ?? null;
  const versionsQuery = useQuery({
    queryKey: ["lane-versions", activeLane?.lane_id, versionStrategy, mode],
    queryFn: () => laneVersions(activeLane?.lane_id as string, versionStrategy as string),
    enabled: mode === "PAPER" && Boolean(activeLane && versionStrategy && !installation),
    retry: false,
    ...viewAuto,
  });
  const installationsUnavailable = Boolean(installationsQuery.data && !installationsQuery.data.available);
  const confirmedNoInstallations = Boolean(installationsQuery.data?.available && installations.length === 0);
  const strategyId = mode === "PAPER" && installation ? undefined
    : currentStrategy ?? (mode !== "PAPER" || confirmedNoInstallations || installationsUnavailable
      ? activeLane?.strategies[0] : undefined);

  const sections = installation ? PAPER_SECTIONS : LIVE_SECTIONS;
  const section = sections.includes(selectedSection) ? selectedSection : "performance";
  const pageOffset = pageOffsets[pageOffsets.length - 1];

  const recordQuery = (target: LaneSection, offset = 0, enabled = true) => ({
    queryKey: installation
      ? ["lane-history", installation.install_id, target, offset]
      : mode === "LIVE"
        ? ["lane-live-history", activeLane?.lane_id, target, offset]
        : ["lane-current", activeLane?.lane_id, strategyId, target, offset],
    queryFn: () => installation
      ? laneHistory(installation.install_id, target, offset)
      : mode === "LIVE"
        ? laneLiveHistory(activeLane?.lane_id as string, target, offset)
        : laneStrategy(activeLane?.lane_id as string, strategyId as string, target, offset),
    enabled: enabled && Boolean(installation || (mode === "LIVE" && activeLane) || strategyId),
    retry: false,
    ...viewAuto,
  });

  const performanceRecord = useQuery(recordQuery("performance"));
  const assetsRecord = useQuery(recordQuery("assets"));
  const fillsRecord = useQuery(recordQuery("fills"));
  const sectionRecord = useQuery(recordQuery(section, pageOffset, section !== "performance"));

  const performance = rowData(performanceRecord.data?.data);
  const assets = rowData(assetsRecord.data?.data);
  const balances = arrayData(assets?.balances);
  const quote = String(performance?.quote_asset ?? "USDT");
  const cash = balances.find((row) => row.asset === quote)?.free;
  const fills = arrayData(fillsRecord.data?.data);
  const activeRecord: LaneRecord | undefined = section === "performance" ? performanceRecord.data : sectionRecord.data;
  const recordLoading = section === "performance"
    ? performanceRecord.isPending || assetsRecord.isPending
    : sectionRecord.isPending || performanceRecord.isPending || assetsRecord.isPending;
  const versionRows = ((versionsQuery.data?.data as { strategies?: Record<string, unknown>[] } | undefined)?.strategies ?? []);
  const currentVersionRow = versionRows.find((row) => row.strategy_id === strategyId) ?? versionRows[0];
  const currentStage = typeof currentVersionRow?.stage === "string" ? currentVersionRow.stage : null;
  const liveView = (activeRecord?.view ?? sectionRecord.data?.view) as Record<string, unknown> | undefined;
  const liveStrategy = typeof liveView?.strategy_id === "string" ? liveView.strategy_id : undefined;
  const liveVersion = typeof liveView?.strategy_version === "string" ? liveView.strategy_version : undefined;
  const stage = stageLabel(installation?.stage ?? (mode === "PAPER" ? currentStage : null), language);
  const title = installation?.strategy_id ?? liveStrategy ?? strategyId ?? activeLane?.lane_id ?? "";
  const version = installation?.strategy_version
    ?? (mode === "LIVE" ? liveVersion : (typeof currentVersionRow?.strategy_version === "string" ? currentVersionRow.strategy_version : ""))
    ?? "";
  const technicalLane = activeLane ? (activeLane as LaneRow & { principal?: string | null }) : null;

  const refresh = refreshVisible;

  const sidebarTitle = mode === "PAPER" ? t(language, "paperSidebarTitle") : t(language, "liveSidebarTitle");
  const sidebarHint = mode === "PAPER" ? t(language, "paperSidebarHint") : t(language, "liveSidebarHint");

  return (
    <div className="trading-layout">
      <aside className="trading-sidebar">
        <div className="trading-sidebar-head">
          <h2>{sidebarTitle}</h2>
          <p className="muted small">{sidebarHint}</p>
          <input type="search" value={search} onChange={(event) => setSearch(event.target.value)}
                 placeholder={t(language, "laneSearch")} aria-label={t(language, "laneSearch")} />
        </div>
        {lanes.isPending ? <p role="status" className="muted small">{t(language, "loading")}</p> : null}
        {lanes.error ? (
          <details className="account-details">
            <summary>{t(language, "laneDiagnostics")}</summary>
            <p className="error">{String(lanes.error)}</p>
          </details>
        ) : null}
        {lanes.data && filteredLanes.length === 0 ? <p className="muted small">{t(language, "noLanes")}</p> : null}
        <div className="lane-list">
          {filteredLanes.map((lane) => (
            <button key={lane.lane_id} type="button"
                    className={`lane-item${activeLane?.lane_id === lane.lane_id ? " on" : ""}`}
                    onClick={() => {
                      setSelectedLaneId(lane.lane_id);
                      setSelectedInstallId(null);
                      setCurrentStrategy(null);
                      setSelectedSection("performance");
                      setPageOffsets([0]);
                    }}>
              <span className={`dot ${lane.mode === "LIVE" ? "dot-live" : "dot-paper"}`} aria-hidden="true" />
              <span className="lane-item-main">
                <strong>{lane.strategies.length ? lane.strategies.join(" · ") : lane.lane_id}</strong>
                <span className="muted small">{[lane.venue, lane.product, lane.instrument].filter(Boolean).join(" · ") || lane.lane_id}</span>
              </span>
              <span className={`badge ${lane.mode === "LIVE" ? "badge-live" : "badge-paper"}`}>{lane.mode}</span>
            </button>
          ))}
        </div>
      </aside>

      <section className="trading-main">
        {!activeLane ? (
          <p className="muted">{t(language, "pickLane")}</p>
        ) : (
          <>
            <div className="trading-head">
              <div>
                <h2>
                  {title}
                  {version ? <span className="strategy-version">{version}</span> : null}
                  <span className={`badge ${mode === "LIVE" ? "badge-live" : "badge-paper"}`}>{mode}</span>
                  {stage.text ? <span className={`run-state ${stage.running ? "on" : ""}`}><span className="dot" aria-hidden="true" />{stage.text}</span> : null}
                </h2>
                <p className="muted small">
                  {[activeLane.venue, activeLane.product, activeLane.instrument].filter(Boolean).join(" · ")}
                  {activeLane.account ? ` · ${activeLane.account}` : ""}
                </p>
              </div>
              <div className="trading-actions">
                {mode === "PAPER" ? (
                  <PaperOperations language={language} laneId={activeLane.lane_id}
                                   strategyId={installation?.strategy_id ?? strategyId ?? activeLane.strategies[0] ?? null}
                                   onChanged={refresh} />
                ) : null}
                <button className="ghost" onClick={refresh}>{t(language, "refresh")}</button>
              </div>
            </div>
            <ResponsibilityView lane={activeLane} language={language} failed={lanes.isError} />
            {mode === "LIVE" ? <p className="readonly-strip">{t(language, "liveRecordsReadOnly")}</p> : null}
            <div className="kpi-grid">
              <Metric label={t(language, "kpiCash")} value={assetsRecord.isPending ? "…" : cash == null ? "—" : `${money(cash, 2)} ${quote}`} />
              <Metric label={t(language, "kpiNetPnl")} value={performanceRecord.isPending ? "…" : performance?.net_realized_pnl == null ? "—" : `${money(performance.net_realized_pnl, 2)} ${quote}`}
                      tone={Number(performance?.net_realized_pnl) < 0 ? "lane-warn" : ""} />
              <Metric label={t(language, "kpiFills")} value={performanceRecord.isPending ? "…" : money(rowData(performance?.execution_metrics)?.fills, 0)} />
              <Metric label={t(language, "kpiFees")} value={performanceRecord.isPending ? "…" : performance?.fees_paid == null ? "—" : `${money(performance.fees_paid, 4)} ${quote}`} />
            </div>
            {mode === "PAPER" && installations.length > 0 ? (
              <div className="source-row">
                <label htmlFor="record-source">{t(language, "laneHistory")}</label>
                <select id="record-source" value={currentStrategy ? "current" : installation?.install_id ?? "current"}
                        onChange={(event) => {
                          if (event.target.value === "current") {
                            setCurrentStrategy(activeLane.strategies[0] ?? null);
                            setSelectedInstallId(null);
                          } else {
                            setSelectedInstallId(event.target.value);
                            setCurrentStrategy(null);
                          }
                          setPageOffsets([0]);
                        }}>
                  <option value="current">{t(language, "laneRealtime")}</option>
                  {installations.map((row) => (
                    <option key={row.install_id} value={row.install_id}>
                      {[row.strategy_id, row.strategy_version, row.stage].filter(Boolean).join(" · ")}
                    </option>
                  ))}
                </select>
              </div>
            ) : null}
            {installationsUnavailable ? (
              <details className="account-details">
                <summary>{t(language, "laneDiagnostics")}</summary>
                <p className="error">{installationsQuery.data?.error ?? "HISTORY_UNAVAILABLE"}</p>
              </details>
            ) : null}
            {!installation && activeLane.strategies.length > 1 && !currentStrategy ? (
              <p className="muted small">{t(language, "lanePickSavedRun")}</p>
            ) : null}
            {!installation && strategyId ? (
              <div className="toolbar strategy-chips">
                {activeLane.strategies.map((strategy) => (
                  <button key={strategy} className={currentStrategy === strategy ? "ghost on" : "ghost"}
                          onClick={() => { setCurrentStrategy(strategy); setPageOffsets([0]); }}>{strategy}</button>
                ))}
              </div>
            ) : null}
            <div className="tabs sub-tabs" role="tablist" aria-label={mode === "LIVE" ? t(language, "tabLive") : t(language, "tabPaper")}>
              {sections.map((value) => (
                <button key={value} role="tab" aria-selected={section === value}
                        className={section === value ? "tab on" : "tab"}
                        onClick={() => { setSelectedSection(value); setPageOffsets([0]); }}>
                  {t(language, `laneSection_${value}`)}
                </button>
              ))}
            </div>
            {activeRecord?.available ? (
              section === "performance" ? (
                <>
                  <p className="muted small">
                    {t(language, activeRecord.source === "journal" ? "laneJournal"
                      : activeRecord.source === "worker_trace" ? "laneWorkerTrace" : "laneRealtime")}
                    {installation?.stage ? ` · ${installation.stage}` : ""}
                  </p>
                  <div className="performance-overview">
                    <div className="performance-chart">
                      {fills.length >= 2 ? <FillsChart fills={fills} /> : <p className="muted small">{t(language, "laneNoChart")}</p>}
                    </div>
                    <div className="performance-key">
                      <h4>{t(language, "laneKeyMetrics")}</h4>
                      <dl>
                        <div><dt>{t(language, "laneNetPnl")}</dt><dd>{money(performance?.net_realized_pnl, 2)}</dd></div>
                        <div><dt>{t(language, "laneGrossPnl")}</dt><dd>{money(performance?.gross_realized_pnl, 2)}</dd></div>
                        <div><dt>{t(language, "laneFees")}</dt><dd>{money(performance?.fees_paid, 4)}</dd></div>
                        <div><dt>{t(language, "laneBought")}</dt><dd>{money(performance?.lifetime_bought, 2)}</dd></div>
                        <div><dt>{t(language, "laneSold")}</dt><dd>{money(performance?.lifetime_sold, 2)}</dd></div>
                        <div><dt>{t(language, "laneOrders")}</dt><dd>{money(rowData(performance?.execution_metrics)?.orders, 0)}</dd></div>
                      </dl>
                      <details className="account-details">
                        <summary>{t(language, "laneRawJson")}</summary>
                        <pre className="diag small">{JSON.stringify(activeRecord.view ?? activeRecord.data, null, 2)}</pre>
                      </details>
                    </div>
                  </div>
                </>
              ) : (
                <>
                  <p className="muted small">
                    {t(language, activeRecord.source === "journal" ? "laneJournal"
                      : activeRecord.source === "worker_trace" ? "laneWorkerTrace" : "laneRealtime")}
                    {installation?.stage ? ` · ${installation.stage}` : ""}
                  </p>
                  <LaneReport key={activeLane.lane_id+title+pageOffset} language={language} section={section} data={activeRecord.data}
                              view={activeRecord.view} />
                  {(installation || mode === "LIVE") && (pageOffsets.length > 1 || activeRecord.next_offset != null) ? (
                    <div className="toolbar">
                      <button className="ghost" disabled={pageOffsets.length < 2}
                              onClick={() => setPageOffsets((offsets) => offsets.slice(0, -1))}>{t(language, "lanePrevPage")}</button>
                      <button className="ghost" disabled={activeRecord.next_offset == null}
                              onClick={() => {
                                const next = activeRecord.next_offset;
                                if (next != null) setPageOffsets((offsets) => [...offsets, next]);
                              }}>{t(language, "laneNextPage")}</button>
                    </div>
                  ) : null}
                </>
              )
            ) : recordLoading ? (
              <p role="status" className="muted">{t(language, "loading")}</p>
            ) : (
              <div className="lane-unavailable">
                <p className="muted">{t(language, "laneRecordsUnavailable")}</p>
                {activeRecord?.error || activeRecord?.detail || sectionRecord.error || performanceRecord.error ? (
                  <details className="account-details">
                    <summary>{t(language, "laneDiagnostics")}</summary>
                    <p className="error">
                      {activeRecord?.error ?? ""} {activeRecord?.detail ?? ""}
                      {sectionRecord.error ? String(sectionRecord.error) : ""}
                      {performanceRecord.error ? String(performanceRecord.error) : ""}
                    </p>
                  </details>
                ) : null}
              </div>
            )}
            <details className="account-details trading-technical">
              <summary>{t(language, "laneTechnicalInfo")}</summary>
              <p className="mono small">{activeLane.lane_id}</p>
              {technicalLane?.principal ? <p className="mono small">{technicalLane.principal}</p> : null}
              <p className="muted small">{t(language, "laneFilesHint")}</p>
              <ul className="path-list small">
                {activeLane.files.map((file) => (
                  <li key={file.name}><code>{file.name}</code> · {file.bytes} B</li>
                ))}
              </ul>
            </details>
          </>
        )}
      </section>
    </div>
  );
}
