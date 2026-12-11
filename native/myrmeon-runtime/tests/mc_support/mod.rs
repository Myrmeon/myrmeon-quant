//! Shared fixtures for the MC-W2/W3 integration tests.
//!
//! These helpers build real typed `NormalizedMarketEvent`/`SourceBinding`/manifest values;
//! they never shortcut the frozen typed boundary or the component plan compiler.

#![allow(dead_code)]

use myrmeon_core::component::{CalculationPlan, ComponentLimits};
use myrmeon_core::event::{ExactCutRef, Level, MarketCut};
use myrmeon_core::fixed::{Cash, Price, Qty};
use myrmeon_core::ids::{
    ChannelId, Digest, InstrumentId, LogicalRunId, Mode, Product, ScopeId, TriggerKey, VenueId,
};
use myrmeon_core::json::Json;
use myrmeon_core::market::{
    ChannelKind, Continuity, MarketPayload, NormalizedMarketEvent, SourceBinding,
};
use myrmeon_core::strategy::{
    builtins, AccountView, ComponentPlanEngine, ExecutionScope, Program, StrategyInput,
    StrategyManifest,
};
use myrmeon_core::time::{LogicalTime, TimelineId};

pub const SPOT: &str = "binance-spot";
pub const PERP: &str = "binance-usdm";
pub const INSTRUMENT: &str = "BTCUSDT";
pub const TIMELINE: &str = "mc-timeline";
pub const TOKEN: &str = "mc-test-token";

pub fn timeline() -> TimelineId {
    TimelineId::new(TIMELINE).unwrap()
}

pub fn scope() -> ScopeId {
    ScopeId::new(format!("{SPOT}-{INSTRUMENT}")).unwrap()
}

pub fn binding(
    alias: &str,
    venue: &str,
    product: Product,
    channel: ChannelKind,
    fields: &[&str],
    freshness_ns: i64,
    authorized_scope: &str,
) -> SourceBinding {
    SourceBinding {
        alias: alias.to_string(),
        venue: VenueId::new(venue).unwrap(),
        product,
        instrument: InstrumentId::new(INSTRUMENT).unwrap(),
        channel,
        schema_version: "mc-fixture/1".into(),
        required_fields: fields.iter().map(|field| field.to_string()).collect(),
        required_depth: 5,
        freshness_ns,
        authorized_scope: authorized_scope.to_string(),
    }
}

pub fn spot_book(freshness_ns: i64) -> SourceBinding {
    binding(
        "spot-book",
        SPOT,
        Product::Spot,
        ChannelKind::BookSnapshot,
        &["best_bid", "best_ask", "mid", "spread"],
        freshness_ns,
        "data:spot:read",
    )
}

pub fn spot_trade(freshness_ns: i64) -> SourceBinding {
    binding(
        "spot-trade",
        SPOT,
        Product::Spot,
        ChannelKind::Trade,
        &["last_trade_price"],
        freshness_ns,
        "data:spot:read",
    )
}

pub fn perp_funding(freshness_ns: i64) -> SourceBinding {
    binding(
        "perp-funding",
        PERP,
        Product::Perpetual,
        ChannelKind::PerpFunding,
        &["funding_rate"],
        freshness_ns,
        "data:perp:read",
    )
}

pub fn event(
    binding: SourceBinding,
    sequence: u64,
    occurred_ns: i64,
    available_ns: i64,
    payload: MarketPayload,
) -> NormalizedMarketEvent {
    NormalizedMarketEvent {
        kind: binding.channel,
        schema_version: binding.schema_version.clone(),
        binding,
        native_occurrence_id: format!("occ:{sequence}"),
        source_sequence: sequence,
        source_generation: 1,
        occurred_at_ns: Some(occurred_ns),
        received_at_ns: available_ns,
        available_at_ns: available_ns,
        logical_time: LogicalTime::new(timeline(), occurred_ns),
        provenance: "mc-fixture".into(),
        rules_version: "rules/1".into(),
        continuity: Continuity::complete(),
        payload,
    }
}

pub fn book_event(
    binding: SourceBinding,
    sequence: u64,
    at_ns: i64,
    bid: &str,
    ask: &str,
) -> NormalizedMarketEvent {
    event(
        binding,
        sequence,
        at_ns,
        at_ns,
        MarketPayload::Book {
            image: None,
            is_snapshot: true,
            bids: vec![Level {
                price: Price::parse(bid).unwrap(),
                qty: Qty::parse("2").unwrap(),
            }],
            asks: vec![Level {
                price: Price::parse(ask).unwrap(),
                qty: Qty::parse("3").unwrap(),
            }],
            update_id: Some(sequence),
        },
    )
}

pub fn trade_event(
    binding: SourceBinding,
    sequence: u64,
    at_ns: i64,
    price: &str,
) -> NormalizedMarketEvent {
    event(
        binding,
        sequence,
        at_ns,
        at_ns,
        MarketPayload::Trade {
            price: Price::parse(price).unwrap(),
            qty: Qty::parse("1").unwrap(),
            side: None,
        },
    )
}

pub fn funding_event(
    binding: SourceBinding,
    sequence: u64,
    occurred_ns: i64,
    available_ns: i64,
    rate: &str,
) -> NormalizedMarketEvent {
    event(
        binding,
        sequence,
        occurred_ns,
        available_ns,
        MarketPayload::PerpFunding {
            rate: Cash::parse(rate).unwrap(),
            next_funding_ns: Some(occurred_ns + 1_000_000_000),
        },
    )
}

pub fn raw_operand(alias: &str, field: &str) -> Json {
    Json::object()
        .set("kind", Json::str("RAW_FIELD"))
        .set("alias", Json::str(alias))
        .set("field", Json::str(field))
}

pub fn component_operand(instance_id: &str) -> Json {
    Json::object()
        .set("kind", Json::str("COMPONENT"))
        .set("instance_id", Json::str(instance_id))
}

pub fn compare(left: Json, op: &str, right: Json) -> Json {
    Json::object()
        .set("kind", Json::str("COMPARE"))
        .set("left", left)
        .set("op", Json::str(op))
        .set("right", right)
}

pub fn constant(value: &str) -> Json {
    Json::object()
        .set("kind", Json::str("CONST"))
        .set("value", Json::str(value))
}

pub fn buy_rule(id: &str, when: Json) -> Json {
    Json::object()
        .set("id", Json::str(id))
        .set("when", when)
        .set(
            "action",
            Json::object()
                .set("kind", Json::str("BUY_IOC"))
                .set("cash_bps", Json::int(1000))
                .set("price_offset_bps", Json::int(0)),
        )
}

pub fn no_order_rule(id: &str, when: Json) -> Json {
    Json::object()
        .set("id", Json::str(id))
        .set("when", when)
        .set(
            "action",
            Json::object().set("kind", Json::str("NO_ORDER")),
        )
}

pub fn program(rules: Vec<Json>) -> Program {
    Program::from_json(
        &Json::object().set("schema", Json::str("myrmeon-strategy-ir/1")).set(
            "rules",
            Json::array(rules),
        ),
    )
    .unwrap()
}

pub fn plan(instances: Vec<Json>, edges: Vec<(String, String)>) -> CalculationPlan {
    CalculationPlan::from_json(
        &Json::object()
            .set("schema", Json::str("myrmeon-calculation-plan/1"))
            .set("plan_id", Json::str("mc-plan"))
            .set(
                "artifact_digest",
                Json::str(Digest::of(b"mc-artifact").hex()),
            )
            .set("instances", Json::array(instances))
            .set(
                "edges",
                Json::array(
                    edges
                        .into_iter()
                        .map(|(from, to)| {
                            Json::array(vec![Json::str(from), Json::str(to)])
                        })
                        .collect(),
                ),
            )
            .set("max_nodes", Json::int(8))
            .set("max_depth", Json::int(4)),
    )
    .unwrap()
}

pub fn instance(
    instance_id: &str,
    component_id: &str,
    parameters: Json,
    inputs: Vec<(String, &str, &str)>,
) -> Json {
    Json::object()
        .set("instance_id", Json::str(instance_id))
        .set("component_id", Json::str(component_id))
        .set("semantic_version", Json::str("1"))
        .set("parameters", parameters)
        .set(
            "inputs",
            Json::array(
                inputs
                    .into_iter()
                    .map(|(port, alias, field)| {
                        Json::object()
                            .set("port", Json::str(port))
                            .set(
                                "source",
                                Json::object()
                                    .set("kind", Json::str("SOURCE_FIELD"))
                                    .set("alias", Json::str(alias))
                                    .set("field", Json::str(field)),
                            )
                    })
                    .collect(),
            ),
        )
}

pub fn registry() -> myrmeon_core::component::ComponentRegistry {
    builtins::registry().unwrap()
}

pub fn component_manifest(
    plan: CalculationPlan,
    bindings: Vec<SourceBinding>,
    decision_triggers: Vec<ChannelKind>,
    product: Product,
    capabilities: Vec<&str>,
) -> StrategyManifest {
    StrategyManifest::component_plan_manifest(
        "mc-strategy",
        "1.0.0",
        plan,
        bindings,
        decision_triggers,
        product,
        capabilities.into_iter().map(str::to_string).collect(),
        &registry(),
    )
    .unwrap()
}

pub fn engine(
    program: Program,
    manifest: &StrategyManifest,
    plan: &CalculationPlan,
) -> ComponentPlanEngine {
    let mut engine = ComponentPlanEngine::new(program).unwrap();
    engine
        .set_execution_scope(ExecutionScope {
            venue: VenueId::new(SPOT).unwrap(),
            instrument: InstrumentId::new(INSTRUMENT).unwrap(),
            product: manifest.product_compat[0],
        })
        .unwrap();
    engine
        .install_component_plan(manifest, plan, &registry(), ComponentLimits::default())
        .unwrap();
    engine
}

pub fn cut(at_ns: i64, bid: &str, ask: &str, last_price: Option<&str>, sequence: u64) -> MarketCut {
    MarketCut {
        venue: VenueId::new(SPOT).unwrap(),
        instrument: InstrumentId::new(INSTRUMENT).unwrap(),
        cut_ref: ExactCutRef {
            scope: scope(),
            source_generation: 1,
            apply_sequence: sequence,
            source_identity: format!("mc-cut:{sequence}"),
            schedule_digest: Digest::of(b"mc-schedule"),
            rules_version: "rules/1".into(),
            occurred_at_ns: Some(at_ns),
            received_at_ns: at_ns,
            available_at_ns: at_ns,
            logical_time: LogicalTime::new(timeline(), at_ns),
            original_deadline_ns: at_ns + 5_000_000_000,
        },
        bids: vec![Level {
            price: Price::parse(bid).unwrap(),
            qty: Qty::parse("2").unwrap(),
        }],
        asks: vec![Level {
            price: Price::parse(ask).unwrap(),
            qty: Qty::parse("3").unwrap(),
        }],
        last_price: last_price.map(|price| Price::parse(price).unwrap()),
    }
}

pub fn input(
    cut: MarketCut,
    at_ns: i64,
    events: Vec<NormalizedMarketEvent>,
    cash_free: &str,
    base_free: &str,
) -> StrategyInput {
    let trigger = TriggerKey {
        mode: Mode::Backtest,
        logical_run: LogicalRunId::new("mc-run").unwrap(),
        scope: scope(),
        schedule_digest: Digest::of(b"mc-schedule"),
        channel: ChannelId::new("mc").unwrap(),
        canonical_occurrence_key: format!("mc:{at_ns}"),
    };
    StrategyInput {
        cut,
        trigger,
        logical_time: LogicalTime::new(timeline(), at_ns),
        features: Default::default(),
        account: AccountView {
            cash_free: Cash::parse(cash_free).unwrap().raw(),
            base_free: Cash::parse(base_free).unwrap().raw(),
            position: 0,
            projected_position: None,
            economic_revision: 7,
        },
        events,
    }
}

pub fn virtual_clock(start_ns: i64) -> myrmeon_core::time::VirtualClock {
    myrmeon_core::time::VirtualClock::new(timeline(), start_ns)
}
