"""Coordinate isolated myrmeon-paper-exit processes. No live control, sockets or credentials."""
import argparse
from contextlib import ExitStack, closing
from fractions import Fraction
import json
from pathlib import Path
import re
import sqlite3
import subprocess
import sys


def text(value):
    return json.dumps(value, allow_nan=False, sort_keys=True, separators=(",", ":"))


def query(child, request):
    child.stdin.write(text(request)+"\n")
    child.stdin.flush()
    line=child.stdout.readline()
    if not line:
        raise RuntimeError("Paper process unavailable. Preserve the directory and restart.")
    return json.loads(line)


def validate(spec):
    if set(spec)!={"schema","services","max_lead_bps"} or spec["schema"]!="paper-group/1":
        raise ValueError("Invalid Paper group")
    plans=spec["services"]
    lead=spec["max_lead_bps"]
    if type(lead)!=int or not 0<lead<=10000 or not 2<=len(plans)<=16:
        raise ValueError("Invalid Paper group size or lead")
    accounts=set()
    markets=set()
    for name,config in plans.items():
        if not re.fullmatch("[a-z][a-z0-9_-]{0,30}",name):
            raise ValueError("Invalid service name")
        leg,=config["plan"]["legs"]
        market=config["plan"]["simulation"]["markets"][leg["key"]]["market_id"]
        account=config["accounts"][leg["key"]]["account"]
        if account in accounts or market in markets or leg["orders"]!="CLEAR":
            raise ValueError("Each service needs a unique isolated account and market with no outstanding order")
        accounts.add(account)
        markets.add(market)


class Group:
    def __init__(self,spec,db,children):
        self.spec=spec
        self.db=db
        self.children=children
        db.execute("PRAGMA synchronous=FULL")
        db.execute("CREATE TABLE IF NOT EXISTS state (id INTEGER PRIMARY KEY, spec TEXT, committed INTEGER, request TEXT, phase TEXT)")
        with db:
            db.execute("INSERT OR IGNORE INTO state VALUES (1,?,0,NULL,'READY')",(text(spec),))
        saved,self.committed,request,self.phase=db.execute("SELECT spec,committed,request,phase FROM state WHERE id=1").fetchone()
        if saved!=text(spec):
            raise ValueError("Changed Paper group")
        self.request=json.loads(request) if request else None

    def save(self,phase):
        with self.db:
            self.db.execute("UPDATE state SET phase=?,request=?,committed=? WHERE id=1",
                            (phase,text(self.request),self.committed))
        self.phase=phase

    def status(self):
        states={k:query(p,{"status":True}) for k,p in self.children.items()}
        for state in states.values():
            if self.phase=="READY" and (state["committed_sequence"]!=self.committed or state["pending_sequence"] is not None):
                raise ValueError("Paper service sequence diverged")
        return dict(phase=self.phase,committed=self.committed,services=states)

    def progress(self,states):
        values=[]
        for name,svc in self.spec["services"].items():
            leg,=svc["plan"]["legs"]
            pos=states[name]["accounts"][leg["key"]]["position"]
            start=Fraction(leg["initial"])
            values.append((start-Fraction(pos))/(start-Fraction(leg["target"])))
        return max(values)-min(values)

    def cycle(self,request):
        if request=={"status":True}:
            return self.status()
        if self.phase=="READY":
            if self.request==request:
                return dict(self.status(),duplicate=True)
            if set(request)!={"sequence","now_ns","books"} or type(request["sequence"])!=int or request["sequence"]!=self.committed+1:
                raise ValueError("Expected next frame sequence")
            states=self.status()["services"]
            if self.progress(states)>Fraction(self.spec["max_lead_bps"],10000):
                return dict(self.status(),blocked="LEAD_LIMIT")
            expected={next(iter(c["plan"]["simulation"]["markets"].values()))["market_id"]
                      for c in self.spec["services"].values()}
            if set(request["books"])!=expected:
                raise ValueError("Incomplete group snapshot")
            self.request=request
            self.save("PREPARING")
        elif request!=self.request and request!={"resume":True}:
            return dict(self.status(),blocked="PENDING")
        seq=self.committed+1
        if self.phase=="PREPARING":
            for name,p in self.children.items():
                svc=self.spec["services"][name]
                market,=svc["plan"]["simulation"]["markets"].values()
                key=market["market_id"]
                frame=dict(now_ns=self.request["now_ns"],books={key:self.request["books"][key]})
                # Identical retries yield the existing durable receipt after a process crash.
                query(p,dict(sequence=seq,frame=frame,defer_confirmation=True))
            for state in self.status()["services"].values():
                if (state["committed_sequence"],state["pending_sequence"]) not in ((seq,None),(seq-1,seq)):
                    raise ValueError("Missing Paper reservation")
            self.save("PREPARED")
            return self.status()
        if self.phase not in ("PREPARED","FINALIZING"):
            raise ValueError("Invalid transaction phase")
        self.save("FINALIZING")
        for p in self.children.values():
            state=query(p,{"status":True})
            if state["pending_sequence"]==seq:
                query(p,{"confirm":seq})
            elif state["committed_sequence"]!=seq or state["pending_sequence"] is not None:
                raise ValueError("Unresolved Paper receipt")
        states=self.status()["services"]
        if not all(s["committed_sequence"]==seq and s["pending_sequence"] is None for s in states.values()):
            raise ValueError("Missing Paper commit")
        self.committed=seq
        self.save("READY")
        return self.status()


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("config",type=Path)
    parser.add_argument("directory",type=Path)
    parser.add_argument("--bin-dir",type=Path,required=True)
    parser.add_argument("--step",action="store_true",help="Pause at the reservation barrier for process recovery tests")
    args=parser.parse_args()
    spec=json.loads(args.config.read_text(encoding="utf8"))
    validate(spec)
    root=args.directory.resolve()
    root.mkdir(parents=True,exist_ok=True)
    binary=args.bin_dir.resolve()/("myrmeon-paper-exit.exe" if sys.platform=="win32" else "myrmeon-paper-exit")
    with ExitStack() as stack:
        children={}
        for name,config in sorted(spec["services"].items()):
            cfg=root/(name+".json")
            if not cfg.exists():
                with cfg.open("x",encoding="utf8") as out:
                    out.write(text(config))
            if cfg.read_text(encoding="utf8")!=text(config):
                raise ValueError("Changed Paper service config")
            child=stack.enter_context(subprocess.Popen([binary,cfg,root/name],text=True,encoding="utf8",
                  stdin=subprocess.PIPE,stdout=subprocess.PIPE))
            query(child,{"status":True})
            children[name]=child
        db=stack.enter_context(closing(sqlite3.connect(root/"group.sqlite")))
        group=Group(spec,db,children)
        for line in sys.stdin:
            request=json.loads(line)
            output=group.cycle(request)
            if not args.step and output["phase"]=="PREPARED" and output.get("blocked") is None and "status" not in request:
                output=group.cycle({"resume":True})
            print(text(output),flush=True)


if __name__=="__main__":
    main()
