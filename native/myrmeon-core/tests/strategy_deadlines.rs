//! I08: per-strategy order deadlines derived from the manifest/authorization.
//!
//! These tests exercise the real `myrmeon-core` types and the real component plan engine:
//!
//! * a strategy manifest v2 may declare an order validity window (`order_deadline_ns`);
//! * the effective deadline is bound to the *original trigger visibility boundary*
//!   (`ExactCutRef::available_at_ns`) and to a trusted `ExecutionAuthorization`, and it
//!   is never recomputed from the consumption time;
//! * two strategies on the same shared event may carry different deadlines (short
//!   window expires while the longer window stays legal) while both component plans are
//!   still fully updated (a late decision deadline must not stop independent component
//!   calculation);
//! * the shared exact cut identity is unchanged by deadline computation/evaluation, and
//!   the frozen legacy manifests keep their byte-identical document and the frozen
//!   historical experiment deadline is preserved.

use std::collections::BTreeMap;

use myrmeon_core::component::{
    CalculationPlan, ComponentInstance, ComponentLimits, InputBinding, InputSource,
};
use myrmeon_core::error::EconError;
use myrmeon_core::event::{ExactCutRef, Level, MarketCut};
use myrmeon_core::fixed::{Cash, Price, Qty};
use myrmeon_core::ids::{
    ChannelId, Digest, InstrumentId, LogicalRunId, Mode, Product, ScopeId, StrategyId, TriggerKey,
    VenueId,
};
use myrmeon_core::json::Json;
use myrmeon_core::market::{
    ChannelKind, Continuity, MarketPayload, NormalizedMarketEvent, QualityStatus, SourceBinding,
};
use myrmeon_core::strategy::builtins;
use myrmeon_core::strategy::{
    ComponentPlanEngine, DeadlineStatus, ExecutionAuthorization, ExecutionScope, Expr, Program,
    Rule, RuleAction, StrategyDeadline, StrategyEngine, StrategyInput, StrategyManifest,
    WorkerState,
};
use myrmeon_core::time::{LogicalTime, TimelineId, VirtualClock};

const T: i64 = 1_000_000_000;
const SHORT_DEADLINE_NS: i64 = 500_000_000; // 0.5s
const LONG_DEADLINE_NS: i64 = 5_000_000_000; // 5s
const LEGACY_CUT_DEADLINE_NS: i64 = 5_000_000_000; // frozen historical lane deadline

fn venue() -> VenueId {
    VenueId::new("sim").unwrap()
}

fn instrument() -> InstrumentId {
    InstrumentId::new("BTCUSDT").unwrap()
}

fn scope() -> ScopeId {
    ScopeId::new("sim-BTCUSDT").unwrap()
}

fn timeline() -> TimelineId {
    TimelineId::new("tl").unwrap()
}

fn book_binding() -> SourceBinding {
    SourceBinding {
        alias: "spot-book".into(),
        venue: venue(),
        product: Product::Spot,
        instrument: instrument(),
        channel: ChannelKind::BookSnapshot,
        schema_version: "binance-spot/1".into(),
        required_fields: vec!["best_bid".into(), "best_ask".into()],
        required_depth: 1,
        freshness_ns: 0,
        authorized_scope: "data:public:read".into(),
    }
}

fn spread_plan() -> CalculationPlan {
    CalculationPlan {
        plan_id: "i08-deadline-plan".into(),
        artifact_digest: Digest::of(b"i08-deadline-plan-artifact"),
        instances: vec![ComponentInstance {
            instance_id: "spread".into(),
            component_id: "spread".into(),
            semantic_version: "1".into(),
            parameters: Json::object(),
            inputs: vec![
                InputBinding {
                    port: "bid".into(),
                    source: InputSource::SourceField {
                        alias: "spot-book".into(),
                        field: "best_bid".into(),
                    },
                },
                InputBinding {
                    port: "ask".into(),
                    source: InputSource::SourceField {
                        alias: "spot-book".into(),
                        field: "best_ask".into(),
                    },
                },
            ],
        }],
        edges: vec![],
        max_nodes: 8,
        max_depth: 4,
    }
}

fn manifest(strategy: &str, version: &str, deadline_ns: Option<i64>) -> StrategyManifest {
    let registry = builtins::registry().unwrap();
    let mut manifest = StrategyManifest::component_plan_manifest(
        strategy,
        version,
        spread_plan(),
        vec![book_binding()],
        vec![ChannelKind::BookSnapshot],
        Product::Spot,
        vec!["READ_MARKET".into(), "SPOT_IOC".into()],
        &registry,
    )
    .unwrap();
    manifest.order_deadline_ns = deadline_ns;
    manifest.verify().unwrap();
    manifest
}

fn authorization(
    strategy: &str,
    version: &str,
    manifest: &StrategyManifest,
    max_deadline_ns: i64,
    generation: u64,
) -> ExecutionAuthorization {
    ExecutionAuthorization::new(
        format!("auth:{strategy}:{version}"),
        StrategyId::new(strategy).unwrap(),
        version.to_string(),
        manifest.digest(),
        max_deadline_ns,
        generation,
    )
    .unwrap()
}

/// The shared exact cut: one immutable market fact usable by every strategy on the
/// channel. `original_deadline_ns` keeps the frozen myrmeon-exact-cut/1 identity field with
/// its legacy value; the per-strategy window is never written into the cut.
fn cut(at_ns: i64, sequence: u64) -> MarketCut {
    MarketCut {
        venue: venue(),
        instrument: instrument(),
        cut_ref: ExactCutRef {
            scope: scope(),
            source_generation: 1,
            apply_sequence: sequence,
            source_identity: format!("book:{sequence}"),
            schedule_digest: Digest::of(b"i08-schedule"),
            rules_version: "rules/1".into(),
            occurred_at_ns: Some(at_ns),
            received_at_ns: at_ns,
            available_at_ns: at_ns,
            logical_time: LogicalTime::new(timeline(), at_ns),
            original_deadline_ns: at_ns + LEGACY_CUT_DEADLINE_NS,
        },
        bids: vec![Level {
            price: Price::parse("100").unwrap(),
            qty: Qty::parse("2").unwrap(),
        }],
        asks: vec![Level {
            price: Price::parse("101").unwrap(),
            qty: Qty::parse("3").unwrap(),
        }],
        last_price: Some(Price::parse("100.5").unwrap()),
    }
}

fn book_event(at_ns: i64) -> NormalizedMarketEvent {
    NormalizedMarketEvent {
        binding: book_binding(),
        kind: ChannelKind::BookSnapshot,
        schema_version: "binance-spot/1".into(),
        native_occurrence_id: "book:1".into(),
        source_sequence: 1,
        source_generation: 1,
        occurred_at_ns: Some(at_ns),
        received_at_ns: at_ns,
        available_at_ns: at_ns,
        logical_time: LogicalTime::new(timeline(), at_ns),
        provenance: "i08-test".into(),
        rules_version: "rules/1".into(),
        continuity: Continuity {
            status: QualityStatus::Complete,
            reason: String::new(),
        },
        payload: MarketPayload::Book {
            image: None,
            is_snapshot: true,
            bids: vec![Level {
                price: Price::parse("100").unwrap(),
                qty: Qty::parse("2").unwrap(),
            }],
            asks: vec![Level {
                price: Price::parse("101").unwrap(),
                qty: Qty::parse("3").unwrap(),
            }],
            update_id: Some(1),
        },
    }
}

fn observe_program() -> Program {
    Program {
        rules: vec![Rule {
            id: "observe".into(),
            when: Expr::Always,
            action: RuleAction::NoOrder,
        }],
    }
}

fn install_engine(manifest: &StrategyManifest) -> ComponentPlanEngine {
    let mut engine = ComponentPlanEngine::new(observe_program()).unwrap();
    engine
        .set_execution_scope(ExecutionScope {
            venue: venue(),
            instrument: instrument(),
            product: Product::Spot,
        })
        .unwrap();
    engine
        .install_component_plan(
            manifest,
            &spread_plan(),
            &builtins::registry().unwrap(),
            ComponentLimits::default(),
        )
        .unwrap();
    engine
}

fn input(cut: MarketCut, decision_at_ns: i64) -> StrategyInput {
    StrategyInput {
        trigger: TriggerKey {
            mode: Mode::Backtest,
            logical_run: LogicalRunId::new("i08-run").unwrap(),
            scope: scope(),
            schedule_digest: Digest::of(b"i08-schedule"),
            channel: ChannelId::new("book").unwrap(),
            canonical_occurrence_key: format!("book:{}", cut.cut_ref.apply_sequence),
        },
        logical_time: LogicalTime::new(timeline(), decision_at_ns),
        features: BTreeMap::new(),
        account: myrmeon_core::strategy::AccountView { economic: None,
            cash_free: Cash::parse("1000").unwrap().raw() as i128,
            base_free: 0,
            position: 0,
            projected_position: None,
            economic_revision: 0,
        },
        events: vec![book_event(cut.cut_ref.available_at_ns)],
        cut,
    }
}

#[test]
fn manifest_declares_and_validates_the_order_deadline() {
    let with_deadline = manifest("ema-cross-fast", "2.0.0", Some(SHORT_DEADLINE_NS));
    let without_deadline = manifest("ema-cross-fast", "2.0.0", None);
    assert_eq!(
        with_deadline.declared_order_deadline_ns(),
        Some(SHORT_DEADLINE_NS)
    );
    assert_eq!(without_deadline.declared_order_deadline_ns(), None);

    // Only a manifest that actually declares a window emits the field, so every existing
    // version 2 artifact digest stays byte-identical.
    let declared_json = with_deadline.to_json();
    assert_eq!(
        declared_json.get("order_deadline_ns").and_then(Json::as_i64),
        Some(SHORT_DEADLINE_NS)
    );
    let undeclared_json = without_deadline.to_json();
    assert!(undeclared_json.get("order_deadline_ns").is_none());
    assert_ne!(with_deadline.digest(), without_deadline.digest());

    // Round-trip: the declared window is part of the version 2 manifest identity.
    let reparsed = StrategyManifest::from_json(&declared_json).unwrap();
    assert_eq!(reparsed, with_deadline);
    assert_eq!(reparsed.digest(), with_deadline.digest());

    // Structural bounds: zero/negative/oversized windows are refused.
    for bad in [0i64, -1] {
        let mut invalid = manifest("ema-cross-fast", "2.0.0", None);
        invalid.order_deadline_ns = Some(bad);
        assert!(
            matches!(invalid.verify(), Err(EconError::InvalidInput(_))),
            "deadline {bad} must be rejected"
        );
    }

    // A frozen version 1 manifest cannot smuggle a per-strategy window in.
    let legacy = StrategyManifest::with_defaults("legacy-ema").unwrap();
    let mut legacy_json = legacy.to_json();
    if let Json::Object(ref mut map) = legacy_json {
        map.insert("order_deadline_ns".into(), Json::int(SHORT_DEADLINE_NS));
    }
    assert!(StrategyManifest::from_json(&legacy_json).is_err());
}

#[test]
fn authorization_binds_identity_bounds_and_generation() {
    let fast = manifest("strategy-fast", "2.0.0", Some(SHORT_DEADLINE_NS));
    let authorization = authorization("strategy-fast", "2.0.0", &fast, SHORT_DEADLINE_NS, 7);
    authorization.validate(&fast).unwrap();
    let json = authorization.to_json();
    let roundtrip = ExecutionAuthorization::from_json(&json).unwrap();
    assert_eq!(roundtrip, authorization);
    assert_eq!(roundtrip.digest(), authorization.digest());

    // Declared window beyond the trusted authorization is refused.
    let too_long = manifest("strategy-fast", "2.0.0", Some(LONG_DEADLINE_NS));
    assert!(authorization.validate(&too_long).is_err());

    // Wrong strategy identity / version / manifest digest / generation are all refused.
    let other = manifest("strategy-slow", "2.0.0", Some(SHORT_DEADLINE_NS));
    assert!(authorization.validate(&other).is_err());

    let wrong_version = manifest("strategy-fast", "2.0.1", Some(SHORT_DEADLINE_NS));
    assert!(authorization.validate(&wrong_version).is_err());

    let mut tampered = fast.clone();
    tampered.order_deadline_ns = Some(SHORT_DEADLINE_NS + 1);
    assert!(authorization.validate(&tampered).is_err());

    assert!(ExecutionAuthorization::new(
        "auth:zero-generation",
        StrategyId::new("strategy-fast").unwrap(),
        "2.0.0",
        fast.digest(),
        SHORT_DEADLINE_NS,
        0,
    )
    .is_err());
    assert!(ExecutionAuthorization::new(
        "auth:no-deadline",
        StrategyId::new("strategy-fast").unwrap(),
        "2.0.0",
        fast.digest(),
        0,
        1,
    )
    .is_err());
}

#[test]
fn two_strategies_share_one_event_but_have_different_deadlines() {
    let shared_cut = cut(T, 1);
    let shared_cut_before = shared_cut.to_json().canonical_string();
    let shared_cut_digest_before = shared_cut.cut_ref.digest();

    let fast_manifest = manifest("strategy-fast", "2.0.0", Some(SHORT_DEADLINE_NS));
    let slow_manifest = manifest("strategy-slow", "2.0.0", Some(LONG_DEADLINE_NS));
    let fast_auth = authorization(
        "strategy-fast",
        "2.0.0",
        &fast_manifest,
        SHORT_DEADLINE_NS,
        11,
    );
    let slow_auth = authorization(
        "strategy-slow",
        "2.0.0",
        &slow_manifest,
        LONG_DEADLINE_NS,
        11,
    );

    let fast_deadline = StrategyDeadline::compute(&fast_manifest, &fast_auth, &shared_cut)
        .unwrap()
        .expect("fast strategy declares a deadline");
    let slow_deadline = StrategyDeadline::compute(&slow_manifest, &slow_auth, &shared_cut)
        .unwrap()
        .expect("slow strategy declares a deadline");

    // Same shared fact, same original visible boundary, different legal window.
    assert_eq!(fast_deadline.trigger_available_at_ns, T);
    assert_eq!(slow_deadline.trigger_available_at_ns, T);
    assert_eq!(fast_deadline.deadline_ns, T + SHORT_DEADLINE_NS);
    assert_eq!(slow_deadline.deadline_ns, T + LONG_DEADLINE_NS);
    assert_ne!(fast_deadline.deadline_ns, slow_deadline.deadline_ns);
    assert_eq!(
        fast_deadline.trigger_cut_digest,
        slow_deadline.trigger_cut_digest
    );
    assert_ne!(fast_deadline.digest(), slow_deadline.digest());

    // The exact shared cut identity is untouched by deadline computation.
    assert_eq!(shared_cut.cut_ref.digest(), shared_cut_digest_before);
    assert_eq!(shared_cut.to_json().canonical_string(), shared_cut_before);
    assert_eq!(
        shared_cut.cut_ref.original_deadline_ns,
        T + LEGACY_CUT_DEADLINE_NS,
        "the frozen legacy cut deadline field must be preserved"
    );

    // Delayed consumption: at T+2s the short window is expired, the long one is legal.
    let delayed_decision_at = T + 2_000_000_000;
    assert_eq!(
        fast_deadline.status_at(delayed_decision_at),
        DeadlineStatus::Expired {
            late_ns: delayed_decision_at - (T + SHORT_DEADLINE_NS)
        }
    );
    assert_eq!(
        slow_deadline.status_at(delayed_decision_at),
        DeadlineStatus::Legal {
            remaining_ns: (T + LONG_DEADLINE_NS) - delayed_decision_at
        }
    );
    assert!(!fast_deadline.status_at(delayed_decision_at).is_legal());
    assert!(slow_deadline.status_at(delayed_decision_at).is_legal());
    // Even at exactly the boundary the window is still legal; only a strict excess expires.
    assert!(fast_deadline
        .status_at(T + SHORT_DEADLINE_NS)
        .is_legal());

    // Consumption time never resets the deadline: recomputing from the same trigger while
    // it is already expired yields the identical absolute deadline and digest.
    let recomputed =
        StrategyDeadline::compute(&fast_manifest, &fast_auth, &shared_cut).unwrap().unwrap();
    assert_eq!(recomputed.deadline_ns, fast_deadline.deadline_ns);
    assert_eq!(recomputed.digest(), fast_deadline.digest());
    assert!(!recomputed.status_at(delayed_decision_at).is_legal());

    // A deadline cannot be re-bound to a different trigger.
    assert!(fast_deadline.validate_trigger(&shared_cut).is_ok());
    assert!(fast_deadline.validate_trigger(&cut(T, 2)).is_err());
}

#[test]
fn components_still_update_when_the_decision_deadline_is_expired() {
    let fast_manifest = manifest("strategy-fast", "2.0.0", Some(SHORT_DEADLINE_NS));
    let slow_manifest = manifest("strategy-slow", "2.0.0", Some(LONG_DEADLINE_NS));
    let fast_auth = authorization(
        "strategy-fast",
        "2.0.0",
        &fast_manifest,
        SHORT_DEADLINE_NS,
        11,
    );
    let slow_auth = authorization(
        "strategy-slow",
        "2.0.0",
        &slow_manifest,
        LONG_DEADLINE_NS,
        11,
    );

    let shared_cut = cut(T, 1);
    let delayed_decision_at = T + 2_000_000_000;
    let clock = VirtualClock::new(timeline(), delayed_decision_at);

    let mut fast_engine = install_engine(&fast_manifest);
    let mut slow_engine = install_engine(&slow_manifest);
    let mut fast_state = WorkerState::new("myrmeon-plan-state/1");
    let mut slow_state = WorkerState::new("myrmeon-plan-state/1");

    // The same delayed typed event drives both strategies. The engine evaluates the
    // declared plan on the typed facts (the deadline does not suppress component work);
    // the expired opportunity must only be refused at the trusted installation/send
    // boundary (reported integration: core/gateway), never by silently skipping updates.
    let fast_input = input(shared_cut.clone(), delayed_decision_at);
    let slow_input = input(shared_cut.clone(), delayed_decision_at);
    let fast_draft = fast_engine
        .on_event(&mut fast_state, &fast_input, &clock)
        .unwrap();
    let slow_draft = slow_engine
        .on_event(&mut slow_state, &slow_input, &clock)
        .unwrap();

    // Both components are fully updated on the same event.
    for engine in [&fast_engine, &slow_engine] {
        assert_eq!(engine.updates(), 1);
        assert_eq!(engine.component_calls("spread"), 1);
        let spread = engine.values().get("spread").expect("spread output");
        assert_eq!(spread.numeric, Some(100_000_000), "best_ask - best_bid");
    }
    assert_eq!(fast_engine.values(), slow_engine.values());
    // Both engines produce the same deterministic decision draft here (NO_ORDER because
    // this test rule observes; send-time legality is a separate trusted boundary).
    assert_eq!(fast_draft.actions, slow_draft.actions);
    assert_eq!(fast_draft.state_after, slow_draft.state_after);

    // Per-strategy deadlines differ on the same event and are measured from the trigger.
    let fast_deadline = fast_input
        .strategy_deadline(&fast_manifest, &fast_auth)
        .unwrap()
        .unwrap();
    let slow_deadline = slow_input
        .strategy_deadline(&slow_manifest, &slow_auth)
        .unwrap()
        .unwrap();
    assert!(!fast_deadline.status_at(delayed_decision_at).is_legal());
    assert!(slow_deadline.status_at(delayed_decision_at).is_legal());

    // Duplicate/replayed delivery of the same trigger does not extend the deadline either.
    clock.advance_to(delayed_decision_at + 1_000_000_000).unwrap();
    let later_now = delayed_decision_at + 1_000_000_000;
    assert!(!fast_deadline.status_at(later_now).is_legal());
    assert_eq!(fast_deadline.deadline_ns, T + SHORT_DEADLINE_NS);
}

#[test]
fn legacy_manifest_keeps_the_frozen_lane_deadline() {
    // A version 1 manifest / a version 2 manifest without a declared window is the frozen
    // path: no per-strategy deadline is derived and the execution lane's configured
    // (frozen experiment) deadline stays authoritative.
    let legacy = StrategyManifest::with_defaults("legacy-ema").unwrap();
    let legacy_json = legacy.to_json().canonical_string();
    assert!(!legacy_json.contains("order_deadline_ns"));
    // The frozen v1 document shape is unchanged: an independent rebuild is byte-identical.
    let rebuilt = StrategyManifest::with_defaults("legacy-ema").unwrap();
    assert_eq!(rebuilt.to_json().canonical_string(), legacy_json);
    assert_eq!(rebuilt.digest(), legacy.digest());

    let legacy_manifest = manifest("component-legacy", "1.0.0", None);
    let authorization = authorization(
        "component-legacy",
        "1.0.0",
        &legacy_manifest,
        LONG_DEADLINE_NS,
        3,
    );
    let shared_cut = cut(T, 1);
    assert_eq!(
        StrategyDeadline::compute(&legacy_manifest, &authorization, &shared_cut).unwrap(),
        None
    );
    // The shared cut still describes the frozen historical experiment deadline untouched.
    assert_eq!(
        shared_cut.cut_ref.original_deadline_ns,
        T + LEGACY_CUT_DEADLINE_NS
    );
}
