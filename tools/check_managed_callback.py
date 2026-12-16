"""Real MCP managed Paper regression using three synthetic markets and disposable PostgreSQL."""
import argparse
import asyncio
import json
import os
from pathlib import Path
import runpy
import secrets
import subprocess
import sys
import tempfile
import time
from decimal import Decimal

from check_strategy_paper import ROOT, EXE, cli, demo, setup, save, read, address, fixture, write_feed
from product_probe import Client, StdioServerParameters, HERE, confirm_stopped_worker


async def exercise(args, root, digest, product):
    out, uid, principal = setup(argparse.Namespace(out=root/product, pg_config=root/"pg.json"))
    binaries = args.bin_dir.resolve()
    cfg = read(out/"service.json")
    rules=demo.custom_rules("RUST_PROCESS" if args.rust_process else "PYTHON",digest)
    scope,binding,base,quote,prediction=fixture(args,product,rules)
    lane=scope['venue']+'-'+scope['instrument']
    fee=100 if prediction else 10
    save(out/"control.json",dict(read(out/"control.json"),scope=lane))
    cfg["domain"].update(scope)
    cfg.update(balances={quote:"500",base:"0"},base=base,quote=quote,fee_bps=fee,
               allocations=[dict(strategy="research-spot",asset=quote,amount="500")])
    cfg["limits"]["price_band_bps"]=10000
    cfg["market_sources"]=[dict(scope,authorized_scope=binding["authorized_scope"])]
    reader=dict(read(out/"reader.json"),interval_ms=100,venue=scope["venue"],instrument=scope["instrument"])
    if product=="PERP":
        reader.update(wire_protocol="binance-usdm-perp")
        cfg["perp"]=dict(initial_margin_bps=2000,maintenance_margin_bps=500)
    if prediction:
        reader.update(wire_protocol="polymarket",polymarket_market=prediction[0],authorized_scope=binding["authorized_scope"])
    save(out/"reader.json",reader)
    save(out/"venue.json",dict(read(out/"venue.json"),**scope,base=base,quote=quote,fee_bps=fee))
    cfg["capital"]["cap"]="500"
    cfg["strategy_management"]["managed_strategies"]=["research-spot"]
    save(out/"service.json",cfg)
    env={"PYTHONUTF8":"1","MYRMEON_MCP_PRINCIPAL":principal,
         "MYRMEON_MCP_LIFECYCLE_READY_WAIT_MS":"10000"}
    for key, name in dict(GRANT_FILE="grants.json",APPROVAL_FILE="approvals.json",STATE_DIR="mcp-state",
                          AUDIT_LOG="audit.jsonl",CONTROL_CONFIG="control.json",RESEARCH_CATALOG="catalog.json").items():
        env["MYRMEON_MCP_"+key]=str(out/name)
    for key,name in dict(READER="myrmeon-reader",CONTROL="myrmeon-control",REPLAY="myrmeon-replay",
                         COMPONENTS="examples/list_components",VALIDATOR="examples/validate_strategy_manifest").items():
        env["MYRMEON_MCP_"+key+"_BIN"]=str(binaries/(name+EXE))
    params=StdioServerParameters(command=sys.executable,args=[str(HERE/"myrmeon_mcp_server.py")],cwd=str(ROOT),env=env)
    processes=[]
    async def start(role,binary):
        with (out/(role+".log")).open("wb") as log:
            proc=subprocess.Popen([binaries/("myrmeon-"+binary+EXE),"--config",out/(role+".json")],
                env=dict(os.environ,MYRMEON_PAPER_CALLBACK_ROOT=str(root)),stdout=log,stderr=log)
        processes.append(proc)
        for _ in range(240):
            if (out/(role+"-ready.json")).exists(): return
            if proc.poll() is not None: break
            await asyncio.sleep(.05)
        raise RuntimeError(role+" startup failed")
    async def call(c,name,**kw):
        result=await c.call_tool(name,kw)
        data=result.structured_content or {}
        if result.is_error or not data.get("ok"):
            raise AssertionError((name,data.get("error"),str(data.get("detail"))[:250]))
        return data
    try:
        await start("venue","sim-venue")
        await start("journal","journal")
        await start("service","trading-service")
        async with Client(params,mode="legacy",read_timeout_seconds=45) as client:
            spec=cli["compose"]("research-spot",scope,binding,rules)
            doc=await call(client,"compose_strategy",**spec)
            status=await call(client,"status")
            gen=status["control"]["reply"]["auth_generation"]
            v=doc["validation"]
            manifest=next(i["sha256"] for i in v["digests"]["values"] if i["name"]=="manifest")
            ref="paper-"+secrets.token_hex(10)
            grant=dict(schema="myrmeon-strategy-execution-authorization/1",authorization_ref="test-paper-window",
                       strategy_id="research-spot",strategy_version="v1",manifest_digest=manifest,
                       max_order_deadline_ns=3_000_000_000,auth_generation=gen)
            approval=dict(approval_ref=ref,scope="deploy",action="submit_strategy_plan",approved_by="external-test-parent",
                          mode="PAPER",principal=principal,risk_domain=uid,lane_scope=lane,
                          expires_at_ns=time.time_ns()+120_000_000_000,digest=v["validation_digest"],deadline_authorization=grant)
            save(out/"approvals.json",dict(schema="myrmeon-mcp-approvals/1",approvals=[approval]))
            cmd=dict(command_id="managed-python-01",request=doc["request"],approval_ref=ref)
            # The Service checks Reader bindings at admission. Start the neutral
            # lead-in here, so MCP startup and compilation cannot consume it.
            write_feed(out,product,prediction,100,lead=140,tail=25)
            await start("reader","reader")
            installed=await call(client,"submit_strategy_plan",**cmd)
            assert (await call(client,"submit_strategy_plan",**cmd))["idempotent_replay"]
            info=(await call(client,"get_strategy_versions",strategy_id="research-spot"))["strategies"][0]
            assert info["active"] and info["worker_ready"] and info["manifest_digest"]==manifest,info["stage"]
        # Require both fills to occur after MCP exits.
        assert read(out/"service-status.json")["fills"]==0, "MCP shutdown overlapped input"
        for _ in range(440):
            state=read(out/"service-status.json")
            r=state["responsibilities"]
            if state["fills"]==2 and r["position_count"]==0 and not r["reserved"] and r["journal_durable"]==r["economic_sequence"]:break
            await asyncio.sleep(.05)
        assert state["fills"]==2 and state["gateway_sent"]==2 and not state["open_orders"],state["fills"]
        assert not r["reserved"] and r["position_count"]==0 and r["journal_durable"]==r["economic_sequence"]
        async with Client(params,mode="legacy",read_timeout_seconds=45) as client:
            async def view(section):
                return (await call(client,"get_paper_strategy",strategy_id="research-spot",section=section))["data"]
            fills=await view("fills")
            assets=await view("assets")
            print(product,"MCP",len(fills),"fills",str(assets)[:400],flush=True)
            assert len(fills)==2
            balances={a["asset"]:(Decimal(a["free"]),Decimal(a["reserved"])) for a in assets["balances"]}
            assert balances[quote]==(Decimal("500.976" if prediction else "503.794"),0) and balances.get(base,(0,0))==(0,0),balances
            stopped=await call(client,"request_stop",strategy="research-spot",command_id="stop-managed-test",reason="synthetic completion")
            reply=stopped["reply"]
            if reply.get("final_stop"):
                from myrmeon_mcp_proc import pid_alive
                final=reply["final_stop"]
                assert reply["durable_ack"] and final["stop_effective"]
                for _ in range(260):
                    states=read(out/"service-status.json")["final_stops"]["states"]
                    final=next((s for s in states if s["command_id"]=="stop-managed-test"),final)
                    if final["process_exit"] and not pid_alive(info["worker_pid"]):break
                    await asyncio.sleep(.05)
                assert final["process_exit"] and final["clean_completion"] and final["worker_final_completion"],final
                assert not pid_alive(info["worker_pid"])
                print("Verified durable STOP, final checkpoint and worker exit")
            else:
                await confirm_stopped_worker(info["worker_pid"],reply)
    except Exception:
        for name in ("process.log","reader.log","service.log","worker.jsonl"):
            for f in out.rglob(name):
                print(name,f.read_bytes()[-500:])
        raise
    finally:
        for p in reversed(processes):
            if p.poll() is None:p.terminate()
            p.wait(timeout=8)


def main():
    parser=argparse.ArgumentParser()
    parser.add_argument("--bin-dir",required=True,type=Path)
    parser.add_argument("--pg-bin",required=True,type=Path)
    parser.add_argument("--rust-process",type=Path)
    args=parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="managed-paper-") as name:
        root=Path(name)
        stage=runpy.run_path(str(ROOT/"tools/research/prepare_paper_callback.py"))["prepare"]
        digest=stage(root,args.rust_process or ROOT/"examples/custom-strategy/inventory_target.py",
                     language="RUST_PROCESS" if args.rust_process else "PYTHON")["source_sha256"]
        port=int(address().split(":")[1])
        pg=dict(host="127.0.0.1",port=port,user="managed",password=secrets.token_hex(24),database="postgres")
        save(root/"pg.json",dict(pg=pg))
        (root/"pw").write_text(pg["password"]+"\n")
        def cmd(tool,*params):
            subprocess.run([args.pg_bin/(tool+EXE),*params],check=True,timeout=45,stdout=subprocess.DEVNULL)
        cmd("initdb","-U","managed","--pwfile",root/"pw","-A","scram-sha-256","-D",root/"db","--no-sync","--locale=C","-E","UTF8")
        cmd("pg_ctl","-D",root/"db","-l",root/"server.log","-o",f"-h 127.0.0.1 -p {port}","-w","start")
        try:
            for product in ("PERP","PREDICTION_CLAIM","SPOT"):
                asyncio.run(exercise(args,root,digest,product))
        finally:
            cmd("pg_ctl","-D",root/"db","-m","fast","-w","stop")


if __name__=="__main__":
    main()
