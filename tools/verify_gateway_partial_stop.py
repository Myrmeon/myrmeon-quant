"""Run the original four-byte STOP witness against a built gateway_r1_i06_stop test."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import socket
import struct
import subprocess
import sys
import time


def save(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n", encoding="utf-8")


def exactly(sock, n):
    data = bytearray()
    while len(data) < n:
        chunk = sock.recv(n - len(data))
        if not chunk:
            raise EOFError(f"expected {n} bytes, received {len(data)}")
        data.extend(chunk)
    return bytes(data)


def welcome(listener):
    conn, _ = listener.accept()
    conn.settimeout(12)
    length, = struct.unpack(">I", exactly(conn, 4))
    assert json.loads(exactly(conn, length))["type"] == "HELLO"
    msg = json.dumps({"type": "WELCOME", "venue_instance": f"local-peer-{os.getpid()}"}).encode()
    conn.sendall(struct.pack(">I", len(msg)) + msg)
    return conn


def run(binary, out):
    out.mkdir(parents=True, exist_ok=False)
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(15)
        env = dict(os.environ, MYRMEON_FINANCE_GATE_DIR=str(out),
                   MYRMEON_FINANCE_GATE_ADDR=f"127.0.0.1:{listener.getsockname()[1]}")
        with (out / "test.log").open("wb") as log:
            child = subprocess.Popen([str(binary), "scoped_partial_stop_independent_peer",
                                      "--exact", "--ignored", "--nocapture"],
                                     env=env, stdout=log, stderr=subprocess.STDOUT)
            try:
                with welcome(listener) as conn:
                    header = exactly(conn, 4)
                    assert int.from_bytes(header, "big") > 0
                    prefix_ns = time.time_ns()
                    (out / "prefix-ready").write_text("received four bytes")
                    rest = bytearray()
                    while chunk := conn.recv(65536):
                        rest.extend(chunk)
                    eof_ns = time.time_ns()
                    (out / "old-wire.bin").write_bytes(header + rest)
                    assert (out / "stop-ack").is_file() and not rest, "old connection continued writing"
                with welcome(listener) as conn:
                    second = bytearray()
                    while chunk := conn.recv(65536):
                        second.extend(chunk)
                    (out / "new-wire.bin").write_bytes(second)
                assert child.wait(timeout=12) == 0, (out / "test.log").read_text(errors="replace")
            finally:
                if child.poll() is None:
                    child.kill()
                    child.wait()
    local = json.loads((out / "local.json").read_bytes())
    n, = struct.unpack(">I", second[:4])
    assert len(second) == 4 + n
    order = json.loads(second[4:])
    assert order["logical_order_id"] == local["unaffected_b"]
    assert hashlib.sha256(second[4:]).hexdigest() == local["b_facts"][-1]["wire_digest"]
    result = dict(verdict="PASS", peer_pid=os.getpid(), writer_pid=child.pid,
                  test_exe_sha256=hashlib.sha256(binary.read_bytes()).hexdigest(),
                  prefix_seen_ns=prefix_ns, old_eof_ns=eof_ns, old_prefix_bytes=4,
                  old_body_bytes_after_ack=len(rest), revoked_additional_orders=0,
                  complete_orders=1, other_strategy_wire_bytes=len(second),
                  other_order=order["logical_order_id"], retained=local["partial_state"],
                  held_cash=local["partial_reserved_cash"])
    save(out / "result.json", result)
    print(json.dumps(result))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    run(args.binary.resolve(), args.output.resolve())
