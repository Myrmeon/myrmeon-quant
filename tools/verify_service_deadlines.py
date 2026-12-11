"""Run two real strategy workers against the same event and delay both consumers by 300ms."""
import argparse
from decimal import Decimal
import json
import socket
import subprocess
import threading
import time
import uuid
from pathlib import Path
from verify_journal_service_restart import endpoint, frame, port, put, read, wait_for


class WorkerBoundary:
    def __init__(self, upstream):
        self.upstream=endpoint(upstream)
        self.server=socket.socket()
        self.server.bind(("127.0.0.1",0))
        self.server.listen()
        self.addr=f"127.0.0.1:{self.server.getsockname()[1]}"
        self.orders=[]
        self.views=[]
        threading.Thread(target=self.relay,daemon=True).start()

    def relay(self):
        client,_=self.server.accept()
        with client,socket.create_connection(self.upstream) as service:
            def responses():
                try:
                    while True:
                        raw,response=frame(service)
                        if "account" in response:
                            self.views.append(response["account"])
                        client.sendall(raw)
                except (EOFError,OSError):
                    pass
            threading.Thread(target=responses,daemon=True).start()
            try:
                while True:
                    raw,value=frame(client)
                    if value.get("type")=="DECISION_PROPOSAL":
                        order=value.get("proposal",{})
                        if any(item.get("kind",item.get("type",item.get("action")))=="PLACE_IOC" for item in order.get("actions",[])):
                            self.orders.append(dict(trigger=order.get("trigger_key"), ticket=value.get("order_validity")))
                            time.sleep(.3)
                    service.sendall(raw)
            except (EOFError,OSError):
                pass


def run(args):
    tag=uuid.uuid4().hex[:10]
    out=args.output/tag
    out.mkdir(parents=True)
    processes=[]
    def start(binary,config,name):
        with (out/(name+".log")).open("wb") as log:
            p=subprocess.Popen([str(args.bins/(binary+".exe")),"--config",str(put(out/(name+".json"),config))],stdout=log,stderr=log)
        processes.append(p)
        return p
    try:
        grants=read(args.fixtures)
        s=read(args.configs/"service.json")
        j=read(args.configs/"journal.json")
        v=read(args.configs/"venue.json")
        assert j["pg"]["host"]=="127.0.0.1" and j["pg"]["port"]==55432
        j.update(bind=port(),boot_file=str(out/"boot"),state_dir=str(out/"journal-state"),ready_file=str(out/"jr"))
        start("myrmeon-journal",j,"journal")
        wait_for(lambda:read(out/"jr"),"journal")
        v.update(bind=port(),boot_file=str(out/"boot"),ready_file=str(out/"vr"),tape_path=str(out/"tape"),reject_first_orders=0)
        start("myrmeon-sim-venue",v,"venue")
        wait_for(lambda:read(out/"vr"),"venue")
        s.update(bind=port(),boot_file=str(out/"boot"),ready_file=str(out/"sr"),status_file=str(out/"status"),stop_file=str(out/"stop"),
                 logical_run="b1-"+tag,client_namespace="b"+tag,execution_authorizations=[g["grant"] for g in grants])
        s["domain"].update(domain_id="b1-"+tag,risk_domain="b1-"+tag)
        s["venue"]["addr"]=v["bind"]
        s["journal"]["addr"]=j["bind"]
        s["allocations"]=[dict(s["allocations"][0],strategy=name,amount="1000") for name in ("short","long")]
        start("myrmeon-trading-service",s,"service")
        wait_for(lambda:read(out/"sr"),"service")
        proxies=[]
        for g in grants:
            name=g["manifest"]["strategy_id"]
            p=WorkerBoundary(s["bind"])
            proxies.append(p)
            w=read(args.configs/"worker.json")
            w.update(service_addr=p.addr,boot_file=str(out/"boot"),strategy_id=name,manifest=g["manifest"],logical_run=s["logical_run"],
                     report_path=str(out/(name+"-report.json")),state_path=str(out/(name+"-state")),log_path=str(out/(name+"-decisions")),ready_file=str(out/(name+"-ready")))
            w["program"]["rules"]=w["program"]["rules"][:1]
            w["program"]["rules"][0]["when"]["right"]["value"]="0.00000100"
            start("myrmeon-strategy-worker",w,"worker-"+name)
            wait_for(lambda:read(out/(name+"-ready")),name)
        r=read(args.configs/"reader.json")
        r.update(service_addr=s["bind"],boot_file=str(out/"boot"),ready_file=str(out/"rr"),raw_dir=str(out/"raw"),
                 interval_ms=140,limit=18)
        assert start("myrmeon-reader",r,"reader").wait(15)==0
        def receipts(name):
            return [json.loads(v) for v in (out/(name+"-decisions")).read_text().splitlines()]
        wait_for(lambda:len(receipts("short"))>=18 and len(receipts("long"))>=18,"all receipts")
        short,long=receipts("short"),receipts("long")
        assert any(r["disposition"].get("code")=="ORDER_DEADLINE_EXPIRED" for r in short),short
        assert sum(r["orders"] for r in short)==0
        actual=sum(r["orders"] for r in long)
        assert actual>0 and all(p.orders for p in proxies)
        state=wait_for(lambda:(st if (st:=read(out/"status"))["gateway_sent"]==actual and st["fills"]>0 and st["open_orders"]==0 else None),"venue receipts")
        first=[p.orders[0]["ticket"]["payload"] for p in proxies]
        assert first[0]["cut"]==first[1]["cut"] and first[1]["deadline_mono_ns"]-first[0]["deadline_mono_ns"]==300_900_000_000
        venue=[json.loads(row) for row in (out/"tape").read_text().splitlines()]
        assert venue
        # The long strategy is the only buyer. Its settled position in every market
        # frame must equal a prefix of the separate Venue trade tape; the short
        # strategy shares the same custody account but acquires no base.
        seen={Decimal(0)}
        total=Decimal(0)
        for record in venue:
            total+=Decimal(record["payload"]["qty"])
            seen.add(total)
        short_views,long_views=[proxy.views for proxy in proxies]
        assert len(short_views)>=18 and len(long_views)>=18
        assert all(Decimal(v["position"])==Decimal(v["projected_position"])==0 for v in short_views)
        for v in long_views:
            assert Decimal(v["position"]) in seen
            assert Decimal(v["base_free"])==Decimal(v["position"])<=Decimal(v["projected_position"])
        measured={v["position"] for v in long_views}
        assert len(measured)>1,measured
        result=dict(same_cut=first[0]["cut"],original_windows_ns=[100_000_000,301_000_000_000],pause_per_proposal_ms=300,
                    denied_short=sum(r["disposition"].get("code")=="ORDER_DEADLINE_EXPIRED" for r in short),
                    measured_settled_positions=sorted(measured,key=Decimal),short_view_rows=len(short_views),long_view_rows=len(long_views),
                    short_orders=0,long_orders=actual,sends=state["gateway_sent"],fills=state["fills"],venue_tape_rows=len(venue))
        put(out/"verified.json",result)
        print(json.dumps(result))
    finally:
        for child in reversed(processes):
            if child.poll() is None:
                child.kill()
                child.wait(6)


if __name__=="__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    for arg in ("fixtures","configs","bins","output"):
        parser.add_argument("--"+arg,type=Path,required=True)
    run(parser.parse_args())

