//! Fresh-engine checkpoint restore must preserve visible values, provenance and quality.
//! No old market fact is replayed merely to recreate an output map.
mod mc_support;

use mc_support::*;
use myrmeon_core::component::{CalculationPlan, ValueState};
use myrmeon_core::event::Action;
use myrmeon_core::ids::{Product, Side};
use myrmeon_core::json::Json;
use myrmeon_core::market::{ChannelKind, SourceBinding};
use myrmeon_core::strategy::{ComponentPlanEngine, StrategyEngine, StrategyInput, TruthValue, WorkerState};

const SECOND: i64 = 1_000_000_000;

fn component_engine(component: &str) -> ComponentPlanEngine {
    let (instance, source): (Json, SourceBinding) = match component {
        "funding" => (
            instance("indicator", "funding_rate", Json::object(), vec![]),
            perp_funding(2 * SECOND),
        ),
        "ema" => (
            instance("indicator", "ema.standard", Json::object().set("period", Json::int(3)),
                vec![("in".into(), "spot-trade", "last_trade_price")]),
            spot_trade(2 * SECOND),
        ),
        _ => unreachable!(),
    };
    let calc_plan: CalculationPlan = plan(vec![instance], vec![]);
    let manifest = component_manifest(calc_plan.clone(), vec![spot_book(0), source],
        vec![ChannelKind::BookSnapshot], Product::Spot, vec!["READ_MARKET", "SPOT_IOC"]);
    let threshold = if component == "funding" { "0.00005" } else { "99" };
    engine(program(vec![buy_rule("indicator-positive", compare(component_operand("indicator"),
        "GT", constant(threshold)))]), &manifest, &calc_plan)
}

fn decision(at: i64) -> StrategyInput {
    input(cut(at, "100", "101", None, at as u64), at,
        vec![book_event(spot_book(0), at as u64, at, "100", "101")], "10000", "0")
}

fn ready_engine(component: &str) -> ComponentPlanEngine {
    let mut engine = component_engine(component);
    if component == "funding" {
        engine.apply_market_event(&funding_event(perp_funding(2 * SECOND), 3,
            3 * SECOND, 3 * SECOND, "0.0001")).unwrap();
    } else {
        for sequence in 1..=3 {
            engine.apply_market_event(&trade_event(spot_trade(2 * SECOND), sequence,
                sequence as i64 * SECOND, "101")).unwrap();
        }
    }
    assert_eq!(engine.values()["indicator"].state, ValueState::Ready);
    engine
}

#[test]
fn funding_and_ema_resume_with_identical_silent_source_decisions_then_expire() {
    for component in ["funding", "ema"] {
        let mut running = ready_engine(component);
        let mut running_state = WorkerState::default();
        let saved = running.snapshot(&running_state);
        let mut resumed = component_engine(component);
        let mut resumed_state = resumed.restore(&saved, 0).unwrap();
        assert_eq!(resumed.values(), running.values(), "{component}: exact visible output envelope");
        assert_eq!(resumed.component_calls("indicator"), 0,
            "restore must not feed the last source event through the component again");
        let original = resumed.values()["indicator"].clone();
        assert_eq!(original.available_at_ns, 3 * SECOND);
        assert_eq!(original.source_versions[0].source_sequence, 3);

        let clock = virtual_clock(4 * SECOND);
        let input = decision(4 * SECOND);
        assert_eq!(resumed.evaluate_rule_truths(&input, 4 * SECOND).unwrap(), vec![TruthValue::True]);
        let expected = running.on_event(&mut running_state, &input, &clock).unwrap();
        let actual = resumed.on_event(&mut resumed_state, &input, &clock).unwrap();
        assert_eq!(actual, expected, "{component}: action and decision state after fresh restore");
        assert!(matches!(actual.actions.as_slice(), [Action::PlaceIoc { side: Side::Buy, .. }]),
            "one action must be an actual buy, not a length-one NoOrder vector");
        assert_eq!(resumed.values()["indicator"], original);
        assert_eq!(resumed.component_calls("indicator"), 0,
            "book-only decisions must not silently replay a Funding/Trade update");

        clock.advance_to(6 * SECOND).unwrap();
        let expired = decision(6 * SECOND);
        assert_eq!(resumed.evaluate_rule_truths(&expired, 6 * SECOND).unwrap(), vec![TruthValue::Unknown]);
        let expected = running.on_event(&mut running_state, &expired, &clock).unwrap();
        let actual = resumed.on_event(&mut resumed_state, &expired, &clock).unwrap();
        assert_eq!(actual, expected, "{component}: restored timestamps cannot extend freshness");
        assert_eq!(actual.actions, vec![Action::NoOrder]);
    }
}

#[test]
fn checkpoint_preserves_not_ready_and_untrusted_outputs_after_repair_unblocks() {
    for component in ["funding", "ema"] {
        let alias = if component == "funding" { "perp-funding" } else { "spot-trade" };
        let mut running = ready_engine(component);
        running.set_source_untrusted(alias, true);
        running.set_input_untrusted("indicator", true);
        let saved = running.snapshot(&WorkerState::default());
        let mut resumed = component_engine(component);
        resumed.restore(&saved, 0).unwrap();
        assert_eq!(resumed.values(), running.values());
        assert_eq!(resumed.values()["indicator"].state, ValueState::NotReady);
        assert_eq!(resumed.values()["indicator"].numeric, None);
        let saved_json = Json::parse(std::str::from_utf8(&saved).unwrap()).unwrap();
        let resumed_json = Json::parse(std::str::from_utf8(&resumed.snapshot(&WorkerState::default())).unwrap()).unwrap();
        assert_eq!(resumed_json.get("plan").unwrap().get("untrusted"),
            saved_json.get("plan").unwrap().get("untrusted"));
        assert_eq!(resumed_json.get("invalidated_sources"), saved_json.get("invalidated_sources"));

        for engine in [&mut running, &mut resumed] {
            assert_eq!(engine.evaluate_rule_truths(&decision(4 * SECOND), 4 * SECOND).unwrap(),
                vec![TruthValue::Unknown]);
            engine.set_source_untrusted(alias, false);
            engine.set_input_untrusted("indicator", false);
            assert_eq!(engine.evaluate_rule_truths(&decision(4 * SECOND), 4 * SECOND).unwrap(),
                vec![TruthValue::Unknown], "unblocking is not a new source sample");
        }
        assert_eq!(resumed.component_calls("indicator"), 0);
    }
}

#[test]
fn generation_boundary_is_alias_scoped_for_restored_non_book_components() {
    for component in ["funding", "ema"] {
        let running = ready_engine(component);
        let mut resumed = component_engine(component);
        resumed.restore(&running.snapshot(&WorkerState::default()), 0).unwrap();
        let mut repair = book_event(spot_book(0), 4, 4 * SECOND, "100", "101");
        repair.source_generation = 2;
        resumed.observe_source_generation(&repair).unwrap();
        assert_eq!(resumed.evaluate_rule_truths(&decision(4 * SECOND), 4 * SECOND).unwrap(), vec![TruthValue::True],
            "book metadata is not a Reader id that can override non-book alias generations");
        let mut boundary = if component == "ema" {
            trade_event(spot_trade(2 * SECOND), 4, 4 * SECOND, "101")
        } else {
            funding_event(perp_funding(2 * SECOND), 4, 4 * SECOND, 4 * SECOND, "0.0001")
        };
        boundary.source_generation = 2;
        resumed.observe_source_generation(&boundary).unwrap();
        assert_eq!(resumed.evaluate_rule_truths(&decision(4 * SECOND), 4 * SECOND).unwrap(), vec![TruthValue::Unknown],
            "the output alias's own new generation hides its previous value");
    }
}

#[test]
fn fresh_engine_restores_incomplete_ema_warmup_without_inventing_output() {
    let mut running = component_engine("ema");
    running.apply_market_event(&trade_event(spot_trade(2 * SECOND), 1, SECOND, "101")).unwrap();
    assert_ne!(running.values()["indicator"].state, ValueState::Ready);
    let mut resumed = component_engine("ema");
    resumed.restore(&running.snapshot(&WorkerState::default()), 0).unwrap();
    assert_eq!(resumed.values(), running.values());
    assert_eq!(resumed.evaluate_rule_truths(&decision(2 * SECOND), 2 * SECOND).unwrap(), vec![TruthValue::Unknown]);
    for sequence in 2..=3 {
        let event = trade_event(spot_trade(2 * SECOND), sequence, sequence as i64 * SECOND, "101");
        running.apply_market_event(&event).unwrap();
        resumed.apply_market_event(&event).unwrap();
    }
    assert_eq!(resumed.values(), running.values());
    assert_eq!(resumed.values()["indicator"].state, ValueState::Ready);
}

#[test]
fn legacy_or_incomplete_checkpoint_envelopes_fail_with_explicit_recovery_requirement() {
    let ready = ready_engine("funding");
    let saved = Json::parse(std::str::from_utf8(&ready.snapshot(&WorkerState::default())).unwrap()).unwrap();
    let legacy_sources = saved.clone().set("source_cache_schema", Json::str("myrmeon-source-cache/1"));
    let error = component_engine("funding").restore(&legacy_sources.canonical_bytes(), 0).unwrap_err().to_string();
    assert!(error.contains("SOURCE_CHECKPOINT_IDENTITY_REQUIRED"));
    let legacy_plan = saved.get("plan").unwrap().clone().set("schema", Json::str("myrmeon-component-state/1"));
    let error = component_engine("funding").restore(&saved.clone().set("plan", legacy_plan).canonical_bytes(), 0)
        .unwrap_err().to_string();
    assert!(error.contains("COMPONENT_CHECKPOINT_OUTPUTS_REQUIRED"));
    for field in ["values", "untrusted", "instances"] {
        let incomplete = saved.get("plan").unwrap().clone().set(field, Json::Null);
        assert!(component_engine("funding").restore(&saved.clone().set("plan", incomplete).canonical_bytes(), 0).is_err(),
            "missing {field} is not an equivalent checkpoint");
    }
}

#[test]
fn restore_rejects_output_unit_provenance_time_and_quality_corruption() {
    let ready = ready_engine("funding");
    let saved = Json::parse(std::str::from_utf8(&ready.snapshot(&WorkerState::default())).unwrap()).unwrap();
    let original_plan = saved.get("plan").unwrap().clone();
    let original_value = original_plan.get("values").unwrap().get("indicator").unwrap().clone();
    let corrupt = [
        original_value.clone().set("unit", Json::str("PRICE")),
        original_value.clone().set("source_versions", Json::array(vec![])),
        original_value.clone().set("source_versions", Json::array(vec![Json::object()
            .set("alias", Json::str("spot-book")).set("generation", Json::int(1)).set("sequence", Json::int(3))])),
        original_value.clone().set("source_versions", Json::array(vec![Json::object()
            .set("alias", Json::str("perp-funding")).set("generation", Json::int(2)).set("sequence", Json::int(3))])),
        original_value.clone().set("source_versions", Json::array(vec![Json::object()
            .set("alias", Json::str("perp-funding")).set("generation", Json::int(1)).set("sequence", Json::int(4))])),
        original_value.clone().set("available_at_ns", Json::str("not-a-time")),
        original_value.clone().set("state", Json::str("NOT_READY")),
    ];
    for value in corrupt {
        let plan = original_plan.clone().set("values", Json::object().set("indicator", value));
        assert!(component_engine("funding").restore(&saved.clone().set("plan", plan).canonical_bytes(), 0).is_err());
    }
    let untrusted_ready = original_plan.set("untrusted", Json::array(vec![Json::str("indicator")]));
    assert!(component_engine("funding").restore(&saved.set("plan", untrusted_ready).canonical_bytes(), 0).is_err(),
        "a READY output cannot be restored beneath a blocked dependency");
}
