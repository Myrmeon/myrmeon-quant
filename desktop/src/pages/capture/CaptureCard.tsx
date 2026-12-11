import type { CaptureSummary } from "../../api";
import { StatusBadge, Metric } from "../../components/Primitives";
import { t, utc, type Language } from "../../i18n";

export function CaptureCard({
  language,
  capture,
  onOpen,
}: {
  language: Language;
  capture: CaptureSummary;
  onOpen: () => void;
}) {
  const healthy = capture.status === "ENDED" && capture.verified;
  return (
    <article className="card" aria-labelledby={`capture-${capture.key}`}>
      <header className="card-head">
        <h2 id={`capture-${capture.key}`}>
          {capture.instrument ?? "—"} <span className="muted">· {capture.venue ?? "—"}</span>
        </h2>
        <StatusBadge tone={healthy ? "ok" : "warn"}>{capture.status}</StatusBadge>
      </header>
      <p className="muted small">
        {capture.capture_id} · {capture.feed ?? "—"} · {t(language, "started")} {utc(capture.started_at_ns)}
      </p>
      <div className="metrics">
        <Metric label={t(language, "individualTrades")} value={capture.individual_trades ?? "—"} />
        <Metric label={t(language, "bookRecords")} value={capture.book_records ?? "—"} />
        <Metric label={t(language, "latestMarket")} value={utc(capture.last_market_at_ns)} />
      </div>
      <p className="muted small">
        gaps {capture.source_gaps ?? "—"} · reconnects {capture.reconnects ?? "—"}
      </p>
      {capture.error ? <p className="error">{capture.error}</p> : null}
      {capture.verified ? (
        <div className="row">
          <span className="ok-text">{t(language, "verified")}</span>
          <button onClick={onOpen}>{t(language, "viewData")}</button>
        </div>
      ) : (
        <p className="warn-text">{t(language, "notVerified")}</p>
      )}
    </article>
  );
}
