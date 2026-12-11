//! MC-W2/W3 integration tests for the typed market adapter + component plan runtime.
//!
//! Covers supplement acceptance assertions MC03 (plan/no-plan, zero calls for undeclared
//! components, install rejection), MC04 (standard vs legacy EMA semantics, missing value
//! never zero), MC05 (Spot execution consuming authorized Perp funding, PIT/freshness, no
//! Perp execution authority), MC06 (independent state, kill/restore, duplicate
//! occurrence). MC01/MC02 adapter evidence lives in the `market_adapter` unit tests and
//! `mc_reader_e2e.rs`.

mod mc_support;

use myrmeon_core::component::{CalculationPlan, ComponentLimits};
use myrmeon_core::event::Action;
use myrmeon_core::ids::Product;
use myrmeon_core::json::Json;
use myrmeon_core::market::ChannelKind;
use myrmeon_core::strategy::{
    ComponentPlanEngine, ExecutionScope, Program, StrategyEngine, StrategyManifest, WorkerState,
};
use mc_support::*;

fn install(
    program: Program,
    manifest: &StrategyManifest,
    plan: &CalculationPlan,
) -> myrmeon_core::error::Result<ComponentPlanEngine> {
    let mut engine = ComponentPlanEngine::new(program)?;
    engine.set_execution_scope(ExecutionScope {
        venue: myrmeon_core::ids::VenueId::new(SPOT).unwrap(),
        instrument: myrmeon_core::ids::InstrumentId::new(INSTRUMENT).unwrap(),
        product: manifest.product_compat[0],
    })?;
    engine.install_component_plan(manifest, plan, &registry(), ComponentLimits::default())?;
    Ok(engine)
}

fn always_rule() -> Json {
    Json::object().set("kind", Json::str("ALWAYS"))
}

#[test]
fn zero_component_raw_field_plan_works_without_fast_or_slow_fields() {
    // Supplement example A: components = [], rules compare declared raw fields directly.
    let calc_plan = CalculationPlan::empty();
    let manifest = component_manifest(
        calc_plan.clone(),
        vec![spot_book(0)],
        vec![ChannelKind::BookSnapshot],
        Product::Spot,
        vec!["READ_MARKET", "SPOT_IOC"],
    );
    let rules = program(vec![buy_rule(
        "raw-bid-above",
        compare(raw_operand("spot-book", "best_bid"), "GT", constant("99")),
    )]);
    // No fast_period/slow_period exist anywhere in this setup.
    let mut engine = install(rules, &manifest, &calc_plan).unwrap();
    let mut state = WorkerState::new("myrmeon-state/1");
    let clock = virtual_clock(0);

    clock.advance_to(1_000_000_000).unwrap();
    let draft = engine
        .on_event(
            &mut state,
            &input(
                cut(1_000_000_000, "100", "101", Some("100.5"), 1),
                1_000_000_000,
                vec![book_event(spot_book(0), 1, 1_000_000_000, "100", "101")],
                "10000",
                "0",
            ),
            &clock,
        )
        .unwrap();
    assert_eq!(draft.actions.len(), 1, "{:?}", draft.actions);
    match &draft.actions[0] {
        Action::PlaceIoc {
            product,
            side,
            venue,
            ..
        } => {
            assert_eq!(*product, Product::Spot);
            assert_eq!(*side, myrmeon_core::ids::Side::Buy);
            assert_eq!(venue.as_str(), SPOT);
        }
        other => panic!("unexpected action {other:?}"),
    }
    // No component was declared or called; no fast/slow field was required.
    assert_eq!(engine.total_component_calls(), 0);
    assert_eq!(calc_plan.instances.len(), 0);

    // A false raw-field comparison produces an explicit NO_ORDER, never a fabricated buy.
    clock.advance_to(2_000_000_000).unwrap();
    let draft = engine
        .on_event(
            &mut state,
            &input(
                cut(2_000_000_000, "98", "99", Some("98.5"), 2),
                2_000_000_000,
                vec![book_event(spot_book(0), 2, 2_000_000_000, "98", "99")],
                "10000",
                "0",
            ),
            &clock,
        )
        .unwrap();
    assert_eq!(draft.actions, vec![Action::NoOrder]);
}

#[test]
fn only_declared_instances_run_on_declared_channels() {
    // Supplement example B: ema.standard@1(period=3) on explicit Trade events plus
    // spread@1 on book snapshots. Only declared instances/channels are ever called.
    let calc_plan = plan(
        vec![
            instance(
                "ema",
                "ema.standard",
                Json::object().set("period", Json::int(3)),
                vec![("in".into(), "spot-trade", "last_trade_price")],
            ),
            instance(
                "spread",
                "spread",
                Json::object(),
                vec![
                    ("bid".into(), "spot-book", "best_bid"),
                    ("ask".into(), "spot-book", "best_ask"),
                ],
            ),
        ],
        vec![],
    );
    let manifest = component_manifest(
        calc_plan.clone(),
        vec![spot_trade(0), spot_book(0)],
        vec![ChannelKind::Trade, ChannelKind::BookSnapshot],
        Product::Spot,
        vec!["READ_MARKET", "SPOT_IOC"],
    );
    let rules = program(vec![
        buy_rule(
            "ema-above",
            compare(component_operand("ema"), "GT", constant("100.5")),
        ),
        no_order_rule(
            "spread-positive",
            compare(component_operand("spread"), "GT", constant("0")),
        ),
    ]);
    let mut engine = install(rules, &manifest, &calc_plan).unwrap();
    let mut state = WorkerState::new("myrmeon-state/1");
    let clock = virtual_clock(0);

    // Trade 100 and 102 -> NOT_READY (period=3); explicit NO_ORDER, EMA called, spread not.
    for (seq, price) in [(1u64, "100"), (2, "102")] {
        let at_ns = seq as i64 * 1_000_000_000;
        clock.advance_to(at_ns).unwrap();
        let draft = engine
            .on_event(
                &mut state,
                &input(
                    cut(at_ns, "100", "101", Some(price), seq),
                    at_ns,
                    vec![trade_event(spot_trade(0), seq, at_ns, price)],
                    "10000",
                    "0",
                ),
                &clock,
            )
            .unwrap();
        assert_eq!(draft.actions, vec![Action::NoOrder]);
        assert_eq!(engine.component_calls("ema"), seq);
        assert_eq!(engine.component_calls("spread"), 0, "book component must not run on trades");
    }

    // Trade 104 -> READY at 102.5; rule becomes TRUE -> one Spot IOC.
    clock.advance_to(3_000_000_000).unwrap();
    let draft = engine
        .on_event(
            &mut state,
            &input(
                cut(3_000_000_000, "100", "101", Some("104"), 3),
                3_000_000_000,
                vec![trade_event(spot_trade(0), 3, 3_000_000_000, "104")],
                "10000",
                "0",
            ),
            &clock,
        )
        .unwrap();
    assert_eq!(draft.actions.len(), 1);
    assert!(matches!(draft.actions[0], Action::PlaceIoc { .. }));
    assert_eq!(engine.component_calls("ema"), 3);
    assert_eq!(
        engine.values().get("ema").expect("ema output").numeric,
        Some(102_5000_0000)
    );
    assert_eq!(engine.component_calls("spread"), 0);

    // An unrelated book snapshot updates only spread and must not resample the trade EMA.
    clock.advance_to(4_000_000_000).unwrap();
    let draft = engine
        .on_event(
            &mut state,
            &input(
                cut(4_000_000_000, "100", "101", None, 4),
                4_000_000_000,
                vec![book_event(spot_book(0), 4, 4_000_000_000, "100", "101")],
                "10000",
                "0",
            ),
            &clock,
        )
        .unwrap();
    assert_eq!(engine.component_calls("ema"), 3, "depth update must not update the trade EMA");
    assert_eq!(engine.component_calls("spread"), 1);
    assert_eq!(
        engine.values().get("spread").expect("spread output").numeric,
        Some(1_0000_0000)
    );
    // The trade EMA value is no longer visible at the book step: no implicit stale reuse.
    assert_eq!(draft.actions, vec![Action::NoOrder]);

    // Re-sending the same trade occurrence must not sample it again.
    clock.advance_to(5_000_000_000).unwrap();
    let draft = engine
        .on_event(
            &mut state,
            &input(
                cut(5_000_000_000, "100", "101", None, 5),
                5_000_000_000,
                vec![trade_event(spot_trade(0), 3, 3_000_000_000, "104")],
                "10000",
                "0",
            ),
            &clock,
        )
        .unwrap();
    assert_eq!(draft.actions, Vec::<Action>::new(), "duplicate occurrence is a no-op");
    assert_eq!(engine.component_calls("ema"), 3);
    assert_eq!(engine.updates(), 4);
}

#[test]
fn standard_and_legacy_ema_are_distinct_versioned_components() {
    let trade = spot_trade(0);
    let standard_plan = plan(
        vec![instance(
            "ema",
            "ema.standard",
            Json::object().set("period", Json::int(3)),
            vec![("in".into(), "spot-trade", "last_trade_price")],
        )],
        vec![],
    );
    let legacy_plan = plan(
        vec![instance(
            "ema",
            "legacy_n_ema",
            Json::object().set("period", Json::int(3)),
            vec![("in".into(), "spot-trade", "last_trade_price")],
        )],
        vec![],
    );
    let build = |calc: CalculationPlan| {
        let manifest = component_manifest(
            calc.clone(),
            vec![trade.clone()],
            vec![ChannelKind::Trade],
            Product::Spot,
            vec!["READ_MARKET"],
        );
        install(
            program(vec![no_order_rule("always", always_rule())]),
            &manifest,
            &calc,
        )
        .unwrap()
    };
    let mut standard = build(standard_plan);
    let mut legacy = build(legacy_plan);
    let mut standard_state = WorkerState::new("myrmeon-state/1");
    let mut legacy_state = WorkerState::new("myrmeon-state/1");
    let clock = virtual_clock(0);
    for (seq, price) in [(1u64, "100"), (2, "102"), (3, "104")] {
        let at_ns = seq as i64 * 1_000_000_000;
        clock.advance_to(at_ns).unwrap();
        let trade_event = trade_event(trade.clone(), seq, at_ns, price);
        standard
            .on_event(
                &mut standard_state,
                &input(
                    cut(at_ns, "100", "101", Some(price), seq),
                    at_ns,
                    vec![trade_event.clone()],
                    "10000",
                    "0",
                ),
                &clock,
            )
            .unwrap();
        legacy
            .on_event(
                &mut legacy_state,
                &input(
                    cut(at_ns, "100", "101", Some(price), seq),
                    at_ns,
                    vec![trade_event],
                    "10000",
                    "0",
                ),
                &clock,
            )
            .unwrap();
    }
    let standard_value = standard.values().get("ema").expect("standard ema").numeric;
    let legacy_value = legacy.values().get("ema").expect("legacy ema").numeric;
    assert_eq!(standard_value, Some(102_5000_0000));
    // Old candidate integer-truncation semantics on exact 1e-8 raw integers:
    // 0 -> 33.33333333 -> 56.22222222 -> 72.14814814. This is NOT the standard EMA and it
    // stays behind the explicit legacy_n_ema@1 component/version.
    assert_eq!(legacy_value, Some(72_1481_4814));
    assert_ne!(standard_value, legacy_value);
}

#[test]
fn install_rejections_are_fail_closed() {
    let no_order = program(vec![no_order_rule("always", always_rule())]);

    // Unknown component/version. The manifest shape itself is valid; the plan compiler must
    // reject the unknown definition at install time.
    let unknown_plan = plan(
        vec![instance("x", "does_not_exist", Json::object(), vec![])],
        vec![],
    );
    let mut unknown_manifest = component_manifest(
        CalculationPlan::empty(),
        vec![spot_book(0)],
        vec![ChannelKind::BookSnapshot],
        Product::Spot,
        vec!["READ_MARKET"],
    );
    unknown_manifest.calculation_plan = Some(unknown_plan.clone());
    unknown_manifest.feature_requirements = vec!["x".into()];
    assert!(install(no_order.clone(), &unknown_manifest, &unknown_plan).is_err());

    // Cycle between two upstream-bound instances. Two separate guarantees:
    // (1) the manifest constructor compiles the plan, so it is the earliest rejection point;
    let cycle_plan = CalculationPlan::from_json(
        &Json::object()
            .set("plan_id", Json::str("cycle"))
            .set("artifact_digest", Json::str(myrmeon_core::ids::Digest::ZERO.hex()))
            .set(
                "instances",
                Json::array(vec![
                    Json::object()
                        .set("instance_id", Json::str("a"))
                        .set("component_id", Json::str("spread"))
                        .set("semantic_version", Json::str("1"))
                        .set("parameters", Json::object())
                        .set(
                            "inputs",
                            Json::array(vec![Json::object()
                                .set("port", Json::str("bid"))
                                .set(
                                    "source",
                                    Json::object()
                                        .set("kind", Json::str("UPSTREAM"))
                                        .set("instance_id", Json::str("b"))
                                        .set("port", Json::str("out")),
                                )]),
                        ),
                    Json::object()
                        .set("instance_id", Json::str("b"))
                        .set("component_id", Json::str("spread"))
                        .set("semantic_version", Json::str("1"))
                        .set("parameters", Json::object())
                        .set(
                            "inputs",
                            Json::array(vec![Json::object()
                                .set("port", Json::str("ask"))
                                .set(
                                    "source",
                                    Json::object()
                                        .set("kind", Json::str("UPSTREAM"))
                                        .set("instance_id", Json::str("a"))
                                        .set("port", Json::str("out")),
                                )]),
                        ),
                ]),
            )
            .set("edges", Json::array(vec![]))
            .set("max_nodes", Json::int(8))
            .set("max_depth", Json::int(4)),
    )
    .unwrap();
    let cycle_error = StrategyManifest::component_plan_manifest(
        "mc-strategy",
        "1.0.0",
        cycle_plan.clone(),
        vec![spot_book(0)],
        vec![ChannelKind::BookSnapshot],
        Product::Spot,
        vec!["READ_MARKET".to_string()],
        &registry(),
    )
    .unwrap_err();
    assert!(
        cycle_error.to_string().contains("cycle"),
        "unexpected cycle rejection {cycle_error:?}"
    );

    // (2) the install entry point keeps its own guard: a legal manifest carrying the
    // tampered (cyclic) plan is refused and leaves no installed bindings behind.
    let mut cycle_manifest = component_manifest(
        CalculationPlan::empty(),
        vec![spot_book(0)],
        vec![ChannelKind::BookSnapshot],
        Product::Spot,
        vec!["READ_MARKET"],
    );
    cycle_manifest.calculation_plan = Some(cycle_plan.clone());
    cycle_manifest.feature_requirements = vec!["a".into(), "b".into()];
    let mut rejected = ComponentPlanEngine::new(no_order.clone()).unwrap();
    rejected
        .set_execution_scope(ExecutionScope {
            venue: myrmeon_core::ids::VenueId::new(SPOT).unwrap(),
            instrument: myrmeon_core::ids::InstrumentId::new(INSTRUMENT).unwrap(),
            product: Product::Spot,
        })
        .unwrap();
    assert!(rejected
        .install_component_plan(
            &cycle_manifest,
            &cycle_plan,
            &registry(),
            ComponentLimits::default(),
        )
        .is_err());
    assert!(
        rejected.declared_bindings().is_empty(),
        "a refused install must not leave declared bindings"
    );

    // Missing required binding (ema input port unbound).
    let missing_plan = plan(
        vec![instance(
            "ema",
            "ema.standard",
            Json::object().set("period", Json::int(3)),
            vec![],
        )],
        vec![],
    );
    // The constructor refuses an unbound input port; a legal manifest spliced with the same
    // plan must also be refused at install.
    assert!(
        StrategyManifest::component_plan_manifest(
            "mc-strategy",
            "1.0.0",
            missing_plan.clone(),
            vec![spot_trade(0)],
            vec![ChannelKind::Trade],
            Product::Spot,
            vec!["READ_MARKET".to_string()],
            &registry(),
        )
        .is_err(),
        "unbound ema input port must be refused by the manifest builder"
    );
    let mut missing_manifest = component_manifest(
        CalculationPlan::empty(),
        vec![spot_trade(0)],
        vec![ChannelKind::Trade],
        Product::Spot,
        vec!["READ_MARKET"],
    );
    missing_manifest.calculation_plan = Some(missing_plan.clone());
    missing_manifest.feature_requirements = vec!["ema".into()];
    assert!(install(no_order.clone(), &missing_manifest, &missing_plan).is_err());

    // Undeclared source alias in a plan input.
    let undeclared_plan = plan(
        vec![instance(
            "ema",
            "ema.standard",
            Json::object().set("period", Json::int(3)),
            vec![("in".into(), "undeclared-source", "last_trade_price")],
        )],
        vec![],
    );
    // An alias no binding declares is accepted by the plan shape and refused at install.
    let undeclared_manifest = component_manifest(
        undeclared_plan.clone(),
        vec![spot_trade(0)],
        vec![ChannelKind::Trade],
        Product::Spot,
        vec!["READ_MARKET"],
    );
    assert!(install(no_order.clone(), &undeclared_manifest, &undeclared_plan).is_err());

    // Per-event component work budget exceeded.
    let work_plan = plan(
        vec![instance(
            "ema",
            "ema.standard",
            Json::object().set("period", Json::int(3)),
            vec![("in".into(), "spot-trade", "last_trade_price")],
        )],
        vec![],
    );
    let mut work_manifest = component_manifest(
        work_plan.clone(),
        vec![spot_trade(0)],
        vec![ChannelKind::Trade],
        Product::Spot,
        vec!["READ_MARKET"],
    );
    work_manifest.resource_limits.max_event_work = 1;
    assert!(install(no_order.clone(), &work_manifest, &work_plan).is_err());

    // Decision trigger channel that no source binding provides.
    let bad_trigger_plan = plan(
        vec![instance(
            "ema",
            "ema.standard",
            Json::object().set("period", Json::int(3)),
            vec![("in".into(), "spot-trade", "last_trade_price")],
        )],
        vec![],
    );
    let bad_trigger_manifest = component_manifest(
        bad_trigger_plan.clone(),
        vec![spot_trade(0)],
        vec![ChannelKind::BookSnapshot],
        Product::Spot,
        vec!["READ_MARKET"],
    );
    assert!(install(no_order.clone(), &bad_trigger_manifest, &bad_trigger_plan).is_err());

    // Trade rules with only READ_MARKET (no execution capability) are refused.
    let trade_rule = program(vec![buy_rule("always-buy", always_rule())]);
    let trade_plan = plan(
        vec![instance(
            "ema",
            "ema.standard",
            Json::object().set("period", Json::int(3)),
            vec![("in".into(), "spot-trade", "last_trade_price")],
        )],
        vec![],
    );
    let trade_manifest = component_manifest(
        trade_plan.clone(),
        vec![spot_trade(0)],
        vec![ChannelKind::Trade],
        Product::Spot,
        vec!["READ_MARKET"],
    );
    assert!(install(trade_rule.clone(), &trade_manifest, &trade_plan).is_err());

    // Version 1 manifest cannot silently carry component plan fields, and its JSON keeps
    // the historical byte shape/digest.
    let mut legacy = StrategyManifest::with_defaults("legacy").unwrap();
    legacy.calculation_plan = Some(trade_plan.clone());
    assert!(legacy.verify().is_err());
    assert!(!legacy
        .to_json()
        .canonical_string()
        .contains("\"source_bindings\""));
    let valid_legacy = StrategyManifest::with_defaults("legacy").unwrap();
    valid_legacy.verify().unwrap();
    let roundtrip = StrategyManifest::from_json(&valid_legacy.to_json()).unwrap();
    assert_eq!(roundtrip.digest(), valid_legacy.digest());

    // The strict version 2 manifest verifies and installs.
    let good_plan = plan(
        vec![instance(
            "ema",
            "ema.standard",
            Json::object().set("period", Json::int(3)),
            vec![("in".into(), "spot-trade", "last_trade_price")],
        )],
        vec![],
    );
    let good_manifest = component_manifest(
        good_plan.clone(),
        vec![spot_trade(0)],
        vec![ChannelKind::Trade],
        Product::Spot,
        vec!["READ_MARKET"],
    );
    good_manifest.verify().unwrap();
    let roundtrip = StrategyManifest::from_json(&good_manifest.to_json()).unwrap();
    assert_eq!(roundtrip.digest(), good_manifest.digest());
    assert!(roundtrip.calculation_plan.is_some());
    assert_eq!(roundtrip.source_bindings.len(), 1);
    assert!(install(no_order, &good_manifest, &good_plan).is_ok());
}

#[test]
fn spot_strategy_consumes_authorized_perp_funding_without_execution_authority() {
    // Supplement example C: Spot execution scope, Perp funding only as authorized data.
    let funding_binding = perp_funding(0);
    let calc_plan = plan(
        vec![instance("funding", "funding_rate", Json::object(), vec![])],
        vec![],
    );
    let manifest = component_manifest(
        calc_plan.clone(),
        vec![spot_book(0), funding_binding.clone()],
        vec![ChannelKind::BookSnapshot, ChannelKind::PerpFunding],
        Product::Spot,
        vec!["READ_MARKET", "SPOT_IOC"],
    );
    assert!(!manifest
        .authorized_capabilities
        .iter()
        .any(|capability| capability == "PERP_IOC"));
    let rules = program(vec![buy_rule(
        "funding-positive",
        compare(component_operand("funding"), "GT", constant("0.00005")),
    )]);
    let mut engine = install(rules, &manifest, &calc_plan).unwrap();
    let mut state = WorkerState::new("myrmeon-state/1");
    let clock = virtual_clock(0);

    // t=2: only Spot book facts are visible; the funding record happened at t=1 but is
    // only available at t=3. The rule must stay UNKNOWN and produce no intent.
    clock.advance_to(2_000_000_000).unwrap();
    let draft = engine
        .on_event(
            &mut state,
            &input(
                cut(2_000_000_000, "100", "101", None, 2),
                2_000_000_000,
                vec![book_event(spot_book(0), 2, 2_000_000_000, "100", "101")],
                "10000",
                "0",
            ),
            &clock,
        )
        .unwrap();
    assert_eq!(draft.actions, vec![Action::NoOrder]);
    assert_eq!(engine.component_calls("funding"), 0);

    // t=3: the funding record becomes visible. The Spot strategy consumes it and builds a
    // Spot action only; no Perp execution authority is involved.
    clock.advance_to(3_000_000_000).unwrap();
    let draft = engine
        .on_event(
            &mut state,
            &input(
                cut(3_000_000_000, "100", "101", None, 3),
                3_000_000_000,
                vec![
                    book_event(spot_book(0), 3, 3_000_000_000, "100", "101"),
                    funding_event(
                        funding_binding.clone(),
                        3,
                        3_000_000_000,
                        3_000_000_000,
                        "0.0001",
                    ),
                ],
                "10000",
                "0",
            ),
            &clock,
        )
        .unwrap();
    assert_eq!(engine.component_calls("funding"), 1);
    assert_eq!(engine.values().get("funding").unwrap().numeric, Some(10_000));
    assert_eq!(draft.actions.len(), 1);
    match &draft.actions[0] {
        Action::PlaceIoc { product, venue, .. } => {
            assert_eq!(*product, Product::Spot);
            assert_eq!(venue.as_str(), SPOT);
        }
        other => panic!("unexpected action {other:?}"),
    }

    // t=4: freshness_ns = 0 means the funding value must come from the current step; the
    // old value is not silently reused and no intent is produced.
    clock.advance_to(4_000_000_000).unwrap();
    let draft = engine
        .on_event(
            &mut state,
            &input(
                cut(4_000_000_000, "100", "101", None, 4),
                4_000_000_000,
                vec![book_event(spot_book(0), 4, 4_000_000_000, "100", "101")],
                "10000",
                "0",
            ),
            &clock,
        )
        .unwrap();
    assert_eq!(draft.actions, vec![Action::NoOrder]);
    assert_eq!(engine.component_calls("funding"), 1, "stale value must not be recycled");
}

#[test]
fn declared_freshness_allows_reuse_but_undeclared_perp_data_is_rejected() {
    // Declared freshness policy: an older value may be reused explicitly within its window.
    let fresh_binding = perp_funding(2_000_000_000);
    let calc_plan = plan(
        vec![instance("funding", "funding_rate", Json::object(), vec![])],
        vec![],
    );
    let manifest = component_manifest(
        calc_plan.clone(),
        vec![spot_book(0), fresh_binding.clone()],
        vec![ChannelKind::BookSnapshot],
        Product::Spot,
        vec!["READ_MARKET", "SPOT_IOC"],
    );
    let rules = program(vec![buy_rule(
        "funding-positive",
        compare(component_operand("funding"), "GT", constant("0.00005")),
    )]);
    let mut engine = install(rules, &manifest, &calc_plan).unwrap();
    let mut state = WorkerState::new("myrmeon-state/1");
    let clock = virtual_clock(0);
    clock.advance_to(3_000_000_000).unwrap();
    engine
        .on_event(
            &mut state,
            &input(
                cut(3_000_000_000, "100", "101", None, 3),
                3_000_000_000,
                vec![
                    book_event(spot_book(0), 3, 3_000_000_000, "100", "101"),
                    funding_event(
                        fresh_binding.clone(),
                        3,
                        3_000_000_000,
                        3_000_000_000,
                        "0.0001",
                    ),
                ],
                "10000",
                "0",
            ),
            &clock,
        )
        .unwrap();
    // t=4 (1s later): inside the declared 2s freshness window -> reusable by declaration.
    clock.advance_to(4_000_000_000).unwrap();
    let draft = engine
        .on_event(
            &mut state,
            &input(
                cut(4_000_000_000, "100", "101", None, 4),
                4_000_000_000,
                vec![book_event(spot_book(0), 4, 4_000_000_000, "100", "101")],
                "10000",
                "0",
            ),
            &clock,
        )
        .unwrap();
    assert_eq!(draft.actions.len(), 1, "declared freshness window must be honoured");
    assert_eq!(engine.component_calls("funding"), 1);

    // Undeclared Perp data use is rejected at install time (raw field, no binding).
    let undeclared_plan = CalculationPlan::empty();
    let undeclared_manifest = component_manifest(
        undeclared_plan.clone(),
        vec![spot_book(0)],
        vec![ChannelKind::BookSnapshot],
        Product::Spot,
        vec!["READ_MARKET"],
    );
    let undeclared_program = program(vec![no_order_rule(
        "uses-undeclared-funding",
        compare(
            raw_operand("perp-funding", "funding_rate"),
            "GT",
            constant("0"),
        ),
    )]);
    let error = install(undeclared_program, &undeclared_manifest, &undeclared_plan)
        .err()
        .expect("undeclared Perp source must be rejected at install");
    assert!(
        format!("{error:?}").contains("undeclared"),
        "install must reject undeclared sources: {error:?}"
    );

    // A product-specific Perp channel cannot be declared on a Spot source binding.
    let mut wrong_product = perp_funding(0);
    wrong_product.product = Product::Spot;
    let plan_with_bad_binding = plan(
        vec![instance("funding", "funding_rate", Json::object(), vec![])],
        vec![],
    );
    let bad_manifest = component_manifest(
        plan_with_bad_binding.clone(),
        vec![wrong_product],
        vec![ChannelKind::PerpFunding],
        Product::Spot,
        vec!["READ_MARKET"],
    );
    assert!(install(
        program(vec![]),
        &bad_manifest,
        &plan_with_bad_binding
    )
    .is_err());
}

#[test]
fn worker_kill_restore_preserves_component_state_and_never_repeats_occurrences() {
    let trade = spot_trade(0);
    let calc_plan = plan(
        vec![instance(
            "ema",
            "ema.standard",
            Json::object().set("period", Json::int(3)),
            vec![("in".into(), "spot-trade", "last_trade_price")],
        )],
        vec![],
    );
    let manifest = component_manifest(
        calc_plan.clone(),
        vec![trade.clone()],
        vec![ChannelKind::Trade],
        Product::Spot,
        vec!["READ_MARKET", "SPOT_IOC"],
    );
    let rules = program(vec![buy_rule(
        "ema-above",
        compare(component_operand("ema"), "GT", constant("100.5")),
    )]);
    let clock = virtual_clock(0);

    // Continuous engine trajectory: 3 trades -> READY 102.5 and one intent.
    let mut continuous = install(rules.clone(), &manifest, &calc_plan).unwrap();
    let mut continuous_state = WorkerState::new("myrmeon-state/1");
    for (seq, price) in [(1u64, "100"), (2, "102"), (3, "104")] {
        let at_ns = seq as i64 * 1_000_000_000;
        clock.advance_to(at_ns).unwrap();
        continuous
            .on_event(
                &mut continuous_state,
                &input(
                    cut(at_ns, "100", "101", Some(price), seq),
                    at_ns,
                    vec![trade_event(trade.clone(), seq, at_ns, price)],
                    "10000",
                    "0",
                ),
                &clock,
            )
            .unwrap();
    }
    assert!(continuous.values().get("ema").unwrap().is_ready());
    let bytes = StrategyEngine::snapshot(&continuous, &continuous_state);

    // Kill: a fresh engine with the same artifact restores the snapshot and its cursors.
    let mut killed = install(rules, &manifest, &calc_plan).unwrap();
    let mut restored_state = StrategyEngine::restore(&mut killed, &bytes, 42).unwrap();
    assert_eq!(restored_state.accepted_cursor, 42);
    assert_eq!(killed.updates(), 3);

    // A duplicate occurrence re-delivered after restore must not resample or re-intend.
    clock.advance_to(3_500_000_000).unwrap();
    let draft = killed
        .on_event(
            &mut restored_state,
            &input(
                cut(3_500_000_000, "100", "101", None, 3),
                3_500_000_000,
                vec![trade_event(trade.clone(), 3, 3_000_000_000, "104")],
                "10000",
                "0",
            ),
            &clock,
        )
        .unwrap();
    assert_eq!(draft.actions, Vec::<Action>::new());
    assert_eq!(killed.component_calls("ema"), 0);
    assert_eq!(killed.updates(), 3);

    // The next genuinely new trade resumes the continuous trajectory: restored state had
    // samples 3 / value 102.5, new trade 106 -> 104.25.
    clock.advance_to(4_000_000_000).unwrap();
    killed
        .on_event(
            &mut restored_state,
            &input(
                cut(4_000_000_000, "100", "101", Some("106"), 4),
                4_000_000_000,
                vec![trade_event(trade.clone(), 4, 4_000_000_000, "106")],
                "10000",
                "0",
            ),
            &clock,
        )
        .unwrap();
    assert_eq!(
        killed.values().get("ema").unwrap().numeric,
        Some(104_2500_0000)
    );
    assert_eq!(killed.updates(), 4);

    // A snapshot from a different plan/artifact must be rejected.
    let other_plan = plan(
        vec![instance(
            "ema",
            "ema.standard",
            Json::object().set("period", Json::int(5)),
            vec![("in".into(), "spot-trade", "last_trade_price")],
        )],
        vec![],
    );
    let other_manifest = component_manifest(
        other_plan.clone(),
        vec![trade],
        vec![ChannelKind::Trade],
        Product::Spot,
        vec!["READ_MARKET"],
    );
    let mut other = install(
        program(vec![no_order_rule("always", always_rule())]),
        &other_manifest,
        &other_plan,
    )
    .unwrap();
    assert!(StrategyEngine::restore(&mut other, &bytes, 0).is_err());
}

#[test]
fn online_direction_visible_samples_change_trade_decisions() {
    let trade = spot_trade(0);
    let calc_plan = plan(vec![instance(
        "model", "online.direction_probability", Json::object(),
        vec![("in".into(), "spot-trade", "last_trade_price")],
    )], vec![]);
    let manifest = component_manifest(calc_plan.clone(), vec![trade.clone()],
        vec![ChannelKind::Trade], Product::Spot, vec!["READ_MARKET", "SPOT_IOC"]);
    let rules = program(vec![buy_rule("predict_up",
        compare(component_operand("model"), "GT", constant("0.6")))]);
    let mut engine = install(rules, &manifest, &calc_plan).unwrap();
    let mut state = WorkerState::new("myrmeon-state/1");
    let clock = virtual_clock(0);
    let samples = [
        ("100", None), ("101", None), ("103", Some(66_666_667)),
        ("102", Some(50_000_000)), ("101", Some(33_333_333)), ("100", Some(25_000_000)),
    ];
    for (index, (price, expected)) in samples.into_iter().enumerate() {
        let seq = index as u64 + 1;
        let at = seq as i64 * 1_000_000_000;
        clock.advance_to(at).unwrap();
        let frame = input(cut(at, "100", "101", Some(price), seq), at,
            vec![trade_event(trade.clone(), seq, at, price)], "10000", "0");
        let draft = engine.on_event(&mut state, &frame, &clock).unwrap();
        assert_eq!(engine.values()["model"].numeric, expected);
        assert_eq!(draft.actions.iter().any(|a| matches!(a, Action::PlaceIoc { .. })), index == 2);
        let duplicate = engine.on_event(&mut state, &frame, &clock).unwrap();
        assert!(duplicate.actions.is_empty());
        assert_eq!(engine.component_calls("model"), seq);
    }
}
