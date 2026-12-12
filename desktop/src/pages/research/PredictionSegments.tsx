import { useState } from "react";
import { experimentRequest } from "../../api";
import { t, utc, type Language } from "../../i18n";

type Segment = {
  clock: string; retrieved_at_ns?: string; market_id: string; outcome: string; segment_key?: string; status: string; reason?: string;
  start_ns?: string; end_ns?: string; channels?: Record<string, number>;
};
type Coverage = { state: string; segments?: Segment[]; next_offset?: number; captures?: string[] };
export type Selection = {
  datasets: {alias: string; dataset_id: string; sha256: string}[];
  source_bindings: {instrument: string; channel: string}[];
  window: {start_ns: string; end_ns: string};
  segment: Segment;
};

export function PredictionSegments({language, onSelect}: {language: Language; onSelect: (data: Selection) => void}) {
  const [form, setForm] = useState({capture_id: "", market: "", outcome: "", seconds: "900", depth: "1", start_ns: "", end_ns: ""});
  const [coverage, setCoverage] = useState<Coverage>();
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);

  async function request(action: "record" | "segments" | "select", key?: string, offset = 0) {
    setBusy(true);
    setError("");
    const {capture_id, market, outcome, seconds, depth, start_ns, end_ns} = form;
    try {
      if (action === "select") {
        onSelect(await experimentRequest<Selection>("select", {capture_id, segment_key: key}));
      } else {
        const input = action === "record"
          ? {capture_id, market, ...(outcome && {outcome}), seconds: Number(seconds), depth: Number(depth)}
          : {offset, ...(capture_id && {capture_id}), ...(/^\d+$/.test(market) && {market_id: market}),
             ...(outcome && {outcome}), ...(start_ns && {start_ns}), ...(end_ns && {end_ns})};
        setCoverage(await experimentRequest<Coverage>(action, input));
      }
    } catch (reason) {
      setError(String(reason));
    } finally {
      setBusy(false);
    }
  }

  return <details>
    <summary>{t(language, "segmentTitle")}</summary>
    <p>{t(language, "segmentHelp")}</p>
    <div className="grid-3">{Object.entries(form).map(([key, value]) =>
      <label className="field" key={key}>{key}
        <input disabled={busy} value={value} onChange={event => {setCoverage(undefined); setForm({...form, [key]: event.target.value});}} />
      </label>)}</div>
    <div className="toolbar">
      <button disabled={busy || !form.capture_id || !form.market} onClick={() => request("record")}>{t(language, "segmentRecord")}</button>
      <button disabled={busy} onClick={() => request("segments")}>{t(language, "segmentLoad")}</button>
      {coverage?.state}
      {coverage?.captures?.map(id => <button key={id} onClick={() => {setForm({...form, capture_id: id}); setCoverage(undefined);}}>{id}</button>)}
    </div>
    {error && <p className="error">{error}</p>}
    {coverage?.segments?.map((row, index) => <p key={row.segment_key ?? index}>
      {row.market_id} · {row.outcome} · {row.clock} {row.retrieved_at_ns && ("(" + t(language, "downloadTime") + " " + utc(row.retrieved_at_ns) + " UTC)")} · {utc(row.start_ns)} – {utc(row.end_ns)} UTC · {row.status} {row.reason} {JSON.stringify(row.channels)}
      {row.segment_key && ["REPLAYABLE", "SNAPSHOT_ONLY"].includes(row.status) &&
        <button disabled={busy} onClick={() => request("select", row.segment_key)}>{t(language, "segmentChoose")}</button>}
    </p>)}
    {coverage?.next_offset && <button disabled={busy} onClick={() => request("segments", undefined, coverage.next_offset)}>{t(language, "experimentNext")}</button>}
  </details>;
}
