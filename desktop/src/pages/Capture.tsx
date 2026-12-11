import { useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { capturesList } from "../api";
import { useAutoQuery, useRefreshVisible } from "../refresh";
import { CaptureCard } from "./capture/CaptureCard";
import { CaptureHistory } from "./capture/CaptureHistory";
import { t, type Language } from "../i18n";

export function CapturePage({ language }: { language: Language }) {
  const [selected, setSelected] = useState<string | null>(null);
  const [interval, setIntervalMs] = useState<number | null>(null);
  const [view, setView] = useState<"candles" | "records">("candles");
  // The page is mounted only while it is the current page, so polling stops on leave.
  const auto = useAutoQuery(true);
  const refreshVisible = useRefreshVisible();
  const list = useQuery({
    queryKey: ["captures"],
    queryFn: capturesList,
    ...auto,
  });
  // Derived, not synchronised in an effect: a stale key simply renders the list.
  const captures = list.data?.captures ?? [];
  const active = captures.find((row) => row.key === selected) ?? null;

  return (
    <section className="page">
      <div className="page-head">
        <h1>{t(language, "capture")}</h1>
        <button className="ghost" onClick={refreshVisible}>
          {t(language, "refresh")}
        </button>
      </div>
      <p className="muted small">{t(language, "captureSources")}</p>
      {list.isPending ? (
        <p role="status" className="muted">
          {t(language, "loading")}
        </p>
      ) : null}
      {list.error ? <p className="error">{String(list.error)}</p> : null}
      {(list.data?.warnings ?? []).map((warning) => (
        <p className="warn-text" key={warning}>
          {warning}
        </p>
      ))}
      {list.data && captures.length === 0 ? <p className="muted">{t(language, "noCaptures")}</p> : null}
      <div className="cards">
        {captures.map((capture) => (
          <CaptureCard key={capture.key} language={language} capture={capture} onOpen={() => setSelected(capture.key)} />
        ))}
      </div>
      {active ? (
        <CaptureHistory
          language={language}
          capture={active}
          stepMs={interval}
          view={view}
          onStep={setIntervalMs}
          onView={setView}
          onBack={() => setSelected(null)}
        />
      ) : null}
    </section>
  );
}
