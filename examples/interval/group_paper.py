"""Run group Paper on loopback only: group_paper.py READER_EXE PG_BIN NEW_OUTPUT_DIR."""
from contextlib import ExitStack
from copy import deepcopy
from decimal import Decimal
import json
from pathlib import Path
import subprocess
import sys
import time
from types import SimpleNamespace

from paper import account, database, EXE, load, reader, save, setup, until

STRATEGY = "research-spot"
SECOND = 1_000_000_000


def configure(root, doc, case):
    folder, uid, _ = setup(SimpleNamespace(out=root/case, pg_config=root/"test.json"))
    cfg = load(folder/"service.json")
    cfg.pop("strategy_management")
    venue = load(folder/"venue.json")
    race = case == "race"
    cash = "4" if race else "10"
    x = doc["feeds"]["x"]["feed"]["binding"]
    markets = [dict(reader.market, conditionId=f"0x{256:064x}", positionIds=["256","257"])]
    if case in ("thin", "carry"):
        markets.append(dict(reader.market, id="11", conditionId=f"0x{512:064x}", positionIds=["512","513"]))
    identities = json.loads(subprocess.check_output(
        [account.binary, "--polymarket-claims"], input=json.dumps(markets).encode(), timeout=8))
    claims = [*identities[0]["outcomes"]]
    if len(markets) > 1:
        claims.append(identities[1]["outcomes"][0])
    instruments = [c["instrument"] for c in claims]
    pm = dict(venue="polymarket", product="PREDICTION_CLAIM", instrument=instruments[0])
    extras = [dict(instrument=i, base=i, quote="pUSD") for i in instruments[1:]]
    cfg["domain"].update(**pm, spot_instruments=[dict(s, strategies=[STRATEGY]) for s in extras])
    cfg["capital"]["cap"] = cash
    cfg["limits"]["price_band_bps"] = 10000
    sources = [dict(pm, instrument=i, authorized_scope="data:public:polymarket") for i in instruments]
    sources.append({k:x[k] for k in ("venue","product","instrument","authorized_scope")})
    cfg.update(base=instruments[0], quote="pUSD", fee_bps=500, market_sources=sources,
               balances=dict(dict.fromkeys(instruments, "0"), pUSD=cash),
               allocations=[dict(strategy=STRATEGY, asset="pUSD", amount=cash)])
    venue.update(**pm, base=instruments[0], quote="pUSD", fee_bps=500,
                 spot_instruments=[dict(s, base_liquidity="1000") for s in extras])
    save(folder/"venue.json", venue)
    slots = []
    # Allow extra time for cold process startup. Start publication near the
    # first tick so the venue ticket remains valid through both windows.
    start = time.time_ns()+(10 if case=="pair" else 3)*SECOND
    for n, claim in enumerate(claims):
        session = n//2
        plan = deepcopy(doc["plan"])
        plan["session"] = f"window-{session}"
        t = start+session*2*SECOND
        plan["clock"].update(start_ns=t, end_ns=t+2*SECOND, late_budget_ns=350_000_000)
        plan["actions"][0].update(confirm=2, attempts=1, shares="6")
        next(node for node in plan["nodes"] if node["id"]=="cap")["value"] = "0.60"
        for source in plan["sources"].values():
            source["max_age_ns"] = 8*SECOND
        plan["sources"]["y"]["binding"] = f"polymarket/PREDICTION_CLAIM/{claim['instrument']}/BOOK"
        book = [b for b in claim["source_bindings"] if b["channel"].startswith("BOOK_")]
        hedge = n==1 and not race
        spec = dict(schema="interval-paper/2", strategy=STRATEGY, plan=plan,
                    bindings=[dict(b, freshness_ns=8*SECOND) for b in [x,*book]],
                    time_in_force="FOK" if hedge else "FAK", max_price="0.60", tick="0.01",
                    step="0.01", min_qty="1", fee_bps=500, order_deadline_ns=cfg["order_deadline_ns"])
        slot = dict(id="ABC"[n], priority=1-n if race else n, max_unhedged="5",
                    market=markets[session], spec=spec)
        if hedge:
            slot.update(after="A", pair_cap="1.3")
        slots.append(slot)
    # Old unpaired cost 2.20968 plus C's 3.78 reservation. Only the cap differs.
    cap = {"thin":"5.98968", "carry":"5.98967"}.get(case, "10")
    pin = dict(schema="interval-paper/3", strategy=STRATEGY, max_loss=cap, slots=slots)
    worker = dict(mode="PAPER", service_addr=cfg["bind"], token=cfg["token"], boot_file=cfg["boot_file"],
                  logical_run=uid, interval_paper=pin, attempt_file=str(folder/"attempt.json"))
    cfg.update(interval_paper=pin, execution_authorizations=[authorization(folder/"worker.json", worker, cfg)])
    save(folder/"service.json", cfg)
    return folder, cfg, venue, worker, claims


def authorization(path, worker, cfg):
    save(path, worker)
    manifest = json.loads(subprocess.check_output(
        [account.worker,"--interval-paper-manifest",path], timeout=8))
    return dict(schema="myrmeon-strategy-execution-authorization/1", authorization_ref="fixture-only",
                 strategy_id=manifest["strategy_id"], strategy_version=manifest["strategy_version"],
                 manifest_digest=manifest["manifest_digest"], max_order_deadline_ns=cfg["order_deadline_ns"],
                 auth_generation=1)


def feed(folder, claims, slots, launch):
    for alias, claim, slot in zip("ABC"[:len(claims)]+"x", claims+[None], slots+[None]):
        cfg = load(folder/"reader.json")
        cfg.update(dataset=str(folder/(alias+".wire")), raw_dir=str(folder/(alias+"-raw")),
                   ready_file=str(folder/(alias+"-ready.json")), start_sequence=1, source_generation=1)
        t = time.time_ns()//1_000_000
        if claim:
            market = slot["market"]
            cfg.update(venue="polymarket", instrument=claim["instrument"], polymarket_market=market,
                       authorized_scope="data:public:polymarket", wire_protocol="polymarket", publish_depth=1)
            book = reader.book(timestamp=str(t), market=market["conditionId"])
            book["asset_id"] = claim["asset_id"]
            if alias=="B" and folder.name in ("thin", "carry"):
                book["asks"][0]["size"] = "2"
            rows = [dict(text=json.dumps(book), received_at_ns=t*1000000+1, available_at_ns=t*1000000+2)]
        else:
            cfg["interval_ms"] = 200
            rows = [dict(e="aggTrade", E=t+i*200, T=t+i*200, s="BTCUSDT", a=i+1, f=i+1, l=i+1,
                         p="100", q="0.5", m=False) for i in range(32)]
        Path(cfg["dataset"]).write_text("".join(json.dumps(r)+"\n" for r in rows))
        save(folder/(alias+".json"), cfg)
        launch(alias, "reader", False)


def verify(folder, rows, venue, claims, worker):
    lines = [json.loads(line) for line in (folder/"worker.log").read_text().splitlines()]
    submitted = [r for r in lines if r.get("type")=="PAPER_SUBMITTED"]
    slots = worker["interval_paper"]["slots"]
    names = [s["id"] for s in slots]
    instruments = {name:c["instrument"] for name,c in zip(names,claims)}
    race = folder.name=="race"
    expected = {"race":["B"], "carry":["A","B"]}.get(folder.name, names)
    filled = {"thin":["A","C"], "carry":["A"]}.get(folder.name, expected)
    orders = [r["payload"] for r in rows if r["type"]=="ORDER_INSTALLED"]
    fills = [r["payload"] for r in rows if r["type"]=="FILL_APPLIED"]
    terminal = [r["payload"] for r in rows if r["type"]=="ORDER_TERMINAL"]
    tape = [json.loads(line)["payload"] for line in Path(venue["tape_path"]).read_text().splitlines()]
    trades = [t for t in tape if t.get("native_trade_id")]
    assert [o["instrument"] for o in orders]==[instruments[k] for k in expected], orders
    assert [t["instrument"] for t in trades]==[instruments[k] for k in filled], trades
    assert len(terminal)==len(expected) and len(fills)==len(trades)
    assert [r["slot_id"] for r in submitted]==(["B","A"] if race else names), submitted
    receipts = [r["receipt"] for r in lines if r.get("type")=="DECISION_RECEIPT"]
    assert [r["decision_key"] for r in receipts]==[r["decision_key"] for r in submitted]
    codes = [r["disposition"]["code"] for r in receipts]
    assert codes==[None]*len(expected)+{"race":["INSUFFICIENT_FUNDS"],"carry":["PORTFOLIO_LOSS"]}.get(folder.name, []), codes
    if race:
        assert submitted[0]["t"]==submitted[1]["t"]
    else:
        first = next(i for i,r in enumerate(lines) if r.get("type")=="INTERVAL_SETTLED" and r["slot_id"]=="A")
        assert Decimal(lines[first]["filled_qty"])==4 and first<lines.index(submitted[1])
    for name, order, end in zip(expected, orders, terminal):
        proposal, = [r for r in submitted if r["slot_id"]==name]
        assert proposal["decision_key"]==order["decision_key"]
        clock = slots[names.index(name)]["spec"]["plan"]["clock"]
        assert clock["start_ns"]<=order["created_logical_ns"]<clock["end_ns"]
        hedge = name=="B" and not race
        assert Decimal(order["qty"])==(4 if hedge else 6)
        assert Decimal(order["reserved_cash"])==Decimal(order["qty"])*Decimal(".63")
        assert Decimal(end["filled_qty"])==(4 if name in filled else 0)
        assert end["state"]==("FILLED" if hedge and name in filled else "CANCELED")
        assert Decimal(proposal["shares"])==Decimal(order["qty"])
        assert proposal["time_in_force"]==("FOK" if hedge else "FAK")
    settled = [r for r in lines if r.get("type")=="INTERVAL_SETTLED"]
    assert [r["slot_id"] for r in settled]==expected
    for notice, end in zip(settled, terminal):
        assert notice["state"]==end["state"]
        assert Decimal(notice["filled_qty"])==Decimal(end["filled_qty"])
        assert Decimal(notice["cost"])==Decimal(end["filled_qty"])*Decimal(".55242")
    if "C" in names:
        # A single continuously running spot Reader advances across sessions.
        def spot_seq(name):
            tick, = [r for r in lines if r.get("actions") and r["slot_id"]==name and r["actions"][0]["intent_id"]]
            return tick["sources"]["x"]["point"]["seq"]
        assert spot_seq("C")>spot_seq("A")
    balances = dict.fromkeys(instruments.values(), "0")
    cash = Decimal("4" if race else "10")
    for trade, fill in zip(trades, fills):
        assert trade["side"]=="BUY" and Decimal(trade["qty"])==Decimal(fill["qty"])==4
        assert Decimal(trade["gross_quote"])==Decimal(fill["settlement"]["cost_basis"])==Decimal("2.16")
        assert Decimal(trade["fee"])==Decimal(fill["fee"])==Decimal(".04968")
        balances[trade["instrument"]] = trade["qty"]
        cash -= Decimal(trade["gross_quote"])+Decimal(trade["fee"])
    balances["pUSD"] = str(cash)
    return dict(case=folder.name, orders=expected, filled=filled, balances=balances,
                submissions=submitted, codes=codes, settled=settled,
                max_loss=worker["interval_paper"]["max_loss"], terminals=[r["state"] for r in terminal])


def exercise(root, doc, db, case):
    folder, cfg, venue, worker, claims = configure(root, doc, case)
    uid = worker["logical_run"]

    def events():
        cur = db.cursor()
        cur.execute("SELECT payload FROM myrmeon_journal.journal_events WHERE stream_id=%s ORDER BY epoch,sequence",
                    ("domain:"+uid,))
        return [row[0] for row in cur.fetchall()]

    with ExitStack() as stack:
        def launch(name, exe, ready=True):
            log = stack.enter_context((folder/(name+".log")).open("wb"))
            proc = subprocess.Popen([account.binary.with_name("myrmeon-"+exe+EXE),
                                     "--interval-paper" if name=="worker" else "--config", folder/(name+".json")],
                                    stdout=log, stderr=subprocess.STDOUT)

            def stop():
                if proc.poll() is None:
                    proc.terminate()
                    proc.wait(timeout=5)
            stack.callback(stop)
            if ready:
                until(lambda: proc.poll() is not None or (folder/(name+"-ready.json")).is_file())
                assert proc.poll() is None, name
            return proc

        launch("venue", "sim-venue")
        launch("journal", "journal")
        server = launch("service", "trading-service")
        proc = launch("worker", "strategy-worker", False)
        until(lambda: proc.poll() is not None or b"INTERVAL_READY" in (folder/"worker.log").read_bytes())
        assert proc.poll() is None, "worker"
        slots = worker["interval_paper"]["slots"]
        time.sleep(max(0, (slots[0]["spec"]["plan"]["clock"]["start_ns"]-time.time_ns())/SECOND-1))
        feed(folder, claims, slots, launch)
        rc = proc.wait(timeout=16)
        rows = events()
        save(folder/"before.json", rows)
        assert rc==0 and Path(worker["attempt_file"]).exists(), rc
        result = verify(folder, rows, venue, claims, worker)
        server.terminate()
        server.wait(timeout=5)
        cutoff = time.time_ns()
        witness = folder/"witness.json"
        save(witness, dict(schema="myrmeon-account-witness/1", risk_domain=uid, account=uid,
             venue=venue["venue"], product=venue["product"], cutoff_ns=cutoff,
             coverage=dict(from_ns=0, through_ns=cutoff, complete=True), settlements=[], positions=[],
             balances=[dict(asset=k, free=v, locked="0") for k,v in result["balances"].items()]))
        cfg["recovery"].update(pg=load(root/"test.json")["pg"], venue_tape=venue["tape_path"],
                               account_witness=str(witness))
        cfg.update(ready_file=str(folder/"restart-ready.json"))
        retry_cfg = dict(worker, attempt_file=str(folder/"retry-attempt.json"))
        if case=="carry":
            # The restarted Service, grant and Worker all agree on the new
            # manifest. A prior version still owns four unpaired shares.
            changed = deepcopy(worker["interval_paper"])
            changed["max_loss"] = "10"
            changed["slots"][2]["priority"] = 3
            retry_cfg["interval_paper"] = changed
            old = cfg["execution_authorizations"][0]
            new = authorization(folder/"retry.json", retry_cfg, cfg)
            assert old["strategy_version"]!=new["strategy_version"]
            cfg.update(interval_paper=changed, execution_authorizations=[new])
            result.update(old_version=old["strategy_version"], retry_version=new["strategy_version"])
        else:
            save(folder/"retry.json", retry_cfg)
        save(folder/"restart.json", cfg)
        launch("restart", "trading-service")
        status = {}

        def restored():
            try:
                sample = load(folder/"service-status.json")
            except (FileNotFoundError, PermissionError, json.JSONDecodeError):
                return False
            if sample["restore_epoch"]==2 and sample["economic_restore_complete"] and sample["journal_durable"]==sample["seq"]:
                status.update(sample)
                return True
            return False

        until(restored)
        assert status["fills"]==len(result["filled"]) and status["open_orders"]==0 and status["stopped"]
        retry = subprocess.run([account.worker, "--interval-paper", folder/"retry.json"], capture_output=True, timeout=8)
        assert retry.returncode and b"INTERVAL_INSTALL_DENIED" in retry.stderr, retry.stderr
        after = events()
        save(folder/"events.json", after)
        for kind in ("ORDER_INSTALLED", "FILL_APPLIED", "ORDER_TERMINAL"):
            assert [r for r in rows if r["type"]==kind]==[r for r in after if r["type"]==kind]
        result.update(epoch=status["restore_epoch"], restore=status["restore_reason"], retry=retry.stderr.decode())
        if case=="pair":
            # Keep the selected claim (256) valid and alter only the unused
            # opposite outcome. Use one slot to exclude cross-slot conflicts.
            bad = deepcopy(worker)
            bad["interval_paper"]["slots"] = bad["interval_paper"]["slots"][:1]
            authorization(folder/"valid-pair.json", bad, cfg)
            bad["interval_paper"]["slots"][0]["market"]["positionIds"][1] = "513"
            save(folder/"bad-pair.json", bad)
            denied = subprocess.run([account.worker, "--interval-paper-manifest", folder/"bad-pair.json"],
                                    capture_output=True, timeout=8)
            assert denied.returncode and b"V2 position, on-chain outcome and condition disagree" in denied.stderr, denied.stderr
            result.update(bad_pair=denied.stderr.decode())
        save(folder/"verification.json", result)
        print(case, result["terminals"], result["balances"]["pUSD"], result["restore"], flush=True)


if __name__=="__main__":
    root = Path(sys.argv[3]).resolve()
    root.mkdir(exist_ok=False)
    doc, _ = account.setup(root)
    with database(root, Path(sys.argv[2]).resolve()) as db:
        for case in ("pair", "thin", "carry", "race"):
            exercise(root, doc, db, case)
