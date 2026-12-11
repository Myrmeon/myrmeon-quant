import { useQuery } from "@tanstack/react-query";
import { captureHistory, type CaptureSummary } from "../../api";
import { useAutoQuery } from "../../refresh";
import { CandleChart } from "../../CandleChart";
import { EmptyState, StatusBadge } from "../../components/Primitives";
import { t, utc, type Language } from "../../i18n";

const INTERVALS: { label: string; ms: number | null }[] = [
  { label: "auto", ms: null },
  { label: "1s", ms: 1000 },
  { label: "5s", ms: 5000 },
  { label: "15s", ms: 15000 },
  { label: "1m", ms: 60000 },
  { label: "5m", ms: 300000 },
];

export function CaptureHistory({
  language,
  capture,
  stepMs,
  view,
  onStep,
  onView,
  onBack,
}: {
  language: Language;
  capture: CaptureSummary;
  stepMs: number | null;
  view: "candles" | "records";
  onStep: (value: number | null) => void;
  onView: (value: "candles" | "records") => void;
  onBack: () => void;
}) {
  // Mounted only while a capture is selected, so it joins the current view automatically.
  const auto = useAutoQuery(true);
  const history = useQuery({
    queryKey: ["capture-history", capture.key, stepMs],
    queryFn: () => captureHistory(capture.key, stepMs),
    retry: false,
    ...auto,
  });
  return (
    <article className="panel" aria-labelledby="capture-history-title">
      <div className="page-head">
        <h2 id="capture-history-title">{t(language, "history")}</h2>
        <button className="ghost" onClick={onBack}>
          {t(language, "back")}
        </button>
      </div>
      <div className="toolbar">
        <div className="segmented" role="radiogroup" aria-label={t(language, "candles")}>
          {(["candles", "records"] as const).map((name) => (
            <button key={name} role="radio" aria-checked={view === name} className={view === name ? "on" : ""} onClick={() => onView(name)}>
              {t(language, name)}
            </button>
          ))}
        </div>
        <label className="inline">
          {t(language, "interval")}
          <select
            value={stepMs === null ? "auto" : String(stepMs)}
            onChange={(event) => onStep(event.target.value === "auto" ? null : Number(event.target.value))}
          >
            {INTERVALS.map((row) => (
              <option key={row.label} value={row.ms === null ? "auto" : String(row.ms)}>
                {row.ms === null ? t(language, "auto") : row.label}
              </option>
            ))}
          </select>
        </label>
        <StatusBadge tone={history.data?.market_series?.quality.status === "COMPLETE" ? "ok" : "warn"}>
          {t(language, "quality")}: {history.data?.market_series?.quality.status ?? "UNKNOWN"}
        </StatusBadge>
      </div>
      {history.isPending ? (
        <p role="status" className="muted">
          {t(language, "loading")}
        </p>
      ) : null}
      {history.error ? <p className="error">{String(history.error)}</p> : null}
      {history.data ? (
        <>
          <p className="ok-text" role="status">
            {t(language, "verifiedArchive")}
          </p>
          <p className="muted small">{t(language, "previewNote")}</p>
          <dl className="facts">
            <div>
              <dt>sha256</dt>
              <dd className="mono">{history.data.content_sha256}</dd>
            </div>
            <div>
              <dt>session</dt>
              <dd className="mono">{history.data.raw_session}</dd>
            </div>
            <div>
              <dt>records</dt>
              <dd>{history.data.records}</dd>
            </div>
            <div>
              <dt>channels</dt>
              <dd>{Object.entries(history.data.channels).map(([key, value]) => `${key} ${value}`).join(" · ")}</dd>
            </div>
          </dl>
          {history.data.chart_error ? <p className="error">{history.data.chart_error}</p> : null}
          {view === "candles" ? (
            <CandleChart
              language={language}
              series={history.data.market_series?.series ?? null}
              intervalMs={history.data.market_series?.interval_ms ?? 1000}
              quality={history.data.market_series?.quality ?? null}
              emptyReason={history.data.market_series?.empty_reason ?? history.data.empty_reason}
            />
          ) : history.data.rows.length === 0 ? (
            <EmptyState code={history.data.empty_reason}>{t(language, "noRecords")}</EmptyState>
          ) : (
            <div className="table-wrap">
              <table>
                <caption className="visually-hidden">{t(language, "records")}</caption>
                <thead>
                  <tr>
                    <th scope="col">raw_seq</th>
                    <th scope="col">channel</th>
                    <th scope="col">occurred (UTC)</th>
                    <th scope="col">occurrence</th>
                    <th scope="col">price</th>
                    <th scope="col">qty</th>
                  </tr>
                </thead>
                <tbody>
                  {history.data.rows.map((row, index) => {
                    const payload = (row.payload ?? {}) as Record<string, unknown>;
                    return (
                      <tr key={String(row.raw_seq ?? index)}>
                        <td>{String(row.raw_seq ?? "")}</td>
                        <td>{String(row.channel ?? "")}</td>
                        <td>{utc(row.occurred_at_ns as string | number | null)}</td>
                        <td className="mono">{String(row.occurrence ?? "")}</td>
                        <td>{payload.price === undefined ? "" : String(payload.price)}</td>
                        <td>{payload.qty === undefined ? "" : String(payload.qty)}</td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
          )}
        </>
      ) : null}
    </article>
  );
}
