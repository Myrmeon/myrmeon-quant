"""Real native Paper processes, synthetic accounts and no external services."""
from copy import deepcopy
import json
import subprocess
import sys
from pathlib import Path
import tempfile
import time
from check_paper_exit import config,frame,send,ROOT,BINARY


def run(work):
    services={}
    original=config()
    for key,leg in zip(["first","second"],original["plan"]["legs"]):
        c=deepcopy(original)
        c["plan"]["legs"]=[leg]
        c["accounts"]={leg["key"]:c["accounts"][leg["key"]]}
        sim=c["plan"]["simulation"]
        sim["markets"]={leg["key"]:sim["markets"][leg["key"]]}
        services[key]=c
    spec=dict(schema="paper-group/1",services=services,max_lead_bps=2500)
    cfg=work/"config.json"
    cfg.write_text(json.dumps(spec))
    def start(*extra):
        return subprocess.Popen([sys.executable,"-I","-B",ROOT/"tools/research/paper_exit_group.py",cfg,
            work/"test","--bin-dir",BINARY.parent,*extra],text=True,stdin=subprocess.PIPE,stdout=subprocess.PIPE)
    def request(i):
        return dict(sequence=i,**frame(i)["frame"])
    status=dict(status=True)
    with start("--step") as p:
        pending=send(p,request(1))
        assert pending["phase"]=="PREPARED"
        assert send(p,request(2))["blocked"]=="PENDING"
        assert all(x["pending_sequence"]==1 for x in pending["services"].values())
        p.kill()
    time.sleep(0.4)
    with start() as p:
        assert send(p,status)==pending
        assert send(p,dict(resume=True))["committed"]==1
        assert send(p,request(1))["duplicate"]
        for i in range(2,5):
            result=send(p,request(i))
        assert result["committed"]==4
        a,b=result["services"].values()
        assert a["status"]==b["status"]=="DONE"
        assert a["accounts"]["demo-a/spot"]["quote_balance"]=="809.2"
        assert b["accounts"]["demo-b/perp"]["quote_balance"]=="72.788"
        p.stdin.close()
        assert p.wait(timeout=10)==0
    with start() as p:
        assert send(p,status)==result
        p.stdin.close()
        assert p.wait(timeout=10)==0
    print(json.dumps(result))


if __name__=="__main__":
    with tempfile.TemporaryDirectory() as t:
        run(Path(t))
