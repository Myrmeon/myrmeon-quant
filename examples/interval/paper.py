"""Loopback-only interval Paper harness. Usage: paper.py READER_EXE PG_BIN NEW_OUTPUT_DIR."""
from contextlib import contextmanager, ExitStack
from decimal import Decimal
import json
import asyncio
import threading
from pathlib import Path
import secrets
import subprocess
import sys
import time
from types import SimpleNamespace
import pg8000.dbapi as pg
import account
import reader

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "mcp"))
from product_probe import setup, address, save, EXE
from paper_delivery_probe import DeliveryRelay

def load(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))

def until(test):
    end = time.monotonic() + 12
    while time.monotonic() < end:
        if test():
            return
        time.sleep(.03)
    raise TimeoutError(test)

@contextmanager
def database(root, pg_bin):
    """Never use an existing database or an ambient PostgreSQL identity."""
    data = root / "cluster"
    passwd = root / "init.pw"
    params = dict(host="127.0.0.1", port=int(address().split(":")[-1]), user="fixture",
                  password=secrets.token_hex(20), database="postgres")
    passwd.write_text(params["password"] + "\n", encoding="ascii")
    with (root / "pg.log").open("wb") as log:
        opts = dict(stdout=log, stderr=subprocess.STDOUT, creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
        subprocess.run([pg_bin / ("initdb"+EXE), "-D", data, "-U", "fixture", "-A", "scram-sha-256",
                        "--pwfile", passwd, "--no-locale", "-E", "UTF8"], check=True, **opts)
        passwd.unlink()
        ctl = pg_bin / ("pg_ctl"+EXE)
        subprocess.run([ctl, "-D", data, "-o", f"-h 127.0.0.1 -p {params['port']}", "-w", "start"], check=True, **opts)
        try:
            db = pg.connect(**params)
            db.autocommit = True
            db.cursor().execute("CREATE DATABASE interval_test")
            db.close()
            params["database"] = "interval_test"
            save(root/"test.json", dict(pg=params))
            db = pg.connect(**params)
            db.autocommit = True
            try:
                yield db
            finally:
                db.close()
        finally:
            subprocess.run([ctl, "-D", data, "-m", "fast", "-w", "stop"], check=True, **opts)

@contextmanager
def held_reports(venue):
    loop = asyncio.new_event_loop()
    thread = threading.Thread(target=loop.run_forever)
    thread.start()
    relay = DeliveryRelay(venue)
    relay.armed = True
    try:
        addr = asyncio.run_coroutine_threadsafe(relay.start(), loop).result(timeout=5)
        yield relay, addr
    finally:
        try:
            asyncio.run_coroutine_threadsafe(relay.close(), loop).result(timeout=5)
        finally:
            loop.call_soon_threadsafe(loop.stop)
            thread.join()
            loop.close()

def check_replay(plan, triggered, ticks):
    # Each synthetic producer emitted exactly one observation. Reuse the actual
    # Worker admission timestamps, not wire receipt time or the intended grid.
    inputs = sorted((s["point"] for s in triggered["sources"].values()),
                    key=lambda p: (p["available_at_ns"],p["source"]))
    assert {p["source"]: Decimal(p["value"]) for p in inputs} == {"x":Decimal("100"),"y":Decimal("0.54")}
    binary = account.binary.parent / "examples" / ("interval"+EXE)
    replay = subprocess.check_output([binary,"replay"],input="".join(
        json.dumps(row)+"\n" for row in [plan,*inputs]).encode(),timeout=8)
    expected = {row["t"]:row for row in map(json.loads,replay.splitlines())}
    compared=0
    for row in ticks:
        if not row.get("actions") or row["missed"]:
            continue
        actual = {k:v for k,v in row.items() if k not in {"calculation_start_ns","calculation_end_ns"}}
        assert expected[row["t"]]==actual, row["t"]
        compared+=1
    assert compared>=2
    return compared

def exercise(root, db, doc, interrupt, terms=None):
    folder, uid, _ = setup(SimpleNamespace(out=root/(terms[0] if terms else ("lost" if interrupt else "lane")),pg_config=root/"test.json"))
    plan = doc["plan"]
    cfg = load(folder/"service.json")
    cfg.pop("strategy_management")
    inst = reader.claim["instrument"]
    pm = dict(venue="polymarket", instrument=inst, product="PREDICTION_CLAIM")
    x = doc["feeds"]["x"]["feed"]["binding"]
    plan["sources"]["y"]["binding"] = plan["sources"]["y"]["binding"].removesuffix("_SNAPSHOT")
    start = time.time_ns()+1_000_000_000
    plan["clock"].update(start_ns=start, end_ns=start+13_000_000_000, late_budget_ns=350_000_000)
    plan["actions"][0].update(confirm=2, attempts=1)
    for source in plan["sources"].values():
        source["max_age_ns"] = 5_000_000_000
    bindings = [dict(b,freshness_ns=5_000_000_000) for b in
                [x]+[b for b in reader.claim["source_bindings"] if b["channel"].startswith("BOOK_")]]
    pin = dict(schema="interval-paper/1", time_in_force="FAK", plan=plan, bindings=bindings,
               strategy="research-spot", max_price="0.62", tick="0.01", step="0.01", min_qty="1")
    if terms:
        name,tif,shares,budget,expected=terms
        rule=plan["actions"][0]
        if budget:
            rule.pop("shares")
            rule["total_pusd"]=budget
        else:
            rule["shares"]=shares
        next(n for n in plan["nodes"] if n["id"]=="cap")["value"]="0.60"
        pin.update(schema="interval-paper/2", time_in_force=tif, fee_bps=500, max_price="0.60",
                   step="0.000001" if budget else "0.01",order_deadline_ns=cfg["order_deadline_ns"])
    cfg["domain"].update(pm)
    cfg["capital"]["cap"]="10"
    cfg["limits"]["price_band_bps"]=10000
    cfg.update(interval_paper=pin,base=inst, quote="pUSD", fee_bps=500,
               balances={inst:"0","pUSD":"10"}, allocations=[dict(strategy=pin["strategy"],asset="pUSD",amount="10")],
               market_sources=[dict(pm,authorized_scope="data:public:polymarket"),
                               dict(venue=x["venue"],instrument=x["instrument"],product=x["product"],authorized_scope=x["authorized_scope"])])
    save(folder/"service.json",cfg)
    venue=load(folder/"venue.json")
    venue.update(**pm,base=inst,quote="pUSD",fee_bps=500)
    save(folder/"venue.json",venue)
    worker = dict(mode="PAPER",service_addr=cfg["bind"],token=cfg["token"],boot_file=cfg["boot_file"],
                  logical_run=uid,interval_paper=pin,attempt_file=str(folder/"attempt.json"))
    save(folder/"worker.json", worker)
    if terms:
        if terms[0]=="budget-full":
            denied=subprocess.run([account.binary.with_name("myrmeon-trading-service"+EXE),
                                   "--config",folder/"service.json"],capture_output=True,timeout=8)
            assert denied.returncode and b"interval Paper requires" in denied.stderr,denied.stderr
        prepared=json.loads(subprocess.check_output([account.worker,"--interval-paper-manifest",folder/"worker.json"]))
        grant=dict(schema="myrmeon-strategy-execution-authorization/1",authorization_ref="fixture-only",
                   strategy_id=prepared["strategy_id"],strategy_version=prepared["strategy_version"],
                   manifest_digest=prepared["manifest_digest"],max_order_deadline_ns=cfg["order_deadline_ns"],auth_generation=1)
        cfg.update(execution_authorizations=[grant])
        save(folder/"service.json",cfg)
    with ExitStack() as stack:
        def launch(name,exe,ready=True):
            log=stack.enter_context((folder/(name+".log")).open("wb"))
            child=subprocess.Popen([account.binary.with_name("myrmeon-"+exe+EXE),
                                    "--interval-paper" if name=="worker" else "--config",folder/(name+".json")],
                                   stdout=log,stderr=subprocess.STDOUT)
            def stop():
                if child.poll() is None:
                    child.terminate()
                    child.wait(timeout=5)
            stack.callback(stop)
            if ready:
                until(lambda: child.poll() is not None or (folder/(name+"-ready.json")).is_file())
                assert child.poll() is None, name
            return child
        launch("venue","sim-venue")
        launch("journal","journal")
        endpoint = cfg["venue"]["addr"]
        if interrupt:
            relay, cfg["venue"]["addr"] = stack.enter_context(held_reports(venue))
            save(folder/"service.json",cfg)
        server=launch("service","trading-service")
        save(folder/"wrong.json",dict(worker,interval_paper=dict(pin,max_price="0.61")))
        wrong=subprocess.run([account.worker,"--interval-paper",folder/"wrong.json"],capture_output=True,timeout=8)
        assert wrong.returncode!=0 and b"INTERVAL_INSTALL_DENIED" in wrong.stderr,wrong.stderr
        if not interrupt and not terms:
            for bad,reason in [
                (dict(worker,mode="LIVE"),b"explicit interval mode mismatch"),
                (dict(worker,interval_paper=dict(pin,time_in_force="FOK")),b"fixed-share FAK"),
                (dict(worker,interval_paper=dict(pin,bindings=bindings[:-1])),b"subscription mismatch"),
                (dict(worker,interval_paper=dict(pin,total_pusd="2")),b"unknown interval Paper option"),
            ]:
                save(folder/"bad.json",bad)
                check=subprocess.run([account.worker,"--interval-paper",folder/"bad.json"],capture_output=True,timeout=8)
                assert check.returncode!=0 and reason in check.stderr,check.stderr
            assert not Path(worker["attempt_file"]).exists()
        proc=launch("worker","strategy-worker",False)
        until(lambda: proc.poll() is not None or b'INTERVAL_READY' in (folder/"worker.log").read_bytes())
        assert proc.poll() is None, "worker"
        for alias in ("x","y"):
            c=load(folder/"reader.json")
            t=time.time_ns()//1_000_000
            wire=dict(e="aggTrade",E=t,T=t,s="BTCUSDT",a=1,f=1,l=1,p="100",q="0.5",m=False)
            c.update(dataset=str(folder/(alias+".wire")), raw_dir=str(folder/(alias+"-raw")),
                     ready_file=str(folder/(alias+"-ready.json")), start_sequence=1,source_generation=1)
            if alias=="y":
                c.update(venue="polymarket",instrument=inst,polymarket_market=reader.market,
                         authorized_scope="data:public:polymarket",wire_protocol="polymarket",publish_depth=1)
                wire=dict(text=json.dumps(reader.book(timestamp=str(t),market=reader.market["conditionId"])),
                          received_at_ns=t*1000000+1,available_at_ns=t*1000000+2)
            Path(c["dataset"]).write_text(json.dumps(wire)+"\n")
            save(folder/(alias+".json"),c)
            launch(alias,"reader",False)
        def events():
            cur=db.cursor()
            cur.execute("SELECT payload FROM myrmeon_journal.journal_events WHERE stream_id=%s ORDER BY epoch,sequence",("domain:"+uid,))
            return [row[0] for row in cur.fetchall()]
        if interrupt:
            until(lambda: relay.venue_confirmed.is_set() or relay.errors)
            assert not relay.errors,relay.errors
            until(lambda: any(r["payload"].get("state")=="UNKNOWN" for r in events()))
            assert relay.evidence["native_order_frames_forwarded"]==1
            save(folder/"held.json",relay.evidence)
            proc.terminate()
            proc.wait(timeout=5)
        else:
            if not terms:
                assert proc.wait(timeout=20)==0, "worker"
            until(lambda: any(r["type"]=="ORDER_TERMINAL" for r in events()))
        rows=events()
        save(folder/"before.json",rows)
        if terms:
            return check_terms(folder, terms, rows, venue)
        assert sum(r["type"]=="FILL_APPLIED" for r in rows)==int(not interrupt)
        check=subprocess.run([account.worker,"--interval-paper",folder/"worker.json"],capture_output=True,timeout=5)
        assert check.returncode!=0 and b"prior interval attempt" in check.stderr
        ticks=[json.loads(row) for row in (folder/"worker.log").read_text().splitlines()]
        decisions=[r["actions"][0] for r in ticks if r.get("actions")]
        assert sum(a["intent_id"] is not None for a in decisions)==1
        assert any(a["reason"]=="CONFIRMING" for a in decisions)
        submission,=[r for r in ticks if r.get("type")=="PAPER_SUBMITTED"]
        triggered,=[r for r in ticks if r.get("actions") and r["actions"][0]["intent_id"] is not None]
        installed,=[r["payload"] for r in rows if r["type"]=="ORDER_INSTALLED"]
        paired=check_replay(plan,triggered,ticks)
        assert submission["decision_key"]==installed["decision_key"]
        assert submission["intent_id"]==triggered["actions"][0]["intent_id"]
        assert submission["t"]==installed["created_logical_ns"]==triggered["t"]
        assert all(s["point"]["available_at_ns"] < triggered["t"] for s in triggered["sources"].values())
        assert triggered["t"] <= triggered["calculation_start_ns"] <= triggered["calculation_end_ns"] <= submission["ipc_written_ns"]
        assert Decimal(installed["reserved_cash"])==Decimal("1.953")
        if not interrupt:
            assert any(d["ask"]=={"error":"STALE"} and d["intent_id"] is None for d in decisions)
        server.terminate()
        server.wait(timeout=6)
        cfg["venue"]["addr"]=endpoint
        # Independent simulator statement from its trade tape and fixed opening balances.
        tape=[json.loads(row)["payload"] for row in Path(venue["tape_path"]).read_text().splitlines()]
        trade,=[v for v in tape if v.get("native_trade_id")]
        assert trade["side"]=="BUY" and trade["instrument"]==inst
        cash=Decimal("10")-Decimal(trade["qty"])*Decimal(trade["price"])-Decimal(trade["fee"])
        assert cash==Decimal("8.34274")
        cutoff=time.time_ns()
        witness=folder/"witness.json"
        save(witness,dict(schema="myrmeon-account-witness/1",risk_domain=uid,account=uid,venue=pm["venue"],
            product=pm["product"],cutoff_ns=cutoff,coverage=dict(from_ns=0,through_ns=cutoff,complete=True),
            balances=[dict(asset="pUSD",free=str(cash),locked="0"),dict(asset=inst,free=trade["qty"],locked="0")],
            settlements=[],positions=[]))
        cfg["recovery"].update(pg=load(root/"test.json")["pg"],venue_tape=venue["tape_path"],account_witness=str(witness))
        cfg.update(ready_file=str(folder/"restart-ready.json"))
        save(folder/"restart.json",cfg)
        launch("restart","trading-service")
        status={}
        def restored():
            # The status file is refreshed asynchronously. Keep the exact verified sample.
            try:
                current=load(folder/"service-status.json")
            except (FileNotFoundError,PermissionError,json.JSONDecodeError):
                return False
            if current["restore_epoch"]==2 and current["economic_restore_complete"] and current["journal_durable"]==current["seq"]:
                status.update(current)
                return True
            return False
        until(restored)
        assert status["fills"]==1 and status["open_orders"]==0 and status["stopped"]
        # A second Worker with an empty local directory is refused by restored Service history.
        save(folder/"retry.json",dict(worker,attempt_file=str(folder/"retry-attempt.json")))
        retry=subprocess.run([account.worker,"--interval-paper",folder/"retry.json"],capture_output=True,timeout=8)
        assert retry.returncode!=0 and b"INTERVAL_INSTALL_DENIED" in retry.stderr,retry.stderr
        rows=events()
        save(folder/"events.json",rows)
        fill,=[r["payload"] for r in rows if r["type"]=="FILL_APPLIED"]
        assert Decimal(fill["qty"])==3 and Decimal(fill["settlement"]["cost_basis"])==Decimal("1.62")
        assert Decimal(fill["fee"])==Decimal("0.03726"),fill
        assert sum(r["type"]=="ORDER_INSTALLED" for r in rows)==1
        assert sum(r["type"]=="ORDER_TERMINAL" for r in rows)==1
        assert Path(venue["tape_path"]).read_text().count('"native_trade_id"')==1
        save(folder/"verification.json",dict(scenario=folder.name,plan_id=triggered["plan_id"],submission=submission,
            restored_epoch=status["restore_epoch"],restore=status["restore_reason"],durable=status["journal_durable"],
            replay_ticks=paired,unknown_before_exit=interrupt,orders=1,fills=status["fills"],cash=str(cash),quantity=fill["qty"],
            fee=fill["fee"],price=fill["price"],reserved_cash=installed["reserved_cash"],stopped=status["stopped"]))
        print(folder.name,status["restore_reason"],paired,"matched ticks")
        print("Paper",fill["qty"],fill["settlement"]["cost_basis"],fill["fee"],"cash",cash,"epoch 2, retry fenced")

def check_terms(folder, terms, rows, venue):
    name,tif,shares,budget,qty=terms
    installed,=[r["payload"] for r in rows if r["type"]=="ORDER_INSTALLED"]
    terminal,=[r["payload"] for r in rows if r["type"]=="ORDER_TERMINAL"]
    fills=[r["payload"] for r in rows if r["type"]=="FILL_APPLIED"]
    trades=[json.loads(line)["payload"] for line in Path(venue["tape_path"]).read_text().splitlines()
            if json.loads(line)["payload"].get("native_trade_id")]
    reserve=Decimal(budget) if budget else Decimal(shares)*Decimal(".60")*Decimal("1.05")
    assert Decimal(installed["reserved_cash"])==reserve, installed
    assert len(trades)==len(fills)==int(qty>0), (fills,trades)
    assert Decimal(terminal["filled_qty"])==qty, terminal
    assert terminal["state"]==("FILLED" if qty==3 else "CANCELED"),terminal
    cost=Decimal(".54")*qty
    fee=Decimal(".01242")*qty
    if fills:
        assert Decimal(trades[0]["qty"])==Decimal(fills[0]["qty"])==qty
        assert Decimal(trades[0]["fee"])==Decimal(fills[0]["fee"])==fee
        assert Decimal(trades[0]["gross_quote"])==Decimal(fills[0]["settlement"]["cost_basis"])==cost
    result=dict(case=name,tif=tif,shares=shares,budget=budget,reserved=str(reserve),principal=str(cost),
                qty=qty,fee=str(fee),terminal=terminal["state"])
    save(folder/"verification.json",result)
    print(result,flush=True)

if __name__=="__main__":
    root=Path(sys.argv[3]).resolve()
    root.mkdir(exist_ok=False)
    doc,_=account.setup(root)
    with database(root,Path(sys.argv[2]).resolve()) as db:
        if "--terms" in sys.argv:
            import copy
            for case in [("budget-full","FOK",None,"1.701",3),("budget-thin","FOK",None,"3.402",0),
                         ("budget-part","FAK",None,"3.402",4),("shares-thin","FOK","6",None,0),
                         ("shares-full","FOK","3",None,3),("shares-part","FAK","6",None,4)]:
                exercise(root,db,copy.deepcopy(doc),False,case)
        else:
            for interrupt in ([True] if "--lost-only" in sys.argv else [False, True]):
                exercise(root,db,doc,interrupt)
