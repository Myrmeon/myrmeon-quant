import { useRef, useState } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import {
  composeStrategy,
  registerDataset,
  registerTarget,
  researchDatasets,
  researchStrategies,
  researchTargets,
  submitExample,
  type DatasetRow,
  type StrategyRow,
  type TargetRow,
} from "../../api";
import { t, type Language } from "../../i18n";

import { CoveragePreview, PredictionSegments, type Selection } from "./PredictionSegments";

const FORMATS = [
  "SYNTHETIC_SPOT_BOOK_JSONL",
  "SYNTHETIC_SPOT_OBSERVATION_JSONL",
  "NORMALIZED_MARKET_EVENT_JSONL",
  "NORMALIZED_MARKET_EVENT_PARQUET",
  "BINANCE_TRADES_ZIP",
  "BINANCE_AGG_TRADES_ZIP",
];

const DEFAULT_BINDING = {
  schema: "myrmeon-source-binding/1",
  alias: "book",
  venue: "sim",
  product: "SPOT",
  instrument: "BTCUSDT",
  channel: "BOOK_SNAPSHOT",
  schema_version: "synthetic-spot/1",
  required_fields: ["best_bid", "best_ask"],
  required_depth: 1,
  freshness_ns: 0,
  authorized_scope: "data:controlled:read",
};

function readFile(file: File): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onerror = () => reject(new Error("FILE_READ_FAILED"));
    reader.onload = () => {
      const text = String(reader.result ?? "");
      const base64 = text.includes(",") ? text.slice(text.indexOf(",") + 1) : text;
      resolve(base64);
    };
    reader.readAsDataURL(file);
  });
}

export function CustomSetup({ language, onAccepted, pending, onPending }: {
  language: Language; onAccepted: (taskId: string) => void;
  pending: string | null; onPending: (commandId: string) => void;
}) {
  const queryClient = useQueryClient();
  const [fault, setFault] = useState<string | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [registered, setRegistered] = useState<{ dataset: string; sha256: string } | null>(null);
  const [composed, setComposed] = useState<string | null>(null);
  const [target, setTarget] = useState<string | null>(null);
  const [datasetForm, setDatasetForm] = useState({
    dataset_id: "desk-book-v1", label: "Desktop uploaded book", format: FORMATS[0],
    provenance: "USER_PROVIDED", rules_version: "operator-declared/1",
    binding: JSON.stringify(DEFAULT_BINDING, null, 2),
  });
  const [strategyText, setStrategyText] = useState(() =>
    JSON.stringify({
      strategy_id: "desk-strategy", strategy_version: "v1",
      execution_scope: { venue: "sim", product: "SPOT", instrument: "BTCUSDT" },
      source_bindings: [DEFAULT_BINDING],
      component_plan: { plan_id: "raw-only", instances: [], edges: [], max_nodes: 8, max_depth: 4 },
      decision_triggers: ["BOOK_SNAPSHOT"], order_deadline_ns: 2_000_000_000,
      program: { schema: "myrmeon-strategy-ir/1", rules: [{ id: "observe", when: { kind: "ALWAYS" }, action: { kind: "NO_ORDER" } }] },
    }, null, 2));
  const [selection, setSelection] = useState<Selection>();
  const [diagnostic, setDiagnostic] = useState(false);
  const [settlement, setSettlement] = useState({available_at_ns: "", payout_per_share: "", evidence: ""});
  const [targetForm, setTargetForm] = useState({
    product: "SPOT", target_id: "desk-spot-v1", venue: "sim", instrument: "BTCUSDT", base: "BTC", quote: "USDT",
    capital: "500", fee_bps: "0",
  });
  const [submitForm, setSubmitForm] = useState({
    start_ns: "1700000000000000000", end_ns: "1700000100000000000", capital: "500",
  });
  const fileRef = useRef<HTMLInputElement | null>(null);

  const datasets = useQuery({ queryKey: ["datasets"], queryFn: researchDatasets, retry: false });
  const strategies = useQuery({ queryKey: ["strategies"], queryFn: researchStrategies, retry: false });
  const targets = useQuery({ queryKey: ["targets"], queryFn: researchTargets, retry: false });

  const guard = async (label: string, action: () => Promise<void>) => {
    setFault(null);
    setBusy(label);
    try {
      await action();
    } catch (error) {
      setFault(String(error));
    } finally {
      setBusy(null);
    }
  };

  const uploadDataset = () =>
    guard("dataset", async () => {
      const file = fileRef.current?.files?.[0];
      if (!file) throw new Error("选择要上传的数据文件（≤ 512 KiB）");
      if (file.size > 512 * 1024) throw new Error("文件超过 512 KiB；请由操作者登记后选择");
      const content_base64 = await readFile(file);
      const binding = JSON.parse(datasetForm.binding) as Record<string, unknown>;
      const result = await registerDataset({ ...datasetForm, binding, content_base64 });
      setSelection(undefined);
      setComposed(null);
      setRegistered({ dataset: result.dataset_id, sha256: result.sha256 });
      await datasets.refetch();
      queryClient.invalidateQueries({ queryKey: ["datasets"] });
    });

  const validateStrategy = () =>
    guard("strategy", async () => {
      const definition = JSON.parse(strategyText) as Record<string, unknown>;
      if (selection && JSON.stringify(definition.source_bindings) !== JSON.stringify(selection.source_bindings)) {
        throw new Error(language === "zh" ? "来源或时效已更改，请重新选择片段并预检。" : "Bindings changed. Reselect the segment to refresh coverage.");
      }
      const result = await composeStrategy(definition);
      setComposed(result.strategy_ref);
      await strategies.refetch();
    });

  const registerSimTarget = () =>
    guard("target", async () => {
      const prediction = targetForm.product === "PREDICTION_CLAIM";
      if (!targetForm.fee_bps.trim()) throw new Error(t(language, "historicalFee"));
      const result = await registerTarget({
        target_id: targetForm.target_id,
        execution_scope: { venue: targetForm.venue, product: targetForm.product, instrument: targetForm.instrument },
        base: prediction ? targetForm.instrument : targetForm.base, quote: targetForm.quote, capital: targetForm.capital,
        ...(prediction && Object.values(settlement).some(Boolean) && {prediction_settlement: settlement}),
        fee_bps: Number(targetForm.fee_bps),
      });
      setTarget(result.target_id);
      await targets.refetch();
    });

  const submitCustom = () =>
    guard("submit", async () => {
      if (!composed || !target || (!registered && !selection)) {
        throw new Error("先完成第 1–3 步：登记数据集、校验策略、登记模拟目标");
      }
      const record = await submitExample({
        strategy_ref: composed,
        target_id: target,
        datasets: selection?.datasets ?? [{ dataset_id: registered!.dataset, alias: JSON.parse(datasetForm.binding).alias, sha256: registered!.sha256 }],
        initial_capital: submitForm.capital,
        window: selection?.window ?? { start_ns: submitForm.start_ns, end_ns: submitForm.end_ns },
        ...(selection && {send_delay_ns: selection.send_delay_ns}),
      });
      if (record.state === "UNKNOWN" || record.state === "PENDING") {
        onPending(record.command_id);
        return;
      }
      if (record.state === "ACCEPTED" && record.task_id) {
        queryClient.invalidateQueries({ queryKey: ["runs"] });
        onAccepted(record.task_id);
        return;
      }
      throw new Error(`${record.state}: ${record.error ?? ""} ${record.detail ?? ""}`.trim());
    });

  const table = (rows: string[][], headers: string[]) =>
    rows.length ? (
      <div className="table-wrap">
        <table>
          <thead>
            <tr>{headers.map((name) => <th key={name} scope="col">{name}</th>)}</tr>
          </thead>
          <tbody>
            {rows.map((cells, index) => (
              <tr key={index}>{cells.map((cell, column) => <td key={column}>{cell}</td>)}</tr>
            ))}
          </tbody>
        </table>
      </div>
    ) : null;

  return (
    <div className="custom-setup">
      {fault ? (
        <div className="fault" role="alert">
          <code>{fault}</code>
        </div>
      ) : null}
      <section>
        <h3>{t(language, "stepDataset")}</h3>
        <PredictionSegments language={language} onSelect={data => {
          const instrument = data.source_bindings[0].instrument;
          const execution_scope = {venue: "polymarket", product: "PREDICTION_CLAIM", instrument};
          const plan = JSON.parse(strategyText);
          setStrategyText(JSON.stringify({...plan, execution_scope, source_bindings: data.source_bindings}, null, 2));
          setSelection(data);
          setDiagnostic(false);
          setRegistered(null);
          setTarget(null);
          setComposed(null);
          setSettlement({available_at_ns: "", payout_per_share: "", evidence: ""});
          setTargetForm({...execution_scope, base: instrument, quote: "pUSD", fee_bps: "", capital: "100",
            target_id: "pm-" + data.segment.segment_key!.slice(0, 20)});
          setSubmitForm({...data.window, capital: "100"});
          datasets.refetch();
        }} />
        {selection && <CoveragePreview data={selection} language={language} />}
        <div className="grid-2">
          <label className="field">
            <span>dataset_id</span>
            <input value={datasetForm.dataset_id} onChange={(event) => setDatasetForm({ ...datasetForm, dataset_id: event.target.value })} />
          </label>
          <label className="field">
            <span>{t(language, "label")}</span>
            <input value={datasetForm.label} onChange={(event) => setDatasetForm({ ...datasetForm, label: event.target.value })} />
          </label>
          <label className="field">
            <span>format</span>
            <select value={datasetForm.format} onChange={(event) => setDatasetForm({ ...datasetForm, format: event.target.value })}>
              {FORMATS.map((name) => <option key={name}>{name}</option>)}
            </select>
          </label>
          <label className="field">
            <span>provenance</span>
            <input value={datasetForm.provenance} onChange={(event) => setDatasetForm({ ...datasetForm, provenance: event.target.value })} />
          </label>
        </div>
        <label className="field">
          <span>binding JSON</span>
          <textarea rows={8} value={datasetForm.binding} onChange={(event) => setDatasetForm({ ...datasetForm, binding: event.target.value })} />
        </label>
        <div className="toolbar">
          <input ref={fileRef} type="file" accept=".jsonl,.json,.parquet,.zip" aria-label={t(language, "dataFile")} />
          <button type="button" onClick={uploadDataset} disabled={busy !== null}>
            {t(language, "registerDataset")}
          </button>
          {registered ? <span className="ok-text small">sha256 {registered.sha256.slice(0, 16)}…</span> : null}
        </div>
        {table((datasets.data?.datasets ?? []).map((row: DatasetRow) => [
          row.dataset_id, row.channel ?? "", row.availability ?? "", row.provenance ?? ""]),
          ["dataset", "channel", "availability", "provenance"])}
      </section>

      <section>
        <h3>{t(language, "stepStrategy")}</h3>
        <textarea rows={14} value={strategyText} onChange={(event) => {setComposed(null); setStrategyText(event.target.value);}} />
        <div className="toolbar">
          <button type="button" onClick={validateStrategy} disabled={busy !== null}>{t(language, "validateStrategy")}</button>
          {composed ? <span className="ok-text small">ref {composed.slice(0, 16)}…</span> : null}
        </div>
        {table((strategies.data?.strategies ?? []).map((row: StrategyRow) => [
          row.strategy_id ?? "", row.strategy_version ?? "", (row.manifest_digest ?? "").slice(0, 12)]),
          ["strategy", "version", "manifest"])}
      </section>

      <section>
        <h3>{t(language, "stepTarget")}</h3>
        <label className="field">product<select value={targetForm.product} onChange={event => {
          setTarget(null);
          const product = event.target.value;
          setTargetForm(product === "SPOT"
            ? {...targetForm, product, target_id: "desk-spot-v1", venue: "sim", instrument: "BTCUSDT", base: "BTC", quote: "USDT", fee_bps: "0"}
            : {...targetForm, product, target_id: "desk-prediction-v1", venue: "polymarket", instrument: "", base: "", quote: "pUSD", fee_bps: ""});
        }}><option>SPOT</option><option>PREDICTION_CLAIM</option></select></label>
        {targetForm.product === "PREDICTION_CLAIM" && <>
          <p>{t(language, "settlementHelp")}</p>
          <div className="grid-3">{Object.entries(settlement).map(([key, value]) =>
            <label className="field" key={key}>{key}<input value={value} onChange={event => {
              setTarget(null);
              setSettlement({...settlement, [key]: event.target.value});
            }} /></label>)}</div>
        </>}
        <div className="grid-3">
          {(["target_id", "venue", "instrument", "base", "quote", "capital"] as const).map((key) => (
            <label className="field" key={key}>
              <span>{key}</span>
              <input disabled={targetForm.product === "PREDICTION_CLAIM" && ["venue", "base", "quote"].includes(key)}
                value={targetForm.product === "PREDICTION_CLAIM" && key === "base" ? targetForm.instrument : targetForm[key]}
                onChange={(event) => {setTarget(null); setTargetForm({ ...targetForm, [key]: event.target.value });}} />
            </label>
          ))}
          <label className="field">
            <span>{targetForm.product === "SPOT" ? "fee_bps" : t(language, "historicalFee")}</span>
            <input type="number" min={0} max={10000} value={targetForm.fee_bps} onChange={(event) => {setTarget(null); setTargetForm({ ...targetForm, fee_bps: event.target.value });}} />
          </label>
        </div>
        <div className="toolbar">
          <button type="button" onClick={registerSimTarget} disabled={busy !== null}>{t(language, "registerTarget")}</button>
          {target ? <span className="ok-text small">{target}</span> : null}
        </div>
        {table((targets.data?.targets ?? []).map((row: TargetRow) => [row.target_id, row.venue ?? "", row.product ?? "", row.instrument ?? ""]),
          ["target", "venue", "product", "instrument"])}
      </section>

      <section>
        <h3>{t(language, "stepSubmit")}</h3>
        <div className="grid-3">
          <label className="field">
            <span>start_ns</span>
            <input readOnly={!!selection} value={submitForm.start_ns} onChange={(event) => setSubmitForm({ ...submitForm, start_ns: event.target.value })} />
          </label>
          <label className="field">
            <span>end_ns</span>
            <input readOnly={!!selection} value={submitForm.end_ns} onChange={(event) => setSubmitForm({ ...submitForm, end_ns: event.target.value })} />
          </label>
          <label className="field">
            <span>initial_capital</span>
            <input value={submitForm.capital} onChange={(event) => setSubmitForm({ ...submitForm, capital: event.target.value })} />
          </label>
        </div>
        <div className="toolbar">
          {pending && <p role="status">{t(language, "pendingNote")} · {pending}</p>}
          {!!selection?.coverage.issues.length && <label><input type="checkbox" checked={diagnostic} onChange={e => setDiagnostic(e.target.checked)} />
            {language === "zh" ? "仅作诊断回放，保留原生质量检查" : "Diagnostic replay only, subject to native quality checks"}</label>}
          <button type="button" onClick={submitCustom} disabled={!!pending || busy !== null || !composed || !target || (!registered && !selection) || (!!selection?.coverage.issues.length && !diagnostic)}>
            {t(language, "submitCustom")}
          </button>
          {busy ? <span className="muted small" role="status">{busy}…</span> : null}
        </div>
      </section>
    </div>
  );
}
