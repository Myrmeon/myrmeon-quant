import { useState } from "react";
import { useMutation } from "@tanstack/react-query";
import {
  paperShutdown, paperStart, paperStop, paperStrategyStop, type PaperActionReply,
} from "../../api";
import { t, type Language } from "../../i18n";

type Status = { kind: "ok" | "error"; text: string; raw?: unknown } | null;

function short(value: unknown): string {
  const text = JSON.stringify(value);
  return text.length > 400 ? `${text.slice(0, 400)}…` : text;
}

export function PaperOperations({
  language, laneId, strategyId, onChanged,
}: {
  language: Language;
  laneId: string;
  strategyId: string | null;
  onChanged: () => void;
}) {
  const [status, setStatus] = useState<Status>(null);

  const report = (label: string) => (reply: PaperActionReply) => {
    if (!reply.available) {
      setStatus({ kind: "error", text: `${label}: ${reply.error ?? "REFUSED"} ${reply.detail ?? ""}`.trim(), raw: reply });
      return;
    }
    setStatus({ kind: "ok", text: `${label}: ${reply.state ?? (reply.pid ? `pid ${reply.pid}` : "OK")}`, raw: reply });
    onChanged();
  };
  const failed = (error: unknown) => setStatus({ kind: "error", text: String(error) });

  const start = useMutation({ mutationFn: () => paperStart(laneId), onSuccess: report(t(language, "paperStart")), onError: failed });
  const stop = useMutation({
    mutationFn: () => window.confirm(t(language, "paperStopConfirm")) ? paperStop(laneId) : Promise.reject(new Error("cancelled")),
    onSuccess: report(t(language, "paperStop")), onError: failed,
  });
  const shutdown = useMutation({
    mutationFn: () => window.confirm(t(language, "paperShutdownConfirm")) ? paperShutdown(laneId) : Promise.reject(new Error("cancelled")),
    onSuccess: report(t(language, "paperShutdown")), onError: failed,
  });
  const strategyStop = useMutation({
    mutationFn: () => {
      if (!strategyId) return Promise.reject(new Error(t(language, "paperNoStrategy")));
      return window.confirm(t(language, "paperStrategyStopConfirm")) ? paperStrategyStop(laneId, strategyId) : Promise.reject(new Error("cancelled"));
    },
    onSuccess: report(t(language, "paperStrategyStop")), onError: failed,
  });

  return (
    <div className="paper-actions">
      <button className="danger" disabled={!strategyId || strategyStop.isPending} onClick={() => strategyStop.mutate()}>
        {t(language, "paperStrategyStop")}
      </button>
      <details className="account-details paper-more">
        <summary>{t(language, "paperMoreActions")}</summary>
        <div className="paper-more-menu">
          <p className="muted small">{t(language, "paperChannelOps")}</p>
          <div className="toolbar">
            <button className="ghost" disabled={start.isPending} onClick={() => start.mutate()}>{t(language, "paperStart")}</button>
            <button className="ghost" disabled={stop.isPending} onClick={() => stop.mutate()}>{t(language, "paperStop")}</button>
            <button className="ghost" disabled={shutdown.isPending} onClick={() => shutdown.mutate()}>{t(language, "paperShutdown")}</button>
          </div>
          <p className="muted small">{t(language, "paperAgentInstallHint")}</p>
        </div>
      </details>
      {status ? (
        <details className="account-details paper-action-status">
          <summary>{status.kind === "error" ? t(language, "paperActionFailed") : t(language, "paperActionResult")}</summary>
          <p className={status.kind === "error" ? "error" : "muted small"} role="status">{status.text}</p>
          {status.raw ? <pre className="diag small">{short(status.raw)}</pre> : null}
        </details>
      ) : null}
    </div>
  );
}
