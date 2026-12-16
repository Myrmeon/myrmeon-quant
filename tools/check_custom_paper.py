"""Synthetic CUSTOM publisher -> native Reader, Service, Worker and Paper, then archive Replay."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import socket
import tempfile
import time

from check_strategy_paper import ROOT, EXE, cli, demo, fixture, read, save, setup, write_feed
from check_supervised_execution import database, stop_test_supervisor
from research.myrmeon_source import Publisher


def replay_books(out, entries):
    # Keep the original book decision times. CUSTOM availability is stamped
    # by the Reader in real UTC, not the toy clock used by demo.write_book.
    deltas = [r for r in entries if any(e["channel"] == "BOOK_DELTA" for e in r.get("event_occurrences", []))]
    with (out / "book.jsonl").open("w", encoding="utf-8") as stream:
        for bid, event in zip(demo.BIDS, deltas, strict=True):
            row = dict(ts_ns=event["execution_available_at_ns"], bids=[dict(price=str(bid), qty="10")],
                       asks=[dict(price=str(bid + 1), qty="10")])
            print(json.dumps(row), file=stream)


def check(root, args):
    def binary(name):
        return args.bin_dir / ("myrmeon-" + name + EXE)

    out, uid, _ = setup(argparse.Namespace(out=root / "paper", pg_config=root / "test.json"))
    field = "custom.decimal.score"
    value = dict(kind="RAW_FIELD", alias="reference", field=field)
    rules = demo.declarative_rules()
    rules[0]["when"]["items"].append(cli["compare"](value, "EQ", "1"))
    rules[1]["when"] = dict(kind="AND", items=[rules[1]["when"], cli["compare"](value, "EQ", "-1")])
    flags = []
    if args.python or args.rust_process:
        from research.prepare_paper_callback import prepare
        from research.myrmeon_strategy import with_economic_events
        language = "PYTHON" if args.python else "RUST_PROCESS"
        staged = prepare(root/"callbacks",args.rust_process or ROOT/"examples/custom-strategy/inventory_events.py",language=language)
        os.environ["MYRMEON_PAPER_CALLBACK_ROOT"]=staged["MYRMEON_PAPER_CALLBACK_ROOT"]
        flags=["--strategy-profile"]
        rules=with_economic_events(demo.custom_rules(language,staged["source_sha256"]))
        rules[0]["action"]["events"] = True
        values=rules[0]["action"]["inputs"]
        for key,signal,threshold,other in (("entry","1",100,0),("exit","-1",105,200)):
            values[key]={"kind":"SELECT","when":cli["compare"](value,"EQ",signal),
                         "then":demo.constant(threshold),"else":demo.constant(other)}
    scope, book, base, quote, _ = fixture(args, "SPOT", rules)
    reference = dict(venue="custom", product="SPOT", instrument="fixture")
    fields = dict(score="decimal")
    declaration = dict(instrument="fixture", product="SPOT", alias="reference", fields=fields,
                       authorized_scope="data:fixture", freshness_ns=10_000_000_000)
    binding = json.loads(subprocess.check_output([binary("reader"), "--custom-binding"],
                         input=json.dumps(declaration).encode(), timeout=10))
    plan = cli["compose"]("s", scope, book, rules)
    from myrmeon_mcp_product import Product
    from myrmeon_mcp_rustbridge import RustBridge
    bridge=RustBridge(out, binary("unused"),binary("unused"),binary("replay"),binary("control"),out)
    product=Product(out/"catalog.json",out,bridge,"fixture",out/"control.json")
    result = product.call("compose_strategy",dict(plan,custom_sources=[declaration]),None)
    assert result["ok"], result
    assert binding in result["request"]["manifest"]["source_bindings"]
    req = result["request"]
    manifest = req["manifest"]
    digest = next(d["sha256"] for d in result["validation"]["digests"]["values"] if d["name"] == "manifest")
    service = read(out / "service.json")
    service.pop("strategy_management")
    funds = dict(balances={quote: "500", base: "0"},
                 allocations=[dict(strategy="s", asset=quote, amount="500")], fee_bps=10)
    service.update(funds)
    service["capital"]["cap"] = "500"
    service["market_sources"] = [dict(scope, authorized_scope=book["authorized_scope"]),
                                 dict(reference, channels=["CUSTOM"], authorized_scope=binding["authorized_scope"])]
    service["execution_authorizations"] = [dict(schema="myrmeon-strategy-execution-authorization/1",
        authorization_ref="paper-test", strategy_id="s", strategy_version="v1", manifest_digest=digest,
        max_order_deadline_ns=2_000_000_000, auth_generation=1)]
    save(out / "service.json", service)
    save(out / "venue.json", dict(read(out / "venue.json"), **scope, base=base, quote=quote, fee_bps=10))
    connection = dict(service_addr=service["bind"], boot_file=service["boot_file"], token=service["token"])
    save(out / "worker.json", dict(connection, **scope, strategy_id="s", logical_run=uid, mode="PAPER",
        manifest=manifest, program=req["program"], engine="component-plan", decision_triggers=["BOOK_DELTA"],
        source_bindings=manifest["source_bindings"], component_plan=manifest["calculation_plan"],
        state_path=str(out / "worker-state.json"), log_path=str(out / "worker.jsonl"),
        ready_file=str(out / "worker-ready.json")))
    save(out / "reader.json", dict(read(out / "reader.json"), interval_ms=500))
    raw = out / "observations"
    save(out / "custom.json", dict(connection, timeline=service["timeline"], feed_mode="custom",
        venue="custom", instrument="fixture", interval_ms=0, source_generation=1, start_sequence=1,
        ready_file=str(out / "custom-ready.json"), authorized_scope=binding["authorized_scope"],
        raw_dir=str(raw), custom_source=dict(alias="reference", product="SPOT",
        fields=fields, freshness_ns=binding["freshness_ns"], archive_only=False)))
    procs = {}

    def wait(predicate):
        end = time.monotonic() + 15
        while not predicate():
            if time.monotonic() > end or any(p.poll() not in (None, 0) for p in procs.values()):
                for path in [*out.glob("*.log"), out / "worker.jsonl", out / "service-status.json"]:
                    if path.is_file():
                        print(path.name, path.read_bytes()[-1000:])
                raise RuntimeError("Native process failure or timeout")
            time.sleep(.025)

    def start(name, exe):
        with (out / (name + ".log")).open("wb") as log:
            procs[name] = subprocess.Popen([binary(exe), "--config", out / (name + ".json")],
                env=dict(os.environ, MYRMEON_TRACE_DIR=str(out)) if name == "worker" else None,
                stdin=subprocess.PIPE if name == "custom" else subprocess.DEVNULL, stdout=log, stderr=log)
        wait(lambda: (out / (name + "-ready.json")).exists())

    def status():
        return read(out / "service-status.json")

    def trace():
        return [json.loads(line) for line in (out / "worker-trace.jsonl").read_bytes().splitlines(keepends=True)
                if line.endswith(b"\n")]

    supervisor = None
    stream = None
    try:
        if args.supervised:
            with socket.socket() as server:
                server.bind(("127.0.0.1",0))
                server.listen(1)
                server.settimeout(15)
                custom=read(out/"custom.json")
                custom["custom_source"]["publisher_addr"]="127.0.0.1:"+str(server.getsockname()[1])
                save(out/"custom.json",custom)
                components={name:dict(program=str(binary(program)),config=str(out/(key+".json")),
                                      log=str(out/(key+".log"))) for name,key,program in (
                    ("venue","venue","sim-venue"),("journal","journal","journal"),
                    ("service","service","trading-service"),("reader_reference","custom","reader"),
                    ("reader","reader","reader"),("worker","worker","strategy-worker"))}
                save(out/"supervisor.json",dict(product_lane=True,components=components,scenario=[],
                    work_dir=str(out),boot_file=service["boot_file"],report_path=str(out/"supervisor-report.json"),
                    control_addr=service["bind"],token=service["token"],control_token=service["control_token"],
                    mode="PAPER",scope="binance-spot-BTCUSDT",shutdown=False,
                    auto_restart=dict(components=["worker","reader"],max_restarts=1,backoff_ms=250)))
                write_feed(out,"SPOT",None,500,lead=4)
                supervisor=subprocess.Popen([binary("supervisor"),"--config",out/"supervisor.json"],
                    env=dict(os.environ,MYRMEON_TRACE_DIR=str(out)))
                sock,_=server.accept()
                stream=sock.makefile("wb")
                sock.close()
            wait(lambda:(out/"worker-ready.json").exists())
        else:
            start("venue", "sim-venue")
            start("journal", "journal")
            start("service", "trading-service")
            start("worker", "strategy-worker")
            start("custom", "reader")
            stream=procs["custom"].stdin
        assert read(out / "custom-ready.json")["binding"] == binding
        publisher = Publisher(fields, stream)
        publisher.publish(dict(score="1"))
        if not supervisor:
            write_feed(out, "SPOT", None, 500)
            start("reader", "reader")
        wait(lambda: status()["fills"] == 1)
        assert status()["responsibilities"]["positions"][0]["quantity"] == "1"
        publisher.publish(dict(score="-1"))
        wait(lambda: status()["fills"] == 2)
        stream.close()
        if supervisor:
            wait(lambda:(raw/"reader-report.json").exists())
            assert read(out/"supervisor-report.json")["components"]["reader_reference"]["mode"]=="custom"
            wait(lambda:status()["responsibilities"]["journal_durable"]==status()["responsibilities"]["economic_sequence"])
            assert status()["gateway_sent"]==2 and not status()["responsibilities"]["position_count"]
            print("Supervised Paper supplemental Reader and native Worker: two fills, flat")
            return
        wait(lambda: procs["reader"].poll() == procs["custom"].poll() == 0)
        wait(lambda: sum(e["channel"] == "BOOK_DELTA" for row in trace()
                         for e in row.get("event_occurrences", [])) == len(demo.BIDS))
        wait(lambda: status()["responsibilities"]["journal_durable"] == status()["responsibilities"]["economic_sequence"])
        final = status()
        assert final["mode"] == "PAPER" and final["gateway_sent"] == 2 and not final["open_orders"]
        assert not final["responsibilities"]["position_count"] and not final["responsibilities"]["reserved"]
    finally:
        if stream:stream.close()
        if supervisor:stop_test_supervisor(supervisor)
        for p in reversed(list(procs.values())):
            if p.poll() is None:
                p.terminate()
            p.wait(timeout=5)
            if p.stdin:
                p.stdin.close()

    entries = trace()
    if flags:
        rows = [r["event"] for r in entries if r.get("kind") == "STRATEGY_EVENT"]
        keys = [(r["epoch"], r["sequence"]) for r in rows]
        assert keys == sorted(set(keys)), keys
        fills_seen = [r for r in rows if r["kind"] == "FILL_APPLIED"]
        assert len(fills_seen) == 2 and len({r["order_id"] for r in fills_seen}) == 2, rows
        assert sum(r["kind"] == "ORDER_TERMINAL" for r in rows) == 2, rows
        snapshot = json.loads(bytes.fromhex(read(out / "worker-state.json")["state_bytes"]))
        memory = snapshot["callback_memory"]
        assert memory["state"] == "2" and memory["sequence"] == keys[-1][1], memory
        print("Verified ordered callbacks and durable state", [r["kind"] for r in rows])
    received = [e["sequence"] for row in entries for e in row.get("event_occurrences", [])
                if e["channel"] == "CUSTOM" and e["alias"] == "reference"]
    assert received == [1, 2], received
    assert not any(row.get("engine_error") for row in entries)

    def fills(rows):
        return [tuple(row[k] for k in ("side", "qty", "price", "fee", "fee_asset")) for row in rows]

    tape = (json.loads(line)["payload"] for line in (out / "venue-tape.jsonl").read_bytes().splitlines())
    actual = fills(tape)
    rejected = [r for r in entries if r.get("kind") == "RECEIPT"
                and r["disposition"]["disposition"] == "REJECTED"]
    assert not rejected, rejected
    assert actual == [("BUY", "1", "101", "0.101", "USDT"), ("SELL", "1", "105", "0.105", "USDT")], actual
    print("Paper", actual, flush=True)
    quality = read(raw / "reader-report.json")
    assert quality["raw_written"] == 2 and quality["raw_dropped_total"] == 0
    archive, = raw.glob("*.zst")
    config = out / "backtest.json"
    demo.write_config(config, rules)
    replay = dict(read(config), **funds)
    replay["source_bindings"].append(binding)
    replay["historical_feeds"].append(dict(source="reference", path=str(archive),
        format="NORMALIZED_MARKET_EVENT_JSONL", provenance="custom-reader/1", rules_version="myrmeon-custom-observation/1"))
    save(config, replay)
    replay_books(out, entries)
    report = out / "replay-result.json"
    subprocess.run([binary("replay"), *flags, "--config", config, "--out", report],
                   check=True, stdout=subprocess.DEVNULL, timeout=20)
    expected = read(report)
    assert expected["deterministic"] and expected["outcome"]["status"] == "COMPLETE"
    assert fills(expected["fills_log"]) == actual, expected["orders_log"]
    assert demo.balances(expected)["USDT"] == "503.794"
    if flags:
        import hashlib
        assert expected["callback_state_sha256"] == hashlib.sha256(b"2").hexdigest()
    print("Archive Replay", actual, demo.balances(expected), flush=True)
    # With current-cut-only observations, a book decision never sees
    # either earlier CUSTOM value. Missing input must not silently trade.
    replay["source_bindings"][-1]["freshness_ns"] = 0
    save(config, replay)
    stale = out / "stale-result.json"
    subprocess.run([binary("replay"), *flags, "--config", config, "--out", stale],
                   check=True, stdout=subprocess.DEVNULL, timeout=20)
    blocked = read(stale)
    assert blocked["deterministic"] and not blocked["fills"] and not blocked["orders_log"]
    assert demo.balances(blocked)["USDT"] == "500"
    print("Current-cut-only Replay: no orders", flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Assertions required")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", required=True, type=Path)
    parser.add_argument("--pg-bin", required=True, type=Path)
    parser.add_argument("--supervised", action="store_true")
    external=parser.add_mutually_exclusive_group()
    external.add_argument("--python", action="store_true")
    external.add_argument("--rust-process", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="custom-paper-") as folder:
        root = Path(folder)
        with database(root, args.pg_bin):
            check(root, args)
