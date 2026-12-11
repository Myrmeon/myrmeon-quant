import { useQuery } from "@tanstack/react-query";
import { researchReport } from "../../api";
import { useAutoQuery } from "../../refresh";
import { CandleChart } from "../../CandleChart";
import { Metric, StatusBadge } from "../../components/Primitives";
import { t, type Language } from "../../i18n";

function fraction(value: unknown): string {
  if (value === null || value === undefined || value === "") return "—";
  const number = Number(value);
  return Number.isFinite(number) ? `${(number * 100).toFixed(4)}%` : "—";
}

export function ReportPanel({
  language,
  taskId,
  stepMs,
  onStep,
  onBack,
}: {
  language: Language;
  taskId: string;
  stepMs: number;
  onStep: (value: number) => void;
  onBack: () => void;
}) {
  // Mounted only while a run is selected: the open report is part of the current view.
  const auto = useAutoQuery(true);
  const report = useQuery({
    queryKey: ["report", taskId, stepMs],
    queryFn: () => researchReport(taskId, stepMs),
    retry: false,
    ...auto,
  });
  const summary = report.data?.report?.equity_summary;
  const asset = summary?.quote_asset ? String(summary.quote_asset) : "";
  const money = (value: unknown) => (value === null || value === undefined ? "—" : `${String(value)} ${asset}`.trim());
  const sources = report.data?.report?.data_quality?.sources ?? [];

  return (
    <article className="panel" aria-labelledby="report-title">
      <div className="page-head">
        <h2 id="report-title" className="mono">
          {taskId}
        </h2>
        <button className="ghost" onClick={onBack}>
          {t(language, "back")}
        </button>
      </div>
      {report.isPending ? (
        <p role="status" className="muted">
          {t(language, "loading")}
        </p>
      ) : null}
      {report.error ? <p className="error">{String(report.error)}</p> : null}
      {report.data?.report ? (
        <>
          <div className="metrics">
            <Metric label={t(language, "openingEquity")} value={money(summary?.opening_equity)} />
            <Metric label={t(language, "closingEquity")} value={money(summary?.closing_equity)} />
            <Metric label={t(language, "netReturn")} value={fraction(summary?.return_fraction)} />
            <Metric label={t(language, "maxDrawdown")} value={fraction(summary?.max_drawdown_fraction)} />
            <Metric label={t(language, "fills")} value={report.data.report.fills ?? "—"} />
          </div>
          <div className="toolbar">
            <label className="inline">
              {t(language, "interval")}
              <select value={stepMs} onChange={(event) => onStep(Number(event.target.value))}>
                <option value={60000}>auto / 1m</option>
                <option value={300000}>5m</option>
                <option value={900000}>15m</option>
              </select>
            </label>
            <StatusBadge tone={report.data.report.outcome?.status === "COMPLETE" ? "ok" : "warn"}>
              {String(report.data.report.outcome?.status ?? "UNKNOWN")}
            </StatusBadge>
          </div>
          {report.data.report.chart_error ? <p className="warn-text">{report.data.report.chart_error}</p> : null}
          <CandleChart
            language={language}
            series={report.data.series?.series ?? null}
            intervalMs={report.data.series?.interval_ms ?? stepMs}
            quality={report.data.series?.quality ?? null}
            emptyReason={report.data.series?.empty_reason ?? null}
          />
          <h3>{t(language, "sources")}</h3>
          <div className="table-wrap">
            <table>
              <caption className="visually-hidden">{t(language, "sources")}</caption>
              <thead>
                <tr>
                  <th scope="col">alias</th>
                  <th scope="col">channel</th>
                  <th scope="col">status</th>
                  <th scope="col">input sha256</th>
                </tr>
              </thead>
              <tbody>
                {sources.map((row, index) => (
                  <tr key={`${String(row.alias)}-${index}`}>
                    <td>{String(row.alias ?? "")}</td>
                    <td>{String(row.channel ?? "")}</td>
                    <td>{String(row.status ?? "")}</td>
                    <td className="mono">{String(row.input_sha256 ?? "").slice(0, 16)}…</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
          <dl className="facts">
            <div>
              <dt>{t(language, "reportDigest")}</dt>
              <dd className="mono">{String(report.data.report.report_sha256 ?? "")}</dd>
            </div>
          </dl>
        </>
      ) : null}
    </article>
  );
}
