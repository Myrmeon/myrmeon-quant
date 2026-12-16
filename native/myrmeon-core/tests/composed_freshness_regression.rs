// Regression for actual operand age (not the derived output timestamp).
use std::collections::BTreeMap;

use myrmeon_core::component::{
    CalculationPlan, ComponentInstance, ComponentLimits, InputBinding, InputSource,
};
use myrmeon_core::event::{ExactCutRef, Level, MarketCut};
use myrmeon_core::fixed::{Price, Qty};
use myrmeon_core::ids::{
    ChannelId, Digest, InstrumentId, LogicalRunId, Mode, Product, ScopeId, TriggerKey, VenueId,
};
use myrmeon_core::json::Json;
use myrmeon_core::market::{
    ChannelKind, Continuity, MarketPayload, NormalizedMarketEvent, QualityStatus, SourceBinding,
};
use myrmeon_core::strategy::builtins;
use myrmeon_core::strategy::{
    AccountView, CmpOp, ComponentPlanEngine, ExecutionScope, Expr, Operand, Program, Rule,
    RuleAction, StrategyInput, StrategyManifest, TruthValue,
};
use myrmeon_core::time::{LogicalTime, TimelineId};

const SECOND: i64 = 1_000_000_000;

fn binding(alias: &str, freshness_ns: i64) -> SourceBinding {
    SourceBinding {
        alias: alias.into(),
        // Independent markets avoid sharing producer-generation repair namespaces.
        venue: VenueId::new(if alias == "a" { "source-a" } else { "source-b" }).unwrap(),
        product: Product::Spot,
        instrument: InstrumentId::new("BTCUSDT").unwrap(),
        channel: ChannelKind::BookSnapshot,
        schema_version: "binance-spot/1".into(),
        required_fields: vec!["best_bid".into(), "best_ask".into()],
        required_depth: 1,
        freshness_ns,
        authorized_scope: "data:public:read".into(),
    }
}

fn plan() -> CalculationPlan {
    CalculationPlan {
        plan_id: "composed-freshness-audit".into(),
        artifact_digest: Digest::of(b"composed-freshness-audit"),
        instances: vec![
            ComponentInstance {
                instance_id: "ask_a".into(), component_id: "raw_field".into(),
                semantic_version: "1".into(),
                parameters: Json::object().set("field", Json::str("best_ask")),
                inputs: vec![InputBinding {
                    port: "in".into(),
                    source: InputSource::SourceField { alias: "a".into(), field: "best_ask".into() },
                }],
            },
            ComponentInstance {
                instance_id: "combined".into(), component_id: "spread".into(),
                semantic_version: "1".into(), parameters: Json::object(),
                inputs: vec![
                    InputBinding { port: "bid".into(), source: InputSource::SourceField {
                        alias: "b".into(), field: "best_bid".into(),
                    } },
                    InputBinding { port: "ask".into(), source: InputSource::Upstream {
                        instance_id: "ask_a".into(), port: "out".into(),
                    } },
                ],
            },
        ],
        edges: vec![], max_nodes: 8, max_depth: 4,
    }
}

fn program() -> Program {
    Program { rules: ["ask_a", "combined"].into_iter().map(|id| Rule {
        id: id.into(),
        when: Expr::Compare {
            left: Operand::Component { instance_id: id.into() },
            op: CmpOp::Gt, right: Operand::Const(0),
        },
        // Probe truth resolution only; never creates a trade or simulated account effect.
        action: RuleAction::NoOrder,
    }).collect() }
}

fn event(binding: SourceBinding, at_ns: i64) -> NormalizedMarketEvent {
    let alias = binding.alias.clone();
    NormalizedMarketEvent {
        binding, kind: ChannelKind::BookSnapshot, schema_version: "binance-spot/1".into(),
        native_occurrence_id: format!("{alias}:1"), source_sequence: 1, source_generation: 1,
        occurred_at_ns: Some(at_ns), received_at_ns: at_ns, available_at_ns: at_ns,
        logical_time: LogicalTime::new(TimelineId::new("tl").unwrap(), at_ns),
        provenance: format!("composed-freshness-{alias}"), rules_version: "rules/1".into(),
        continuity: Continuity { status: QualityStatus::Complete, reason: String::new() },
        payload: MarketPayload::Book {
            image: None, is_snapshot: true,
            bids: vec![Level { price: Price::parse("100").unwrap(), qty: Qty::parse("2").unwrap() }],
            asks: vec![Level { price: Price::parse("101").unwrap(), qty: Qty::parse("3").unwrap() }],
            update_id: Some(1),
        },
    }
}

fn input(event: NormalizedMarketEvent) -> StrategyInput {
    let at_ns = event.available_at_ns;
    let scope = ScopeId::new("source-b-BTCUSDT").unwrap();
    let schedule = Digest::of(b"composed-freshness-schedule");
    let cut = MarketCut {
        venue: event.binding.venue.clone(), instrument: event.binding.instrument.clone(),
        cut_ref: ExactCutRef {
            scope: scope.clone(), source_generation: 1, apply_sequence: 1,
            source_identity: event.native_occurrence_id.clone(), schedule_digest: schedule,
            rules_version: "rules/1".into(), occurred_at_ns: Some(at_ns),
            received_at_ns: at_ns, available_at_ns: at_ns, logical_time: event.logical_time.clone(),
            original_deadline_ns: at_ns + SECOND,
        },
        bids: vec![Level { price: Price::parse("100").unwrap(), qty: Qty::parse("2").unwrap() }],
        asks: vec![Level { price: Price::parse("101").unwrap(), qty: Qty::parse("3").unwrap() }],
        last_price: None,
    };
    StrategyInput {
        trigger: TriggerKey {
            mode: Mode::Backtest, logical_run: LogicalRunId::new("freshness-audit").unwrap(),
            scope, schedule_digest: schedule, channel: ChannelId::new("book").unwrap(),
            canonical_occurrence_key: "b:1".into(),
        },
        logical_time: event.logical_time.clone(), features: BTreeMap::new(),
        account: AccountView { economic: None, cash_free: 0, base_free: 0, position: 0,
            projected_position: None, economic_revision: 0 },
        events: vec![event], cut,
    }
}

fn evaluate(a_freshness_ns: i64, a_at_ns: i64) -> Vec<TruthValue> {
    let registry = builtins::registry().unwrap();
    let plan = plan();
    let a = binding("a", a_freshness_ns);
    let b = binding("b", 0);
    let manifest = StrategyManifest::component_plan_manifest(
        "freshness-audit", "1.0.0", plan.clone(), vec![a.clone(), b.clone()],
        vec![ChannelKind::BookSnapshot], Product::Spot,
        vec!["READ_MARKET".into(), "SPOT_IOC".into()], &registry,
    ).unwrap();
    let mut engine = ComponentPlanEngine::new(program()).unwrap();
    engine.set_execution_scope(ExecutionScope {
        venue: b.venue.clone(), instrument: b.instrument.clone(), product: Product::Spot,
    }).unwrap();
    engine.install_component_plan(&manifest, &plan, &registry, ComponentLimits::default()).unwrap();
    assert!(engine.apply_market_event(&event(a, a_at_ns)).unwrap());
    let b_event = event(b, 11 * SECOND);
    assert!(engine.apply_market_event(&b_event).unwrap());
    engine.evaluate_rule_truths(&input(b_event), 11 * SECOND).unwrap()
}

#[test]
fn stale_upstream_must_not_be_rejuvenated_by_a_fresh_sibling_event() {
    // A is 10s old, with a 1s budget. B is fresh; combined uses A.ask - B.bid.
    // The directly read A output and the combined output must both remain unavailable.
    assert_eq!(evaluate(SECOND, SECOND), vec![TruthValue::Unknown, TruthValue::Unknown]);
}

#[test]
fn a_fresh_upstream_and_fresh_sibling_remain_available() {
    assert_eq!(evaluate(SECOND, 10 * SECOND + SECOND / 2), vec![TruthValue::True, TruthValue::True]);
}

#[test]
fn zero_budget_requires_the_original_source_in_the_current_decision_step() {
    assert_eq!(evaluate(0, SECOND), vec![TruthValue::Unknown, TruthValue::Unknown]);
}

#[test]
fn decoupled_full_plan_checkpoint_matches_existing_bytes() {
    use myrmeon_core::strategy::{StrategyEngine, WorkerState};
    let registry = builtins::registry().unwrap();
    let plan = plan();
    let a = binding("a", SECOND);
    let b = binding("b", 0);
    let manifest = StrategyManifest::component_plan_manifest(
        "freshness-audit", "1.0.0", plan.clone(), vec![a.clone(), b.clone()],
        vec![ChannelKind::BookSnapshot], Product::Spot,
        vec!["READ_MARKET".into(), "SPOT_IOC".into()], &registry,
    ).unwrap();
    let mut engine = ComponentPlanEngine::new(program()).unwrap();
    engine.set_execution_scope(ExecutionScope {
        venue: b.venue.clone(), instrument: b.instrument.clone(), product: Product::Spot,
    }).unwrap();
    engine.install_component_plan(&manifest, &plan, &registry, ComponentLimits::default()).unwrap();
    let mut state = WorkerState::default();
    assert!(engine.apply_market_event(&event(a, SECOND)).unwrap());
    let expected = StrategyEngine::snapshot(&engine, &state);
    let frozen = engine.freeze_checkpoint(&state);
    assert!(engine.apply_market_event(&event(b, 11 * SECOND)).unwrap());
    state.accepted_cursor = 19;
    assert_ne!(StrategyEngine::snapshot(&engine, &state), expected);
    let actual = std::thread::spawn(move || frozen.materialize().canonical_bytes()).join().unwrap();
    assert_eq!(actual, expected);
}

#[test]
fn zero_ttl_stateful_composition_uses_both_sources_only_in_the_current_batch() {
    let registry = builtins::registry().unwrap();
    let mut plan = plan();
    plan.instances[0].component_id = "ema.standard".into();
    plan.instances[0].parameters = Json::object().set("period", Json::int(3));
    let a = binding("a", 0);
    let b = binding("b", 0);
    let manifest = StrategyManifest::component_plan_manifest(
        "freshness-audit", "1.0.0", plan.clone(), vec![a.clone(), b.clone()],
        vec![ChannelKind::BookSnapshot], Product::Spot,
        vec!["READ_MARKET".into(), "SPOT_IOC".into()], &registry,
    ).unwrap();
    let mut engine = ComponentPlanEngine::new(program()).unwrap();
    engine.set_execution_scope(ExecutionScope {
        venue: b.venue.clone(), instrument: b.instrument.clone(), product: Product::Spot,
    }).unwrap();
    engine.install_component_plan(&manifest, &plan, &registry, ComponentLimits::default()).unwrap();

    assert!(engine.apply_market_event(&event(a.clone(), SECOND)).unwrap());
    let now = 11 * SECOND;
    let mut warmup = event(a.clone(), 2 * SECOND);
    warmup.source_sequence = 2;
    warmup.native_occurrence_id = "a:2".into();
    assert!(engine.apply_market_event(&warmup).unwrap());
    let mut a_event = event(a, now);
    a_event.source_sequence = 3;
    a_event.native_occurrence_id = "a:3".into();
    if let MarketPayload::Book { asks, update_id, .. } = &mut a_event.payload {
        asks[0].price = Price::parse("103").unwrap();
        *update_id = Some(3);
    }
    let b_event = event(b, now);
    assert!(engine.apply_market_event(&a_event).unwrap());
    assert!(engine.apply_market_event(&b_event).unwrap());

    let mut step = input(b_event);
    assert_eq!(engine.evaluate_rule_truths(&step, now).unwrap(),
        [TruthValue::Unknown, TruthValue::Unknown]);
    step.events.insert(0, a_event);
    assert_eq!(engine.evaluate_rule_truths(&step, now).unwrap(),
        [TruthValue::True, TruthValue::True]);
}

#[test]
fn adaptive_exit_uses_book_basis_and_guards_actual_projection() {
    use myrmeon_core::strategy::{EconomicInputs, EconomicField, WorkerState};
    use myrmeon_core::time::VirtualClock;
    use myrmeon_core::event::Action;
    let registry=builtins::registry().unwrap();
    let plan=plan();
    let b=binding("b",0);
    let manifest=StrategyManifest::component_plan_manifest(
        "freshness-audit","1.0.0",plan.clone(),vec![binding("a",SECOND),b.clone()],
        vec![ChannelKind::BookSnapshot],Product::Spot,
        vec!["READ_MARKET".into(),"SPOT_IOC".into()],&registry).unwrap();
    let avg=Operand::Economic(EconomicField::AverageEntry);
    let program=Program {rules:vec![
        Rule{id:"state".into(),when:Expr::Always,action:RuleAction::SetState{name:"line".into(),
            value:Operand::AdaptiveEma{register:"line".into(),input:Box::new(Operand::BestBid),
                period:Box::new(Operand::Const(200000000)),max_period:10}}},
        Rule{id:"exit".into(),when:Expr::Compare{left:avg,op:CmpOp::Gt,right:Operand::BestBid},
            action:RuleAction::TargetPosition{quantity:Operand::Const(0),price_offset_bps:0}}]};
    assert_eq!(Program::from_json(&program.to_json()).unwrap(),program);
    for (entry, projected, exit) in [("105",Some(100000000),true),("95",Some(100000000),false),("105",None,false)] {
        let mut engine=ComponentPlanEngine::new(program.clone()).unwrap();
        engine.set_execution_scope(ExecutionScope{venue:b.venue.clone(),instrument:b.instrument.clone(),product:Product::Spot}).unwrap();
        engine.install_component_plan(&manifest,&plan,&registry,ComponentLimits::default()).unwrap();
        let mut v=input(event(b.clone(),SECOND));
        let mut row=Json::object();
        for key in ["POSITION_COST_BASIS","REALIZED_PNL","CASH_RESERVED","PROJECTED_POSITION","PENDING_NET_QUANTITY","UNREALIZED_PNL","EXECUTION_SCOPE_EQUITY"] {
            row=row.set(key,Json::Null);
        }
        v.account.economic=EconomicInputs::decode(&row.set("OPEN_ORDER_QUANTITY",Json::str("0")).set("POSITION_AVG_ENTRY_PRICE",Json::str(entry)));
        v.account.position=100000000;
        v.account.projected_position=projected;
        let clock=VirtualClock::new(v.logical_time.timeline_id.clone(),SECOND);
        let draft=engine.on_event_with_execution(&mut WorkerState::default(),&v,&clock,Some(&v.cut)).unwrap();
        assert_eq!(matches!(draft.actions.as_slice(),[Action::PlaceIoc{side:myrmeon_core::ids::Side::Sell,..}]),exit);
        assert_eq!(draft.position_guard.is_some(),exit);
        assert_eq!(engine.protection_leg(),None);
    }
}

#[test]
fn protective_exit_has_priority_and_only_sells_remaining_position() {
    use myrmeon_core::strategy::{EconomicInputs, EconomicField, WorkerState};
    use myrmeon_core::time::VirtualClock;
    use myrmeon_core::event::Action;
    let registry=builtins::registry().unwrap();
    let plan=plan();
    let b=binding("b",0);
    let manifest=StrategyManifest::component_plan_manifest(
        "freshness-audit","1.0.0",plan.clone(),vec![binding("a",SECOND),b.clone()],
        vec![ChannelKind::BookSnapshot],Product::Spot,
        vec!["READ_MARKET".into(),"SPOT_IOC".into()],&registry).unwrap();
    let avg=Operand::Economic(EconomicField::AverageEntry);
    let program=Program {rules:vec![
        Rule{id:"state".into(),when:Expr::Always,action:RuleAction::SetState{name:"line".into(),
            value:Operand::AdaptiveEma{register:"line".into(),input:Box::new(Operand::BestBid),
                period:Box::new(Operand::Const(200000000)),max_period:10}}},
        Rule{id:"add".into(),when:Expr::Always,action:RuleAction::TargetPosition{quantity:Operand::Const(300000000),price_offset_bps:0}},
        Rule{id:"guard".into(),when:Expr::Always,action:RuleAction::Protect{
          stop:Operand::Calc{left:Box::new(avg.clone()),right:Box::new(Operand::Const(100000000)),op:myrmeon_core::strategy::Arithmetic::Sub},
          take:Operand::Calc{left:Box::new(avg),right:Box::new(Operand::Const(100000000)),op:myrmeon_core::strategy::Arithmetic::Add},price_offset_bps:0}}]};
    assert!(EconomicInputs::requested(&program.to_json()));
    assert_eq!(Program::from_json(&program.to_json()).unwrap(),program);
    for (entry, projected, exit) in [("105",Some(40000000),true),("95",Some(40000000),true),("105",None,false),("95",Some(30000000),false)] {
        let mut engine=ComponentPlanEngine::new(program.clone()).unwrap();
        engine.set_execution_scope(ExecutionScope{venue:b.venue.clone(),instrument:b.instrument.clone(),product:Product::Spot}).unwrap();
        engine.install_component_plan(&manifest,&plan,&registry,ComponentLimits::default()).unwrap();
        let mut v=input(event(b.clone(),SECOND));
        let mut row=Json::object();
        for key in ["POSITION_COST_BASIS","REALIZED_PNL","CASH_RESERVED","PROJECTED_POSITION","PENDING_NET_QUANTITY","UNREALIZED_PNL","EXECUTION_SCOPE_EQUITY"] {
            row=row.set(key,Json::Null);
        }
        v.account.economic=EconomicInputs::decode(&row.set("OPEN_ORDER_QUANTITY",Json::str("0")).set("POSITION_AVG_ENTRY_PRICE",Json::str(entry)));
        v.account.position=40000000;
        v.account.projected_position=projected;
        let clock=VirtualClock::new(v.logical_time.timeline_id.clone(),SECOND);
        let draft=engine.on_event_with_execution(&mut WorkerState::default(),&v,&clock,Some(&v.cut)).unwrap();
        assert_eq!(matches!(draft.actions.as_slice(),[Action::PlaceIoc{side:myrmeon_core::ids::Side::Sell,..}]),exit);
        if exit {
            assert!(matches!(draft.actions.as_slice(),[Action::PlaceIoc{qty,..}] if qty.raw()==40000000));
        }else{ assert!(matches!(draft.actions.as_slice(),[Action::NoOrder])); }
        assert_eq!(draft.position_guard.is_some(),exit);
        assert_eq!(engine.protection_leg(),exit.then_some(if entry=="105" {"STOP"} else {"TAKE"}));
    }
}
