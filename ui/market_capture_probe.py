"""Isolated real Reader acceptance helper (authenticated IPC sink, NOT a real Service).

No strategy/Worker/Journal/private credentials/order permission. Public data still comes
from the actual native Reader, its official adapter and RawArchive file readback. Run the
workbench independently with MYRMEON_UI_CAPTURE_ROOTS=<out>/raw before this command.
"""
import argparse
from dataclasses import asdict, is_dataclass
import json
from pathlib import Path
import secrets
import socket
import struct
import subprocess
import threading

from market_capture import CaptureError, discover, read_history


def frame(stream):
    def exact(length):
        result = b""
        while len(result) < length:
            part = stream.recv(length - len(result))
            if not part:
                raise EOFError
            result += part
        return result
    length, = struct.unpack(">I", exact(4))
    if not 0 < length <= 16 * 1024 * 1024:
        raise ValueError("Invalid IPC frame length")
    return json.loads(exact(length))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reader", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--limit", type=int, default=1200)
    parser.add_argument("--interval-ms", type=int, default=50)
    parser.add_argument("--timeout", type=int, default=240)
    parser.add_argument("--dataset", type=Path, help="Optional controlled wire fixture; NOT public-market qualification")
    args = parser.parse_args()
    if args.limit <= 0 or args.interval_ms < 0:
        parser.error("limit must be positive and interval-ms nonnegative")
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=False)  # Never overwrite previous evidence.
    token, boot = secrets.token_hex(24), secrets.token_hex(24)
    (out / "boot.txt").write_text(boot, encoding="ascii")
    listener = socket.socket()
    listener.bind(("127.0.0.1", 0))
    listener.listen(1)
    listener.settimeout(args.timeout)
    config = {"service_addr": f"127.0.0.1:{listener.getsockname()[1]}", "token": token,
              "boot_file": str(out / "boot.txt"), "raw_dir": str(out / "raw"),
              "ready_file": str(out / "reader-ready.json"), "venue": "binance-spot", "instrument": "BTCUSDT",
              "timeline": "isolated-capture-acceptance", "interval_ms": args.interval_ms, "limit": args.limit,
              "feed_mode": "wire", "wire_protocol": "binance-spot", "publish_depth": 5,
              "max_reconnects": 1, "authorized_scope": "data:public:read",
              "wire_public_ws": "wss://stream.binance.com:9443/stream?streams=btcusdt@depth@100ms/btcusdt@trade"}
    if args.dataset:
        del config["wire_public_ws"]
        config["dataset"] = str(args.dataset.resolve())
    config_path = out / "reader.json"
    config_path.write_text(json.dumps(config), encoding="utf-8")
    evidence = {"ipc_sink": "controlled authenticated IPC sink, not trading Service", "strategies": 0,
                "input": "controlled wire fixture" if args.dataset else "official Binance public WebSocket + REST",
                "frames_received": 0}

    def sink():
        try:
            with listener, listener.accept()[0] as stream:
                stream.settimeout(args.timeout)
                hello = frame(stream)
                if hello.get("type") != "HELLO" or hello.get("token") != token or hello.get("boot_namespace") != boot or hello.get("role") != "READER":
                    raise ValueError("Reader IPC authentication failed")
                welcome = b'{"type":"WELCOME"}'
                stream.sendall(struct.pack(">I", len(welcome)) + welcome)
                try:
                    while True:
                        message = frame(stream)
                        evidence["frames_received"] += 1
                        key = "frames_" + str(message.get("type"))
                        evidence[key] = evidence.get(key, 0) + 1
                except EOFError:
                    pass
        except Exception as error:
            evidence["sink_error"] = str(error)
    thread = threading.Thread(target=sink, daemon=True)
    thread.start()
    with (out / "reader.stdout.log").open("wb") as stdout, (out / "reader.stderr.log").open("wb") as stderr:
        process = subprocess.Popen([str(args.reader.resolve()), "--config", str(config_path)], stdout=stdout, stderr=stderr)
        evidence["reader_pid"] = process.pid
        print(json.dumps({"reader_pid": process.pid, "raw_dir": str(out / "raw")}), flush=True)
        try:
            evidence["exit_code"] = process.wait(timeout=args.timeout)
        except subprocess.TimeoutExpired:
            process.kill()
            evidence["exit_code"] = process.wait()
            evidence["timeout_forced_termination"] = True
    thread.join(timeout=5)
    captures, errors = discover([out / "raw"])
    evidence["discovery_errors"] = errors
    evidence["captures"] = [capture.data for capture in captures]
    if len(captures) == 1 and captures[0].verified:
        try:
            evidence["history"] = read_history(captures[0])
            projected = evidence["history"].get("market_series")
            if is_dataclass(projected):
                evidence["history"]["market_series"] = asdict(projected)
        except CaptureError as error:
            # Preserve the native outcome even if this probe's Python environment
            # lacks a history dependency or verification fails.
            evidence["history_error"] = str(error)
    (out / "acceptance.json").write_text(json.dumps(evidence, ensure_ascii=False, indent=2), encoding="utf-8")
    success = evidence.get("exit_code") == 0 and "history" in evidence and "sink_error" not in evidence
    print(json.dumps({"success": success, "evidence": str(out / "acceptance.json")}), flush=True)
    return 0 if success else 1


if __name__ == "__main__":
    raise SystemExit(main())
