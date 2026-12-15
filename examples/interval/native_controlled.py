"""Offline interval-controlled conformance. Usage: native_controlled.py READER_EXE PG_BIN NEW_DIR."""
import asyncio
from contextlib import closing
from copy import deepcopy
from decimal import Decimal
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import time
from types import SimpleNamespace
import uuid

if not __debug__:
    raise RuntimeError("This test requires enabled assertions")
ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools"))
MODE = "LIVE_CONTROLLED"


from eth_account import Account
from paper import account, reader, database, setup, save, load, EXE
from check_polymarket_budget_service import Children, until, read_lines

BIN = account.binary.parent
DEADLINE = 4_000_000_000


def binary(name):
    return BIN / ("myrmeon-" + name + EXE)


def fixture(children, cfg):
    folder = children.run
    profile = folder / "isolated-profile"
    profile.mkdir()
    children.env.update(LOCALAPPDATA=str(profile), XDG_DATA_HOME=str(profile))
    credentials = dict(api_key=str(uuid.uuid4()), api_secret="fixture-" + uuid.uuid4().hex,
                       passphrase="fixture-" + uuid.uuid4().hex, wallet_seed="fixture-" + uuid.uuid4().hex)
    maker = Account.from_key(hashlib.sha256(credentials["wallet_seed"].encode()).digest()).address
    ident = "fixture-" + uuid.uuid4().hex
    req = dict(action="put", command_id=uuid.uuid4().hex, account_id=ident, expected_revision=0,
               venue="polymarket", product="PREDICTION_CLAIM", environment=MODE,
               account_scope=maker, signature_type="EOA", credentials=credentials)
    output = subprocess.check_output([binary("control"), "credentials", "apply"],
                                     input=json.dumps(req).encode(), env=children.env, timeout=10)
    assert not any(v.encode() in output for v in credentials.values())
    assert json.loads(output)["account"]["verification"] == "NOT_TESTED"
    cfg["domain"]["account"] = ident
    cfg["venue"].update(credential_ref=ident, credential_revision=1)
    children.start("peer", [sys.executable, ROOT/"tools"/"polymarket_native_peer.py", folder], credentials)


def pin_for(doc, tif):
    plan = deepcopy(doc["plan"])
    plan["sources"]["y"]["binding"] = plan["sources"]["y"]["binding"].removesuffix("_SNAPSHOT")
    start = time.time_ns() + 2_000_000_000
    plan["clock"].update(start_ns=start, end_ns=start+18_000_000_000, late_budget_ns=600_000_000)
    rule = plan["actions"][0]
    rule.pop("shares")
    rule.update(confirm=2, attempts=1, total_pusd="5.5")
    next(n for n in plan["nodes"] if n["id"] == "cap")["value"] = "0.50"
    for src in plan["sources"].values():
        src["max_age_ns"] = 5_000_000_000
    sources = [doc["feeds"]["x"]["feed"]["binding"]]
    sources.extend(b for b in reader.claim["source_bindings"] if b["channel"].startswith("BOOK_"))
    return dict(schema="interval-controlled/1", time_in_force=tif, plan=plan, market=reader.market,
                bindings=[dict(b, freshness_ns=5_000_000_000) for b in sources], strategy="research-spot",
                max_price="0.50", tick="0.01", step="0.000001", min_qty="1",
                fee_bps=1000, order_deadline_ns=DEADLINE)


def publish(folder, alias, inst):
    cfg = load(folder/"reader.json")
    t = time.time_ns() // 1_000_000
    wire = dict(e="aggTrade", E=t, T=t, s="BTCUSDT", a=1, f=1, l=1, p="100", q="0.5", m=False)
    cfg.update(dataset=str(folder/(alias+".wire")), raw_dir=str(folder/(alias+"-raw")),
               ready_file=str(folder/(alias+"-ready.json")), start_sequence=1, source_generation=1)
    if alias == "y":
        cfg.update(venue="polymarket", instrument=inst, polymarket_market=reader.market,
                   authorized_scope="data:public:polymarket", wire_protocol="polymarket", publish_depth=1)
        book = reader.book(timestamp=str(t), market=reader.market["conditionId"])
        book["asset_id"] = reader.claim["asset_id"]
        book["asks"] = [dict(price="0.50", size="100")]
        wire = dict(text=json.dumps(book), received_at_ns=t*1000000+1, available_at_ns=t*1000000+2)
    Path(cfg["dataset"]).write_text(json.dumps(wire)+"\n")
    save(folder/(alias+".json"), cfg)


async def case(root, db, doc, tif, partial=False):
    name = "partial-lost-response" if partial else tif.lower()
    folder, uid, _ = setup(SimpleNamespace(out=root/name, pg_config=root/"test.json"))
    children = Children(folder)
    cfg = load(folder/"service.json")
    cfg.pop("strategy_management")
    inst = reader.claim["instrument"]
    pm = dict(venue="polymarket", instrument=inst, product="PREDICTION_CLAIM")
    cfg["domain"].update(pm)
    cfg["capital"]["cap"] = "20"
    cfg["limits"]["price_band_bps"] = 10000
    save(folder/"peer.json", dict(case=name, tif=tif, version="v2", negative_risk=False,
         asset_id=reader.claim["asset_id"], condition=reader.market["conditionId"], managed_credentials=True))

    def events():
        with closing(db.cursor()) as cur:
            cur.execute("SELECT payload FROM myrmeon_journal.journal_events WHERE stream_id=%s ORDER BY epoch,sequence",
                        ("domain:"+uid,))
            return [r[0] for r in cur.fetchall()]

    def start(role, exe):
        children.start(role, [binary(exe), "--config", folder/(role+".json")])

    def witness():
        rows = read_lines(folder/"peer.jsonl")
        assert not any("error" in r for r in rows), [r for r in rows if "error" in r]
        return rows

    try:
        fixture(children, cfg)
        await children.ready("peer")
        peer_addr = load(folder/"peer-ready.json")
        assert all(v.startswith("127.0.0.1:") and v[10:].isdigit() for v in peer_addr.values())
        cfg["venue"].update(adapter="POLYMARKET_NATIVE_LOOPBACK", addr=peer_addr["clob"],
            polygon_rpc_addr=peer_addr["polygon"], timeout_ms=30000, reconciliation_poll_ms=100,
            ca_der=str(ROOT/"native/myrmeon-runtime/tests/binance_fixture/ca.der"),
            claims=[dict(market=reader.market, asset_id=reader.claim["asset_id"], tick_size="0.01", fee_upper_bps=1000)])
        start("journal", "journal")
        await children.ready("journal")
        pin = pin_for(doc, tif)
        x = pin["bindings"][0]
        cfg.update(mode=MODE, interval_paper=pin, base=inst, quote="pUSD", fee_bps=1000, order_deadline_ns=DEADLINE,
                   balances={inst:"0", "pUSD":"20"}, allocations=[dict(strategy=pin["strategy"],asset="pUSD",amount="20")],
                   market_sources=[dict(pm, authorized_scope="data:public:polymarket"),
                                   {k:x[k] for k in ("venue","instrument","product","authorized_scope")}])
        worker = dict(mode=MODE, service_addr=cfg["bind"], token=cfg["token"], boot_file=cfg["boot_file"],
                      logical_run=uid, interval_paper=pin, attempt_file=str(folder/"attempt.json"))
        save(folder/"worker.json", worker)
        prepared = json.loads(subprocess.check_output([account.worker,"--interval-paper-manifest",folder/"worker.json"],
                                                      env=children.env, timeout=10))
        grant = dict(schema="myrmeon-strategy-execution-authorization/1", authorization_ref="fixture-only",
                     strategy_id=prepared["strategy_id"], strategy_version=prepared["strategy_version"],
                     manifest_digest=prepared["manifest_digest"], max_order_deadline_ns=DEADLINE, auth_generation=1)
        if name == "fak":
            fixed = deepcopy(pin)
            action = fixed["plan"]["actions"][0]
            action.pop("total_pusd")
            action["shares"] = "10"
            # Keep the target token and the other outcome index intact, but
            # encode a foreign condition in the unselected position.
            foreign = deepcopy(pin)
            foreign["market"]["positionIds"][1] = "513"
            for bad, reason in [(dict(worker, mode="PAPER"), b"interval mode mismatch"),
                                (dict(worker, interval_paper=foreign), b"V2 position, on-chain outcome and condition disagree"),
                                (dict(worker, interval_paper=fixed), b"requires total_pusd")]:
                save(folder/"bad.json",bad)
                check = subprocess.run([account.worker,"--interval-paper-manifest",folder/"bad.json"],
                                       env=children.env,capture_output=True,timeout=8)
                assert check.returncode and reason in check.stderr, check.stderr
        cfg.update(execution_authorizations=[grant])
        save(folder/"service.json",cfg)
        start("service","trading-service")
        await children.ready("service")
        accounts = json.loads(subprocess.check_output([binary("control"),"credentials","status"],env=children.env))["accounts"]
        assert len(accounts)==1 and accounts[0]["verification"]=="CONTROLLED_ACCOUNT_VERIFIED" and not accounts[0]["live_enabled"]
        wrong = dict(pin, time_in_force="FAK" if tif=="FOK" else "FOK")
        save(folder/"wrong.json",dict(worker,interval_paper=wrong))
        denied = subprocess.run([account.worker,"--interval-paper",folder/"wrong.json"],env=children.env,capture_output=True,timeout=8)
        assert denied.returncode and b"INTERVAL_INSTALL_DENIED" in denied.stderr, denied.stderr
        assert not Path(worker["attempt_file"]).exists() and not any("post" in r for r in witness())
        children.start("worker",[account.worker,"--interval-paper",folder/"worker.json"])
        await until(lambda: b"INTERVAL_READY" in (folder/"worker.log").read_bytes(), "Worker install")
        for alias in ("x","y"):
            publish(folder,alias,inst)
            start(alias,"reader")
        await until(lambda: any(r.get("method")=="eth_getBlockByNumber" and r["params"][0]=="finalized"
                                for r in witness()), "pre-finality observation")
        await until(lambda: any(r["type"]=="ORDER_ACKNOWLEDGED" for r in events()), "acknowledgement")
        before = events()
        if partial:
            assert any(e["payload"].get("state")=="UNKNOWN" for e in before)
        assert not any(e["type"] in ("FILL_APPLIED","ORDER_TERMINAL") for e in before)
        save(folder/"before.json",before)
        (folder/"allow-finality").touch()
        await until(lambda: any(r["type"]=="ORDER_TERMINAL" for r in events()), "terminal order")
        rows = events()
        save(folder/"events.json",rows)
        installed, = [r["payload"] for r in rows if r["type"]=="ORDER_INSTALLED"]
        terminal, = [r["payload"] for r in rows if r["type"]=="ORDER_TERMINAL"]
        applied, = [r for r in rows if r["type"]=="FILL_APPLIED"]
        fill = applied["payload"]
        peer_rows = witness()
        assert [r["received_tif"] for r in peer_rows if "received_tif" in r]==[tif]
        post, = [r["post"] for r in peer_rows if "post" in r]
        assert applied["order_ref"]==post["metadata"][2:] and fill["native_trade_id"]=="137:"+post["tx"]+":5"
        assert {r["authentication"] for r in peer_rows if "authentication" in r}=={"EOA_L1","ACCOUNT_L2"}
        cost, fee, qty = (3, Decimal(".12"), 12) if partial else (5, Decimal(".2"), 20)
        assert Decimal(installed["reserved_cash"])==Decimal("5.5")
        assert Decimal(fill["qty"])==qty and Decimal(fill["report"]["gross_quote"])==cost and Decimal(fill["fee"])==fee
        assert terminal["state"]==("CANCELED" if partial else "FILLED") and Decimal(terminal["released"])==Decimal("5.5")-cost-fee
        retry = subprocess.run([account.worker,"--interval-paper",folder/"worker.json"],
                               env=children.env,capture_output=True,timeout=8)
        assert retry.returncode and b"prior interval attempt" in retry.stderr
        assert [r["received_tif"] for r in witness() if "received_tif" in r] == [tif]
        ticks = list(map(json.loads,(folder/"worker.log").read_text().splitlines()))
        triggered, = [r for r in ticks if r.get("actions") and r["actions"][0]["intent_id"]]
        assert all(s["point"]["available_at_ns"] < triggered["t"] for s in triggered["sources"].values())
        submitted, = [r for r in ticks if "ipc_written_ns" in r]
        assert submitted["type"] == "CONTROLLED_SUBMITTED"
        assert not any(r.get("type") == "PAPER_SUBMITTED" for r in ticks)
        assert submitted["decision_key"] == installed["decision_key"]
        assert submitted["intent_id"] == triggered["actions"][0]["intent_id"]
        assert submitted["time_in_force"] == tif and submitted["total_pusd"] == "5.5"
        assert triggered["t"] == installed["created_logical_ns"] == submitted["t"]
        assert triggered["t"] <= triggered["calculation_start_ns"] <= triggered["calculation_end_ns"] <= submitted["ipc_written_ns"]
        result = dict(case=name, mode=MODE, tif=tif, posts=1, terminal=terminal["state"], principal=cost,
                      qty=qty, fee=str(fee), released=terminal["released"], before_finality_fills=0,
                      tick=triggered["t"], wrong_tif_denied=True, retry_denied=True, unknown_before_finality=partial,
                      submission=submitted["type"], manifest=prepared["manifest_digest"])
        if name == "fak":
            result.update(foreign_second_condition_denied=True)
        save(folder/"verification.json",result)
        print(result,flush=True)
    finally:
        children.close()


if __name__=="__main__":
    root = Path(sys.argv[3]).resolve()
    root.mkdir(exist_ok=False)
    doc, _ = account.setup(root)
    # The Reader-only sample tokens 100/101 do not encode a V2 condition.
    # Use a synthetic condition with the low byte reserved for outcome index.
    reader.market = dict(reader.market, conditionId=f"0x{256:064x}", positionIds=["256", "257"])
    claims = subprocess.check_output([account.binary, "--polymarket-claims"], input=json.dumps([reader.market]).encode())
    reader.claim = json.loads(claims)[0]["outcomes"][0]
    doc["plan"]["sources"]["y"]["binding"] = f"polymarket/PREDICTION_CLAIM/{reader.claim['instrument']}/BOOK"
    with database(root,Path(sys.argv[2]).resolve()) as db:
        asyncio.run(case(root,db,doc,"FAK"))
        asyncio.run(case(root,db,doc,"FOK"))
        asyncio.run(case(root,db,doc,"FAK",partial=True))
