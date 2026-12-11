"""Normalize recorder receipts for Myrmeon's eight-decimal native history reader."""
import argparse
import hashlib
import json
import subprocess
from decimal import Decimal, ROUND_HALF_EVEN
from pathlib import Path

def canonical(obj):
    return json.dumps(obj, ensure_ascii=False, sort_keys=True, separators=(",",":"))

def fixed(number):
    value = Decimal(str(number))
    rounded = value.quantize(Decimal("0.00000001"), rounding=ROUND_HALF_EVEN)
    return format(rounded.normalize(),"f")

def make_event(binding, seq, observed, received, identity, payload, *, provenance="POLYMARKET_PUBLIC_API",
               rules="poll-receipt-local-seq-8dp/1", reason="SAMPLED_HTTP_QUERY",
               timeline="myrmeon-http-receipt", continuity="PARTIAL"):
    row = dict(schema="myrmeon-normalized-market-event/1",binding=binding,
               channel=binding["channel"],schema_version=binding["schema_version"],
               source_generation=1,source_sequence=seq,occurred_at_ns=observed,
               received_at_ns=received,available_at_ns=received,occurrence=identity,
               provenance=provenance,rules_version=rules,
               continuity=continuity,continuity_reason=reason,payload=payload)
    row["digest"] = hashlib.sha256(canonical(row).encode()).hexdigest()
    row["logical_time"] = {"timeline":timeline,"ticks_ns":received}
    return row

def write_dataset(folder, name, binding, events, program, *, content_addressed=False):
    if not events:
        return
    raw = "".join(canonical(e)+"\n" for e in events).encode()
    digest = hashlib.sha256(raw).hexdigest()
    if content_addressed:
        name += "-" + digest[:12]
    jsonl = folder / (name + ".jsonl")
    with jsonl.open("xb") as output:
        output.write(raw)
    meta = dict(dataset_id=name, binding=binding, format="NORMALIZED_MARKET_EVENT_JSONL",
                label="Polymarket sampled "+name, provenance=events[0]["provenance"],
                rules_version=events[0]["rules_version"], sha256=digest)
    request = {"action":"history","offset":0,"limit":1,"feed":{"path":str(jsonl.resolve()),
               **{k:meta[k] for k in ["binding","format","provenance","rules_version"]}}}
    cmd = [program / "bin/myrmeon-replay.exe", "--research"]
    reply = subprocess.run(cmd,input=canonical(request).encode(),capture_output=True)
    if reply.returncode:
        raise RuntimeError(f"Native history rejected {name}: {reply.stderr.decode(errors='replace')}")
    history = json.loads(reply.stdout)
    assert history["total_events"] == len(events)
    jsonl.with_suffix(".meta").write_text(canonical(meta),encoding="utf-8")
    print(name,history["total_events"],history["quality"]["status"])
    return {"id": name, "label": meta["label"], "path": str(jsonl.resolve()), "sha256": digest,
            "binding": binding, "feed": {key: meta[key] for key in ("format", "provenance", "rules_version")}}

def client_levels(levels, descending):
    ordered = sorted(levels,key=lambda r:Decimal(r["price"]),reverse=descending)
    return [{"price":fixed(r["price"]),"qty":fixed(r["size"])} for r in ordered]

def convert(records, folder, program):
    market = records[0]["market"]
    for claim in market["outcomes"]:
        name = f"pm-{market['id']}-o{claim['index']}"
        bindings = {b["channel"]:b for b in claim["source_bindings"]}
        books = [r for r in records if r["kind"]=="book" and r["outcome"]==claim["name"]]
        books.sort(key=lambda r:r["source"]["received_at_ns"])
        events = []
        for seq,record in enumerate(books,1):
            b = record["book"]
            recv = record["source"]["received_at_ns"]
            # REST books have no exchange sequence. update_id names this recorder sample.
            payload = {"kind":"BOOK","is_snapshot":True,"update_id":seq,
                       "bids":client_levels(b["bids"],True),"asks":client_levels(b["asks"],False)}
            events.append(make_event(bindings["BOOK_SNAPSHOT"],seq,int(b["timestamp"])*1000000,
                                     recv,f"http-book:{recv}:{b['hash']}",payload))
        if events:
            write_dataset(folder,name+"-book-"+str(events[0]["received_at_ns"]),bindings["BOOK_SNAPSHOT"],events,program)
        page = next((r for r in records if r["kind"]=="trades"),None)
        if not page:
            continue
        recv = page["source"]["received_at_ns"]
        tape = [t for t in reversed(page["trades"]) if t["token_id"]==claim["asset_id"]]
        events = []
        for seq,t in enumerate(tape,1):
            payload = {"kind":"TRADE","price":fixed(t["price"]),"qty":fixed(t["size"]),"side":t["side"]}
            events.append(make_event(bindings["TRADE"],seq,int(t["timestamp"])*1000000000,recv,
                          f"http-tape:{page['source']['body_sha256']}:{seq}",payload))
        write_dataset(folder,name+"-trade-"+str(recv),bindings["TRADE"],events,program)

if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--program", type=Path, required=True)
    parser.add_argument("recordings",type=Path)
    parser.add_argument("dest",type=Path)
    args = parser.parse_args()
    args.dest.mkdir(exist_ok=True,parents=True)
    for path in sorted(args.recordings.glob("*.jsonl")):
        convert([json.loads(s) for s in path.read_text(encoding="utf-8").splitlines()],args.dest,args.program)
