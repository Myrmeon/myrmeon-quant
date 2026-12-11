"""Read-only public Polymarket market capture. Sample books and recent trades for explicit market IDs."""
import argparse
import concurrent.futures
import hashlib
import json
import pathlib
import threading
import time
import urllib.request

lock = threading.Lock()

def read(url):
    req = urllib.request.Request(url, headers={"User-Agent": "flow-research/1.0", "Cache-Control":"no-cache"})
    with urllib.request.urlopen(req, timeout=6) as resp:
        body = resp.read()
        return time.time_ns(), json.loads(body), hashlib.sha256(body).hexdigest(), resp.headers.get("date")

def append(path, row):
    with lock:
        with path.open("a", encoding="utf-8") as f:
            f.write(json.dumps(row, separators=(",", ":"))+"\n")

def record_loop(kind, mid, url, filename, hold, until):
    while time.monotonic() < until:
        start = time.time_ns()
        try:
            recv, data, digest, date = read(url)
            row = {"send_ns":start,"recv_ns":recv,"http_date":date,"url":url,"kind":kind,"market_id":mid,"sha256":digest,"body":data}
        except Exception as err:
            row = {"send_ns":start,"recv_ns":time.time_ns(),"kind":kind,"market_id":mid,"error":str(err)}
        append(filename, row)
        time.sleep(hold)

if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=pathlib.Path)
    parser.add_argument("market_ids", nargs="+")
    parser.add_argument("--seconds", type=int, default=60)
    args = parser.parse_args()
    if args.seconds <= 0 or not all(m.isascii() and m.isdecimal() for m in args.market_ids):
        parser.error("Use a positive duration and numeric Gamma market IDs.")
    market_ids, duration, out = args.market_ids, args.seconds, args.output
    out.mkdir(parents=True)
    with concurrent.futures.ThreadPoolExecutor(max_workers=16) as pool:
        metadata = list(pool.map(lambda m: read("https://gamma-api.polymarket.com/markets/"+m)[1],market_ids))
        meta = {"markets":metadata,"start_ns":time.time_ns(),"duration_s":duration}
        (out/"metadata.json").write_text(json.dumps(meta),encoding="utf-8")
        print(out.name, flush=True)
        end = time.monotonic()+duration
        futures=[]
        for m in metadata:
            for token in json.loads(m["clobTokenIds"]):
                futures.append(pool.submit(record_loop, "book", m["id"], "https://clob.polymarket.com/book?token_id="+token, out/"books.jsonl", 2, end))
            url="https://data-api.polymarket.com/v2/trades?limit=100&taker_only=true&condition="+m["conditionId"]
            futures.append(pool.submit(record_loop,"trades",m["id"],url,out/"trades.jsonl",3,end))
        for future in futures:
            future.result()
        (out/"finished.json").write_text(json.dumps({"end_ns":time.time_ns()}))
