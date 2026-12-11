"""Record public WebSocket frames to a running capture directory."""
import argparse
import json
import pathlib
import time
import urllib.parse
import urllib.request

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("capture", type=pathlib.Path)
args = parser.parse_args()

import websocket

out = args.capture
meta = json.loads((out/"metadata.json").read_text())
assets = [token for m in meta["markets"] for token in json.loads(m["clobTokenIds"])]
end = meta["start_ns"]/1e9 + meta["duration_s"]
url = "wss://ws-subscriptions-clob.polymarket.com/ws/market"
proxy = urllib.parse.urlparse(urllib.request.getproxies().get("https",""))
options = {"http_proxy_host":proxy.hostname,"http_proxy_port":proxy.port,"proxy_type":"http"} if proxy.hostname else {}
def save(handle, obj):
    handle.write(json.dumps(obj,separators=(",",":"))+"\n")
    handle.flush()

with (out/"stream.jsonl").open("x",encoding="utf-8") as handle:
    while time.time()<end:
        ws=None
        try:
            ws=websocket.create_connection(url,timeout=5,**options)
            ws.send(json.dumps({"assets_ids":assets,"type":"market","custom_feature_enabled":True}))
            last_ping=time.monotonic()
            save(handle,{"recv_ns":time.time_ns(),"status":"subscribed"})
            while time.time()<end:
                if time.monotonic()-last_ping>8:
                    ws.send("PING")
                    last_ping=time.monotonic()
                try:
                    payload=ws.recv()
                except websocket.WebSocketTimeoutException:
                    continue
                received=time.time_ns()
                if not payload:
                    raise ConnectionError("empty connection")
                if payload=="PONG":
                    continue
                obj=json.loads(payload)
                save(handle,{"recv_ns":received,"body":obj})
        except Exception as err:
            save(handle,{"recv_ns":time.time_ns(),"error":type(err).__name__+": "+str(err)[:240]})
            time.sleep(1)
        finally:
            if ws:
                ws.close()
