"""Exercise the rollover Worker with local Reader output. No external connections."""
import json
import subprocess
import time
from pathlib import Path

import reader

worker = reader.reader.with_name("myrmeon-strategy-worker" + reader.reader.suffix)
ms = 1_000_000
base = 1797120000000
second = dict(reader.market, id="11", conditionId="0x" + "2"*64, positionIds=["102", "103"])
claim = json.loads(subprocess.check_output(
    [reader.reader, "--polymarket-claims"], input=json.dumps([second]).encode()))[0]["outcomes"][0]


def run(header, rows, wall=False, error=None):
    mode = "--interval-rollover-" + ("shadow" if wall else "recorded")
    tape = "".join(json.dumps(row) + "\n" for row in [header, *rows])
    p = subprocess.run([worker, mode], input=tape, capture_output=True, text=True, timeout=10)
    if error:
        assert p.returncode and error in p.stderr, p.stderr
        return
    assert not p.returncode, p.stderr
    return [json.loads(line) for line in p.stdout.splitlines()]


def key(e):
    return "/".join(e["binding"][k] for k in ("venue", "product", "instrument", "channel"))


def setup(start_ms, wall=False):
    x = reader.capture(["100"], spot=True, start_ms=start_ms)[0]
    a = reader.capture([reader.book()], start_ms=start_ms+1)[0]
    messages = [dict(reader.book(), asset_id="102")]
    if not wall:
        for seq, epoch, snapshot in [
            (42, reader.epoch, False), (44, reader.epoch, False), (45, reader.epoch, True),
            (1, reader.other, False), (1, reader.other, True), (2, reader.other, False),
        ]:
            if snapshot:
                messages.append(dict(reader.book(epoch=epoch, seq=seq), asset_id="102"))
                continue
            delta = reader.delta(seq, epoch)
            for i, change in enumerate(delta["price_changes"]):
                change.update(asset_id=str(102+i), side=["SELL","BUY"][i], price=["0.51","0.49"][i])
            messages.append(delta)
    b = reader.capture(messages, market=second, claim=claim, step_ms=100,
                       start_ms=start_ms + (2 if wall else 750))
    origin = time.time_ns()+220*ms if wall else (start_ms+100)*ms
    duration = (300 if wall else 700)*ms
    plan = json.loads(Path(__file__).with_name("dual.json").read_text())
    plan["sources"]["x"].update(binding=key(x), max_age_ns=5_000*ms, unit="USDT")
    plan["sources"]["y"].update(max_age_ns=5_000*ms, unit="pUSD")
    plan["nodes"] = plan["nodes"][:2] + [
        dict(id="threshold", op="const", value="99", unit="USDT"),
        dict(id="signal", op="ge", args=["x","threshold"]),
        dict(id="cap", op="const", value="0.62", unit="pUSD")]
    plan.update(outputs=["x","y"], actions=[dict(plan["actions"][0], condition="signal",
                                                limit="cap", confirm=2, attempts=1)])
    calendar = dict(schema="interval-rollover/1", origin_ns=origin, duration_ns=duration,
                    preload_ns=duration, family="pair", outcomes=dict(y="Yes"),
                    references=dict(x=str(x["source_generation"])), template=plan)
    def meta(name, event, t, at):
        market = dict(family="pair", id=name, start_ns=t, end_ns=t+duration,
                      bindings=dict(Yes=key(event).replace("BOOK_SNAPSHOT","BOOK")))
        return dict(available_at_ns=at, observation=dict(type="metadata", market=market, eligible=True))
    first = meta("A", a, origin, start_ms*ms)
    nxt = meta("B", b[0], origin+duration, (start_ms+(2 if wall else 750))*ms)
    return dict(calendar=calendar, through_ns=origin+duration*2-1), [first,x,a,nxt,*b]


def ids(trace):
    return [(t["market_id"],t["t"],a["intent_id"]) for t in trace if t["type"]=="tick"
            for a in (t["decision"] or {}).get("actions",[]) if a["intent_id"]]


header, rows = setup(base)
trace = run(header, rows)

origin = header["calendar"]["origin_ns"]
assert [(name,t-origin) for name,t,_ in ids(trace)] == [("A",100*ms),("B",800*ms)]
assert all(t["decision"]["outputs"]["x"] == "100" for t in trace)
assert [t["decision"]["outputs"]["y"] for t in trace[7:]] == [
    "0.54","0.51",{"error":"GAP"},"0.54",{"error":"GAP"},"0.54","0.51"]
assert [t["status"] for t in trace[7:]] == [
    "SELECTED","SELECTED","BOOK_UNREADY","SELECTED","BOOK_UNREADY","SELECTED","SELECTED"]
assert run(header, rows[:6]+rows[5:]) == trace
detached = run(header,rows[:4]+[rows[5]])
assert all(t["status"]=="BOOK_UNREADY" for t in detached[7:])
run(dict(header,calendar=dict(header["calendar"],references={"x":"2"})),
    rows[:2],error="generation")
run(header,rows[:6]+[rows[4]],error="sequence conflict")
print("14 ticks, one inherited reference, fresh confirmation and attempt per market, NEX gap and epoch repaired")
receipt = dict(available_at_ns=header["through_ns"], observation=dict(
    type="receipt",intent_id=ids(trace)[0][2],receipt_id="late",status="observed"))
rows.append(receipt)
expected = run(header,rows)
assert expected[-1]["owner"]["market_id"] == "A"
for split in (5,6,7,9,11):
    partial = run(header, rows[:split]+[dict(checkpoint=True)])
    index = next(i for i,t in enumerate(partial) if t["type"]=="checkpoint")
    cp = partial[index]
    resume = dict(header, prefix=cp["prefix"],resume=cp["resume"])
    assert partial[:index]+run(resume,rows[split:]) == expected
run(dict(resume,prefix="bad"),[],error="fingerprint mismatch")
run(dict(resume,resume=dict(cp["resume"],digest="bad")),[],error="checkpoint version/digest")
run(header,rows[:2]+[dict(rows[2],digest="bad")],error="digest")
print("five process restarts match uninterrupted trace including late A receipt, bad digest/prefix rejected")
alt = json.loads(json.dumps(rows[0]))
alt["available_at_ns"] = origin+50*ms
alt["observation"]["market"]["id"] = "replacement"
alt["observation"]["market"]["bindings"]["Yes"] = "other/BOOK"
withdraw = dict(alt,available_at_ns=origin+150*ms,observation=dict(rows[0]["observation"],eligible=False))
blocked = run(header,rows[:3]+[alt,withdraw])
assert not ids(blocked)
assert [t["status"] for t in blocked[:3]] == ["SELECTED","AMBIGUOUS_METADATA","MARKET_CHANGED"]
print("ambiguous metadata blocks, replacement cannot steal pinned window")
wall, current = setup(time.time_ns()//ms-10,True)
with subprocess.Popen([worker,"--interval-rollover-shadow"],stdin=subprocess.PIPE,
                      stdout=subprocess.PIPE,text=True) as child:
    def write(batch):
        for row in batch:
            print(json.dumps(row),file=child.stdin,flush=True)
    write([wall,*current[:3]])
    first = json.loads(child.stdout.readline())
    write(current[3:])
    output,_ = child.communicate(timeout=5)
    live = [first,*map(json.loads,output.splitlines())]
    assert child.returncode == 0 and [name for name,_,_ in ids(live)] == ["A","B"], live
    assert len(live) == 6
print("wall shadow crossed two windows with six real timer ticks, no execution")
