//! MC-03 differential evidence: Rust component/value/rule semantics vs the independent
//! b13 oracle (`evidence/mc/oracle/b13_oracle.py`, output `expected.json`).
//!
//! The oracle side is faithful extraction from b13 `features/pipeline.py`, `spec.py`,
//! `features/composite.py` plus the declared candidate component math at the declared
//! 1e-8 / ROUND_HALF_EVEN precision (see the oracle header). This test rebuilds the same
//! scenarios through the real typed market events, registry, compiled plan and rule IR,
//! then compares exact canonical values and Kleene truths.

mod mc_support;

use myrmeon_core::component::{CalculationPlan, ComponentLimits};
use myrmeon_core::event::Level;
use myrmeon_core::fixed::{Cash, Price, Qty};
use myrmeon_core::ids::Product;
use myrmeon_core::json::Json;
use myrmeon_core::market::{ChannelKind, MarketPayload, SourceBinding};
use myrmeon_core::strategy::{
    builtins, ComponentPlanEngine, ExecutionScope, Program, StrategyEngine, TruthValue,
    WorkerState,
};
use mc_support::*;
use std::path::PathBuf;

fn expected_document() -> Json {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("evidence")
        .join("mc")
        .join("oracle")
        .join("expected.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "missing differential oracle output {}: {error}\nrun: python evidence/mc/oracle/b13_oracle.py",
            path.display()
        )
    });
    Json::parse(&text).expect("oracle output is canonical JSON")
}

fn value_object<'a>(value: &'a Json, key: &str) -> &'a Json {
    value.get(key).unwrap_or_else(|| panic!("missing {key}"))
}

fn value_array<'a>(value: &'a Json, key: &str) -> &'a Vec<Json> {
    value
        .get(key)
        .and_then(Json::as_array)
        .unwrap_or_else(|| panic!("missing array {key}"))
}

fn string_list(value: &Json, key: &str) -> Vec<String> {
    value_array(value, key)
        .iter()
        .map(|item| item.as_str().expect("string").to_string())
        .collect()
}

fn field_raw(value: &Json, field: &str) -> Option<i128> {
    match value.get(field) {
        Some(Json::Null) | None => None,
        Some(Json::Str(text)) => Some(Cash::parse(text).expect("canonical decimal").raw()),
        Some(Json::Int(raw)) => Some(*raw as i128),
        Some(other) => panic!("unexpected numeric representation {other:?}"),
    }
}

fn oracle_canonical_raw(value: Option<&str>) -> Option<i128> {
    value.map(|text| Cash::parse(text).expect("oracle canonical decimal").raw())
}

fn canonical(numeric: Option<i128>) -> Option<String> {
    numeric.map(|raw| Cash(raw).to_canonical())
}

fn no_order_rules() -> Program {
    program(vec![no_order_rule(
        "oracle-observation",
        Json::object().set("kind", Json::str("ALWAYS")),
    )])
}

fn book_binding() -> SourceBinding {
    spot_book(0)
}

fn trade_binding() -> SourceBinding {
    spot_trade(0)
}

fn funding_binding() -> SourceBinding {
    perp_funding(0)
}

fn book_payload(bid: Option<&str>, ask: Option<&str>, seq: u64) -> MarketPayload {
    let mut bids = Vec::new();
    let mut asks = Vec::new();
    if let Some(bid) = bid {
        bids.push(Level {
            price: Price::parse(bid).unwrap(),
            qty: Qty::parse("1").unwrap(),
        });
    }
    if let Some(ask) = ask {
        asks.push(Level {
            price: Price::parse(ask).unwrap(),
            qty: Qty::parse("1").unwrap(),
        });
    }
    MarketPayload::Book {
        image: None,
        is_snapshot: true,
        bids,
        asks,
        update_id: Some(seq),
    }
}

fn raw_field_instance(instance_id: &str, field: &str) -> Json {
    instance(
        instance_id,
        "raw_field",
        Json::object().set("field", Json::str(field)),
        vec![],
    )
}

fn engine_with(
    program: Program,
    bindings: Vec<SourceBinding>,
    decision_triggers: Vec<ChannelKind>,
    calc_plan: &CalculationPlan,
    product: Product,
) -> ComponentPlanEngine {
    let manifest = component_manifest(
        calc_plan.clone(),
        bindings,
        decision_triggers,
        product,
        vec!["READ_MARKET"],
    );
    let mut engine = ComponentPlanEngine::new(program).unwrap();
    engine
        .set_execution_scope(ExecutionScope {
            venue: myrmeon_core::ids::VenueId::new(SPOT).unwrap(),
            instrument: myrmeon_core::ids::InstrumentId::new(INSTRUMENT).unwrap(),
            product,
        })
        .unwrap();
    engine
        .install_component_plan(
            &manifest,
            calc_plan,
            &builtins::registry().unwrap(),
            ComponentLimits::default(),
        )
        .unwrap();
    engine
}

fn source_books<'a>(expected: &'a Json) -> &'a Vec<Json> {
    value_array(value_object(expected, "fixtures"), "books")
}

#[test]
fn b13_l1_features_match_declared_precision() {
    let expected = expected_document();
    let declared = value_array(&expected, "declared_precision_features");
    let books = source_books(&expected);
    let b13_features = value_array(&expected, "b13_l1_features");
    let calc_plan = plan(
        vec![
            raw_field_instance("bid", "best_bid"),
            raw_field_instance("ask", "best_ask"),
            raw_field_instance("mid", "mid"),
            raw_field_instance("spread", "spread"),
        ],
        vec![],
    );
    let mut engine = engine_with(
        no_order_rules(),
        vec![book_binding()],
        vec![ChannelKind::BookSnapshot],
        &calc_plan,
        Product::Spot,
    );
    let mut state = WorkerState::new("myrmeon-state/1");
    let clock = virtual_clock(0);
    for (index, book) in books.iter().enumerate() {
        let seq = (index + 1) as u64;
        let at_ns = seq as i64 * 1_000_000_000;
        let bid = book.get("best_bid").and_then(Json::as_str);
        let ask = book.get("best_ask").and_then(Json::as_str);
        let event = event(
            book_binding(),
            seq,
            at_ns,
            at_ns,
            book_payload(bid, ask, seq),
        );
        clock.advance_to(at_ns).unwrap();
        engine
            .on_event(
                &mut state,
                &input(
                    cut(at_ns, "100", "101", None, seq),
                    at_ns,
                    vec![event],
                    "10000",
                    "0",
                ),
                &clock,
            )
            .unwrap();
        let raw = value_object(&declared[index], "raw");
        for (instance_id, field) in [
            ("bid", "best_bid"),
            ("ask", "best_ask"),
            ("mid", "mid"),
            ("spread", "spread"),
        ] {
            let oracle_raw = field_raw(raw, field);
            let rust_raw = engine
                .values()
                .get(instance_id)
                .expect("component output")
                .numeric;
            assert_eq!(
                canonical(rust_raw),
                canonical(oracle_raw),
                "book {} field {} must match the b13-derived declared precision",
                book.str_field("book_id").unwrap(),
                field
            );
        }
        // b13 keeps the exact decimal mid; document the declared-precision divergence for
        // the odd raw-sum book instead of hiding it.
        let exact_mid = b13_features[index]
            .get("mid_exact")
            .and_then(Json::as_str);
        if let Some(exact) = exact_mid {
            let rust_mid = engine.values().get("mid").unwrap().numeric;
            if exact.contains("000000015") {
                // b13 exact 9-decimal mid; declared 1e-8 ROUND_HALF_EVEN -> .00000002.
                assert_eq!(rust_mid, Some(10_000_000_002));
            } else {
                assert_eq!(
                    rust_mid,
                    oracle_canonical_raw(Some(exact)),
                    "even-sum mid is exact in both"
                );
            }
        }
    }
}

fn b13_operand_to_ir(ast: &Json) -> Json {
    match ast.str_field("kind").expect("kind") {
        "compare" => {
            let operator = match ast.str_field("operator").expect("operator") {
                "lt" => "LT",
                "lte" => "LE",
                "eq" => "EQ",
                "gte" => "GE",
                "gt" => "GT",
                other => panic!("unmapped b13 comparator {other}"),
            };
            let value = match ast.get("value") {
                Some(Json::Str(text)) => text.clone(),
                Some(Json::Int(number)) => number.to_string(),
                other => panic!("invalid b13 literal {other:?}"),
            };
            compare(
                raw_operand("spot-book", ast.str_field("field").expect("field")),
                operator,
                constant(&value),
            )
        }
        "all" => Json::object()
            .set("kind", Json::str("AND"))
            .set(
                "items",
                Json::array(
                    ast.get("children")
                        .and_then(Json::as_array)
                        .expect("children")
                        .iter()
                        .map(b13_operand_to_ir)
                        .collect(),
                ),
            ),
        "any" => Json::object()
            .set("kind", Json::str("OR"))
            .set(
                "items",
                Json::array(
                    ast.get("children")
                        .and_then(Json::as_array)
                        .expect("children")
                        .iter()
                        .map(b13_operand_to_ir)
                        .collect(),
                ),
            ),
        "not" => {
            let child = ast.get("child").expect("child");
            Json::object()
                .set("kind", Json::str("NOT"))
                .set("item", b13_operand_to_ir(child))
        }
        other => panic!("unmapped b13 expression kind {other}"),
    }
}

fn in_approved_scope(node: &Json) -> bool {
    match node.str_field("kind").expect("kind") {
        "compare" => {
            let field = node.str_field("field").expect("field");
            ["best_bid", "best_ask", "mid", "spread"].contains(&field)
        }
        "all" | "any" => node
            .get("children")
            .and_then(Json::as_array)
            .map(|children| children.iter().all(in_approved_scope))
            .unwrap_or(false),
        "not" => node
            .get("child")
            .map(in_approved_scope)
            .unwrap_or(false),
        _ => false,
    }
}

#[test]
fn b13_kleene_rule_truth_matches() {
    let expected = expected_document();
    let rules = value_array(value_object(&expected, "fixtures"), "rules");
    let kleene = value_array(&expected, "b13_kleene");
    let books = source_books(&expected);
    let mut mapped_rules = Vec::new();
    let mut excluded_rules = Vec::new();
    for rule in rules {
        let ast = value_object(rule, "ast");
        if in_approved_scope(ast) {
            mapped_rules.push(rule);
        } else {
            excluded_rules.push(rule);
        }
    }
    assert_eq!(
        excluded_rules.len(),
        1,
        "only the out-of-scope wallet-delay rule is excluded from the Rust mapping"
    );
    let excluded_id = excluded_rules[0]
        .str_field("rule_id")
        .expect("excluded rule id");
    for checked in kleene {
        assert_eq!(
            value_object(checked, "truths")
                .str_field(excluded_id)
                .unwrap(),
            "UNKNOWN",
            "b13 returns UNKNOWN for a field missing from the visible book"
        );
    }
    let rule_list = mapped_rules
        .iter()
        .map(|rule| {
            no_order_rule(
                rule.str_field("rule_id").expect("rule id"),
                b13_operand_to_ir(value_object(rule, "ast")),
            )
        })
        .collect::<Vec<_>>();
    let calc_plan = CalculationPlan::empty();
    let mut engine = engine_with(
        program(rule_list),
        vec![book_binding()],
        vec![ChannelKind::BookSnapshot],
        &calc_plan,
        Product::Spot,
    );
    let mut state = WorkerState::new("myrmeon-state/1");
    let clock = virtual_clock(0);
    for (index, checked) in kleene.iter().enumerate() {
        let seq = (index + 1) as u64;
        let at_ns = seq as i64 * 1_000_000_000;
        let book = &books[index];
        let bid = book.get("best_bid").and_then(Json::as_str);
        let ask = book.get("best_ask").and_then(Json::as_str);
        let event = event(
            book_binding(),
            seq,
            at_ns,
            at_ns,
            book_payload(bid, ask, seq),
        );
        clock.advance_to(at_ns).unwrap();
        let step_input = input(
            cut(at_ns, "100", "101", None, seq),
            at_ns,
            vec![event],
            "10000",
            "0",
        );
        engine.on_event(&mut state, &step_input, &clock).unwrap();
        let truths = engine.evaluate_rule_truths(&step_input, at_ns).unwrap();
        let expected_truths = value_object(checked, "truths");
        for (mapped_index, rule) in mapped_rules.iter().enumerate() {
            let rule_id = rule.str_field("rule_id").expect("rule id");
            let expected_truth = expected_truths.str_field(rule_id).expect("oracle truth");
            assert_eq!(
                truths[mapped_index].as_str(),
                expected_truth,
                "rule {rule_id} on book {}",
                checked.str_field("book_id").unwrap()
            );
        }
    }
}

#[test]
fn component_trajectories_match_oracle() {
    let expected = expected_document();
    let trajectories = value_object(&expected, "component_trajectories");
    let fixtures = value_object(&expected, "fixtures");
    let registry = builtins::registry().unwrap();

    // --- standard EMA + legacy EMA trajectories over the same valid trade samples.
    let calc_plan = plan(
        vec![
            instance(
                "ema_standard",
                "ema.standard",
                Json::object().set("period", Json::int(3)),
                vec![("in".into(), "spot-trade", "last_trade_price")],
            ),
            instance(
                "legacy_ema",
                "legacy_n_ema",
                Json::object().set("period", Json::int(3)),
                vec![("in".into(), "spot-trade", "last_trade_price")],
            ),
        ],
        vec![],
    );
    let manifest = component_manifest(
        calc_plan.clone(),
        vec![trade_binding()],
        vec![ChannelKind::Trade],
        Product::Spot,
        vec!["READ_MARKET"],
    );
    let mut engine = ComponentPlanEngine::new(no_order_rules()).unwrap();
    engine
        .set_execution_scope(ExecutionScope {
            venue: myrmeon_core::ids::VenueId::new(SPOT).unwrap(),
            instrument: myrmeon_core::ids::InstrumentId::new(INSTRUMENT).unwrap(),
            product: Product::Spot,
        })
        .unwrap();
    engine
        .install_component_plan(&manifest, &calc_plan, &registry, ComponentLimits::default())
        .unwrap();
    let mut state = WorkerState::new("myrmeon-state/1");
    let clock = virtual_clock(0);
    let trades = string_list(fixtures, "trades");
    let standard_expected = value_array(trajectories, "ema_standard_period_3");
    let legacy_expected = value_array(trajectories, "legacy_n_ema_period_3");
    for (index, trade_price) in trades.iter().enumerate() {
        let seq = (index + 1) as u64;
        let at_ns = seq as i64 * 1_000_000_000;
        let event = trade_event(trade_binding(), seq, at_ns, trade_price);
        clock.advance_to(at_ns).unwrap();
        engine
            .on_event(
                &mut state,
                &input(
                    cut(at_ns, "100", "101", Some(trade_price), seq),
                    at_ns,
                    vec![event],
                    "10000",
                    "0",
                ),
                &clock,
            )
            .unwrap();
        let standard = engine.values().get("ema_standard").expect("standard");
        let legacy = engine.values().get("legacy_ema").expect("legacy");
        assert_eq!(
            standard.state.as_str(),
            standard_expected[index]
                .get("state")
                .and_then(Json::as_str)
                .unwrap(),
            "standard EMA state at sample {seq}"
        );
        assert_eq!(
            standard.numeric,
            oracle_canonical_raw(standard_expected[index].get("numeric").and_then(Json::as_str)),
            "standard EMA value at sample {seq}"
        );
        assert_eq!(
            legacy.numeric,
            oracle_canonical_raw(legacy_expected[index].get("numeric").and_then(Json::as_str)),
            "legacy EMA value at sample {seq}"
        );
    }

    // --- spread_ratio@1 over the same books.
    let ratio_plan = plan(
        vec![instance(
            "ratio",
            "spread_ratio",
            Json::object(),
            vec![
                ("bid".into(), "spot-book", "best_bid"),
                ("ask".into(), "spot-book", "best_ask"),
            ],
        )],
        vec![],
    );
    let ratio_manifest = component_manifest(
        ratio_plan.clone(),
        vec![book_binding()],
        vec![ChannelKind::BookSnapshot],
        Product::Spot,
        vec!["READ_MARKET"],
    );
    let mut ratio_engine = ComponentPlanEngine::new(no_order_rules()).unwrap();
    ratio_engine
        .set_execution_scope(ExecutionScope {
            venue: myrmeon_core::ids::VenueId::new(SPOT).unwrap(),
            instrument: myrmeon_core::ids::InstrumentId::new(INSTRUMENT).unwrap(),
            product: Product::Spot,
        })
        .unwrap();
    ratio_engine
        .install_component_plan(
            &ratio_manifest,
            &ratio_plan,
            &registry,
            ComponentLimits::default(),
        )
        .unwrap();
    let mut ratio_state = WorkerState::new("myrmeon-state/1");
    let ratio_clock = virtual_clock(0);
    let ratio_expected = value_array(trajectories, "spread_ratio");
    let books = source_books(&expected);
    for (index, book) in books.iter().enumerate() {
        let seq = (index + 1) as u64;
        let at_ns = seq as i64 * 1_000_000_000;
        let bid = book.get("best_bid").and_then(Json::as_str);
        let ask = book.get("best_ask").and_then(Json::as_str);
        let event = event(
            book_binding(),
            seq,
            at_ns,
            at_ns,
            book_payload(bid, ask, seq),
        );
        ratio_clock.advance_to(at_ns).unwrap();
        ratio_engine
            .on_event(
                &mut ratio_state,
                &input(
                    cut(at_ns, "100", "101", None, seq),
                    at_ns,
                    vec![event],
                    "10000",
                    "0",
                ),
                &ratio_clock,
            )
            .unwrap();
        let ratio = ratio_engine.values().get("ratio").expect("ratio");
        assert_eq!(
            ratio.numeric,
            oracle_canonical_raw(ratio_expected[index].get("ratio").and_then(Json::as_str)),
            "spread_ratio book {}",
            book.str_field("book_id").unwrap()
        );
    }

    // --- funding_rate field reader.
    let funding_plan = plan(
        vec![instance("funding", "funding_rate", Json::object(), vec![])],
        vec![],
    );
    let funding_manifest = component_manifest(
        funding_plan.clone(),
        vec![funding_binding()],
        vec![ChannelKind::PerpFunding],
        Product::Spot,
        vec!["READ_MARKET"],
    );
    let mut funding_engine = ComponentPlanEngine::new(no_order_rules()).unwrap();
    funding_engine
        .set_execution_scope(ExecutionScope {
            venue: myrmeon_core::ids::VenueId::new(SPOT).unwrap(),
            instrument: myrmeon_core::ids::InstrumentId::new(INSTRUMENT).unwrap(),
            product: Product::Spot,
        })
        .unwrap();
    funding_engine
        .install_component_plan(
            &funding_manifest,
            &funding_plan,
            &registry,
            ComponentLimits::default(),
        )
        .unwrap();
    let mut funding_state = WorkerState::new("myrmeon-state/1");
    let funding_clock = virtual_clock(0);
    let funding_expected = value_array(trajectories, "funding_rate_raw");
    let funding_rates = string_list(fixtures, "funding");
    for (index, rate) in funding_rates.iter().enumerate() {
        let seq = (index + 1) as u64;
        let at_ns = seq as i64 * 1_000_000_000;
        let event = funding_event(funding_binding(), seq, at_ns, at_ns, rate);
        funding_clock.advance_to(at_ns).unwrap();
        funding_engine
            .on_event(
                &mut funding_state,
                &input(
                    cut(at_ns, "100", "101", None, seq),
                    at_ns,
                    vec![event],
                    "10000",
                    "0",
                ),
                &funding_clock,
            )
            .unwrap();
        let value = funding_engine.values().get("funding").expect("funding");
        assert_eq!(
            value.numeric,
            funding_expected[index].as_i64().map(|raw| raw as i128),
            "funding rate raw at {seq}"
        );
        assert_eq!(value.unit.as_str(), "RATE");
    }
}

#[test]
fn oracle_artifact_is_pinned() {
    // Evidence identity: the committed oracle output must name its sources and fixtures.
    let expected = expected_document();
    assert_eq!(expected.str_field("schema").unwrap(), "myrmeon-mc-b13-oracle/1");
    let anchors = value_object(&expected, "source_anchors");
    for key in [
        "book_features",
        "target_features",
        "kleene_rules",
        "rule_asts",
        "legacy_ema",
        "declared_components",
    ] {
        assert!(
            anchors.str_field(key).is_ok(),
            "missing oracle source anchor {key}"
        );
    }
    assert!(anchors
        .str_field("book_features")
        .unwrap()
        .contains("pipeline.py"));
    assert!(anchors.str_field("kleene_rules").unwrap().contains("spec.py"));
    assert!(anchors
        .str_field("target_features")
        .unwrap()
        .contains("composite.py"));
    let fixtures_sha = expected.str_field("fixtures_sha256").unwrap();
    assert_eq!(fixtures_sha.len(), 64);
    let notes = string_list(&expected, "notes");
    assert!(notes.iter().any(|note| note.contains("ROUND_HALF_EVEN")));
    let books = source_books(&expected);
    assert_eq!(books.len(), 4);
    assert_eq!(TruthValue::Unknown.as_str(), "UNKNOWN");
}
