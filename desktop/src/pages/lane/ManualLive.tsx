import { PrivateRecords } from "./OrderActivity";
import { useEffect, useRef, useState } from "react";
import { ticketMarket, orderTemplate, listProposals, readProposal, archiveProposal } from "../../api";
import { TradingRecords } from "./TradingRecords";
import { importStrategyFile, manualLiveReview, manualLiveConfirm, type ManualLiveReview } from "../../api";
import type { Language } from "../../i18n";
import { ContractManagement, type OperationDraft } from "./ContractManagement";

// Parsing pasted data never contacts an account or starts a service.
const fields = ["market", "asset_id", "outcome", "tick_size", "fee_upper_bps", "capital", "max_order", "expires_at"] as const;
type Contract = Record<string, unknown>;
const binanceFields = ["base", "quote", "capital", "max_order", "max_position_notional", "fee_upper_bps", "expires_at"];
const margins = ["initial_margin_bps", "maintenance_margin_bps"];
function inputFields(doc: Contract) {
  const execution = doc.execution as Contract | undefined;
  return execution?.venue === "binance"
    ? [...binanceFields, ...(execution.product === "PERP" ? margins : [])]
    : fields;
}

export function complete(doc: Contract, extra: Record<string, string>): Contract {
  if (doc.schema) return doc;
  const result = { ...doc };
  const execution = doc.execution as Contract | undefined;
  const binance = execution?.venue === "binance";
  const binding = { ...execution };
  for (const key of inputFields(doc)) {
    const target = binance && (key === "base" || key === "quote" || margins.includes(key)) ? binding : result;
    if (target[key] !== undefined) continue;
    const value = extra[key]?.trim();
    if (!value) throw new Error("Required · " + key);
    if (key.endsWith("_bps") && !/^\d{1,5}$/.test(value)) throw new Error("Invalid bps · " + key);
    target[key] = key === "market" ? JSON.parse(value) : key.endsWith("_bps") ? Number(value) : value;
  }
  if (binance) result.execution = binding;
  return result;
}
export function extract(text: string): Contract {
  const reserved = new Set(["privatekey", "apikey", "apisecret", "secret", "secretkey", "passphrase",
    "credential", "credentials", "accesstoken", "signingkey", "password", "mnemonic", "seedphrase",
    "clobcredentials", "apipassphrase"]);
  const value: unknown = JSON.parse(text, (key, item) => {
    if (reserved.has(key.toLowerCase().replace(/[^a-z0-9]/g, ""))) throw new Error("Credentials do not belong in a contract");
    return item;
  });
  if (!value || typeof value !== "object" || Array.isArray(value)) throw new Error("Expected contract JSON");
  const doc = value as Contract;
  if (doc.schema === "myrmeon-manual-contract/1") {
    // Preserve the envelope for the authoritative adapter. It validates the
    // venue and account as well as the financial fields after local parsing.
    return doc;
  }
  if (typeof doc.schema === "string" && doc.schema.startsWith("myrmeon-manual-contract/")) throw new Error("Unsupported manual contract version");
  const source = doc.intent && typeof doc.intent === "object" ? doc.intent as Contract : doc;
  if (source.kind !== undefined) {
    if (source.kind !== "SINGLE_EXECUTION" && source.kind !== "CONTINUOUS") throw new Error("Unsupported contract kind");
    return source;
  }
  const request = doc.request ?? (doc.manifest && doc.program ? doc : undefined);
  const result: Contract = {};
  for (const name of fields) if (source[name] !== undefined) result[name] = source[name];
  if (source.kind === "SINGLE_EXECUTION") {
    result.kind = source.kind; result.order = source.order; result.execution_id = source.execution_id;
  } else {
    result.kind = "CONTINUOUS"; result.strategy = source.strategy ?? request;
  }
  if (!result.kind || (result.kind === "CONTINUOUS" && !result.strategy)) throw new Error("Missing strategy manifest and program");
  const scope = (result.strategy as Contract)?.execution_scope as Contract | undefined;
  if (scope?.venue === "binance") {
    if (!["SPOT","PERP"].includes(String(scope.product)) || !scope.instrument) throw new Error("Unsupported Binance execution scope");
    result.execution = { venue: scope.venue, product: scope.product, instrument: scope.instrument };
    if (source.max_position_notional !== undefined) result.max_position_notional = source.max_position_notional;
  }
  if (source.wind_down !== undefined) result.wind_down = source.wind_down;
  return result;
}

type Values = Record<string, string>;
const labels: Record<string, [string,string]> = {
  base:["基础资产","Base asset"], quote:["计价资产","Quote asset"], price:["限价","Limit price"],
  quantity:["数量","Quantity"],cost:["分配库存的总成本","Assigned cost basis"],
  capital:["本次预算","Ticket budget"], max_order:["本单上限","Ticket cap"],
  max_position_notional:["持仓金额上限","Position cap"], fee_upper_bps:["费率上限 (bps)","Fee cap (bps)"],
  initial_margin_bps:["初始保证金 (bps)","Initial margin (bps)"], maintenance_margin_bps:["维持保证金 (bps)","Maintenance margin (bps)"],
  expires_at:["授权截止（本地时间）","Expiry (local time)"], market:["市场元数据 JSON","Market metadata JSON"],
  asset_id:["结果代币 ID","Outcome token ID"], outcome:["结果方向","Outcome"], tick_size:["最小价格步长","Price tick"],
  min_order_notional:["本机最低金额","Local minimum"],max_open_orders:["活动单上限","Open order limit"],
  max_in_flight_notional:["在途金额上限","In-flight cap"],price_band_bps:["价格带（bps，留空默认关闭）","Price band (bps, off by default)"],
  total_pusd:["含费预算 (pUSD)","All-in budget (pUSD)"],
};

function choices(market: Contract) {
  const list = (v:unknown):string[] => {
    const value = typeof v === "string" ? JSON.parse(v) : v;
    if (!Array.isArray(value) || value.some(x=>typeof x!=="string" || !x)) throw Error("Invalid market metadata");
    return value;
  };
  const ids = list(market.positionIds ?? market.clobTokenIds);
  const names = list(market.outcomes);
  if (!ids.length || names.length!==ids.length || new Set(ids).size!==ids.length) throw Error("Ambiguous market");
  return ids.map((id,i)=>({id,name:names[i]}));
}

export function orderDraft(v:Values, id:string, zh=true):Contract {
  const get = (key:string) => {
    const value=v[key]?.trim();
    if (!value) throw Error((zh?"请填写 ":"Required · ")+(labels[key]?.[zh?0:1] ?? key));
    return value;
  };
  const bps=(key:string)=>{
    const value=get(key);
    if (!/^\d{1,5}$/.test(value)||Number(value)>10000) throw Error(labels[key][zh?0:1]);
    return Number(value);
  };
  const product=get("product"), pm=product==="PREDICTION_CLAIM";
  const execution: Contract={product,venue:pm?"polymarket":"binance"};
  const limits:Contract={capital:get("capital"),max_order:get("max_order"),fee_upper_bps:bps("fee_upper_bps")};
  const settings:Contract={};
  for(const k of ["min_order_notional","max_open_orders","max_in_flight_notional","price_band_bps"]){
    if(v[k]?.trim()) settings[k]=k==="max_open_orders"||k==="price_band_bps"?bps(k):get(k);
  }
  if(Object.keys(settings).length) limits.ticket_settings=settings;
  const order:Contract=!pm && v.tif==="MARKET"?{}:{price:get("price")};
  if (pm) {
    const market=extractMarket(get("market"));
    const selected=choices(market).find(item=>item.id===v.asset_id);
    if (!selected) throw Error(zh?"请选择市场结果":"Choose an outcome");
    Object.assign(execution,{market,asset_id:selected.id,outcome:selected.name,tick_size:get("tick_size")});
    const side=v.side||"BUY", size=side==="BUY" && v.tif!=="GTC"?"total_pusd":"quantity";
    Object.assign(order,{side,order_type:get("tif"),[size]:get(size)});
  } else {
    const base=get("base").toUpperCase(),quote=get("quote").toUpperCase();
    Object.assign(execution,{base,quote,instrument:base+quote});
    limits.max_position_notional=get("max_position_notional");
    if (product==="PERP") Object.assign(execution,{initial_margin_bps:bps("initial_margin_bps"),maintenance_margin_bps:bps("maintenance_margin_bps")});
    else if (v.side==="SELL" && v.cost?.trim()) execution.inventory={qty:get("quantity"),cost:get("cost")};
    if (product==="PERP" && v.reduce_only==="yes") order.reduce_only=true;
    if (v.tif==="MARKET") Object.assign(order,{side:get("side"),order_type:"MARKET",quantity:get("quantity")});
    else Object.assign(order,{side:get("side"),order_type:"LIMIT",time_in_force:get("tif"),quantity:get("quantity")});
  }
  const expires_at=new Date(get("expires_at")).toISOString().replace(".000Z","Z");
  return {schema:"myrmeon-manual-contract/1",execution,limits,validity:{expires_at},single_execution:{id,order}};
}
function extractMarket(raw:string):Contract {
  const market=JSON.parse(raw);
  if (!market || Array.isArray(market) || typeof market!=="object") throw Error("Market JSON");
  return market;
}

function ProposalInbox({zh,load}:{zh:boolean;load:(text:string,source:string)=>void}) {
  const [rows,setRows]=useState<{id:string;received:number}[]>([]);
  const [error,setError]=useState("");
  const [busy,setBusy]=useState(true);
  const t=(a:string,b:string)=>zh?a:b;
  async function refresh(){
    setBusy(true);setError("");
    try {setRows(await listProposals());} catch(e){setError(String(e));} finally{setBusy(false);}
  }
  useEffect(()=>{void refresh();},[]);
  async function open(id:string,archive:boolean){
    setBusy(true);setError("");
    try {
      if(archive){await archiveProposal(id);await refresh();return;}
      const draft=await readProposal(id);
      load(JSON.stringify(draft.contract,null,2),draft.principal+" · "+id.slice(0,12));
    }catch(e){setError(String(e));}finally{setBusy(false);}
  }
  return <section className="panel proposal-inbox">
    <div><h2>{t("待确认提案","Pending proposals")}</h2><button disabled={busy} onClick={refresh}>{t("刷新","Refresh")}</button></div>
    <p>{t("打开只会将提案复制到导入页。确认后归你个人管理。归档仅移出列表，不影响已提交的合同。","Opening copies a draft to Import. Confirmed contracts belong to you. Archiving only removes the draft from this list.")}</p>
    {error?<p role="alert">{error}</p>:busy?<p role="status">{t("读取中…","Loading…")}</p>:!rows.length&&<p>{t("暂无提案","No pending proposals")}</p>}
    {rows.map(row=><div key={row.id}>
      <code title={row.id}>{row.id.slice(0,12)}</code><time>{new Date(row.received*1000).toLocaleString()}</time>
      <button disabled={busy} onClick={()=>open(row.id,false)}>{t("打开草稿","Open draft")}</button>
      <button className="ghost" disabled={busy} onClick={()=>open(row.id,true)}>{t("归档","Archive")}</button>
    </div>)}
  </section>;
}

export function ManualLive({ language }: { language: Language }) {
  const zh=language==="zh";
  const t=(a:string,b:string)=>zh?a:b;
  const [page, setPage]=useState("order");
  const [text,setText]=useState("");
  const [source,setSource]=useState("");
  const [change,setChange]=useState<OperationDraft>();
  const [account,setAccount]=useState("");
  const [extra,setExtra]=useState<Values>({});
  const [form,setForm]=useState<Values>({product:"SPOT",side:"BUY",tif:"GTC"});
  const [review,setReview]=useState<ManualLiveReview>();
  const [message,setMessage]=useState("");
  const [busy,setBusy]=useState(false);
  const [attempted,setAttempted]=useState(false);
  const [confirmedTicket,setConfirmedTicket]=useState(false);
  const submitting=useRef<string>("");
  const [staged,setStaged]=useState("");
  const [orderId,setOrderId]=useState(()=>crypto.randomUUID());
  const ticket=page==="order", pm=form.product==="PREDICTION_CLAIM";
  let parsed:Contract|undefined, parseError="";
  if (!ticket && text.trim()) {try {parsed=extract(text);} catch(e){parseError=String(e);}}
  const binding=parsed?.execution as Contract|undefined;
  const missing=parsed && !parsed.schema ? inputFields(parsed).filter(k=>
    (binding?.venue==="binance" && (k==="base" || k==="quote" || margins.includes(k))?binding[k]:parsed![k])===undefined):[];
  const strategy=parsed?.strategy as Contract|undefined;
  const request=(strategy?.request ?? strategy) as {program?:{rules?:{action?:Contract}[]};manifest?:Contract}|undefined;
  const first=request?.program?.rules?.[0]?.action;
  const kind=first?.kind==="CUSTOM_STRATEGY"?String(first.language):"Calculation Graph";
  const digest=String(first?.source_sha256??"");
  const external=kind==="PYTHON"||kind==="RUST_PROCESS";
  const disabled=busy||attempted||!!review;
  function clear(){setReview(undefined);setMessage("");}
  function update(key:string,value:string){
    clear();
    if (ticket) setForm(v=>({...v,[key]:value,...(key==="market"?{asset_id:"",lookupId:"",quoteText:"",tick_size:"",fee_upper_bps:""}:{})}));
    else setExtra(v=>({...v,[key]:value}));
  }
  function field(key:string){
    const value=(ticket?form:extra)[key]??"";
    return <label key={key} className={key==="market"||key==="expires_at"?"wide":""}>
      {labels[key]?.[zh?0:1]??key}
      {key==="market"?<textarea rows={3} value={value} onChange={e=>update(key,e.target.value)}/>:
      <input type={key==="expires_at"?"datetime-local":"text"} value={value} onChange={e=>update(key,e.target.value)} autoComplete="off"/>}
    </label>;
  }
  let outcomes:{name:string;id:string}[]=[];
  let question="";
  if (ticket&&pm&&form.market) {try{const m=extractMarket(form.market); outcomes=choices(m);question=String(m.question??m.slug??m.id??"");}catch{parseError=t("请提供包含结果名称与代币 ID 的完整市场 JSON","Market JSON needs outcome names and token IDs");}}
  async function lookup(id:string,token=""){
    setBusy(true);clear();
    setForm(v=>({...v,asset_id:"",quoteText:"",tick_size:"",fee_upper_bps:"",price:"",quantity:"",total_pusd:""}));
    try{
      const data=await ticketMarket(id.trim(),token);
      if(data.market.id!==id.trim()||token!==(data.asset_id??""))throw Error("Market mismatch");
      const market=JSON.stringify(data.market);
      choices(data.market);
      setForm(v=>({...v,market,lookupId:id.trim(),asset_id:token,tick_size:data.tick_size??"",
        fee_upper_bps:data.fee_bps??"",price:"",quantity:"",total_pusd:"",
        quoteText:token?t("买一 ","Bid ")+(data.bids??"—")+t(" · 卖一 "," · Ask ")+(data.asks??"—")+" · "+new Date().toLocaleTimeString():""}));
    }catch(e){setMessage(String(e));}finally{setBusy(false);}
  }
  async function reuseTicket(id:string){
    if (busy || (attempted&&!confirmedTicket)) return;
    setBusy(true);
    try {
      const data=await orderTemplate(id);
      if (data.id!==id) throw Error(t("订单身份不匹配","Ticket identity mismatch"));
      const until=new Date(data.expires_at);
      const local=until.getTime()-until.getTimezoneOffset()*60000;
      const expires_at=until.getTime()>Date.now()?new Date(local).toISOString().slice(0,16):"";
      clear();setConfirmedTicket(false);setAttempted(false);setOrderId(crypto.randomUUID());
      setForm({...data.fields,side:"BUY",tif:data.fields.product==="PREDICTION_CLAIM"?"FAK":"GTC",expires_at});
      setAccount(data.account);setPage("order");
      setMessage(t("已带入市场和限额。请重新核对方向、费用、有效期和订单金额。","Market and limits copied. Review side, fees, expiry and size."));
    } catch(e) {setMessage(String(e));setPage("order");} finally {setBusy(false);}
  }
  async function prepare(){
    setBusy(true);clear();
    try {
      if (!ticket&&!parsed) throw Error(parseError||t("请先选择或粘贴合同","Select or paste a contract first"));
      const params={...extra};
      if (params.expires_at) params.expires_at=new Date(params.expires_at).toISOString().replace(".000Z","Z");
      const intent=ticket?orderDraft(form,orderId,zh):complete(parsed!,params);
      setReview(await manualLiveReview(intent,account.trim()||null,language));
    } catch(e){setMessage(String(e));} finally{setBusy(false);}
  }
  async function confirm(){
    if (!review||busy||attempted||submitting.current===review.id) return;
    submitting.current=review.id;
    setConfirmedTicket(false);
    setBusy(true);setAttempted(true);
    try {
      const reply=await manualLiveConfirm(review.id,review.review_sha256);
      if (reply.status==="PERSONAL_ACCOUNT_ENABLED") {
        setAttempted(false);setReview(undefined);
        setMessage(t("个人账户已启用，尚未提交订单。请重新预览。","Account enabled. No order submitted. Preview the order again."));
        return;
      }
      setConfirmedTicket(ticket && ["PERSONAL_ORDER_RECEIVED","ARMED","DECIDED","CONTRACT_COMMITTED"].includes(reply.status));
      const label=reply.status==="AWAITING_JOURNAL"
        ?t("提交结果待核对。请按原请求号查询，不要重发。","Submission pending verification. Check the original request. Do not resubmit.")
        :reply.status==="PERSONAL_ORDER_RECEIVED"
        ?t("服务已接收请求，请查询原请求查看发送和成交情况。","Service received the request. Check its delivery and fills.")
        :reply.status==="CONTRACT_COMMITTED"
        ?t("合同已写入账本，成交情况请查交易记录","Contract recorded. See Activity for execution status.")
        :reply.status;
      setMessage([label,reply.execution_id].filter(Boolean).join(" · "));
    } catch(e){
      if (String(e).includes("PREFLIGHT_NOT_SUBMITTED")) {
        setAttempted(false);setReview(undefined);setMessage(t("未提交，可直接修改草稿。","Not submitted. Edit this draft. ")+String(e).split("PREFLIGHT_NOT_SUBMITTED").pop());
      } else setMessage(String(e)+" · "+t("请核查原回执，勿重复提交","Check the original receipt. Do not resubmit."));
    }
    finally{setBusy(false);}
  }
  async function stage(){
    setBusy(true);clear();
    try {const result=await importStrategyFile(kind,digest);if (result.imported && result.digest===digest) setStaged(digest);}
    catch(e){setMessage(String(e));}finally{setBusy(false);}
  }
  const rawOrder=(parsed?.single_execution as Contract)?.order??parsed?.order;
  const budget=pm && form.side==="BUY" && form.tif!=="GTC";
  const title=ticket?t("普通下单","Order ticket"):t("导入策略或订单","Import strategy or order");
  const asset=pm?[question,outcomes.find(x=>x.id===form.asset_id)?.name].filter(Boolean).join(" · "):[form.base,form.quote].filter(Boolean).join(" / ").toUpperCase();
  const info=ticket?[
    [t("标的","Instrument"),asset],[t("方向","Side"),form.side==="BUY"?t("买入","Buy"):t("卖出","Sell")],
    [t("限价","Price"),form.tif==="MARKET"?t("市价","Market"):form.price],[budget?t("含费预算","Budget"):t("数量","Quantity"),budget?form.total_pusd:form.quantity],
    [t("有效方式","Time in force"),form.tif],[t("本次预算","Ticket budget"),form.capital]
  ]:[
    [t("类型","Type"),rawOrder?t("单次订单","Single order"):strategy?kind:""],
    [t("标的","Instrument"),binding?.instrument??binding?.outcome??parsed?.outcome],
    [t("策略","Strategy"),request?.manifest?.strategy_id],
    [t("单笔上限","Order cap"),(parsed?.limits as Contract)?.max_order??parsed?.max_order??extra.max_order],
    [t("截止","Expiry"),(parsed?.validity as Contract)?.expires_at??parsed?.expires_at??extra.expires_at]
  ];
  return <div className="dealing">
    <nav aria-label={t("交易操作","Trading actions")}>
    {Object.entries({order:t("普通下单","Order"),import:t("导入合同","Import contract"),inbox:t("Agent 提案","Agent proposals"),manage:t("我的合同","My contracts"),history:t("交易记录","Activity")}).map(([key,name])=>
      <button key={key} disabled={busy} aria-pressed={page===key} onClick={()=>{if(page!==key){setChange(undefined);setPage(key);if(!attempted)clear();}}}>{name}</button>)}
    </nav>
    {page==="inbox"&&!attempted?<ProposalInbox zh={zh} load={(data,origin)=>{
      const proposal=JSON.parse(data);
      if(proposal.schema==="myrmeon-operation-proposal/1"){
        setChange({...proposal,origin});setPage("manage");return;
      }
      clear();setText(data);setSource(origin);setAccount("");setExtra({});setStaged("");setPage("import");
    }}/>:page==="history"?<><PrivateRecords language={language} reuse={busy||attempted&&!confirmedTicket?undefined:reuseTicket}/><TradingRecords language={language} mode="LIVE"/></>:page==="manage"?<ContractManagement language={language} draft={change} submitted={attempted?review?.id:undefined}/>:attempted?
    <section className="panel"><h3>{t("提交回执","Submission receipt")}</h3><p>{review?.id}</p><p role="status">{message}</p>
      <button onClick={()=>setPage("manage")}>{t("核查合同状态","Inspect contract")}</button>
      {confirmedTicket && ticket && <button disabled={busy} onClick={()=>{
        clear();setAttempted(false);setConfirmedTicket(false);setOrderId(crypto.randomUUID());
        setForm(v=>({...v,price:"",quantity:"",total_pusd:"",cost:""}));
      }}>{t("同一账户再下一单","New order on this account")}</button>}
      <button className="ghost" disabled={busy} onClick={()=>{clear();setAttempted(false);setOrderId(crypto.randomUUID());setText("");setForm({product:"SPOT",side:"BUY",tif:"GTC"});setExtra({});setAccount("");}}>{t("新建草稿","New draft")}</button></section>:
    <div className="deal-grid">
      <section className="panel"><h2>{title}</h2>
      <fieldset disabled={disabled}>
      {ticket?<>
        <label className="wide">{t("交易市场","Market")}<select value={form.product} onChange={e=>{const product=e.target.value;setAccount("");clear();setForm({product,side:"BUY",tif:product==="PREDICTION_CLAIM"?"FAK":"GTC"});}}>
          <option value="SPOT">Binance Spot</option><option value="PERP">Binance USD-M</option><option value="PREDICTION_CLAIM">Polymarket</option></select></label>
        {pm?<><label>{t("市场编号","Market ID")}<input value={form.lookupId??""} inputMode="numeric" onChange={e=>{clear();setForm(v=>({...v,lookupId:e.target.value,market:"",asset_id:"",quoteText:"",tick_size:"",fee_upper_bps:""}));}}/></label>
        <button type="button" disabled={!form.lookupId} onClick={()=>lookup(form.lookupId)}>{t("读取公开市场","Load public market")}</button>
        <details className="wide"><summary>{t("或手动输入市场 JSON","Or enter market JSON")}</summary>{field("market")}</details>
        {question&&<strong className="wide">{question}</strong>}<label>{t("结果方向","Outcome")}<select value={form.asset_id??""} onChange={e=>{const id=e.target.value;if(id&&form.lookupId)void lookup(form.lookupId,id);else update("asset_id",id);}}><option value="">{t("选择结果","Select outcome")}</option>{outcomes.map(o=><option key={o.id} value={o.id}>{o.name}</option>)}</select></label>{field("tick_size")}{form.quoteText&&form.asset_id&&<small className="wide">{form.quoteText} · {t("仅供参考，核对费率上限及保护价","Snapshot only. Verify fee ceiling and protective price.")}</small>}</>:
        <>{field("base")}{field("quote")}</>}<label>{t("方向","Side")}<select value={form.side} onChange={e=>update("side",e.target.value)}><option value="BUY">{t("买入","Buy")}</option><option value="SELL">{t("卖出","Sell")}</option></select></label>
        <label>{t("交易方式","Order type")}<select value={form.tif} onChange={e=>update("tif",e.target.value)}>{(pm?["FAK","FOK","GTC"]:["MARKET","GTC","IOC","FOK"]).map(k=><option key={k} value={k}>{k==="MARKET"?t("市价","Market"):k==="GTC"?t("限价挂单","Resting limit"):t("立即成交","Immediate")} · {k}</option>)}</select></label>
        <small className="wide">{form.tif==="MARKET"?t("按市场流动性成交，不指定限价，可能有滑点。","No limit price. Slippage possible."):form.tif==="GTC"?t("可立即成交，余量持续挂单，授权到期不会自动撤单。","May fill immediately. Remainder stays open beyond authorization expiry."):form.tif==="FOK"?t("按限价或更优价格全部成交，否则取消。","Fill in full at limit or better, otherwise cancel."):t("按限价或更优价格立即成交，未成交部分取消。","Fill immediately at limit or better. Cancel remainder.")}</small>
        {form.tif!=="MARKET"&&field("price")}{field(budget?"total_pusd":"quantity")}
        {form.product==="PERP"&&<label>{t("仓位控制","Exposure")}<select value={form.reduce_only??"no"} onChange={e=>update("reduce_only",e.target.value)}><option value="no">{t("允许开仓","Allow opening")}</option><option value="yes">{t("只减仓","Reduce only")}</option></select></label>}
        {form.product==="SPOT"&&form.side==="SELL"&&<>{field("cost")}<small>{t("首次导入库存需填写成本。卖出后续订单分账中的持仓请留空。","Enter cost for initial inventory only. Leave blank to sell from the existing ticket book.")}</small></>}
        <h3 className="wide">{t("资金与限额","Funding and limits")}</h3>
        {field("capital")}{field("max_order")}{!pm&&field("max_position_notional")}{field("fee_upper_bps")}
        {form.product==="PERP"&&margins.map(field)}{field("expires_at")}
        <details className="wide"><summary>{t("高级限额（可选）","Advanced limits (optional)")}</summary>
          <small>{t("留空沿用已有账户设置。新账户默认不设本机最低金额，活动单 1、价格带 500 bps、定额委托的账户上限默认取分配资金。交易所规则仍生效。","Leave blank to reuse account settings. New accounts have no local minimum by default, one open order, 500 bps band and allocated capital as the default ceiling for bounded tickets. Venue rules still apply.")}</small>
          {["min_order_notional","max_open_orders","max_in_flight_notional","price_band_bps"].map(field)}
        </details>
      </>:<>
        <label className="wide">{t("选择合同文件 (.json)","Choose contract (.json)")}<input type="file" accept=".json" onChange={async e=>{
          const file=e.target.files?.[0];if(!file)return;clear();setSource("");setText("");setExtra({});setBusy(true);
          try{if(file.size>500000)throw Error("500 KB maximum");setText(await file.text());}catch(error){setMessage(String(error));}finally{setBusy(false);}
        }}/></label>
        {source&&text&&<p className="wide">{t("提案来源","Proposal source")} · <bdi>{source}</bdi> · {t("请自行核对全部内容","Review all fields yourself")}</p>}
        <label className="wide">{t("或粘贴合同内容","Or paste contract JSON")}<textarea value={text} rows={6} spellCheck={false} onChange={e=>{clear();setSource("");setText(e.target.value);setExtra({});}}/></label>
        {external&&<div className="wide"><p>{kind} · SHA-256</p><code>{digest}</code>
          <p>{t("只导入信任的文件。导入仅校验和保存，不运行代码。","Only choose trusted files. Import verifies and stores the file without running it.")}</p>
          <button type="button" onClick={stage}>{staged===digest?t("文件已核验","Verified"):t("选择策略文件","Choose strategy file")+(kind==="PYTHON"?" (.py)":" (.exe)")}</button></div>}
        {missing.map(field)}
      </>}
      {parseError&&<p className="wide" role="alert">{parseError}</p>}
      </fieldset></section>
      <aside className="panel"><h2>{review?t("最终确认","Confirm details"):t("提交预览","Preview")}</h2>
        {review?<><pre>{review.summary}</pre><p>{review.account_only?t("本次仅启用账户","Account activation only"):t("确认将使用真实资金","Confirmation uses real funds")}</p>
          <button className="deal-primary" disabled={busy} onClick={confirm}>{review.account_only?t("确认启用账户","Enable account"):t("确认并提交","Confirm and submit")}</button>
          <button disabled={busy} className="ghost" onClick={clear}>{t("返回编辑","Edit")}</button></>:<>
          <dl>{info.map(([k,v])=><div key={String(k)}><dt>{String(k)}</dt><dd>{String(v||"—")}</dd></div>)}</dl>
          <label>{t("账户 ID","Account ID")}<input value={account} disabled={disabled} placeholder={t("只有一个匹配账户时可留空","Optional for a unique match")} onChange={e=>{clear();setAccount(e.target.value);}}/></label>
          <p>{t("检查时不会下单。核对摘要后，由你确认提交。请勿粘贴密钥。","Review sends no order. Confirm after checking the summary. Keep keys out of this form.")}</p>
          <button className="deal-primary" disabled={disabled} onClick={prepare}>{ticket?t("检查订单","Review order"):t("检查合同","Review contract")}</button>
        </>}
        {busy&&<p role="status">{t("正在处理…","Working…")}</p>}
        {message&&<p role="alert">{message}</p>}
      </aside>
    </div>}
  </div>;
}
