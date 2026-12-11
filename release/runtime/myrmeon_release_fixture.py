"""Ephemeral, signed Binance Spot account and single IOC peer on loopback."""
from contextlib import contextmanager
from datetime import datetime, timedelta, timezone
import hmac
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import ssl
from threading import Lock, Thread
import time
from urllib.parse import urlsplit, parse_qs

from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import rsa
from cryptography.x509.oid import ExtendedKeyUsageOID, NameOID
from ipaddress import ip_address


def certificate(directory):
    now = datetime.now(timezone.utc)
    root_key = rsa.generate_private_key(public_exponent=65537, key_size=2048)
    leaf_key = rsa.generate_private_key(public_exponent=65537, key_size=2048)
    root_name = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "Myrmeon ephemeral qualification CA")])
    leaf_name = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "localhost")])

    def identity(name, issuer, key):
        return (x509.CertificateBuilder().subject_name(name).issuer_name(issuer).public_key(key.public_key())
                .serial_number(x509.random_serial_number()).not_valid_before(now - timedelta(minutes=5))
                .not_valid_after(now + timedelta(hours=1)))

    ca = (identity(root_name, root_name, root_key).add_extension(x509.BasicConstraints(ca=True, path_length=0), critical=True)
          .sign(root_key, hashes.SHA256()))
    leaf = (identity(leaf_name, root_name, leaf_key).add_extension(x509.BasicConstraints(ca=False, path_length=None), critical=True)
            .add_extension(x509.ExtendedKeyUsage([ExtendedKeyUsageOID.SERVER_AUTH]), critical=False)
            .add_extension(x509.SubjectAlternativeName([x509.DNSName("localhost"), x509.IPAddress(ip_address("127.0.0.1"))]),
                           critical=False).sign(root_key, hashes.SHA256()))
    ca_der, cert_pem, key_pem = (directory / name for name in ("ca.der", "tls.pem", "tls-key.pem"))
    ca_der.write_bytes(ca.public_bytes(serialization.Encoding.DER))
    cert_pem.write_bytes(leaf.public_bytes(serialization.Encoding.PEM))
    key_pem.write_bytes(leaf_key.private_bytes(serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8,
                                             serialization.NoEncryption()))
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    try:
        context.load_cert_chain(cert_pem, key_pem)
    finally:
        key_pem.unlink()
    return ca_der, context


@contextmanager
def signed_account_peer(directory, credentials):
    ca, tls = certificate(directory)
    requests = []
    lock = Lock()
    order = None
    trade = None

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            self.reply()

        def do_POST(self):
            self.reply()

        def reply(self):
            url = urlsplit(self.path)
            query, marker, signature = url.query.rpartition("&signature=")
            expected = hmac.digest(credentials["hmac_secret"].encode(), query.encode(), "sha256").hex()
            fields = dict((name, values[0]) for name, values in parse_qs(query).items())
            signed = (bool(marker) and hmac.compare_digest(signature, expected)
                      and self.headers.get("X-MBX-APIKEY") == credentials["api_key"]
                      and "timestamp" in fields and "recvWindow" in fields)
            with lock:
                status, payload = route(self.command, url.path, fields) if signed else (401, {"code": -1022, "msg": "fixture refused"})
                requests.append({"method": self.command, "path": url.path, "signature_verified": signed,
                                 "tls": self.connection.version(), "response_status": status, "response": payload})
            body = json.dumps(payload).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_):
            pass

    def route(method, path, fields):
        nonlocal order, trade
        if method == "GET" and path == "/api/v3/account":
            return 200, {"uid": 7819, "accountType": "SPOT", "canTrade": True,
                         "balances": [{"asset": "USDT", "free": "500", "locked": "0"}]}
        if method == "POST" and path == "/api/v3/order" and order is None:
            expected = {"symbol": "BTCUSDT", "type": "LIMIT", "timeInForce": "IOC", "newOrderRespType": "FULL",
                        "side": "BUY", "quantity": "1", "price": "101"}
            if fields.get("newClientOrderId") and all(fields.get(key) == value for key, value in expected.items()):
                now = time.time_ns() // 1_000_000
                order = {"symbol": "BTCUSDT", "clientOrderId": fields["newClientOrderId"], "orderId": 9001,
                         "origQty": "1", "executedQty": "1", "price": "101", "side": "BUY", "type": "LIMIT",
                         "timeInForce": "IOC", "status": "FILLED", "transactTime": now}
                trade = {"symbol": "BTCUSDT", "orderId": 9001, "id": 11, "time": now, "price": "101",
                         "qty": "1", "commission": "0.00000001", "commissionAsset": "BTC", "isBuyer": True}
                fill = {"tradeId": trade["id"], **{key: trade[key] for key in ("price", "qty", "commission", "commissionAsset")}}
                return 200, {**order, "fills": [fill]}
        if method == "GET" and order is not None and fields.get("symbol") == "BTCUSDT":
            if path == "/api/v3/order" and (fields.get("orderId") == "9001" or fields.get("origClientOrderId") == order["clientOrderId"]):
                return 200, order
            if path == "/api/v3/myTrades" and fields.get("orderId") == "9001":
                return 200, [trade]
        return 400, {"code": -1100, "msg": "unexpected controlled request"}

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        server.daemon_threads = True
        server.socket = tls.wrap_socket(server.socket, server_side=True)
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield f"127.0.0.1:{server.server_port}", ca, requests
        finally:
            server.shutdown()
            thread.join(10)
