import { useState } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { experimentRequest } from "../../api";
import type { Language } from "../../i18n";

type Input = { input_id: string; sha256: string };
type StudyPage = {
  run_id: string; state: string; experiment_id: string; evidence: string;
  scenario_count: number; matched: number; next_offset: number | null;
  export: { id: string; sha256: string };
  scenario: { scenario: number; delay: string; signals: number; available: number; paired: { n: number };
    estimated: number; reasons: Record<string, number>; sampling_warning: boolean };
  audit: object; rows: Array<{market: string; asset: string; reason: string; budget: string}>;
};

export function Study({language, onSelect}: {language: Language; onSelect: (id: string) => void}) {
  const zh = language === "zh";
  const cache = useQueryClient();
  const [inputs, setInputs] = useState<Input[]>([]);
  const [next, setNext] = useState<number | null>(null);
  const [source, setSource] = useState("");
  const [rules, setRules] = useState(JSON.stringify({anchors:[[300,420]], delays:[2,30], extras:["0","0.01"],
    curves:["archive"], evidence:"NEXT_BOOK", max_age:30, wait:30, fraction:"0.05", retain:"0.25"}, null, 2));
  const [id,setId] = useState("");
  const [page,setPage] = useState<StudyPage>();
  const [busy,setBusy] = useState(false);
  const [error,setError] = useState("");
  const [reason,setReason] = useState("");
  async function perform(fn: () => Promise<void>) {
    setBusy(true); setError("");
    try { await fn(); } catch(e) { setError(String(e)); } finally { setBusy(false); }
  }
  function reset() { setId(""); setPage(undefined); setReason(""); }
  function list(offset=0) {
    void perform(async () => {
      const data = await experimentRequest<{inputs:Input[];next_offset:number|null}>("study",{offset});
      setInputs(data.inputs); setNext(data.next_offset); setSource(data.inputs[0]?.input_id || ""); reset();
      if (!data.inputs.length) setError(zh ? "请先在 research-reports/study-inputs 下保存 JSON 样本。" : "Add a JSON cohort under research-reports/study-inputs.");
    });
  }
  function read(scenario=0, filter="", offset=0, run=false) {
    void perform(async () => {
      const data=await experimentRequest<StudyPage>(run?"evaluate":"study", run?{run_id:id}:
        {run_id:id,scenario,offset,...(filter && {reason:filter})});
      if (data.state==="FROZEN") throw Error(zh?"已冻结，尚未评估":"Frozen, not evaluated");
      setPage(data); setReason(filter);
      if (run) void cache.invalidateQueries({queryKey:["runs"]});
    });
  }
  return <details className="panel">
    <summary>{zh?"外部估算 · 采样、配对与资金路径":"External estimates · Sampling, pairs and capital"}</summary>
    <fieldset disabled={busy}>
      <p>{zh?"独立于原生回测。时间单位为秒，未来首帧仅用于报价估算。规则与输入一起冻结。":
        "Separate from native Replay. Seconds throughout. A later quote is an estimate. Freeze rules and input together."}</p>
      <div className="toolbar">
        <button type="button" onClick={()=>list()}>{zh?"列出样本":"List inputs"}</button>
        <select value={source} onChange={e=>{setSource(e.target.value);reset();}}>
          {inputs.map(x=><option key={x.input_id} value={x.input_id}>{x.input_id} · {x.sha256.slice(0,10)}</option>)}
        </select>
        {next!==null && <button type="button" onClick={()=>list(next)}>{zh?"下一页":"Next"}</button>}
      </div>
      <textarea aria-label="Study rules JSON" rows={7} style={{width:"100%"}} value={rules}
        onChange={e=>{setRules(e.target.value);reset();}}/>
      <div className="toolbar">
        <button type="button" disabled={!source} onClick={()=>void perform(async()=>{
          const data=await experimentRequest<{run_id:string}>("freeze",{...inputs.find(x=>x.input_id===source),rules:JSON.parse(rules)});
          setId(data.run_id);setPage(undefined);setReason("");
        })}>{zh?"冻结":"Freeze"}</button>
        <input placeholder="run_id" value={id} onChange={e=>{reset();setId(e.target.value.trim());}}/>
        <button type="button" disabled={!id} onClick={()=>read(0,"",0,true)}>{zh?"评估并登记":"Evaluate and register"}</button>
        <button type="button" disabled={!id} onClick={()=>read()}>{zh?"读回":"Read"}</button>
      </div>
      {error && <p role="alert">{error}</p>}
      {page && <>
        <strong>{page.evidence} · {zh?"信号 / 可用 / 共同配对 / 估算成交":"Signals / available / paired / estimated"} ·
          {" "}{page.scenario.signals} / {page.scenario.available} / {page.scenario.paired.n} / {page.scenario.estimated}</strong>
        {page.scenario.sampling_warning && <p role="alert">{zh?"采样偏差警告":"Sampling bias warning"}</p>}
        <div className="toolbar">
          <select value={page.scenario.scenario} onChange={e=>read(Number(e.target.value))}>
            {Array.from({length:page.scenario_count},(_,i)=><option key={i} value={i}>#{i}</option>)}
          </select>
          <select value={reason} onChange={e=>read(page.scenario.scenario,e.target.value)}>
            <option value="">{zh?"全部":"All"}</option>
            {Object.entries(page.scenario.reasons).map(([k,n])=><option key={k} value={k}>{k} ({n})</option>)}
          </select>
          <button type="button" onClick={()=>onSelect(page.experiment_id)}>{zh?"关联实验":"Linked experiment"}</button>
        </div>
        <p>{zh?"完整导出位置":"Full export"} · research-reports/{page.export.id}</p>
        <pre style={{maxHeight:300,overflow:"auto"}}>{JSON.stringify({audit:page.audit,scenario:page.scenario},null,2)}</pre>
        {page.rows.map((row,i)=><details key={i}><summary>{row.asset} · {row.market} · {row.reason} · {row.budget}</summary>
          <pre>{JSON.stringify(row,null,2)}</pre></details>)}
        <button type="button" onClick={()=>read(page.scenario.scenario,reason)}>{zh?"首页":"First"}</button>
        {page.next_offset!==null && <button type="button" onClick={()=>read(page.scenario.scenario,reason,page.next_offset!)}>{zh?"下一页":"Next"}</button>}
      </>}
    </fieldset>
  </details>;
}
