"""Synthetic NEX frames through the real Reader, isolated local IPC and archive."""
import json
from pathlib import Path
import socket
import struct
import subprocess
import sys
import tempfile

sys.path.insert(0,str(Path(__file__).resolve().parents[2]/"tools"))
from check_polymarket_reader import frame

reader=Path(sys.argv[1]).resolve()
market=dict(id="10",version="v2",conditionId="0x"+"1"*64,outcomes=["Yes","No"],positionIds=["100","101"])
claim=json.loads(subprocess.check_output([reader,"--polymarket-claims"],input=json.dumps([market]).encode()))[0]["outcomes"][0]
epoch="019b1a6e-4c2f-7a3d-8e51-3f9c0b7d2a64"
other="119b1a6e-4c2f-7a3d-8e51-3f9c0b7d2a64"
def book(**kw):
    return dict(event_type="book",asset_id="100",hash="",bids=[dict(price="0.41",size="4")],
                asks=[dict(price="0.54",size="4")],**kw)

def delta(seq,gen=epoch):
    return dict(event_type="price_change",price_changes=[dict(asset_id=token,side=side,
        price=px,size=str(seq),hash="",seq=seq,epoch=gen)
        for token,side,px in [("100","BUY","0.41"),("101","SELL","0.59")]])

def capture(messages,market=market,claim=claim,step_ms=1,offset_ms=0,spot=False,start_ms=1797120000000):
    with tempfile.TemporaryDirectory() as tmp,socket.socket() as sock:
        d=Path(tmp)
        sock.bind(("127.0.0.1",0))
        sock.listen()
        sock.settimeout(8)
        cfg=dict(service_addr=f"127.0.0.1:{sock.getsockname()[1]}",token="synthetic-loopback",boot_file=str(d/"boot"),
                 dataset=str(d/"tape"),raw_dir=str(d/"raw"),ready_file=str(d/"ready.json"),feed_mode="wire",
                 wire_protocol="polymarket",interval_ms=0,publish_depth=4,source_generation=1,limit=0,venue="polymarket",
                 polymarket_market=market,instrument=claim["instrument"],timeline='pm-'+claim['instrument'][3:11],authorized_scope="data:public:polymarket")
        if spot:
            cfg.pop("polymarket_market")
            cfg.update(wire_protocol="binance-spot",venue="binance-spot",instrument="BTCUSDT",
                       authorized_scope="data:controlled:read",timeline="spot",start_sequence=1)
        (d/"boot").write_text("isolated-reader-witness")
        (d/"cfg").write_text(json.dumps(cfg))
        with (d/"tape").open("w") as out:
            for i,v in enumerate(messages):
                t=start_ms+offset_ms+i*step_ms
                if spot:
                    v=dict(e="aggTrade",E=t,T=t,s="BTCUSDT",a=i+1,f=i+1,l=i+1,p=v,q="0.5",m=False)
                else:
                    v=dict(v,timestamp=str(t),market=market["conditionId"])
                print(json.dumps(v if spot else dict(text=json.dumps(v),received_at_ns=t*1000000+1,available_at_ns=t*1000000+2)),file=out)
        child=subprocess.Popen([reader,"--config",d/"cfg"],stdout=subprocess.PIPE,stderr=subprocess.STDOUT)
        try:
            with sock.accept()[0] as conn:
                conn.settimeout(8)
                assert frame(conn)["type"]=="HELLO"
                welcome=b'{"type":"WELCOME"}'
                conn.sendall(struct.pack(">I",len(welcome))+welcome)
                events=[]
                while True:
                    try: events.extend(frame(conn).get("events",[]))
                    except EOFError: break
            child.wait(timeout=8)
        finally:
            if child.poll() is None: child.kill()
            output=child.communicate()[0].decode(errors="replace")
            if child.returncode: print(output[-500:])
        assert child.returncode==0,output[-500:]
        return events

if __name__=="__main__":
    events=capture([book(),delta(42),delta(42),delta(41),delta(44),book(epoch=epoch,seq=45),
                    delta(1,other),book(epoch=other,seq=1),delta(2,other)])
    print([(e["channel"],e["continuity"]) for e in events])
    assert [e["continuity"] for e in events]==["COMPLETE","COMPLETE","GAP","COMPLETE","GAP","COMPLETE","COMPLETE"]
    assert events[2]["continuity_reason"]=="NEX_SEQUENCE_GAP"
    assert events[4]["continuity_reason"]=="NEX_EPOCH_CHANGE"
    assert events[-1]["payload"]["bids"][0]["qty"]=="2"
