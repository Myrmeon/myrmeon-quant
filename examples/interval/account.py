"""Use the built Reader, Replay and Worker binaries. Temporary files and local IPC only."""
from pathlib import Path
import json
import subprocess
import sys
import tempfile
import reader

folder=Path(__file__).resolve().parent
binary=Path(sys.argv[1]).resolve()
replay=binary.with_name("myrmeon-replay"+binary.suffix)
worker=binary.with_name("myrmeon-strategy-worker"+binary.suffix)
start=1797120000000000000

def series():
    def snapshot(price,asset="100"):
        row=dict(reader.book(),asset_id=asset)
        row["asks"]=[dict(price=price,size="4")]
        return row
    return dict(x=reader.capture(["100","101"],spot=True,step_ms=500),
                y=reader.capture([snapshot("0.54"),snapshot("0.55")],step_ms=500,offset_ms=1))

def setup(root):
    rows=series()
    plan=json.loads((folder/"dual.json").read_text())
    plan["clock"].update(start_ns=start+100_000_000,end_ns=start+400_000_000)
    plan["sources"]["x"]["unit"]="USDT"
    plan["sources"]["y"]["unit"]="pUSD"
    plan["nodes"]=plan["nodes"][:2]+[
        dict(id="threshold",op="const",value="99",unit="USDT"),
        dict(id="signal",op="ge",args=["x","threshold"]),
        dict(id="cap",op="const",value="0.62",unit="pUSD")]
    plan["outputs"]=["x","y","signal","cap"]
    plan["actions"][0].update(confirm=1,attempts=3,shares="3",condition="signal",limit="cap")
    feeds={}
    for name,events in rows.items():
        e=events[0]
        path=root/(name+".jsonl")
        path.write_text("".join(json.dumps(x)+"\n" for x in events))
        binding=dict(e["binding"],freshness_ns=800_000_000,required_depth=int(name=="y"))
        plan["sources"][name].update(max_age_ns=800_000_000,binding="/".join(
            binding[k] for k in ("venue","product","instrument","channel")))
        feeds[name]=dict(feed=dict(path=str(path),binding=binding,format="NORMALIZED_MARKET_EVENT_JSONL",
                                   provenance=e["provenance"],rules_version=e["rules_version"]))
    execution=dict(target="y",base=feeds["y"]["feed"]["binding"]["instrument"],quote="pUSD",capital="10",fee_bps=500,
                   send_delay_ns=10_000_000,fill_visibility_ns=150_000_000,deadline_ns=600_000_000,
                   time_in_force="FAK",tick="0.01",step="0.01",min_qty="1",min_notional="0.01",
                   max_order_notional="10")
    return dict(action="interval",plan=plan,feeds=feeds,execution=execution),rows

def run(doc):
    return json.loads(subprocess.check_output([replay,"--research"],input=json.dumps(doc).encode()))

def verify_mcp(root,doc,expected):
    import os
    from unittest.mock import Mock
    sys.path.insert(0,str(folder.parents[1]/"mcp"))
    catalog=root/"catalog.json"
    datasets=[]
    def register(alias,entry):
        feed=entry["feed"].copy()
        datasets.append(dict(id=alias,path=feed.pop("path"),binding=feed.pop("binding"),feed=feed))
    for alias,entry in doc["feeds"].items():
        register(alias,entry)
        if "delta" in entry:
            register(alias+"-delta",entry["delta"])
    catalog.write_text(json.dumps(dict(schema="myrmeon-research-catalog/1",datasets=datasets)))
    os.environ.update(MYRMEON_DATA_ROOT=str(root),MYRMEON_MCP_STATE_DIR=str(root/"state"),
                      MYRMEON_MCP_AUDIT_LOG=str(root/"audit.jsonl"),MYRMEON_MCP_REPLAY_BIN=str(replay),
                      MYRMEON_MCP_RESEARCH_CATALOG=str(catalog),
                      MYRMEON_MCP_COMPONENTS_BIN=str(Path(sys.argv[2]).resolve().with_name("list_components"+binary.suffix)))
    import myrmeon_mcp_server as server
    server.STATE_DIR=root/"state"
    server.LIFECYCLE_STATE_DIR=root/"registry"
    server.AUDIT_LOG=root/"audit"
    facade=server.ManagementFacade(recover_ledger=False)
    facade.grants=Mock()
    def call(name,**args):
        server.validate_schema(server.SCHEMAS[name],args)
        facade.grants.reset_mock()
        result=server._dispatch(facade,name,args)
        facade.grants.authorize.assert_called_once_with(("research","data"))
        assert not result.is_error,result
        return result.structured_content
    plan_id=call("compose_strategy",interval=doc["plan"])["plan_id"]
    args=dict(plan_id=plan_id,datasets=[dict(alias=k,dataset_id=k) for k in doc["feeds"]])
    for choice in args["datasets"]:
        if "delta" in doc["feeds"][choice["alias"]]:
            choice["delta_dataset_id"]=choice["alias"]+"-delta"
    signals=call("run_interval_backtest",**args)
    assert signals["mode"]=="SIGNALS_ONLY" and signals["ledger"] is None
    args["execution"]=doc["execution"]
    sim=call("run_interval_backtest",**args)
    assert sim["mode"]=="SIMULATION" and sim["ledger"]==expected["simulation"]["ledger"]
    rid=sim["run_id"]
    assert call("run_interval_backtest",**args)["run_id"]==rid
    for section in ("trace","receipts","orders","fills"):
        offset=0
        rows=[]
        while offset is not None:
            page=call("read_interval_result",run_id=rid,section=section,offset=offset,limit=2)
            rows.extend(page["rows"])
            offset=page["next_offset"]
        assert rows==(expected if section in expected else expected["simulation"])[section],section
    spec=json.loads((folder/"portfolio.json").read_text())
    portfolio=call("run_interval_portfolio",spec=spec)
    assert portfolio["simulation_only"] and portfolio["evidence"]=="CALLER_SUPPLIED_SIMULATION"
    assert "events" not in portfolio and "request" not in portfolio
    assert call("run_interval_portfolio",spec=spec)==portfolio
    raw=json.loads(subprocess.check_output([replay,"--research"],input=json.dumps(spec).encode()))
    assert portfolio["ledger_sha256"]==raw["ledger_sha256"] and raw["events"]
    assert portfolio["scenario_pnl"]==raw["scenario_pnl"]
    pages=[call("read_interval_result",run_id=portfolio["run_id"],section="events",offset=i,limit=1)
           for i in range(portfolio["event_count"])]
    assert [page["rows"][0] for page in pages]==raw["events"]
    for tool,params,code in [
        ("read_interval_result",dict(run_id=rid,section="events"),"INTERVAL_SECTION"),
        ("run_interval_portfolio",dict(spec={**spec,"action":"history"}),"INTERVAL_SCHEMA"),
    ]:
        try:
            call(tool,**params)
            raise AssertionError("unexpected interval route")
        except server.BridgeError as error:
            assert error.code==code,error
    print("MCP portfolio, native parity, replay identity, one-row event pages and route isolation OK")
    (facade.product.state/"interval-runs"/(rid+".json")).write_text("{}")
    try:
        call("read_interval_result",run_id=rid,section="trace")
        raise AssertionError("tampered result read")
    except server.BridgeError as e:
        assert e.code=="INTERVAL_RESULT_CHANGED",e
    print("MCP compose, signals + simulation, replay digest, four views, scope calls and tamper refusal OK")

def worker_trace(plan,events,mode="--interval-recorded"):
    payload="".join(json.dumps(row)+"\n" for row in [plan]+events)
    output=subprocess.check_output([worker,mode],input=payload,text=True,timeout=12)
    return [json.loads(x) for x in output.splitlines()]

def verify(root):
    import copy
    import time
    doc,rows=setup(root)
    result=run(doc)
    sim=result["simulation"]
    balances={b["asset"]:b for b in sim["ledger"]["strategies"][0]["balances"]}
    assert [o["filled_qty"] for o in sim["orders"]]==["3","1","0"]
    assert sim["orders"][2]["venue_disposition"]=="NO_VISIBLE_CONTRA_LIQUIDITY"
    assert sim["orders"][2]["arrival_book"]["remaining_ask"] is None
    assert sim["fees"]=="0.04968" and balances["pUSD"]["free"]=="7.79032"
    assert balances[doc["execution"]["base"]]["free"]=="4"
    assert all(r["decision"]==o["decision"] for r,o in zip(result["receipts"],sim["orders"],strict=True))
    print("FAK 3 + 1 + 0, fees 0.04968, cash 7.79032, shares 4")
    def scenario(**changes):
        return run(dict(doc,execution=dict(doc["execution"],**changes)))
    limited=scenario(capital="2")
    assert [x["risk"] for x in limited["receipts"]]==[
        "ACCEPTED_ORDERS","REJECTED:RISK_LIMIT","REJECTED:INSUFFICIENT_FUNDS"]
    fok=scenario(time_in_force="FOK")["simulation"]
    assert [o["filled_qty"] for o in fok["orders"]]==["3","0","0"]
    assert fok["orders"][2]["arrival_book"]["remaining_ask"]=="0.54"
    assert fok["orders"][1]["venue_disposition"]=="FOK_UNFILLED"
    unknown=scenario(send_delay_ns=450_000_000)["simulation"]
    assert unknown["summary"]["orders_with_unknown_venue_outcome"]==3
    assert next(v["reserved"] for v in unknown["ledger"]["strategies"][0]["balances"] if v["asset"]=="pUSD")=="5.859"
    expired=scenario(deadline_ns=5000)["simulation"]
    assert all(o["venue_disposition"]=="ORDER_DEADLINE_EXPIRED" for o in expired["orders"])
    assert not expired["fills"]
    print("delayed reservations, risk refusal, FOK, expiry and unknown after coverage OK")
    budget=copy.deepcopy(doc)
    action=budget["plan"]["actions"][0]
    action["total_pusd"]="1"
    budget["execution"].update(step="0.000001",min_qty="0.000001",fee_bps=0)
    def reject(d,reason):
        test=subprocess.run([replay,"--research"],input=json.dumps(d),text=True,capture_output=True)
        assert test.returncode and reason in test.stderr,test
    for key in ("max_position_notional","max_account_position_notional"):
        reject(dict(doc,execution=dict(doc["execution"],**{key:"2"})),"POSITION_LIMIT_RECONFIRM_REQUIRED")
        capped=scenario(confirmed_position_basis="OUTCOME_FIFO_PUSD",**{key:"2"})
        assert [x["risk"] for x in capped["receipts"]]==["ACCEPTED_ORDERS","REJECTED:POSITION_LIMIT","REJECTED:POSITION_LIMIT"]
    print("separate strategy and account FIFO cost caps, missing basis refused")
    reject(budget,"exactly one")
    action.pop("shares")
    replayed=run(budget)
    receipt=replayed["receipts"][0]
    assert (receipt["executable_principal"],receipt["grid_dust"],receipt["fee_reserve"])==("0.999998","0.000002","0")
    order=replayed["simulation"]["orders"][0]
    assert order["qty"] is None and order["buy_budget"]["max_total"]=="1" and order["filled_qty"]=="1.851848",order
    edge=copy.deepcopy(budget)
    edge["execution"]["min_notional"]="1"
    assert run(edge)["receipts"][0]["risk"]=="INVALID_GRID_OR_MINIMUM"
    budget["execution"]["time_in_force"]="FOK"
    unfilled=run(budget)["simulation"]["orders"][0]
    assert unfilled["venue_disposition"]=="FOK_UNFILLED" and unfilled["filled_qty"]=="0",unfilled
    action["total_pusd"]="1.674"
    full=run(budget)["simulation"]["orders"][0]
    assert full["filled_qty"]=="3.1",full
    print("budget FAK with grid dust, budget FOK unfillable dust and exact fill, mixed sizing rejected")
    events=sorted(rows["x"]+rows["y"],key=lambda e:e["available_at_ns"])
    assert worker_trace(doc["plan"],events)==result["trace"]
    wall=copy.deepcopy(doc["plan"])
    t=time.time_ns()+500_000_000
    wall["clock"].update(start_ns=t,end_ns=t+300_000_000)
    quiet=worker_trace(wall,[],"--interval-shadow")
    assert len(quiet)==3 and not any(a["intent_id"] for q in quiet for a in q["actions"])
    print("Worker normalized injection matches Replay, three silent timer ticks, no send")
    # A paired snapshot and delta keep the same producer, sequence and book.
    def changed(seq):
        row=reader.delta(seq)
        row["price_changes"][0].update(side="SELL",price="0.51",size="4")
        row["price_changes"][1].update(side="BUY",price="0.49",size="4")
        return row
    tape=reader.capture([reader.book(),changed(42),changed(43),changed(44)],step_ms=160,offset_ms=1)
    base=doc["feeds"]["y"]["feed"]
    Path(base["path"]).write_text(json.dumps(tape[0])+"\n")
    delta=root/"d.jsonl"
    delta.write_text("".join(json.dumps(e)+"\n" for e in tape[1:]))
    doc["feeds"]["y"]["delta"]=dict(feed=dict(base,path=str(delta),
        binding=dict(tape[1]["binding"],freshness_ns=800_000_000,required_depth=1)))
    src=doc["plan"]["sources"]["y"]
    src["binding"]=src["binding"].replace("BOOK_SNAPSHOT","BOOK")
    def merged(tape):
        return sorted(rows["x"]+tape,key=lambda e:e["available_at_ns"])
    paired=run(doc)
    assert worker_trace(doc["plan"],merged(tape))==paired["trace"]
    assert worker_trace(doc["plan"],merged([tape[0],tape[1],*tape[1:]]))==paired["trace"]
    assert len(paired["simulation"]["summary"]["replayed_state_sha256"])==64
    assert [t["outputs"]["y"] for t in paired["trace"]]==["0.54","0.51","0.51"]
    changed_at_arrival=scenario(send_delay_ns=90_000_000)
    assert changed_at_arrival["receipts"][0]["request"]["ask"]=="0.54"
    assert changed_at_arrival["simulation"]["orders"][0]["arrival_book"]["remaining_ask"]=="0.51"
    assert changed_at_arrival["simulation"]["fills"][0]["price"]=="0.51"
    gap=reader.capture([reader.book(),reader.delta(42),reader.delta(44),
        reader.book(epoch=reader.epoch,seq=45)],step_ms=80,offset_ms=1)
    ticks=worker_trace(doc["plan"],merged(gap))
    assert [t["outputs"]["y"] for t in ticks]==["0.54",{"error":"GAP"},"0.54"]
    assert [bool(t["actions"][0]["intent_id"]) for t in ticks]==[True,False,True]
    print("paired book replay equals Worker, 0.54 decision / 0.51 arrival fill, GAP blocks until rebuild")
    verify_mcp(root,doc,paired)
    # An actual wall clock on controlled, current-time Reader messages.
    ts=time.time_ns()//1_000_000-5
    current=reader.capture(["100"],spot=True,start_ms=ts)+reader.capture([reader.book()],start_ms=ts+1)
    active=copy.deepcopy(wall)
    for src in active["sources"].values():
        src["max_age_ns"]=8_000_000_000
    t=time.time_ns()+650_000_000
    active["clock"].update(start_ns=t,end_ns=t+300_000_000,late_budget_ns=200_000_000)
    ticks=worker_trace(active,current,"--interval-shadow")
    assert len(ticks)==3 and all(q["actions"][0]["reason"]=="SHADOW_ONLY" for q in ticks),ticks
    assert all(q["sources"]["y"]["point"]["available_at_ns"]>current[1]["available_at_ns"] for q in ticks)
    print("wall-clock Worker stamped first availability and emitted three read-only signals")

if __name__=="__main__":
    with tempfile.TemporaryDirectory() as tmp:
        verify(Path(tmp))
