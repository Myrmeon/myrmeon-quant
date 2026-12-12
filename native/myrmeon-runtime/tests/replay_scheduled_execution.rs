use myrmeon_core::json::Json;
use myrmeon_core::market::NormalizedMarketEvent;
use myrmeon_runtime::backtest;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn binding(alias: &str, product: &str, channel: &str, venue: &str) -> Value {
    json!({"schema":"myrmeon-source-binding/1","alias":alias,"channel":channel,"product":product,
        "instrument":"BTCUSDT","venue":venue,"authorized_scope":"data:test",
        "schema_version":"fixture/1","freshness_ns":1000,"required_depth":if channel=="PERP_MARK"{0}else{1},
        "required_fields":if channel=="PERP_MARK"{vec![]}else{vec!["bids","asks"]}})
}

fn feed(alias: &str, path: &str, format: &str) -> Value {
    json!({"source":alias,"path":path,"format":format,"provenance":"synthetic","rules_version":"test/1"})
}

fn target(target: &str, op: &str, id: &str) -> Value {
    json!({"id":id,"when":{"kind":"COMPARE","left":{"kind":"POSITION"},"op":op,
        "right":{"kind":"CONST","value":"0"}},"action":{"kind":"TARGET_POSITION_IOC",
        "quantity":{"kind":"CONST","value":target},"price_offset_bps":0}})
}

struct Fixture {
    dir: PathBuf,
    config: Value,
}

impl Fixture {
    fn new(product: &str, books: &[(i64, i64, i64)]) -> Self {
        let unique = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("replay-venue-{}-{unique}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let mut result = Self {
            dir,
            config: json!({
                "logical_run":"order-clock","timeline":"research","mode":"BACKTEST",
                "product":product,"base":"BTC","quote":"USDT","fee_bps":0,
                "domain":{"domain_id":"research","risk_domain":"risk","venue":"sim","account":"fixture","instrument":"BTCUSDT"},
                "balances":{"USDT":"500","BTC":"0"},"allocations":[{"strategy":"s","asset":"USDT","amount":"500"}],
                "strategy":{"id":"s","version":"v1","decision_triggers":["BOOK_SNAPSHOT"],
                    "authorized_capabilities":["READ_MARKET",if product=="PERP"{"PERP_IOC"}else{"SPOT_IOC"}],
                    "component_plan":{"schema":"myrmeon-calculation-plan/1","plan_id":"p","artifact_digest":"0".repeat(64),
                        "instances":[],"edges":[],"max_depth":6,"max_nodes":15},
                    "program":{"schema":"myrmeon-strategy-ir/1","rules":[target("1","EQ","open"),target("0","GT","close")]}},
                "source_bindings":[],"historical_feeds":[],"runs":2,"max_events":1000
            }),
        };
        result.book("book", "sim", books);
        result
    }

    fn book(&mut self, alias: &str, venue: &str, books: &[(i64, i64, i64)]) {
        let product = self.config["product"].as_str().unwrap();
        let b = binding(alias, product, "BOOK_SNAPSHOT", venue);
        let name = format!("{alias}.jsonl");
        let rows = books.iter().map(|(t,bid,ask)|json!({"ts_ns":t,
            "bids":[{"price":bid.to_string(),"qty":"10"}],"asks":[{"price":ask.to_string(),"qty":"10"}]}).to_string())
            .collect::<Vec<_>>().join("\n");
        fs::write(self.dir.join(&name), rows).unwrap();
        self.config["source_bindings"]
            .as_array_mut()
            .unwrap()
            .push(b);
        self.config["historical_feeds"]
            .as_array_mut()
            .unwrap()
            .push(feed(alias, &name, "SYNTHETIC_SPOT_BOOK_JSONL"));
    }

    fn marks(&mut self, prices: &[(i64, i64)]) {
        let b = binding("mark", "PERP", "PERP_MARK", "sim");
        let rows = prices.iter().enumerate().map(|(i,(t,price))| {
            let raw = json!({"binding":b,"channel":"PERP_MARK","schema_version":"fixture/1",
                "occurrence":format!("mark-{i}"),"source_sequence":i+1,"source_generation":1,
                "logical_time":{"timeline":"recorded","ticks_ns":t},"occurred_at_ns":t,"received_at_ns":t,
                "available_at_ns":t,"provenance":"synthetic","rules_version":"test/1","continuity":"COMPLETE",
                "payload":{"kind":"PERP_MARK","price":price.to_string()}});
            NormalizedMarketEvent::from_json(&Json::parse(&raw.to_string()).unwrap()).unwrap().to_json().canonical_string()
        }).collect::<Vec<_>>().join("\n");
        fs::write(self.dir.join("marks.jsonl"), rows).unwrap();
        self.config["source_bindings"]
            .as_array_mut()
            .unwrap()
            .push(b);
        self.config["historical_feeds"]
            .as_array_mut()
            .unwrap()
            .push(feed("mark", "marks.jsonl", "NORMALIZED_MARKET_EVENT_JSONL"));
    }

    fn legacy(&mut self) {
        let config = self.config.as_object_mut().unwrap();
        config.remove("source_bindings");
        config.remove("historical_feeds");
        self.config["dataset"] = json!("book.jsonl");
        self.config["strategy"] = json!({"id":"s","fast_period":1,"slow_period":2,"program":{
            "schema":"myrmeon-strategy-ir/1","rules":[
                {"id":"open","when":{"kind":"COMPARE","left":{"kind":"CASH_FREE"},"op":"EQ",
                    "right":{"kind":"CONST","value":"500"}},"action":{"kind":"BUY_IOC","cash_bps":2000,"price_offset_bps":0}},
                {"id":"close","when":{"kind":"COMPARE","left":{"kind":"BASE_FREE"},"op":"GT",
                    "right":{"kind":"CONST","value":"0"}},"action":{"kind":"SELL_ALL_IOC","price_offset_bps":0}}]}});
    }

    fn collateral(&mut self, amount: &str) {
        self.config["balances"]["USDT"] = json!(amount);
        self.config["allocations"][0]["amount"] = json!(amount);
    }

    fn run(&self) -> Value {
        let path = self.dir.join("config.json");
        fs::write(&path, self.config.to_string()).unwrap();
        let report = backtest::run(&path, None).unwrap();
        let value: Value = serde_json::from_str(&report.canonical_string()).unwrap();
        assert_eq!(value["deterministic"], true);
        value
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn prediction_budget() -> Fixture {
    let mut f = Fixture::new("PREDICTION_CLAIM", &[]);
    f.config["base"] = json!("BTCUSDT");
    f.config["quote"] = json!("pUSD");
    f.config["balances"] = json!({"BTCUSDT":"0","pUSD":"120"});
    f.config["allocations"] = json!([{"strategy":"s","asset":"pUSD","amount":"100"}]);
    f.config["fee_bps"] = json!(100);
    f.config["strategy"]["authorized_capabilities"] = json!(["READ_MARKET","PREDICTION_IOC","PREDICTION_BUDGET_BUY"]);
    f.config["strategy"]["program"]["rules"] = json!([{
        "id":"five-percent","when":{"kind":"ALWAYS"},
        "action":{"kind":"BUY_FAK_BUDGET","price_offset_bps":0,"total_pusd":{
            "kind":"CALC","op":"MUL","left":{"kind":"CASH_FREE"},"right":{"kind":"CONST","value":"0.05"}}}
    }]);
    let books = [100, 110, 130].map(|t| json!({"ts_ns":t,
        "bids":[{"price":"0.68","qty":"10"}],"asks":[{"price":"0.7","qty":"5"}]}).to_string());
    fs::write(f.dir.join("book.jsonl"), books.join("\n")).unwrap();
    f
}

#[test]
fn prediction_dynamic_budget() {
    let f = prediction_budget();
    let r = f.run();
    assert_eq!(r["orders_log"][0]["buy_budget"]["max_total"], "5");
    assert_eq!(r["orders_log"][1]["buy_budget"]["max_total"], "4.824475");
    assert_eq!(r["fills_log"].as_array().unwrap().len(), 1);
    assert_eq!(r["fills_log"][0]["fee"], "0.0105");
    let mut fixed = prediction_budget();
    fixed.config["strategy"]["program"]["rules"] = json!([target("5","EQ","fixed")]);
    let control = fixed.run();
    assert_eq!(control["ledger"]["strategies"][0]["balances"], r["ledger"]["strategies"][0]["balances"]);
    assert_eq!(control["ledger"]["totals"], r["ledger"]["totals"]);
}

#[test]
fn prediction_fee_half_quantum_does_not_overdraw() {
    let mut f = prediction_budget();
    f.config["strategy"]["program"]["rules"][0]["action"]["total_pusd"] =
        json!({"kind":"CONST","value":"0.000562"});
    let book = json!({"ts_ns":100,"bids":[{"price":"0.09","qty":"5"}],"asks":[{"price":"0.1","qty":"5"}]});
    fs::write(f.dir.join("book.jsonl"), book.to_string()).unwrap();
    assert_eq!(f.run()["fills"], 0); // below default Replay risk minimum
    f.config["risk"] = json!({"capital":"100","limits":{
        "max_order_notional":"100","min_order_notional":"0","max_in_flight_notional":"100",
        "max_open_orders":8,"price_band_bps":10000}});
    let r = f.run();
    // 0.005556 shares crosses the half-quantum and costs 0.000565 including fees.
    assert_eq!(r["fills_log"][0]["qty"], "0.005555");
    assert_eq!(r["fills_log"][0]["gross_quote"], "0.000555");
    assert_eq!(r["fills_log"][0]["fee"], "0");
}

#[test]
fn prediction_reservations_and_stale_arrivals() {
    let mut f = prediction_budget();
    f.config["fill_visibility_ns"] = json!(15);
    let r = f.run();
    assert_eq!(r["fills_log"][0]["visible_at_ns"], 115);
    assert_eq!(r["orders_log"][1]["buy_budget"]["max_total"], "4.75");
    f.config["source_bindings"][0]["freshness_ns"] = json!(0);
    f.config["send_delay_ns"] = json!(5);
    let stale = f.run();
    assert_eq!(stale["orders_log"][0]["venue_disposition"], "NO_FRESH_EXECUTION_BOOK");
    assert_eq!(stale["orders_log"][0]["state"], "UNKNOWN");
    assert_eq!(stale["fills"], 0);
}

#[test]
fn prediction_limits_minimum_and_improvement() {
    let mut f = prediction_budget();
    f.config["min_notional"] = json!("5");
    assert_eq!(f.run()["orders_log"][0]["venue_disposition"], "MINIMUM_NOTIONAL");
    f.config["min_notional"] = json!("1");
    f.config["min_qty"] = json!("8");
    assert_eq!(f.run()["orders_log"][0]["venue_disposition"], "MINIMUM_QUANTITY");
    f.config["min_qty"] = json!("5");
    f.config["source_bindings"][0]["required_depth"] = json!(3);
    f.config["send_delay_ns"] = json!(5);
    let books = [100, 103, 120].map(|t| json!({"ts_ns":t,
        "bids":[{"price":"0.39","qty":"10"},{"price":"0.2","qty":"10"},{"price":"0.1","qty":"10"}],
        "asks":if t==100 {json!([{"price":"0.7","qty":"5"},{"price":"0.8","qty":"10"},{"price":"0.9","qty":"10"}])} else {
            json!([{"price":"0.4","qty":"5"},{"price":"0.5","qty":"6"},{"price":"0.8","qty":"10"}])
        }}).to_string());
    fs::write(f.dir.join("book.jsonl"), books.join("\n")).unwrap();
    let r = f.run();
    assert_eq!(r["fills_log"][0]["qty"], "5");
    assert_eq!(r["fills_log"][0]["gross_quote"], "2");
    assert_eq!(r["fills_log"][1]["qty"], "5.90099");
    assert_eq!(r["fills_log"][1]["gross_quote"], "2.950495");
    assert_eq!(r["orders_log"][0]["state"], "FILLED");
    assert_eq!(r["fills"], 2);
}

#[test]
fn both_engines_match_at_arrival_and_trade_only_on_visible_reports() {
    for legacy in [false, true] {
        let mut f = Fixture::new(
            "SPOT",
            &[
                (100, 99, 100),
                (112, 89, 90),
                (122, 109, 110),
                (135, 120, 121),
                (155, 129, 130),
                (170, 129, 130),
            ],
        );
        if legacy {
            f.legacy();
        } else {
            f.book("foreign", "other", &[(113, 1, 2)]);
        }
        f.config["send_delay_ns"] = json!(15);
        f.config["fill_visibility_ns"] = json!(20);
        let r = f.run();
        let fills = r["fills_log"].as_array().unwrap();
        assert_eq!(fills.len(), 2);
        assert_eq!(
            (
                &fills[0]["price"],
                &fills[0]["at_ns"],
                &fills[0]["visible_at_ns"]
            ),
            (&json!("90"), &json!(115), &json!(135))
        );
        assert_eq!(
            (
                &fills[1]["price"],
                &fills[1]["at_ns"],
                &fills[1]["visible_at_ns"]
            ),
            (&json!("120"), &json!(150), &json!(170))
        );
        assert_eq!(r["orders_log"][1]["created_at_ns"], 135);
        assert_eq!(r["orders_log"][0]["venue_observed_at_ns"], 135);
    }
}

#[test]
fn same_time_arrivals_follow_causal_microsteps_and_cutoff_preserves_obligations() {
    let mut f = Fixture::new("SPOT", &[(100, 99, 100), (115, 89, 90), (130, 89, 90)]);
    f.config["send_delay_ns"] = json!(15);
    let r = f.run();
    // A future-timestamp arrival precedes a newly recorded observation at that exact ns.
    assert_eq!(r["fills_log"][0]["price"], "100");
    assert_eq!(r["fills_log"][0]["at_ns"], 115);
    let mut tied = Fixture::new("SPOT", &[(100, 99, 100), (100, 89, 90)]);
    let r = tied.run();
    // All same-time roots precede the zero-delay arrival generated by the first root.
    assert_eq!(r["fills_log"][0]["price"], "90");
    assert_eq!(r["orders"], 1);
    tied.config["fill_visibility_ns"] = json!(3);
    let r = tied.run();
    assert_eq!(r["fills"], 0);
    assert_eq!(
        r["execution_summary"]["unreported_venue_fills"][0]["at_ns"],
        100
    );
    assert_eq!(r["execution_summary"]["open_order_obligations"], 1);
    assert_eq!(r["orders_log"][0]["report_visible_at_ns"], Value::Null);
    assert_eq!(
        r["data_quality"]["result_may_be_presented_as_complete"],
        false
    );
    tied.config["send_delay_ns"] = json!(3);
    let r = tied.run();
    assert_eq!(r["execution_summary"]["venue_fills"], 0);
    assert_eq!(r["execution_summary"]["orders_awaiting_arrival"], 1);
    assert_eq!(r["orders_log"][0]["arrived_at_ns"], Value::Null);
}

#[test]
fn deadline_is_inclusive_and_stale_depth_cannot_fill() {
    let mut f = Fixture::new("SPOT", &[(100, 99, 100), (200, 99, 100)]);
    f.config["risk"] = json!({"capital":"500","order_deadline_ns":10,"limits":{
        "max_order_notional":"500","min_order_notional":"0","max_in_flight_notional":"500",
        "max_open_orders":8,"price_band_bps":10000}});
    f.config["send_delay_ns"] = json!(10);
    assert_eq!(f.run()["fills_log"][0]["at_ns"], 110);
    f.config["send_delay_ns"] = json!(11);
    let expired = f.run();
    assert_eq!(expired["fills"], 0);
    assert_eq!(expired["orders_log"][0]["state"], "EXPIRED");
    assert_eq!(expired["orders_log"][0]["validity_expired_at_ns"], 111);
    f.config["send_delay_ns"] = json!(8);
    f.config["source_bindings"][0]["freshness_ns"] = json!(5);
    let stale = f.run();
    assert_eq!(
        stale["orders_log"][0]["venue_disposition"],
        "NO_FRESH_EXECUTION_BOOK"
    );
    assert_eq!(stale["orders_log"][0]["state"], "UNKNOWN");
    assert_eq!(stale["execution_summary"]["open_order_obligations"], 1);
    assert_eq!(
        stale["data_quality"]["result_may_be_presented_as_complete"],
        false
    );
    f.config["source_bindings"][0]["freshness_ns"] = json!(1000);
    f.config["market_policy"] = json!({"cut_deadline_ns":6});
    assert_eq!(
        f.run()["orders_log"][0]["venue_disposition"],
        "NO_FRESH_EXECUTION_BOOK"
    );
    f.config["market_policy"]["cut_deadline_ns"] = json!(9);
    assert_eq!(f.run()["fills_log"][0]["at_ns"], 108);
}

#[test]
fn window_end_dispatches_only_covered_arrivals_and_existing_receipts() {
    let mut f = Fixture::new("SPOT", &[(100, 99, 100), (200, 1, 2)]);
    f.config["research_window"] = json!({"start_ns":100, "end_ns":125});
    f.config["send_delay_ns"] = json!(15);
    f.config["fill_visibility_ns"] = json!(8);
    let r = f.run();
    assert_eq!(r["market_events"], 1);
    assert_eq!(r["fills_log"][0]["price"], "100");
    assert_eq!(r["fills_log"][0]["at_ns"], 115);
    assert_eq!(r["fills_log"][0]["visible_at_ns"], 123);
    f.config["research_window"]["end_ns"] = json!(122);
    assert_eq!(
        f.run()["execution_summary"]["unreported_venue_fills"][0]["at_ns"],
        115
    );
    f.config["research_window"]["end_ns"] = json!(114);
    assert_eq!(f.run()["execution_summary"]["venue_fills"], 0);
}

#[test]
fn fill_limit_bounds_the_venue_tape_before_reports_or_a_second_price_level() {
    for legacy in [false, true] {
        let mut f = Fixture::new("SPOT", &[(100, 99, 100), (105, 89, 90), (200, 99, 100)]);
        if legacy {
            f.legacy();
        }
        let path = f.dir.join("book.jsonl");
        let mut rows: Vec<Value> = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        rows[1]["asks"] = json!([{"price":"90","qty":"0.4"},{"price":"91","qty":"0.6"}]);
        fs::write(
            path,
            rows.iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        f.config["send_delay_ns"] = json!(10);
        f.config["fill_visibility_ns"] = json!(5);
        f.config["fill_limit"] = json!(1);
        let r = f.run();
        assert_eq!(r["outcome"]["reason"], "FILL_LIMIT");
        let e = &r["execution_summary"];
        assert_eq!(e["venue_fills"], 1);
        assert_eq!(e["reported_fills"], 0);
        assert_eq!(e["unreported_venue_fills"][0]["qty"], "0.4");
        assert_eq!(
            r["orders_log"][0]["venue_disposition"],
            "MATCH_INTERRUPTED_AT_FILL_LIMIT"
        );
    }
}

#[test]
fn rates_apply_and_an_unreported_position_can_breach_before_the_rebound() {
    let mut f = Fixture::new("PERP", &[(100, 99, 100), (140, 120, 121)]);
    f.collateral("10");
    f.marks(&[(90, 100), (110, 95), (120, 120)]);
    f.config["perp"] = json!({"initial_margin_bps":10000,"maintenance_margin_bps":500});
    assert_eq!(f.run()["fills"], 0);
    f.config["perp"]["initial_margin_bps"] = json!(1000);
    assert_eq!(f.run()["fills"], 2);
    f.config["perp"]["maintenance_margin_bps"] = json!(1000);
    f.config["fill_visibility_ns"] = json!(30);
    let r = f.run();
    assert_eq!(r["outcome"]["reason"], "PERP_MAINTENANCE_MARGIN_BREACH");
    assert_eq!(r["fills"], 0);
    assert_eq!(
        r["execution_summary"]["unreported_venue_fills"][0]["price"],
        "100"
    );
    let breach = &r["execution_summary"]["perp_maintenance"]["first_breach"];
    assert_eq!(breach["at_ns"], 110);
    assert_eq!(breach["position_equity"], "5");
    assert_eq!(breach["maintenance_requirement"], "9.5");
    assert_eq!(
        r["data_quality"]["result_may_be_presented_as_complete"],
        false
    );
}

#[test]
fn improving_short_price_still_requires_funded_initial_margin_at_match() {
    let mut f = Fixture::new("PERP", &[(100, 100, 101), (105, 150, 151), (125, 150, 151)]);
    f.collateral("10");
    f.marks(&[(90, 100), (105, 150)]);
    f.config["send_delay_ns"] = json!(10);
    f.config["strategy"]["program"]["rules"] = json!([target("-1", "EQ", "short")]);
    let r = f.run();
    assert_eq!(r["fills"], 0);
    assert_eq!(
        r["orders_log"][0]["venue_disposition"],
        "PERP_INSUFFICIENT_INITIAL_MARGIN_AT_ARRIVAL"
    );
    assert_eq!(r["orders_log"][0]["state"], "REJECTED");
}

#[test]
fn execution_deadline_trade_does_not_renew_book() {
    let mut f = Fixture::new("SPOT", &[(100,99,100),(120,109,110),(140,119,120)]);
    f.config["market_policy"] = json!({"cut_deadline_ns":6});
    f.config["include_semantic_trace"] = json!(true);
    f.config["strategy"]["decision_triggers"] = json!(["TRADE"]);
    f.config["strategy"]["program"]["rules"] = json!([{"id":"trade-buy","when":{"kind":"ALWAYS"},
        "action":{"kind":"BUY_IOC","cash_bps":1000,"price_offset_bps":0}}]);
    let mut b = binding("trade","SPOT","TRADE","sim");
    b["required_depth"] = json!(0);
    b["required_fields"] = json!(["last_trade_price"]);
    let rows = [105,106,107,121].into_iter().enumerate().map(|(i,t)| {
        let raw = json!({"binding":b,"channel":"TRADE","schema_version":"fixture/1",
            "occurrence":format!("trade-{i}"),"source_sequence":i+1,"source_generation":1,
            "logical_time":{"timeline":"recorded","ticks_ns":t},"occurred_at_ns":t,
            "received_at_ns":t,"available_at_ns":t,"provenance":"synthetic","rules_version":"test/1",
            "continuity":"COMPLETE","payload":{"kind":"TRADE","price":"105","qty":"1","side":null}});
        NormalizedMarketEvent::from_json(&Json::parse(&raw.to_string()).unwrap()).unwrap().to_json().canonical_string()
    }).collect::<Vec<_>>().join("\n");
    fs::write(f.dir.join("trades.jsonl"),rows).unwrap();
    f.config["source_bindings"].as_array_mut().unwrap().push(b);
    f.config["historical_feeds"].as_array_mut().unwrap().push(feed("trade","trades.jsonl","NORMALIZED_MARKET_EVENT_JSONL"));
    let report = f.run();
    let trace = report["component_trace"].as_array().unwrap();
    let row = |t:i64| trace.iter().find(|r| r["logical_ns"].as_i64()==Some(t)).unwrap();
    assert_eq!(trace.len(),7);
    let original = &row(100)["execution_cut"];
    assert!(!original.is_null());
    assert_eq!(&row(105)["execution_cut"],original);
    assert_eq!(&row(106)["execution_cut"],original,"original deadline is inclusive");
    assert!(row(107)["execution_cut"].is_null(),"trade must not renew the old book deadline");
    let fresh = &row(120)["execution_cut"];
    assert!(!fresh.is_null());
    assert_ne!(fresh, original);
    assert_eq!(&row(121)["execution_cut"],fresh);
    let stale_intent = report["intent_trace"].as_array().unwrap().iter()
        .find(|r| r["ordinal"]==row(107)["ordinal"]).unwrap();
    assert_eq!(stale_intent["decision"],false);
    assert_eq!(stale_intent["actions"],json!([]));
    assert_eq!(report["orders"],3);
    assert_eq!(report["fills"],3);
    let prices:Vec<_> = report["fills_log"].as_array().unwrap().iter().map(|r| r["price"].as_str().unwrap()).collect();
    assert_eq!(prices,vec!["100","100","110"]);
}
