"""Local timer smoke. Reads no external feed and never opens an account."""
import json, subprocess, sys, time
from pathlib import Path

plan=json.loads(Path(__file__).with_name("dual.json").read_text())
start=time.time_ns()+500_000_000
plan["clock"].update(start_ns=start,end_ns=start+1_000_000_000)
data=[plan]
for key,price in [("x","105"),("y","102")]:
    now=time.time_ns()
    data.append(dict(source=key,id=key,seq=1,occurred_at_ns=now,received_at_ns=now,value=price))
    plan["sources"][key]["max_age_ns"]=2_000_000_000
rows=subprocess.check_output([sys.argv[1],"timer"],text=True,input="".join(json.dumps(x)+"\n" for x in data),timeout=8)
ticks=list(map(json.loads,rows.splitlines()))
assert len(ticks)==10 and not any(t["missed"] for t in ticks)
assert [t["t"]-start for t in ticks if t["actions"][0]["intent_id"]]==[100000000]
print("timer 10 ticks, one read-only intent, 0 missed")
