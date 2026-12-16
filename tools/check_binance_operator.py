"""Exercise private Binance contract review with native validators and synthetic accounts.

Run with the same validator directory and optional control binary as check_live_connect.py.
No credentials, approval, supervisor, venue connection or trading service are used.
"""
import os
import runpy
import unittest
from copy import deepcopy
from unittest.mock import patch

import check_live_connect as fixture

cli = fixture.cli


def observed(data):
    return {"status": "OBSERVED", "data": data}


def contract(product):
    execution = dict(venue="binance", product=product, instrument="ETHUSDT", base="ETH", quote="USDT")
    if product == "PERP":
        execution.update(initial_margin_bps=2000, maintenance_margin_bps=500)
    return dict(schema="myrmeon-manual-contract/1", account="mock", execution=execution,
                limits=dict(capital="100", max_order="50", max_position_notional="90", fee_upper_bps=20),
                validity=dict(expires_at="2031-01-01T01:00:00+08:00"),
                single_execution=dict(id="once", order=dict(side="BUY", order_type="LIMIT",
                                      time_in_force="IOC", price="2000", quantity="0.02")))


def account_read(product):
    data = dict(private_authentication=observed("SIGNED_READ_ACCEPTED"),
                identity=observed("1234" if product == "SPOT" else "mock-alias"))
    if product == "SPOT":
        data.update(account_type=observed("SPOT"), venue_can_trade=observed(True),
                    balances=observed([dict(asset="USDT", free="250.000000000", locked="0"),
                                       dict(asset="ETH", free="0.2", locked="0"),
                                       dict(asset="BNB", free="0.01", locked="0")]))
    else:
        data.update(account_type=observed("USD_M"), margin_mode=observed("SINGLE_ASSET"),
                    position_mode=observed("ONE_WAY"), positions=observed([]),
                    balances=observed([dict(asset="USDT", balance="250", availableBalance="250.00",
                                            crossWalletBalance="250", crossUnPnl="0")]))
    return dict(account_id="mock", credential_revision=3, venue="binance", product=product,
                binding_comparison="MATCH", local_live_sending_approval=False, readings=data)


class BinanceOperator(unittest.TestCase):
    # Use the same temporary lane, simulator and allowlist without inheriting the
    # Polymarket-specific test cases.
    operator = fixture.Connect.operator

    def setUp(self):
        fixture.Connect.setUp(self)
        env = patch.dict(os.environ, LOCALAPPDATA=str(self.root), XDG_DATA_HOME=str(self.root))
        env.start()
        self.addCleanup(env.stop)
        self.op = self.operator()

    def isolated(self, exe, *cmd, request=None, **kw):
        if (exe, cmd) == ("myrmeon-control", ("credentials", "read", "mock")):
            return deepcopy(self.snapshot)
        result = fixture.Connect.isolated(self, exe, *cmd, request=request, **kw)
        if cmd[:1] == ("validate-lane",):
            self.parsed = result
        return result

    def test_additional_spot_route_is_reviewed_and_sealed(self):
        doc=self.setup_product("SPOT")
        doc["additional_markets"]=[dict(base="BTC",quote="USDT",instrument="BTCUSDT")]
        preview=self.op.review(doc,None)
        self.assertIn("BTCUSDT",preview["summary"])
        path,=self.lane.glob("*/reader_route1.json")
        self.assertEqual(cli.document(path)["instrument"],"BTCUSDT")
        path.write_bytes(path.read_bytes()+b" ")
        with self.assertRaisesRegex(ValueError,"changed|differs"):
            self.op.confirm(preview["id"],preview["review_sha256"])
        self.proc.assert_not_called()

    def test_perp_fixed_review(self):
        doc=self.setup_product("PERP")
        doc["additional_markets"]=[dict(base="BTC",quote="USDT",instrument="BTCUSDT",strategy_id="second")]
        preview=self.op.review(doc,None)
        self.assertIn("second",preview["summary"])
        self.assertIn("USD-M",preview["summary"])
        path,=self.lane.glob("*/service.json")
        self.assertEqual(cli.document(path)["domain"]["margin_policy"],"FIXED_USDM_BOOKS_V1")
        self.proc.assert_not_called()

    def setup_product(self, product):
        self.account.update(venue="binance", product=product)
        self.snapshot = account_read(product)
        return contract(product)

    def review(self, doc):
        preview = self.op.review(doc, None)
        self.assertEqual(preview["status"], "REVIEW_REQUIRED")
        self.assertNotIn("approval", self.calls)
        self.proc.assert_not_called()
        record = cli.document(self.root / "manual-contracts" / (preview["id"] + ".review.json"))
        lane = self.root / record["lane"]
        service = cli.document(lane / "service.json")
        worker = cli.document(lane / "worker.json")
        product = doc["execution"]["product"]
        self.assertIn("ETHUSDT", preview["summary"])
        self.assertIn(product, preview["summary"])
        self.assertEqual(cli.document(lane / "control.json")["principal"], "private-operator")
        self.assertEqual(service["venue"]["adapter"], "BINANCE_NATIVE_LIVE")
        self.assertEqual(service["venue"]["credential_revision"], 3)
        self.assertEqual(service["venue"]["credential_ref"], "mock")
        self.assertEqual(service["fee_bps"], 20)
        self.assertEqual(service["limits"]["max_position_notional"], "90")
        self.assertEqual(service["limits"]["max_order_notional"], "50")
        self.assertEqual(service["risk_contract_version"], "myrmeon-risk/2")
        self.assertEqual(service["limits"]["confirmed_position_basis"],
                         "GROSS_PERP" if product == "PERP" else "SPOT_REFERENCE")
        inventory_sale=product=="SPOT" and doc.get("single_execution",{}).get("order",{}).get("side")=="SELL"
        self.assertEqual(service["allocations"], [dict(strategy=record["strategy"], asset="USDT", amount="0" if inventory_sale else "100")])
        if product == "PERP":
            self.assertEqual(service["balances"], {"USDT": "250"})
            self.assertEqual(service["perp"], dict(initial_margin_bps=2000, maintenance_margin_bps=500))
            self.assertEqual(self.parsed["perp_position_mode"], "ONE_WAY")
        else:
            self.assertEqual(service["balances"], {"USDT": "250", "ETH": "0.2", "BNB": "0.01"})
        grant, = service["execution_authorizations"]
        self.assertEqual(grant["authorization_ref"], service["execution_risk"]["manual_operator"])
        self.assertEqual(grant["expires_at_ns"], cli.authorization_expiry_ns(doc["validity"]["expires_at"]))
        for key in ("venue", "product", "instrument"):
            self.assertEqual(worker[key], doc["execution"][key])
            self.assertEqual(service["domain"][key], worker[key])
        # The execution venue is binance, while subscriptions need the exact
        # protocol's public data alias and schema announced by the Reader.
        book, = worker["manifest"]["source_bindings"]
        declared, = [b for b in self.parsed["reader_bindings"] if b["channel"] == "BOOK_DELTA"]
        for key in ("alias", "venue", "product", "instrument", "channel", "schema_version", "authorized_scope"):
            self.assertEqual(book[key], declared[key], key)
        self.assertLessEqual(book["required_depth"], declared["required_depth"])
        self.assertIn("LIVE", worker["manifest"]["mode_compat"])
        self.assertEqual(worker["manifest"]["native_program_digest"], grant["program_digest"])
        return preview, service, worker

    def test_owner_reuse_bound_to_original_market_and_limits(self):
        doc = self.setup_product("SPOT")
        preview, service, _ = self.review(doc)
        self.confirm(preview)
        row = cli.document(self.root / "manual-contracts" / (preview["id"] + ".review.json"))
        lane = self.root / row["lane"]
        cli.write(lane/"launch.json",{"review":preview["review_sha256"]})
        self.account["live_enabled"]=True
        doc["single_execution"]["id"]="second"
        with patch.object(cli,"personal_book",return_value=dict(contract="test",strategy="desk-tickets",allocate=True,renew=True)):
            second=self.op.review(doc,None)
            self.assertIn("desk-tickets",second["summary"])
            doc["limits"]["max_order"]="49"
            with self.assertRaisesRegex(ValueError,"limits differ"):
                self.op.review(doc,None)
        self.assertEqual(self.calls.count("approval"),1)
        self.proc.assert_called_once()

    def confirm(self, preview):
        result = self.op.confirm(preview["id"], preview["review_sha256"])
        self.assertEqual(result["status"], "SIMULATED")
        self.proc.assert_called_once()
        self.assertEqual(self.calls.count("approval"), 1)
        with self.assertRaisesRegex(ValueError, "Already"):
            self.op.confirm(preview["id"], preview["review_sha256"])

    def single(self, doc):
        preview, service, worker = self.review(doc)
        grant, = service["execution_authorizations"]
        self.assertEqual(grant["single_execution"], dict(id="once", principal="private-operator"))
        rule, = worker["program"]["rules"]
        action = rule["action"]
        order = doc["single_execution"]["order"]
        self.assertEqual(rule["when"], {"kind": "ALWAYS"})
        self.assertEqual(action["kind"], "PLACE_NATIVE")
        self.assertEqual(action["side"], order["side"])
        self.assertEqual(action["native_order"], dict(order_type="LIMIT", time_in_force=order["time_in_force"]))
        self.assertNotIn("total_pusd", action)
        for key in ("price", "quantity"):
            self.assertEqual(action[key], dict(kind="CONST", value=order[key]))
        self.confirm(preview)
        return service

    def test_personal_shared_ticket_approval(self):
        op=fixture.operator_module.PersonalOperator(self.root,fixture.installed)
        op.cli=lambda:cli
        for product in ("SPOT","PERP"):
            doc=self.setup_product(product)
            doc["limits"]["ticket_settings"]=dict(max_open_orders=2,max_in_flight_notional="100")
            doc["single_execution"]["order"]=dict(side="BUY",order_type="MARKET",quantity="0.02")
            preview=op.review(doc,None)
            record=cli.document(op.root/"manual-contracts"/(preview["id"]+".review.json"))
            self.assertEqual(record["strategy"],"desk-tickets")
            lane=op.root/record["lane"]
            self.assertNotIn("worker",cli.document(lane/"supervisor.json")["components"])
            cfg=cli.document(lane/"service.json")
            self.assertEqual(cfg["allocations"],[])
            self.assertEqual(cfg["limits"]["max_open_orders"],2)
            self.proc.return_value=dict(status="SERVICE_AUTHORIZED")
            def check_book(lane,svc,intent,request,expiry,review,*,submit):
                self.assertEqual("desk-"+review[:32],submit["contract"])
                self.assertEqual(request["manifest"]["strategy_id"],submit["strategy"])
                self.assertEqual(submit["generation"],1)
                return dict(status="CONTRACT_COMMITTED")
            with patch.object(cli,"personal_book",side_effect=check_book):
                self.assertEqual(op.confirm(preview["id"],preview["review_sha256"])["status"],"CONTRACT_COMMITTED")
                with self.assertRaisesRegex(ValueError,"Already"):
                    op.confirm(preview["id"],preview["review_sha256"])

    def test_sell_inventory_with_no_quote(self):
        doc=self.setup_product("SPOT")
        self.snapshot["readings"]["balances"]["data"][0]["free"]="0"
        doc["execution"]["inventory"]=dict(qty="0.02",cost="36")
        doc["single_execution"]["order"]["side"]="SELL"
        self.assertEqual(self.op.review(doc,None)["status"],"REVIEW_REQUIRED")
        self.proc.assert_not_called()

    def test_market_tickets(self):
        for product in ("SPOT", "PERP"):
            self.setup_product(product)
            for side in ("BUY", "SELL"):
                doc = contract(product)
                doc["single_execution"]["order"] = dict(side=side,order_type="MARKET",quantity="0.02")
                if product=="SPOT" and side=="SELL":
                    doc["execution"]["inventory"]=dict(qty="0.02",cost="36")
                preview, _, worker = self.review(doc)
                self.assertIn("MARKET",preview["summary"])
                action=worker["program"]["rules"][0]["action"]
                self.assertNotIn("price",action)
                self.assertEqual(action["native_order"]["order_type"],"MARKET")

    def test_spot_single_buy(self):
        self.single(self.setup_product("SPOT"))

    def test_spot_single_sell_uses_assigned_lots(self):
        doc = self.setup_product("SPOT")
        doc["execution"]["inventory"] = dict(qty="0.02", cost="36")
        doc["single_execution"]["order"].update(side="SELL", time_in_force="GTC")
        service = self.single(doc)
        self.assertEqual(service["inventory"], [dict(strategy="single-order", asset="ETH", qty="0.02", cost="36")])

    def test_perp_single_sell(self):
        doc = self.setup_product("PERP")
        doc["single_execution"]["order"].update(side="SELL", time_in_force="FOK")
        self.single(doc)

    def continuous(self, product, *, reduce_only=True, short_only=False, **binding_changes):
        doc = self.setup_product(product)
        doc.pop("single_execution")
        scope = dict(venue="binance", product=product, instrument="ETHUSDT")
        perp = product == "PERP"
        venue = "binance-usdm" if perp else "binance-spot"
        book = cli.binding(dict(scope, venue=venue), "perp-book" if perp else "spot-book", "BOOK_DELTA",
                           "binance-usdm-perp-wire/1" if perp else "binance-spot-wire/1",
                           ["bids", "asks"], "data:public:" + venue)
        book.update(binding_changes)
        rules = []
        sides = ["SELL", "BUY"] if perp else ["SELL"]
        for side in (["BUY"] if short_only else sides):
            long = side == "SELL"
            qty = dict(kind="POSITION") if perp else dict(kind="BASE_FREE")
            when = dict(kind="AND", items=[
                cli.compare(dict(kind="ECONOMIC", field="EXIT_REQUESTED"), "EQ", "1"),
                cli.compare(qty, "GT" if long else "LT", "0")])
            if not long:
                qty = dict(kind="CALC", op="SUB", left=dict(kind="CONST", value="0"), right=qty)
            action = dict(kind="PLACE_NATIVE", side=side, quantity=qty, reduce_only=perp and reduce_only,
                          price=dict(kind="BEST_BID" if long else "BEST_ASK"),
                          native_order=dict(order_type="LIMIT", time_in_force="IOC"))
            rules.append(dict(id="close-long" if long else "close-short", when=when, action=action))
        plan = cli.compose("exit-plan", scope, book, rules)
        result = cli.native("myrmeon-replay", "--research", request=dict(plan, action="compose"))
        self.assertTrue(result["ok"], result["validation"])
        return dict(doc, strategy=result["request"], wind_down=dict(max_attempts=2, interval_ms=100, timeout_ms=5000))

    def check_custom_exit(self, product, language):
        doc = self.continuous(product)
        example = fixture.root / "examples"
        sample = cli.document(example / "manual-live" / f"binance-{product.lower()}-exit.synthetic.json")
        self.assertEqual(sample["strategy"], doc["strategy"])
        self.assertEqual(sample["wind_down"], doc["wind_down"])
        builder = runpy.run_path(str(example / "custom-strategy/contract.py"))
        registry = fixture.real("myrmeon-replay", "--research", request={"action":"rust_functions"})
        callback = builder["rules_for"](language, registry, {}, python_worker=True)[0]
        if language == "PYTHON":
            source = example / "custom-strategy/inventory_target.py"
            folder = self.root / "strategies"
            folder.mkdir(exist_ok=True)
            (folder / (callback["action"]["source_sha256"] + ".py")).write_bytes(source.read_bytes())
        req = doc["strategy"]
        rules = req["program"]["rules"]
        output = dict(kind="STRATEGY_OUTPUT", name="target")
        rules[0]["when"]["items"].append(cli.compare(output, "EQ", "0"))
        plan = cli.compose("custom-exit", req["execution_scope"], req["manifest"]["source_bindings"][0],
                           [callback, *rules])
        result = fixture.real("myrmeon-replay", "--research",
                              request=dict(plan, action="compose", python_worker=language == "PYTHON"))
        self.assertTrue(result["ok"], result["validation"])
        doc["strategy"] = result["request"]
        preview, service, worker = self.review(doc)
        self.assertEqual(worker["program"]["rules"][0]["action"]["language"], language)
        self.assertEqual(service["execution_risk"]["manual_exit"], doc["wind_down"])
        self.confirm(preview)

    def test_spot_python(self):
        self.check_custom_exit("SPOT", "PYTHON")

    def test_perp_python(self):
        self.check_custom_exit("PERP", "PYTHON")

    def test_spot_rust(self):
        self.check_custom_exit("SPOT", "RUST")

    def test_perp_rust(self):
        self.check_custom_exit("PERP", "RUST")

    def test_spot_continuous_exit(self):
        doc = self.continuous("SPOT")
        preview, service, worker = self.review(doc)
        self.assertTrue(service["execution_risk"]["account_watch"])
        self.assertEqual(service["execution_risk"]["manual_exit"], doc["wind_down"])
        self.assertEqual(worker["program"]["rules"][0]["action"]["quantity"], dict(kind="BASE_FREE"))
        self.confirm(preview)

    def test_perp_short_exit_does_not_require_a_sell_rule(self):
        preview, service, worker = self.review(self.continuous("PERP", short_only=True))
        rule, = worker["program"]["rules"]
        self.assertEqual(rule["action"]["side"], "BUY")
        self.assertTrue(rule["action"]["reduce_only"])
        self.assertTrue(service["execution_risk"]["account_watch"])
        self.confirm(preview)

    def test_perp_continuous_exit_preserves_long_and_short_reductions(self):
        doc = self.continuous("PERP")
        preview, service, worker = self.review(doc)
        self.assertTrue(service["execution_risk"]["account_watch"])
        self.assertEqual(service["execution_risk"]["manual_exit"], doc["wind_down"])
        self.assertNotIn("single_execution", service["execution_authorizations"][0])
        long, short = [r["action"] for r in worker["program"]["rules"]]
        self.assertTrue(long["reduce_only"] and short["reduce_only"])
        self.assertEqual((long["side"], short["side"]), ("SELL", "BUY"))
        self.assertEqual(long["quantity"], dict(kind="POSITION"))
        self.assertEqual(short["quantity"], dict(kind="CALC", op="SUB", left=dict(kind="CONST", value="0"),
                                                 right=dict(kind="POSITION")))
        self.confirm(preview)

    def rejected(self, doc):
        with self.assertRaises(ValueError):
            self.op.review(doc, None)
        self.assertNotIn("approval", self.calls)
        self.proc.assert_not_called()
        self.assertFalse(list(self.lane.glob("*/connection.json")))

    def test_rejects_unavailable_reader_bindings_after_lane_validation(self):
        for product in ("SPOT", "PERP"):
            for change in (dict(alias="other-book"), dict(schema_version="other-wire/1"), dict(required_depth=3)):
                with self.subTest(product=product, change=change):
                    # Compose each mismatched subscription afresh so valid manifest
                    # digests reach the comparison with the Reader's real bindings.
                    doc = self.continuous(product, **change)
                    before = self.calls.count("validate-lane")
                    with self.assertRaisesRegex(ValueError, "Strategy binding unavailable on this Binance Reader"):
                        self.op.review(doc, None)
                    self.assertEqual(self.calls.count("validate-lane"), before + 1)
                    self.assertFalse(list(self.lane.glob("*/connection.json")))
                    self.assertNotIn("approval", self.calls)
                    self.proc.assert_not_called()

    def test_rejects_mismatched_or_partial_account_and_unresolved_exposure(self):
        for product, field, value in [
            ("SPOT", "venue_can_trade", False), ("SPOT", "locked", "1"), ("SPOT", "free", "250.000000001"),
            ("PERP", "position_mode", "HEDGE"), ("PERP", "margin_mode", "MULTI_ASSET"),
            ("PERP", "positions", [{"symbol": "ETHUSDT", "positionAmt": "-1"}]),
            ("PERP", "availableBalance", "200"), ("PERP", "crossUnPnl", "-1"),
        ]:
            with self.subTest(field=field):
                doc = self.setup_product(product)
                data = self.snapshot["readings"]
                if field in data:
                    data[field] = observed(value)
                else:
                    data["balances"]["data"][0][field] = value
                self.rejected(doc)
        doc = self.setup_product("SPOT")
        self.snapshot["readings"]["balances"]["status"] = "PARTIAL"
        self.rejected(doc)
        doc = self.setup_product("PERP")
        self.snapshot["binding_comparison"] = "MISMATCH"
        self.rejected(doc)

    def test_rejects_wrong_units_inventory_caps_and_unapproved_wind_down(self):
        doc = self.setup_product("SPOT")
        order = doc["single_execution"]["order"]
        for change in (dict(side="SELL"), dict(total_pusd="2"), dict(quantity="1"), dict(time_in_force="FAK")):
            with self.subTest(change=change):
                self.rejected(dict(doc, single_execution=dict(id="once", order=dict(order, **change))))
        self.rejected(dict(doc, limits=dict(doc["limits"], max_position_notional="0")))
        self.rejected(dict(doc, execution=dict(doc["execution"], instrument="BTCUSDT")))
        self.rejected(dict(doc, wind_down=dict(max_attempts=1, interval_ms=10, timeout_ms=100)))
        self.rejected(self.continuous("PERP", reduce_only=False))


if __name__ == "__main__":
    unittest.main()
