"""Isolated cross-account Paper stream, crash, idempotency and integrity checks."""
import json
from pathlib import Path
import tempfile
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
BINARY = Path(sys.argv[1]).resolve()


def config():
    plan = json.loads((ROOT / "examples/exit-schedule.synthetic.json").read_text())
    del plan["now_ns"]
    plan["simulation"] = dict(quote="USD", markets={
        "demo-a/spot": dict(market_id="a", product="SPOT", order_type="LIMIT_IOC", limit="99", taker_bps=10),
        "demo-b/perp": dict(market_id="b", product="LINEAR_PERP", order_type="LIMIT_IOC", limit="101", taker_bps=10),
    })
    return dict(schema="myrmeon-paper-exit/1", plan=plan, accounts={
        "demo-a/spot": dict(account="sim-a", entry_price="98", quote_balance="10"),
        "demo-b/perp": dict(account="sim-b", entry_price="103", quote_balance="50"),
    })


def frame(i):
    return dict(sequence=i, frame=dict(now_ns=i * 1000000000, books={
        "a":dict(bids=[dict(price="100", qty="8")], asks=[]),
        "b":dict(bids=[], asks=[dict(price="101", qty="12")]),
    }))


def send(p, msg):
    p.stdin.write(json.dumps(msg)+"\n")
    p.stdin.flush()
    return json.loads(p.stdout.readline())


def launch(cfg, folder):
    return subprocess.Popen([BINARY, cfg, folder], text=True, stdin=subprocess.PIPE,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE)


def main(root):
    cfg = root / "config.json"
    cfg.write_text(json.dumps(config()))
    folder = root / "recovery"
    first = dict(frame(1), defer_confirmation=True)
    with launch(cfg, folder) as p:
        pending = send(p, first)
        assert pending["status"]=="AWAITING_CONFIRMATION"
        assert pending["accounts"]["demo-a/spot"]["reserved_quantity"]=="2"
        assert pending["accounts"]["demo-b/perp"]["reserved_quantity"]=="3"
        with launch(cfg, folder) as conflict:
            conflict.communicate("",timeout=10)
            assert conflict.returncode!=0
        p.kill()
    with launch(cfg, folder) as p:
        p.communicate(json.dumps(frame(1))+"\n",timeout=10)
        assert p.returncode!=0, "conflicting retry while pending"
    with launch(cfg, folder) as p:
        assert send(p, {"status":True})==pending
        assert send(p, first)["duplicate"]
        assert send(p, frame(2))["blocked"]
        result=send(p, {"confirm":1})
        assert result["fees"]=="0.503"
        assert send(p, {"confirm":1})["duplicate"]
        p.kill()
    with launch(cfg, folder) as p:
        assert send(p, first)["duplicate"]
        for i in range(2,5):
            result=send(p, frame(i))
        assert result["status"]=="DONE"
        a,b=result["accounts"].values()
        assert (a["position"],a["quote_balance"],a["fees"])==("2","809.2","0.8")
        assert (b["position"],b["quote_balance"],b["fees"])==("-2","72.788","1.212")
        assert send(p, frame(4))["duplicate"]
        p.stdin.close()
        assert p.wait(timeout=10)==0
    with launch(cfg,root/"baseline") as p:
        for i in range(1,5):
            normal=send(p,frame(i))
        assert result==normal
        p.stdin.close()
        assert p.wait(timeout=10)==0
    with launch(cfg,folder) as p:
        p.communicate(json.dumps(frame(1))+"\n",timeout=10)
        assert p.returncode!=0
    with (folder/"paper.jsonl").open("ab") as f:
        f.write(b'{"broken"')
    with launch(cfg,folder) as p:
        p.communicate("",timeout=10)
        assert p.returncode!=0
    with launch(cfg, root / "stream") as p:
        for i in range(1, 1002):
            packet = frame(i)
            packet["frame"]["now_ns"] = i * 4_000_000
            stream = send(p, packet)
        assert stream["accounts"] == result["accounts"]
        p.kill()
    with launch(cfg, root / "stream") as p:
        restored = send(p, {"status": True})
        assert restored["committed_sequence"] == 1001
        assert restored["accounts"] == result["accounts"]
        p.stdin.close()
        assert p.wait(timeout=10)==0
    journal=root/"stream"/"paper.jsonl"
    backup=journal.with_suffix(".bak")
    journal.rename(backup)
    with launch(cfg, root/"stream") as p:
        p.communicate("",timeout=10)
        assert p.returncode!=0 and not journal.exists()
    journal.touch()
    with launch(cfg, root/"stream") as p:
        p.communicate("",timeout=10)
        assert p.returncode!=0 and not journal.stat().st_size
    print(json.dumps(result["accounts"]))


if __name__=="__main__":
    with tempfile.TemporaryDirectory() as tmp:
        main(Path(tmp))
