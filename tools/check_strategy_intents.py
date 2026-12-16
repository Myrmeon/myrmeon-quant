"""Exercise named callback choices against the actual native Replay and ledger."""
import argparse
from decimal import Decimal
import json
import subprocess
from pathlib import Path
import sys
from tempfile import TemporaryDirectory

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "examples" / "custom-strategy"))
import run as demo
from myrmeon_intents import IntentMenu

SIZES = [
    dict(name="allocate", code=1, kind="TARGET_POSITION", max_amount="2"),
    dict(name="trim", code=2, kind="REDUCE", max_amount="1"),
    dict(name="flatten", code=3, kind="CLOSE", max_amount="2"),
]
BUY = dict(name="claim", code=4, kind="PLACE", min_price="0.20", max_price="0.45",
           side="BUY", unit="TOTAL_PUSD", tif="FAK", max_amount="2")


def reject(fn, *args, **kwargs):
    try:
        fn(*args, **kwargs)
    except ValueError:
        return
    raise AssertionError((args, kwargs))


def check_sdk():
    spot = IntentMenu("SPOT", SIZES)
    reject(spot.emit, "allocate", amount="-1")
    reject(spot.emit, "trim", amount="0.000000001")
    reject(spot.emit, "flatten", price="1")
    reject(spot.emit, "hold", amount="1")
    reject(spot.emit, "unknown")
    for kind in ["CANCEL", "REPLACE", "GRANT", "WITHDRAW"]:
        reject(IntentMenu, "SPOT", [dict(SIZES[0], kind=kind)])
    reject(IntentMenu, "SPOT", [dict(SIZES[0], account="other")])
    reject(IntentMenu, "SPOT", SIZES + [dict(SIZES[0], name="alias")])
    reject(IntentMenu, "PREDICTION_CLAIM", [dict(BUY, unit="QUANTITY")])
    reject(IntentMenu, "PREDICTION_CLAIM", SIZES)
    pred = IntentMenu("PREDICTION_CLAIM", [BUY])
    reject(pred.emit, "claim", amount="2", price="0.46")
    reject(pred.emit, "claim", amount="3", price="0.40")
    for product in ("SPOT", "PERP"):
        order = dict(BUY, unit="QUANTITY", tif="IOC", min_price="90", max_price="103")
        action = IntentMenu(product, [order]).rules(dict(kind="CUSTOM_STRATEGY", language="RUST_PROCESS"))[1]["action"]
        assert action["native_order"] == dict(order_type="LIMIT", time_in_force="IOC")
        assert "quantity" in action and "total_pusd" not in action


def check_replay(binary, folder, product, hostile=False):
    pred = product == "PREDICTION_CLAIM"
    perp = product == "PERP"
    menu = IntentMenu(product, [BUY, dict(SIZES[2], max_amount="6")] if pred else SIZES)
    calls = []

    def on_event(frame):
        bid = Decimal(frame["inputs"]["bid"])
        position = Decimal(frame["inputs"]["position"])
        calls.append((bid, position))
        if hostile:
            # Deliberately avoid emit(). The immutable native rules must enforce
            # identity, bounds and units independently of callback cooperation.
            if pred:
                amount, price = ("1", "0.46") if bid < Decimal("0.45") else ("2.01", "0.45")
                return dict(intent="4", amount=amount, price=price)
            if bid < 100:
                return dict(intent="1", amount="2.00000001", price="0")
            if bid == 100:
                return dict(intent="1", amount="2", price="1")
            if bid == 103:
                return dict(intent="2", amount="1", price="0")
            return dict(intent="98", amount="1", price="0")
        if pred:
            if bid == Decimal("0.39"):
                return menu.emit("claim", amount="2", price="0.40")
            if bid == Decimal("0.60"):
                return menu.emit("flatten")
        elif bid == 100:
            return menu.emit("allocate", amount="-2" if perp else "2")
        elif bid == 99:
            return menu.emit("trim", amount="1")
        elif bid == 105:
            return menu.emit("flatten")
        return menu.emit()

    spec = demo.custom_rules("PYTHON", demo.source_sha256(on_event))[0]["action"]
    spec.pop("outputs")
    rules = menu.rules(spec)
    assert rules[1:] == menu.rules(dict(spec, language="RUST_PROCESS"))[1:]
    config = folder / "config.json"
    demo.write_config(config, rules)
    demo.write_book(folder)
    conf = json.loads(config.read_bytes())
    quote = "pUSD" if pred else "USDT"
    conf.update(product=product, quote=quote, fee_bps=100 if pred else 10,
                balances={quote: "500", "BTC": "0"},
                allocations=[dict(strategy="s", asset=quote, amount="500")])
    conf["source_bindings"][0]["product"] = product
    if perp:
        conf["perp"] = dict(initial_margin_bps=2000, maintenance_margin_bps=500)
        conf["strategy"]["authorized_capabilities"] = ["READ_MARKET", "PERP_IOC"]
    if pred:
        claim = "pm." + "a"*64
        conf["base"] = conf["domain"]["instrument"] = conf["source_bindings"][0]["instrument"] = claim
        conf["balances"] = {quote: "500", claim: "0"}
        conf["price_tick"] = "0.01"
        conf["domain"]["venue"] = conf["source_bindings"][0]["venue"] = "polymarket"
        strategy = conf["strategy"]
        request = dict(action="compose", prediction_immediate_replay=True, order_deadline_ns=500000000,
                       strategy_id="s", strategy_version="v1",
                       execution_scope=dict(venue="polymarket", instrument=claim, product=product),
                       source_bindings=conf["source_bindings"], decision_triggers=strategy["decision_triggers"],
                       component_plan=strategy["component_plan"], program=strategy["program"])
        result = json.loads(subprocess.check_output([binary, "--research"], timeout=20,
                                                    input=json.dumps(request).encode()))
        assert result["ok"], result
        m = result["request"]["manifest"]
        assert m["mode_compat"] == ["BACKTEST"]
        strategy.update(manifest=m, component_plan=m["calculation_plan"], program=result["request"]["program"],
                        authorized_capabilities=m["authorized_capabilities"])
        digest = next(v["sha256"] for v in result["validation"]["digests"]["values"] if v["name"] == "manifest")
        conf["execution_authorization"] = dict(
            schema="myrmeon-strategy-execution-authorization/1", authorization_ref="isolated-backtest-only",
            strategy_id="s", strategy_version="v1", manifest_digest=digest, auth_generation=1,
            max_order_deadline_ns=m["order_deadline_ns"])
        with (folder / "book.jsonl").open("w") as stream:
            for i, n in enumerate((45, 39, 38, 45, 60, 61)):
                print(json.dumps(dict(ts_ns=100 + 10*i, bids=[dict(price=str(n/100), qty="10")],
                                      asks=[dict(price=str((n+1)/100), qty="10")])), file=stream)
    config.write_text(json.dumps(conf))
    report = demo.run_replay(binary, config, folder / "result.json",
                             name=demo.NAME, version=1, on_event=on_event)
    fills = report["fills"]
    assert report["deterministic"] and calls
    assert fills == (0 if hostile else 2 if pred else 3), (calls, report["orders_log"])
    balances = demo.balances(report)
    assert calls[-1][1] == 0 and Decimal(balances.get(conf["base"], "0")) == 0
    if hostile:
        assert Decimal(balances[quote]) == 500 and not report["orders_log"]
    elif pred:
        assert Decimal(balances[quote]) == Decimal("500.96632"), balances
    elif not pred:
        assert [p for _, p in calls[:6]] == [0, 0, -2 if perp else 2, -1 if perp else 1,
                                               -1 if perp else 1, 0], calls
        # Buy 2@101, sell 1@99 and 1@105 or short 2@100, buy 1@100 and 1@106.
        assert Decimal(balances[quote]) == Decimal("493.594" if perp else "501.594"), balances
    print(product, "untrusted outputs" if hostile else "approved choices", fills, balances)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run without -O, checks require assertions.")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--replay", type=Path, required=True)
    args = parser.parse_args()
    check_sdk()
    with TemporaryDirectory() as tmp:
        for execution_product in ("SPOT", "PERP", "PREDICTION_CLAIM"):
            for malformed in (False, True):
                check_replay(args.replay, Path(tmp), execution_product, malformed)
