"""Route native mock per synthetic asset, without altering signed HTTP frames."""
import sys, pathlib, json, threading
root=pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0,str(root/'tools'))
import polymarket_native_peer as peer
from urllib.parse import urlsplit, parse_qs
class Routed(peer.Witness):
    def __init__(self,folder):
        super().__init__(folder)
        self.by_id={}
        self.assets=self.cfg["assets"]
        self.routes={a["condition"]:a for a in self.assets}
        self.tokens={a["asset_id"]:a for a in self.assets}
        assert len(self.routes)==len(self.tokens)==2
    def units(self,asset):
        if asset is None:
            return 10_700_000-sum(o["principal"]+o["fee"] for o in self.orders.values())
        return sum(o["shares"]*1_000_000 for k,o in self.orders.items() if self.by_id[k]["asset_id"]==asset)
    def accept(self,payload):
        route=self.tokens[payload["order"]["tokenId"]]
        self.cfg.update(route)
        item=super().accept(payload)
        self.by_id[item["id"]]=route
        if self.cfg.get("hold_response_for")==route["asset_id"]:
            self.cfg["case"]="crash-before-response"
        return item
    def receipt(self,o):
        self.cfg.update(self.by_id[o["id"]])
        return super().receipt(o)
mutex=threading.Lock()
class Handler(peer.Handler):
    def do_GET(self):
        with mutex:
            w=self.server.witness
            url=urlsplit(self.path)
            if w.cfg.get("watch") and url.path in ("/balance-allowance","/data/orders"):
                w.authenticate(self.headers,"GET",url.path,b"")
                if url.path=="/data/orders":
                    w.log({"watch_assets":len(w.by_id)})
                    return self.send({"data":[],"next_cursor":"LTE="})
                asset=parse_qs(url.query).get("token_id",[None])[0]
                assert asset in (None,"256","257","512","513")
                return self.send({"balance":str(w.units(asset)),"allowances":{}})
            if url.path.startswith("/data/order/"):
                w.cfg.update(w.by_id[url.path.split("/")[-1]])
            if url.path=="/data/trades":
                route=w.routes[parse_qs(url.query)["market"][0]]
                w.cfg.update(route)
                original=w.orders
                try:
                    w.orders={k:v for k,v in original.items() if w.by_id[k]==route}
                    return super().do_GET()
                finally:
                    w.orders=original
            return super().do_GET()
    def do_POST(self):
        with mutex:
            w=self.server.witness
            if w.cfg.get("watch") and self.server.role!="clob":
                import io
                raw=self.rfile.read(int(self.headers["Content-Length"]))
                req=json.loads(raw)
                if req["method"]=="eth_call" and req["params"][1] in ("0x63","0x64"):
                    data=req["params"][0]["data"]
                    assert data[:10] in ("0x70a08231","0x00fdd58e")
                    asset=str(int(data[-64:],16)) if data.startswith("0x00fdd58e") else None
                    result="0x"+format(w.units(asset),"064x")
                    return self.send({"jsonrpc":"2.0","id":req["id"],"result":result})
                if req["method"]=="eth_getBlockByNumber" and req["params"][0]=="0x63":
                    return self.send({"jsonrpc":"2.0","id":req["id"],"result":{"number":"0x63","hash":peer.PREVIOUS,"timestamp":w.block_time}})
                original=self.rfile
                self.rfile=io.BytesIO(raw)
                try: return super().do_POST()
                finally: self.rfile=original
            super().do_POST()
peer.Witness=Routed
peer.Handler=Handler
peer.main(pathlib.Path(sys.argv[1]))
