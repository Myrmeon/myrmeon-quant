"""Offline MCP prediction replay witness. Run from mcp with python -m tests.verify_prediction_immediate_replay --native-bin DIR."""
import argparse
import base64
import json
from pathlib import Path
from tempfile import TemporaryDirectory

from myrmeon_mcp_ledger import canonical_json, sha256_text
from myrmeon_mcp_product import Product, SCHEMAS
from myrmeon_mcp_rustbridge import BridgeError, RustBridge
from myrmeon_mcp_schema import validate


def verify(native_bin, root):
    repo = Path(__file__).resolve().parents[2]
    suffix = ".exe" if (native_bin / "myrmeon-replay.exe").is_file() else ""

    def binary(name):
        path = native_bin / (name + suffix)
        return path if path.is_file() else native_bin / "examples" / path.name

    bridge = RustBridge(repo, binary("list_components"), binary("validate_strategy_manifest"),
                        binary("myrmeon-replay"), binary("myrmeon-control"),
                        repo / "native/myrmeon-runtime/src/market_adapter.rs")
    catalog = root / "catalog.json"
    catalog.write_text('{"schema":"myrmeon-research-catalog/1","datasets":[],"targets":[]}', encoding="utf-8")
    product = Product(catalog, root / "principal", bridge, "isolated-test", root / "unused-control.json")

    def call(name, **args):
        validate(SCHEMAS[name], args)
        return product.call(name, args, None)

    # Same two-level book and boundary budgets as replay_scheduled_execution.rs.
    claim = "pm." + "a" * 64
    scope = dict(venue="polymarket", instrument=claim, product="PREDICTION_CLAIM")
    target = dict(execution_scope=scope, base=claim, quote="pUSD", capital="120", fee_bps=0)
    call("register_backtest_target", target_id="tick", price_tick="0.01", **target)
    call("register_backtest_target", target_id="no-tick", **target)
    binding = dict(schema="myrmeon-source-binding/1", alias="book", **scope, channel="BOOK_SNAPSHOT",
                   authorized_scope="data:controlled:read", schema_version="fixture/1", freshness_ns=1000,
                   required_depth=2, required_fields=["bids", "asks"])
    book = dict(ts_ns=100, bids=[dict(price="0.48", qty="5"), dict(price="0.47", qty="5")],
                asks=[dict(price="0.49", qty="2"), dict(price="0.50", qty="3")])
    dataset = call("register_backtest_dataset", dataset_id="levels", binding=binding,
                   format="SYNTHETIC_SPOT_BOOK_JSONL", provenance="CONTROLLED_SYNTHETIC", rules_version="test/1",
                   content_base64=base64.b64encode(canonical_json(book).encode()).decode())

    def compose(tif, budget):
        action = dict(kind="PLACE_NATIVE", side="BUY", native_order=dict(order_type=tif),
                      price=dict(kind="CONST", value="0.50"), total_pusd=dict(kind="CONST", value=budget))
        rule = dict(id="buy", when=dict(kind="ALWAYS"), action=action)
        return call("compose_strategy", strategy_id="s", strategy_version="v1", execution_scope=scope,
                    prediction_immediate_replay=True, order_deadline_ns=500_000_000,
                    source_bindings=[binding], decision_triggers=["BOOK_SNAPSHOT"],
                    component_plan=dict(plan_id="raw", instances=[], edges=[], max_nodes=15, max_depth=6),
                    program=dict(schema="myrmeon-strategy-ir/1", rules=[rule]))

    for tif, amount, state, expected in [
        ("FAK", "2.49", "CANCELED", [("2", "0.98"), ("3", "1.5")]),
        ("FOK", "2.49", "CANCELED", []),
        ("FOK", "2.48", "FILLED", [("2", "0.98"), ("3", "1.5")]),
    ]:
        composed = compose(tif, amount)
        assert composed["ok"], composed
        request = composed["request"]
        assert request["manifest"]["mode_compat"] == ["BACKTEST"]
        assert "PREDICTION_IMMEDIATE_REPLAY" in request["manifest"]["authorized_capabilities"]
        args = dict(request=request, datasets=[dict(alias="book", dataset_id=dataset["dataset_id"])])
        config, validation = product.experiment(dict(target_id="tick", **args))
        assert validation["ok"]
        content = config.read_text(encoding="utf-8")
        assert json.loads(content)["price_tick"] == "0.01"
        bridge.validate_backtest_config(config, sha256_text(content))
        output = root / f"{tif}-{amount}.json"
        report = bridge.run_json(bridge.replay_bin, ["--config", str(config), "--out", str(output)],
                                 label="isolated native Replay")["json"]
        assert report["outcome"]["status"] == "COMPLETE", report["outcome"]
        order, = report["orders_log"]
        assert (order["simulated_native_tif"], order["state"], order["buy_budget"]["max_total"]) == (tif, state, amount)
        assert [(f["qty"], f["gross_quote"]) for f in report["fills_log"]] == expected
        print(tif, amount, state, expected)
        try:
            product.experiment(dict(target_id="no-tick", **args))
        except BridgeError as error:
            assert error.code == "REPLAY_TICK_REQUIRED", error
        else:
            raise AssertionError("missing tick accepted")
    invalid = compose("GTC", "2.48")
    assert invalid["ok"] is False and "plan_id" not in invalid
    assert any(error["code"] == "UNSUPPORTED" and "FAK/FOK" in error["message"]
               for error in invalid["validation"]["errors"]), invalid
    print("GTC rejected at composition, missing price_tick rejected before Replay")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--native-bin", type=Path, required=True)
    with TemporaryDirectory(prefix="prediction-replay-") as tmp:
        verify(parser.parse_args().native_bin.resolve(), Path(tmp))
