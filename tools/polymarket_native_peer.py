"""Independent, numeric-loopback CLOB and Polygon witnesses for the controlled Service test."""
import argparse
import base64
import hashlib
import hmac
import json
import socket
import ssl
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit, parse_qs

from eth_abi import encode
from eth_account import Account
from eth_account.messages import encode_typed_data
from eth_utils import keccak

from check_polymarket_signatures import DOMAIN, FIELDS, OWNER, ROUTES, entries

ROOT = Path(__file__).resolve().parents[1]
TLS = ROOT / "native/myrmeon-runtime/tests/binance_fixture"
MAKER = Account.from_key(hashlib.sha256(b"Myrmeon public Polymarket EOA vector 2026").digest()).address
OTHER = "0x" + "75" * 20
BLOCK = "0x" + "ac" * 32
PREVIOUS = "0x" + "bb" * 32
FILL = "OrderFilled(bytes32,address,address,uint8,uint256,uint256,uint256,uint256,bytes32,bytes32)"


def hx(value):
    return "0x" + value.hex()


def save(path, data):
    temp = path.with_suffix(".tmp")
    temp.write_text(json.dumps(data, indent=2), encoding="utf-8")
    temp.replace(path)


def reference_wallet(signer, wallet_type):
    from polymarket._internal.wallet import (derive_beacon_deposit_wallet_address,
        derive_proxy_wallet_address, derive_safe_wallet_address, derive_uups_deposit_wallet_address)
    from polymarket.environments import PRODUCTION
    configs = {
        "POLY_PROXY": (derive_proxy_wallet_address, 1),
        "GNOSIS_SAFE": (derive_safe_wallet_address, 2),
        "UUPS_DEPOSIT": (derive_uups_deposit_wallet_address, 3),
        "BEACON_DEPOSIT": (derive_beacon_deposit_wallet_address, 3),
    }
    derive, signature_type = configs[wallet_type]
    return derive(signer, PRODUCTION._config.wallet_derivation), signature_type


def reference_order(wire, funder, signer, signature_type, key, domain_version, exchange, owner, tif="FAK"):
    from py_clob_client_v2.signer import Signer
    from py_clob_client_v2.order_utils.exchange_order_builder_v2 import ExchangeOrderBuilderV2
    from py_clob_client_v2.order_utils.model.order_data_v2 import OrderDataV2, order_to_json_v2
    from py_clob_client_v2.order_utils.model.signature_type_v2 import SignatureTypeV2
    from py_clob_client_v2.order_utils.model.side import Side
    builder = ExchangeOrderBuilderV2(exchange, 137, Signer(hx(key), 137),
                                     generate_salt=lambda: wire["salt"], domain_version=domain_version)
    order = OrderDataV2(maker=funder, signer=funder if signature_type == 3 else signer,
        tokenId=wire["tokenId"], makerAmount=wire["makerAmount"], takerAmount=wire["takerAmount"],
        side=Side.BUY if wire["side"] == "BUY" else Side.SELL, signatureType=SignatureTypeV2(signature_type),
        timestamp=wire["timestamp"], metadata=wire["metadata"], builder=wire["builder"], expiration="0")
    signed = builder.build_signed_order(order)
    return order_to_json_v2(signed, owner, tif), builder.build_order_hash(builder.build_order_typed_data(signed))


class Witness:
    def __init__(self, directory):
        self.dir = directory
        self.cfg = json.loads((directory / "peer.json").read_text(encoding="utf-8"))
        self.signer = MAKER
        self.key = None
        self.api_key = OWNER
        self.hmac_secret = b"public-fixture-only"
        self.passphrase = "local-verification"
        if self.cfg.get("managed_credentials"):
            fixture = json.load(sys.stdin)
            self.key = hashlib.sha256(fixture["wallet_seed"].encode()).digest()
            self.signer = Account.from_key(self.key).address
            self.api_key = fixture["api_key"]
            self.hmac_secret = fixture["api_secret"].encode()
            self.passphrase = fixture["passphrase"]
        self.wallet_type = self.cfg.get("wallet_type", "EOA")
        self.funder = self.signer
        self.signature_type = 0
        if self.wallet_type != "EOA":
            self.funder, self.signature_type = reference_wallet(self.signer, self.wallet_type)
            assert self.funder.lower() == self.cfg["funder"].lower()
            assert self.funder != self.signer
        self.lock = threading.Lock()
        self.orders = {}
        self.block_time = hex(int(time.time()))

    def log(self, row):
        with self.lock:
            with (self.dir / "peer.jsonl").open("a", encoding="utf-8") as out:
                out.write(json.dumps({"received_wall_ns": time.time_ns(), **row}) + "\n")

    def authenticate(self, headers, method, path, raw):
        payload = (headers["POLY_TIMESTAMP"] + method + path).encode() + raw
        mac = base64.urlsafe_b64encode(hmac.digest(self.hmac_secret, payload, "sha256")).decode()
        assert hmac.compare_digest(mac, headers["POLY_SIGNATURE"])
        assert headers["POLY_ADDRESS"].lower() == self.signer.lower() and headers["POLY_API_KEY"] == self.api_key
        assert headers["POLY_PASSPHRASE"] == self.passphrase

    def derive(self, headers):
        assert self.cfg.get("managed_credentials") and headers["POLY_NONCE"] == "0"
        assert abs(time.time() - int(headers["POLY_TIMESTAMP"])) < 30
        typed = encode_typed_data(
            domain_data={"name":"ClobAuthDomain","version":"1","chainId":137},
            message_types={"ClobAuth":[{"name":name,"type":dtype} for name,dtype in
                (("address","address"),("timestamp","string"),("nonce","uint256"),("message","string"))]},
            message_data={"address":self.signer,"timestamp":headers["POLY_TIMESTAMP"],"nonce":0,
                          "message":"This message attests that I control the given wallet"},
        )
        assert headers["POLY_ADDRESS"] == self.signer
        assert Account.recover_message(typed, signature=headers["POLY_SIGNATURE"]) == self.signer
        self.log({"authentication":"EOA_L1"})
        return {"apiKey":self.api_key, "secret":base64.urlsafe_b64encode(self.hmac_secret).decode(),
                "passphrase":self.passphrase}

    def units(self, token=None):
        with self.lock:
            if token is None:
                return 20_000_000-sum((-1 if r.get("sale") else 1)*r["principal"]+r["fee"] for r in self.orders.values())
            assert token in self.cfg["fixture_claims"]
            return 1_000_000*sum((-1 if r.get("sale") else 1)*r["shares"] for r in self.orders.values() if r["asset"]==token)

    def accept(self, payload):
        wire = payload["order"]
        cfg = self.cfg
        if "fixture_claims" in cfg:
            token=wire["tokenId"]
            cfg=dict(cfg,asset_id=token,condition=cfg["fixture_claims"][token])
        tif = cfg.get("tif", "FAK")
        assert tif in ("FAK", "FOK","GTC") and payload["owner"] == self.api_key and payload["orderType"] == tif
        if "tif" in cfg:
            self.log({"received_tif": payload["orderType"]})
        sell = cfg["case"] == "roundtrip" and bool(self.orders)
        assert wire["tokenId"] == cfg["asset_id"] and wire["side"] == ("SELL" if sell else "BUY") and wire["maker"] == self.funder
        mixed=cfg.get("mixed_terms") and wire["tokenId"]=="768"
        tiny=cfg.get("small_first") and not self.orders
        assert (wire["makerAmount"],wire["takerAmount"]) == (("100000","10000000") if tiny else ("20000000","12000000") if sell else ("4000000","8000000") if mixed else ("5000000","10000000"))
        assert int(wire["metadata"], 16) and wire["signatureType"] == self.signature_type
        version, neg = cfg["version"], cfg["negative_risk"]
        route = next(r for r in ROUTES if r[0] == version and (version == "v2" or r[1] == neg))
        if self.wallet_type != "EOA":
            expected, oid = reference_order(wire, self.funder, self.signer, self.signature_type,
                                            self.key, route[3], route[4], self.api_key, tif)
            assert payload == expected, "native wire order differs from Polymarket's SDK output"
        else:
            typed = {key: wire[key] for key, _ in FIELDS}
            typed.update(side=int(sell))
            for k, t in FIELDS:
                if t.startswith("uint"):
                    typed[k] = int(typed[k])
            msg = encode_typed_data(full_message={
                "types": {"EIP712Domain": entries(DOMAIN), "Order": entries(FIELDS)}, "primaryType": "Order",
                "domain": {"name": "Polymarket CTF Exchange", "version": route[3], "chainId": 137, "verifyingContract": route[4]},
                "message": typed,
            })
            assert Account.recover_message(msg, signature=wire["signature"]) == self.signer
            oid = hx(keccak(b"\x19" + msg.version + msg.header + msg.body))
        tx = hx(keccak(bytes.fromhex(oid[2:]) + b"controlled inclusion"))
        partial = cfg["case"] == "partial-lost-response"
        assert not partial or tif == "FAK"
        item = {"id": oid, "metadata": wire["metadata"], "tx": tx, "exchange": route[4], "shares": 12 if partial else 20,
                "principal": 3_000_000 if partial else 5_000_000, "fee": 120_000 if partial else 200_000}
        if mixed:
            item.update(shares=16,principal=4_000_000,fee=100_000)
        if "fixture_claims" in cfg:
            item.update(asset=token,condition=cfg["condition"],at_ns=int(self.block_time,16)*10**9)
        if tif=="GTC":
            item.update(resting=True,original_price="0.01" if tiny else "0.5",shares=0,fee=0,principal=0)
        if sell:
            item.update(sale=True,principal=12_000_000)
        with self.lock:
            assert oid not in self.orders
            self.orders[oid] = item
        self.log({"post": item, "verified_signature_type": self.wallet_type, "signature_domain": route[3],
                  "wire": {name: value for name, value in wire.items() if name != "signature"}})
        return item

    def receipt(self, o):
        shares = o["shares"] * 1_000_000
        data = encode(["uint8", "uint256", "uint256", "uint256", "uint256", "bytes32", "bytes32"],
                      [int(o.get("sale",False)), int(o.get("asset",self.cfg["asset_id"])),
                       shares if o.get("sale") else o["principal"], o["principal"] if o.get("sale") else shares,
                       o["fee"], bytes(32), bytes.fromhex(o["metadata"][2:])])
        base = {"transactionHash": o["tx"], "blockHash": BLOCK, "blockNumber": "0x64"}
        log = {**base, "address": o["exchange"], "logIndex": "0x5", "removed": False, "data": hx(data),
               "topics": [hx(keccak(text=FILL)), o["id"], hx(encode(["address"], [self.funder])), hx(encode(["address"], [OTHER]))]}
        return {**base, "status": "0x1", "logs": [log]}


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def send(self, data, status=200):
        body = json.dumps(data, separators=(",", ":")).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_DELETE(self):
        w=self.server.witness
        raw=self.rfile.read(int(self.headers["Content-Length"]))
        assert self.server.role=="clob" and self.path=="/order"
        w.authenticate(self.headers,"DELETE",self.path,raw)
        oid=json.loads(raw)["orderID"]
        with w.lock:
            assert w.orders[oid]["resting"] and not w.orders[oid].get("canceled")
            w.orders[oid]["canceled"]=True
        w.log({"cancel":oid})
        self.send({"canceled":[oid],"not_canceled":{}})

    def do_POST(self):
        try:
            raw = self.rfile.read(int(self.headers["Content-Length"]))
            req = json.loads(raw)
            w = self.server.witness
            if self.server.role == "clob":
                assert self.path == "/order"
                w.authenticate(self.headers, "POST", self.path, raw)
                item = w.accept(req)
                if item.get("resting"):
                    self.send({"success":True,"status":"live","orderID":item["id"],"transactionsHashes":[]})
                    return
                if w.cfg["case"] == "crash-before-response":
                    # Hold the initial acknowledgement until the original Service no longer exists.
                    while not (w.dir / "first-service-exited").is_file():
                        time.sleep(.03)
                    self.close_connection = True
                    return
                if w.cfg["case"] == "partial-lost-response":
                    self.connection.shutdown(socket.SHUT_RDWR)
                    self.close_connection = True
                    return
                self.send({"success": True, "status": "matched", "orderID": item["id"], "transactionsHashes": [item["tx"]]})
            else:
                assert self.path == "/" and req["jsonrpc"] == "2.0"
                method, params = req["method"], req["params"]
                final = (w.dir / "allow-finality").exists()
                if method == "eth_chainId":
                    result = "0x89"
                elif method == "eth_getCode" and w.wallet_type != "EOA":
                    assert params == [w.funder.lower(), "latest"]
                    if w.wallet_type == "POLY_PROXY":
                        from polymarket.environments import PRODUCTION
                        implementation = PRODUCTION._config.wallet_derivation.proxy_implementation[2:].lower()
                        result = "0x363d3d373d3d3d363d73" + implementation + "5af43d82803e903d91602b57fd5bf3"
                    else:
                        result = "0x6001600055"
                elif method=="eth_call" and "fixture_claims" in w.cfg:
                    call,block=params
                    data=bytes.fromhex(call["data"][2:])
                    assert block in ("latest","0x64") and data[4:36]==encode(["address"],[w.funder])
                    token=None
                    if data[:4]==keccak(text="balanceOf(address,uint256)")[:4]:
                        token=str(int.from_bytes(data[36:],"big"))
                    else:
                        assert data[:4]==keccak(text="balanceOf(address)")[:4]
                    result=hx(encode(["uint256"],[w.units(token)]))
                elif method == "eth_call" and w.wallet_type != "EOA":
                    request, block = params
                    assert block == "latest"
                    if request["data"] == "0x" + keccak(text="owner()")[:4].hex():
                        assert request["to"] == w.funder.lower()
                        result = hx(encode(["address"], [w.signer]))
                    elif request["data"] == "0x" + keccak(text="getOwners()")[:4].hex():
                        assert request["to"] == w.funder.lower()
                        result = hx(encode(["address[]"], [[w.signer]]))
                    elif request["data"] == "0x" + keccak(text="getThreshold()")[:4].hex():
                        assert request["to"] == w.funder.lower()
                        result = hx(encode(["uint256"], [1]))
                    else:
                        from polymarket.environments import PRODUCTION
                        assert request["to"] == PRODUCTION._config.collateral_token.lower()
                        assert request["data"] == hx(keccak(text="balanceOf(address)")[:4] + encode(["address"], [w.funder]))
                        result = hx(encode(["uint256"], [20_000_000]))
                elif method == "eth_getTransactionReceipt":
                    result = next((w.receipt(o) for o in list(w.orders.values()) if o["tx"] == params[0]), None)
                elif method == "eth_getBlockByNumber":
                    assert params == ["finalized", False] or params == ["0x64", False]
                    earlier = params[0] == "finalized" and not final
                    result = {"number": "0x63" if earlier else "0x64", "hash": PREVIOUS if earlier else BLOCK, "timestamp": w.block_time}
                else:
                    raise AssertionError("unexpected RPC method " + method)
                w.log({"method": method, "params": params, "result": result})
                self.send({"jsonrpc": "2.0", "id": req["id"], "result": result})
        except Exception as e:
            self.server.witness.log({"error": repr(e), "path": self.path})
            self.send({"error": type(e).__name__}, 400)

    def do_GET(self):
        try:
            w = self.server.witness
            assert self.server.role == "clob"
            url = urlsplit(self.path)
            if url.path == "/auth/derive-api-key":
                self.send(w.derive(self.headers))
                return
            w.authenticate(self.headers, "GET", url.path, b"")
            if url.path == "/auth/api-keys":
                assert w.wallet_type != "EOA"
                w.log({"authentication":"CLOB_SIGNER_L2"})
                self.send({"apiKeys":[w.api_key]})
                return
            if "fixture_claims" in w.cfg and url.path=="/data/orders":
                if w.cfg.get("hold_watch") and not (w.dir/"watch-release").exists():
                    w.log({"watch_delayed":True})
                    if w.cfg.get("slow_success"):
                        until=time.monotonic()+4.5
                        while not (w.dir/"watch-release").exists() and time.monotonic()<until:
                            time.sleep(.02)
                    if not (w.dir/"watch-release").exists() or not w.cfg.get("slow_success"):
                        self.send({"error":"fixture account evidence pending"},503)
                        return
                self.send({"data":[],"next_cursor":"LTE="})
                return
            if "fixture_claims" in w.cfg and url.path=="/balance-allowance":
                q=parse_qs(url.query)
                token=q.get("token_id",[None])[0]
                assert token is not None or q["asset_type"]==["COLLATERAL"]
                allowances={}
                if w.cfg.get("slow_allowance") and token is None:
                    time.sleep(0.35)
                    allowances={route[4]:"20000000" for route in ROUTES}
                self.send({"balance":str(w.units(token)),"allowances":allowances})
                return
            if url.path == "/balance-allowance":
                assert parse_qs(url.query) == {"asset_type":["COLLATERAL"], "signature_type":[str(w.signature_type)]}
                w.log({"authentication":"ACCOUNT_L2"})
                self.send({"balance":"20000000","allowances":{}})
                return
            if url.path.startswith("/data/order/"):
                oid = url.path.split("/")[-1]
                o = w.orders[oid]
                result = {"id": oid, "owner": w.api_key, "maker_address": w.funder, "market": o.get("condition",w.cfg["condition"]),
                          "asset_id": o.get("asset",w.cfg["asset_id"]), "side": "SELL" if o.get("sale") else "BUY", "order_type": w.cfg.get("tif", "FAK"), "status": "MATCHED",
                          "size_matched": str(o["shares"])}
                if o.get("resting"):
                    result.update(status="CANCELED" if o.get("canceled") else "LIVE",original_size="10",price=o.get("original_price","0.5"),expiration="0")
            elif url.path == "/data/trades":
                query = parse_qs(url.query)
                assert query["maker_address"][0].lower() == w.funder.lower() and query["market"][0] in w.cfg.get("fixture_claims",{"primary":w.cfg["condition"]}).values()
                if "next_cursor" not in query:
                    result = {"data": [], "next_cursor": "cGFnZT0="}
                else:
                    assert query["next_cursor"] == ["cGFnZT0="]
                    result = {"data": [{"taker_order_id": o["id"], "transaction_hash": o["tx"]} for o in list(w.orders.values()) if not o.get("resting") and o.get("condition",w.cfg["condition"])==query["market"][0]], "next_cursor": "LTE="}
            else:
                raise AssertionError(url.path)
            w.log({"get": self.path, "result": {k:v for k,v in result.items() if k != "owner"}})
            self.send(result)
        except Exception as e:
            self.server.witness.log({"error": repr(e), "path": self.path})
            self.send({"error": type(e).__name__}, 400)


def main(directory):
    witness = Witness(directory)
    servers = {}
    for role in ("clob", "polygon"):
        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        server.role, server.witness = role, witness
        if role == "clob":
            tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            tls.load_cert_chain(TLS / "localhost.pem", TLS / "localhost-test-key.pem")
            server.socket = tls.wrap_socket(server.socket, server_side=True)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        servers[role] = "127.0.0.1:" + str(server.server_port)
    save(directory / "peer-ready.json", servers)
    threading.Event().wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    main(parser.parse_args().directory)
