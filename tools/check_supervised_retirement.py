"""Two self-contained LIVE_CONTROLLED lanes. Only new synthetic fixtures on localhost."""
import argparse
from contextlib import ExitStack
from decimal import Decimal
import json
from pathlib import Path
import secrets
import subprocess
import tempfile
import time

from check_supervised_execution import EXE, NativePeer, cli, database, demo, read, save, supervised, stop_test_supervisor


class ObservedPeer(NativePeer):
    """Independently account for one long round trip. No live balance or order imports."""
    def balances(self):
        qty = Decimal(0)
        wallet = Decimal(10000)
        basis = Decimal(0)
        for order, fills in self.orders.values():
            for fill in fills:
                assert fill["commissionAsset"] == "USDT"
                size = Decimal(fill["qty"])
                price = Decimal(fill["price"])
                wallet -= Decimal(fill["commission"])
                if order["side"] == "BUY":
                    assert not qty
                    basis = price
                    qty += size
                    if self.product == "SPOT":
                        wallet -= price * size
                else:
                    assert size <= qty
                    qty -= size
                    wallet += size * (price if self.product == "SPOT" else price - basis)
        return qty, wallet, basis

    def route(self, method, path, params):
        if method == "GET":
            qty, wallet, basis = self.balances()
            if path == "/api/v3/account" and self.product == "SPOT":
                return 200, dict(uid=7819, accountType="SPOT", canTrade=True, balances=[
                    dict(asset="USDT", free=format(wallet, "f"), locked="0"),
                    dict(asset="BTC", free=format(qty, "f"), locked="0")])
            if self.product == "PERP":
                if path == "/fapi/v3/account":
                    return 200, dict(assets=[dict(asset="USDT", walletBalance=format(wallet, "f"),
                                                  positionInitialMargin=format(qty*basis/5, "f"),
                                                  openOrderInitialMargin="0")])
                if path == "/fapi/v3/positionRisk":
                    return 200, [dict(symbol="BTCUSDT", positionSide="BOTH",
                                      positionAmt=format(qty, "f"), markPrice="100")] if qty else []
                if path == "/fapi/v1/openAlgoOrders":
                    return 200, []
                if path == "/fapi/v1/userTrades" and params["orderId"] == "9002" and not self.release_trades.is_set():
                    self.held_trade_read.set()
                    return 200, []
            if path in ("/api/v3/openOrders", "/fapi/v1/openOrders"):
                return 200, []
        return super().route(method, path, params)


class PartialPeer(ObservedPeer):
    def executed_quantity(self, ordinal, qty):
        if self.product == "PERP" and ordinal == 2:
            return qty / 2
        return qty


class Retirement:
    def __init__(self, scenario):
        self.scenario = scenario
        self.peer = PartialPeer if scenario == "partial" else ObservedPeer

    def rules(self, product):
        entry = demo.declarative_rules()[0]
        if self.scenario == "flat":
            entry["when"]["items"][0]["right"] = demo.constant(1)
        entry["action"] = dict(kind="PLACE_NATIVE", side="BUY", quantity=demo.constant(1),
                               price=dict(kind="BEST_ASK"), reduce_only=False,
                               native_order=dict(order_type="LIMIT", time_in_force="IOC"))
        request = cli["compare"](dict(kind="ECONOMIC", field="EXIT_REQUESTED"), "EQ", "1")
        qty = dict(kind="POSITION" if product == "PERP" else "BASE_FREE")
        exit_rule = dict(id="close", when=dict(kind="AND", items=[request, cli["compare"](qty, "GT", "0")]),
                         action=dict(kind="PLACE_NATIVE", side="SELL", quantity=qty, reduce_only=product=="PERP",
                                     price=dict(kind="BEST_BID"),
                                     native_order=dict(order_type="LIMIT", time_in_force="IOC")))
        return [entry, exit_rule]


def wait_for(read_status, predicate, seconds=22):
    start = time.monotonic()
    while True:
        status = read_status()
        if predicate(status):
            return status
        if time.monotonic() - start >= seconds:
            raise AssertionError(status)
        time.sleep(.25)


def workbench_exit(spot, perp, a, b, size):
    script = Path(__file__).with_name("check_retirement_view.cjs")
    calls = {"a": spot, "b": perp}
    writes = []
    with subprocess.Popen(["node", str(script), "--fixture"], stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, text=True, encoding="utf8") as node:
        try:
            for line in node.stdout:
                req = json.loads(line)
                if req == {"done": True}:
                    break
                key = req["id"]
                call = calls[key]
                op = req["operation"]
                assert op in {"STATUS", "REDUCE_ONLY", "CLOSE_AND_STOP"}
                if op == "STATUS":
                    assert set(req) == {"operation", "id"}
                    row = call()
                else:
                    writes.append((key, op))
                    if op == "CLOSE_AND_STOP":
                        assert req["group_guard"] == "durable_reduction"
                        if key == "a":
                            for query in calls.values():
                                state = query()
                                assert state["reduction_durable"] and not state["draining"]
                            assert len(a.orders) == len(b.orders) == size
                        cmd = secrets.token_hex(16)
                        row = call(op, req["revision"], cmd, guarded=True)
                        if key == "a":
                            wait_for(call, lambda s: s["reduction_durable"])
                            assert call(op, req["revision"], cmd, guarded=True)["replayed"]
                            assert not perp()["draining"]
                    else:
                        row = call(op, req["revision"])
                # Only desktop metadata is synthetic. Native gates, revisions,
                # scope, account observations and persistence come from Service.
                row.update(id=key, account="fixture-" + key, outcome=row["product"], expires_at="fixture")
                node.stdin.write(json.dumps(row) + "\n")
                node.stdin.flush()
            else:
                raise AssertionError(("controller terminated", writes))
            node.stdin.close()
            assert node.wait(8) == 0
        finally:
            if node.poll() is None:
                node.kill()
    assert writes == [(key, op) for op in ("REDUCE_ONLY", "CLOSE_AND_STOP") for key in ("a", "b")]
    print("Workbench controller verified both durable restrictions before guarded exits", flush=True)


def exercise(args):
    with tempfile.TemporaryDirectory(prefix="dual-") as temp, ExitStack() as stack:
        root = Path(temp)
        stack.enter_context(database(root, args.pg_bin))
        retirement = Retirement(args.scenario)
        empty = args.scenario == "flat"
        size = 0 if empty else 1

        def start(product):
            out, peer, proc, result, _, control, env = stack.enter_context(
                supervised(args, root, product, "graph", retirement=retirement))
            assert result["status"] == "SERVICE_AUTHORIZED" and result["pid"] == proc.pid, result
            cfg = out/"control.json"
            service = read(out/"service.json")
            contract = service["execution_authorizations"][0]["authorization_ref"]
            assert contract.startswith("operator-")
            assert peer.address.startswith("127.0.0.1:") and service["venue"]["addr"] == peer.address
            assert service["venue"]["adapter"] == "BINANCE_NATIVE_LOOPBACK"
            assert service["mode"] == "LIVE_CONTROLLED" and out.parent.resolve() == root.resolve()
            assert read(cfg)["control_addr"] == service["bind"] and service["bind"].startswith("127.0.0.1:")
            assert service["execution_risk"]["manual_operator"] == contract
            # Even a host misconfigured with the personal control endpoint cannot
            # mutate the lane. Test against a running loopback service before exit.
            for action in ("stop", "recover", "arm-single-execution", "operator-contract",
                           "activate-strategy", "capital", "risk"):
                refusal = subprocess.run([args.bin_dir / ("myrmeon-control"+EXE),
                    "--config", cfg, "--action", action], capture_output=True,
                    env={**env, "MYRMEON_AGENT_CONTROL":"1"}, timeout=5)
                assert refusal.returncode and b"PERSONAL_CONTRACT_READ_ONLY" in (
                    refusal.stdout + refusal.stderr), (action, refusal.returncode)
            assert proc.poll() is None
            print(product, "7 Agent writes denied on personal lane before user exit", flush=True)
            def call(operation="STATUS", revision=None, command=None, guarded=False):
                req = out/"test-request.json"
                body = dict(operation=operation, contract=contract)
                if revision:
                    body["revision"] = revision
                if guarded:
                    body["group_guard"] = "durable_reduction"
                save(req, body)
                result = control("--config", str(cfg), "--action", "operator-contract",
                                 "--request", str(req), "--command-id", command or secrets.token_hex(16))
                assert result["status"] == "OK" and result["contract"] == contract, result
                return result
            def recover_empty():
                # Never use a running service or a connection supplied by a user.
                assert empty and not peer.submitted and service["recovery"]["pg"] == read(root / "test.json")["pg"]
                stop_test_supervisor(proc)
                with peer.lock:
                    assert not peer.orders and all(row["method"] == "GET" for row in peer.tape)
                    qty, wallet, _ = peer.balances()
                assert qty == 0 and wallet == 10000
                cutoff = time.time_ns()
                domain = service["domain"]
                statement = dict(schema="myrmeon-account-witness/1", account=domain["account"],
                    risk_domain=domain["risk_domain"], venue=domain["venue"], product=product,
                    cutoff_ns=cutoff, coverage=dict(from_ns=0, through_ns=cutoff, complete=True),
                    balances=[dict(asset="USDT", free=str(wallet), locked="0"), dict(asset="BTC", free="0", locked="0")],
                    positions=[], settlements=[])
                # Futures require positive evidence for each position axis even when flat.
                if product == "PERP" and not args.omit_axis:
                    statement["positions"].append(dict(instrument=domain["instrument"], position_side="BOTH",
                                                       qty=str(qty), margin="0"))
                save(out / "witness.json", statement)
                (out / "empty-tape.jsonl").touch(exist_ok=False)
                for name, cfg_name in [("journal", "journal"), ("trading-service", "service")]:
                    log = stack.enter_context((out / ("second-" + name + ".log")).open("wb"))
                    child = subprocess.Popen([args.bin_dir / ("myrmeon-" + name + EXE),
                        "--config", out / (cfg_name + ".json")], env=env, cwd=out, stdout=log,
                        stderr=subprocess.STDOUT, creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
                    def cleanup(child=child):
                        if child.poll() is None:
                            child.terminate()
                        child.wait(8)
                    stack.callback(cleanup)
                    def readiness():
                        if child.poll() is not None:
                            raise AssertionError((name, child.returncode, Path(log.name).read_text(errors="replace")[-300:]))
                        try:
                            return read(out / (cfg_name + "-ready.json"))
                        except (PermissionError, FileNotFoundError):
                            return {}
                    ready = wait_for(readiness, lambda r: r.get("pid") == child.pid)
                assert ready["stopped"] and ready["restore_epoch"] == 2, ready
                if not ready["reconciled_in_memory"]:
                    diff = read(out / "service-status.recovery.json")["witness_differences"]
                    assert product == "PERP" and args.omit_axis, diff
                    assert diff == ["missing position/margin BTCUSDT side BOTH"], diff
                    blocked = call()
                    assert blocked["stopped"] and not blocked["restored"] and not blocked["retirement_verified"]
                    assert not peer.submitted
                    print(product, "missing position evidence correctly blocked restoration", flush=True)
                    return
                assert product != "PERP" or not args.omit_axis
                recovered = wait_for(call, clear)
                assert recovered["attempts"] == 0 and not peer.submitted and not recovered["orders"]
                print(product, "epoch 2 restored durable STOP and empty ledger, no new sends", flush=True)
            return call, peer, recover_empty

        spot, a, restart_spot = start("SPOT")
        perp, b, restart_perp = start("PERP")
        s = wait_for(spot, lambda row: row["account_matched"] and row["position_count"] == size)
        p = wait_for(perp, lambda row: row["account_matched"] and row["position_count"] == size)
        assert s["contract"] != p["contract"]
        assert len(a.orders) == len(b.orders) == size
        print(args.scenario, "independent positions verified", size, flush=True)
        # Freeze both scopes before retiring either. No opening order is canceled by this action.
        if args.check_view:
            workbench_exit(spot, perp, a, b, size)
        else:
            spot("REDUCE_ONLY", s["revision"])
            perp("REDUCE_ONLY", p["revision"])
            s = wait_for(spot, lambda r: r["reducing"] and r["reduction_durable"])
            p = wait_for(perp, lambda r: r["reducing"] and r["reduction_durable"])
            assert not s["draining"] and not p["draining"] and len(a.orders) == len(b.orders) == size
            command = secrets.token_hex(16)
            spot("CLOSE_AND_STOP", s["revision"], command)
            wait_for(spot, lambda row: row["reduction_durable"])
            assert spot("CLOSE_AND_STOP", s["revision"], command)["replayed"]
            assert not perp()["draining"]
            perp("CLOSE_AND_STOP", p["revision"])
        def clear(row):
            return (row["retirement_verified"] and row["account_matched"]
                    and row["economic_sequence"] == row["durable_prefix"]
                    and row["stopped"] and row["stop_durable"] and row["economic_state"] == "CLEAR"
                    and row["orders_state"] == "CLEAR" and row["position_count"] == 0)
        if empty:
            for query, peer in [(spot, a), (perp, b)]:
                final = wait_for(query, clear)
                assert not final["attempts"] and not peer.submitted
                assert all(event["method"] == "GET" for event in peer.tape)
                assert next(Decimal(r["free"]) for r in final["balances"] if r["asset"] == "USDT") == 5000
            print("Two empty lanes, zero submissions or cancellations, STOP durable and reconciled.")
            restart_spot()
            restart_perp()
            return
        assert b.held_trade_read.wait(18), perp()
        done = wait_for(spot, clear)
        pending = perp()
        assert not pending["retirement_verified"]
        assert not clear(pending) and not pending["stopped"] and pending["attempts"] == 1, pending
        assert len(a.orders) == len(b.orders) == 2
        print("SPOT reconciled, PERP missing trade proof", pending["orders_state"],
              pending["economic_state"], flush=True)
        b.release_trades.set()
        finished = wait_for(perp, clear)
        done_again = spot()
        assert clear(done_again)
        if args.check_view:
            # Feed actual per-Service replies into the workbench's read-only projection.
            frames = [[done, pending], [done_again, finished]]
            subprocess.run(["node", str(Path(__file__).with_name("check_retirement_view.cjs")), "--snapshots"],
                           input=json.dumps(frames).encode(), check=True, timeout=15)
        for peer, receipt in [(a, done), (b, finished)]:
            partial = peer.product == "PERP" and args.scenario == "partial"
            count = 3 if partial else 2
            assert receipt["attempts"] == count - 1 and receipt["reduction_durable"]
            assert not receipt["unsettled"] and not receipt["orders"] and not receipt["unknown_count"]
            assert len(peer.orders) == len(peer.submitted) == count
            posts = [event for event in peer.tape if event["method"] == "POST"]
            assert [e["params"]["side"] for e in posts] == ["BUY"] + ["SELL"] * (count - 1)
            assert posts[1]["response_status"] == 503
            if peer.product == "PERP":
                assert all(e["params"]["reduceOnly"] == "true" for e in posts[1:])
            if partial:
                assert [Decimal(e["params"]["quantity"]) for e in posts] == [1, 1, Decimal("0.5")]
                assert [Decimal(o["executedQty"]) for o, _ in peer.orders.values()] == [1, Decimal("0.5"), Decimal("0.5")]
            with peer.lock:
                qty, wallet, _ = peer.balances()
            assert not qty
            funds = next(r for r in receipt["balances"] if r["asset"] == "USDT")
            assert Decimal(funds["free"]) == wallet - 5000 and not Decimal(funds["reserved"])
            print(peer.product, "exit attempts", count - 1, "STOP durable, flat, quote", funds["free"], flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Assertions required")
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin-dir", type=Path, required=True)
    parser.add_argument("--pg-bin", type=Path, required=True)
    parser.add_argument("--check-view", action="store_true")
    parser.add_argument("--scenario", choices=("full", "flat", "partial"), default="full")
    parser.add_argument("--omit-axis", action="store_true", help="Negative check for missing USD-M position evidence")
    args = parser.parse_args()
    if args.omit_axis and args.scenario != "flat":
        parser.error("--omit-axis requires --scenario flat")
    args.bin_dir = args.bin_dir.resolve()
    exercise(args)
