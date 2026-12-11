use super::*;
use crate::component::{CalculationPlan, CompiledPlan, ComponentLimits, InputBinding};
use crate::fixed::{Price, Qty};
use crate::ids::{InstrumentId, Product, VenueId};
use crate::market::{Continuity, MarketPayload};
use crate::time::{LogicalTime, TimelineId};

const SECOND: i64 = 1_000_000_000;

fn input(
    at: i64,
    visible: i64,
    sequence: u64,
    side: Option<Side>,
    dollars: i64,
) -> NormalizedMarketEvent {
    let alias = "spot-individual-trade";
    let binding = SourceBinding {
        alias: alias.into(),
        venue: VenueId::new("binance-spot").unwrap(),
        product: Product::Spot,
        instrument: InstrumentId::new("BTCUSDT").unwrap(),
        channel: ChannelKind::IndividualTrade,
        schema_version: "binance-spot-wire/1".into(),
        required_fields: vec!["trade_notional".into()],
        required_depth: 0,
        authorized_scope: "data:controlled:read".into(),
        freshness_ns: 0,
    };
    NormalizedMarketEvent {
        binding,
        kind: ChannelKind::IndividualTrade,
        schema_version: "binance-spot-wire/1".into(),
        native_occurrence_id: format!("individual-trade:{sequence}"),
        source_sequence: sequence,
        source_generation: 1,
        occurred_at_ns: Some(at * SECOND),
        available_at_ns: visible * SECOND,
        received_at_ns: visible * SECOND,
        logical_time: LogicalTime::new(TimelineId::new("rolling-test").unwrap(), visible * SECOND),
        provenance: "rolling-test".into(),
        rules_version: "binance-wire/1".into(),
        continuity: Continuity::complete(),
        payload: MarketPayload::IndividualTrade {
            price: Price::parse(&dollars.to_string()).unwrap(),
            qty: Qty::parse("1").unwrap(),
            side,
        },
    }
}

fn node(id: &str, operation: &str, params: Json) -> ComponentInstance {
    ComponentInstance {
        instance_id: id.into(),
        component_id: "rolling".into(),
        semantic_version: "1".into(),
        parameters: params.set("operation", Json::str(operation)),
        inputs: vec![InputBinding {
            port: "in".into(),
            source: InputSource::SourceField {
                alias: "spot-individual-trade".into(),
                field: "trade_notional".into(),
            },
        }],
    }
}

fn compile(instances: Vec<ComponentInstance>) -> CompiledPlan {
    let mut plan = CalculationPlan::empty();
    plan.instances = instances;
    let registry = super::super::builtins::registry().unwrap();
    CompiledPlan::compile(&plan, &registry, ComponentLimits::for_plan(&plan)).unwrap()
}

fn base_flow(width: i64) -> Vec<ComponentInstance> {
    let params = || {
        Json::object()
            .set("window_ns", Json::int(width * SECOND))
            .set("capacity", Json::int(16))
    };
    vec![
        node("buy", "SUM", params().set("aggressor", Json::str("BUY"))),
        node("sell", "SUM", params().set("aggressor", Json::str("SELL"))),
        node("count", "COUNT", params()),
    ]
}

#[test]
fn evaluates_given_flow_at_an_idle_decision_and_evicts_without_new_trades() {
    let tape = [
        (1, Side::Buy, 2000),
        (3, Side::Sell, 1000),
        (5, Side::Buy, 5000),
        (8, Side::Sell, 500),
        (9, Side::Buy, 3000),
    ];
    let mut original = compile(base_flow(10));
    let mut sibling = compile(base_flow(5));
    for (offset, (at, side, dollars)) in tape.into_iter().enumerate() {
        let event = input(at, at, offset as u64 + 1, Some(side), dollars);
        original.update(&event).unwrap();
        sibling.update(&event).unwrap();
    }
    original.advance_time(10 * SECOND);
    sibling.advance_time(10 * SECOND);
    let read = |plan: &CompiledPlan, name: &str| plan.values()[name].numeric.unwrap();
    let buy = read(&original, "buy");
    let sell = read(&original, "sell");
    assert_eq!(
        (buy, sell, buy - sell, read(&original, "count")),
        (10_000 * SCALE, 1_500 * SCALE, 8_500 * SCALE, 5 * SCALE)
    );
    assert_eq!(
        div_round_half_even(buy * SCALE, buy + sell),
        Some(86_956_522)
    );
    assert_eq!(
        (
            read(&sibling, "buy"),
            read(&sibling, "sell"),
            read(&sibling, "count")
        ),
        (3_000 * SCALE, 500 * SCALE, 2 * SCALE)
    );

    let mut restored = compile(base_flow(10));
    restored.restore(&original.snapshot()).unwrap();
    let mut duplicate = input(9, 11, 5, Some(Side::Buy), 3000);
    duplicate.source_generation = 2;
    duplicate.source_sequence = 6;
    original.advance_time(11 * SECOND);
    restored.update(&duplicate).unwrap();
    assert_eq!(original.values(), restored.values());
    assert_eq!(read(&restored, "buy"), 8_000 * SCALE);
    restored.advance_time(19 * SECOND);
    assert_eq!(read(&restored, "count"), 0);
    assert_eq!(read(&restored, "buy"), 0);
}

#[test]
fn statistics_use_last_source_events_and_population_std() {
    let mut plan = compile(
        ["SUM", "COUNT", "MEAN", "MIN", "MAX", "STD", "LAST", "FIRST"]
            .into_iter()
            .map(|op| {
                node(
                    op,
                    op,
                    Json::object()
                        .set("window_events", Json::int(3))
                        .set("warmup", Json::str("FULL")),
                )
            })
            .collect(),
    );
    for (i, value) in [20, 1, 2, 3].into_iter().enumerate() {
        let t = i as i64 + 1;
        plan.update(&input(t, t, t as u64, Some(Side::Buy), value))
            .unwrap();
        if i < 2 {
            assert_eq!(plan.values()["SUM"].state, ValueState::NotReady);
        }
    }
    for (name, result) in [
        ("SUM", 6 * SCALE),
        ("COUNT", 3 * SCALE),
        ("MEAN", 2 * SCALE),
        ("MIN", SCALE),
        ("MAX", 3 * SCALE),
        ("STD", 81_649_658),
        ("LAST", 3 * SCALE),
        ("FIRST", SCALE),
    ] {
        assert_eq!(plan.values()[name].numeric, Some(result), "{name}");
    }
}

#[test]
fn handles_late_unknown_and_over_capacity_observations_without_partial_answers() {
    let choice = Json::object()
        .set("window_ns", Json::int(10 * SECOND))
        .set("capacity", Json::int(2))
        .set("aggressor", Json::str("BUY"));
    let mut plan = compile(vec![node("buy", "SUM", choice)]);
    plan.update(&input(7, 7, 1, Some(Side::Buy), 2)).unwrap();
    plan.update(&input(4, 8, 2, Some(Side::Buy), 3)).unwrap();
    assert_eq!(plan.values()["buy"].numeric, Some(5 * SCALE));
    plan.update(&input(8, 9, 3, None, 4)).unwrap();
    assert_eq!(plan.values()["buy"].state, ValueState::Invalid);
    plan.advance_time(14 * SECOND);
    assert_eq!(plan.values()["buy"].state, ValueState::Unknown);
    plan.update(&input(2, 15, 4, Some(Side::Buy), 20)).unwrap();
    assert_eq!(plan.values()["buy"].state, ValueState::Unknown);
    plan.advance_time(18 * SECOND);
    assert_eq!(plan.values()["buy"].numeric, Some(0));
}

#[test]
#[ignore = "optional release-mode calculation latency measurement"]
fn rolling_flow_latency_at_one_thousand_observations_per_second() {
    use std::time::Instant;

    let mut nodes = base_flow(10);
    for node in &mut nodes {
        node.parameters = node.parameters.clone().set("capacity", Json::int(16_384));
    }
    let mut plan = compile(nodes);
    let mut costs = Vec::with_capacity(100_000);
    for ordinal in 1..=100_000 {
        let side = if ordinal % 2 == 0 { Side::Buy } else { Side::Sell };
        let mut event = input(1, 1, ordinal, Some(side), 5);
        let at = ordinal as i64 * 1_000_000;
        event.occurred_at_ns = Some(at);
        event.received_at_ns = at;
        event.available_at_ns = at;
        event.logical_time.ticks_ns = at;
        let start = Instant::now();
        plan.update(&event).unwrap();
        costs.push(start.elapsed().as_nanos());
    }
    assert_eq!(plan.values()["count"].numeric, Some(10_000 * SCALE));
    let total = costs.iter().sum::<u128>();
    costs.sort_unstable();
    let state_bytes = plan.snapshot().canonical_string().len();
    eprintln!(
        "rolling flow: {} updates, total {} ns, p50 {} ns, p99 {} ns, checkpoint {} bytes",
        costs.len(), total, costs[costs.len() / 2], costs[costs.len() * 99 / 100], state_bytes,
    );
}

#[test]
fn decoupled_rolling_frozen_checkpoint_survives_live_mutation() {
    let mut plan = compile(base_flow(10));
    for n in 1..=5 {
        plan.update(&input(n, n, n as u64, Some(Side::Buy), 100)).unwrap();
    }
    let expected = plan.snapshot();
    let frozen = plan.freeze_snapshot();
    plan.advance_time(20 * SECOND);
    assert_ne!(plan.snapshot(), expected);
    let actual = std::thread::spawn(move || frozen.materialize()).join().unwrap();
    assert_eq!(actual.canonical_bytes(), expected.canonical_bytes());
    let mut restored = compile(base_flow(10));
    restored.restore(&actual).unwrap();
    assert_eq!(restored.snapshot(), expected);
}
