//! MC-W4 cross-mode equivalence harness (acceptance MC03 / MC08 / REP01-REP04).
//!
//! Each scenario runs the SAME visible historical event stream through the SAME
//! production component-plan stack:
//!
//! ```text
//! HistoricalEventStream -> ReplayDriver (PIT order + VirtualClock)
//!     -> ComponentPlanEngine (builtins registry + CompiledPlan from CalculationPlan)
//!     -> StrategyEngine::on_event -> EconomicCore::admit
//! ```
//!
//! Backtest vs in-process Paper differ ONLY in the driver/session boundary
//! (`PlanDriverBoundary`) and in `Mode`; the in-process Paper boundary additionally
//! snapshots and restores the engine state across steps to model Paper session
//! persistence. Transport/execution differences are excluded from the semantic digests
//! by design (MC-04: equal feature/intent/economic semantics, execution may differ).
//!
//! No indicator, strategy IR or financial implementation exists in this harness.

use myrmeon_core::component::{
    CalculationPlan, ComponentInstance, ComponentLimits, InputBinding, InputSource,
};
use myrmeon_core::error::EconError;
use myrmeon_core::ids::{InstrumentId, Mode, Product, VenueId};
use myrmeon_core::json::Json;
use myrmeon_core::market::{ChannelKind, SourceBinding};
use myrmeon_core::strategy::builtins;
use myrmeon_core::strategy::{
    validate_component_plan, ExecutionScope, Program, StrategyManifest,
};
use myrmeon_runtime::backtest::{
    run_plan, BacktestConfig, PlanDriverBoundary, PlanExecutionModel, PlanSemanticSummary,
};
use std::path::{Path, PathBuf};

fn candidate_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .expect("candidate root")
}

fn config_path(name: &str) -> PathBuf {
    candidate_root()
        .join("evidence/mc-replay/configs")
        .join(name)
}

fn load_config(name: &str) -> BacktestConfig {
    BacktestConfig::load(&config_path(name)).expect("scenario config loads")
}

fn run(
    config: &BacktestConfig,
    mode: Mode,
    execution: PlanExecutionModel,
    boundary: PlanDriverBoundary,
) -> PlanSemanticSummary {
    run_plan(config, mode, execution, boundary).expect("plan replay runs")
}

fn backtest_semantic(config: &BacktestConfig) -> PlanSemanticSummary {
    run(
        config,
        Mode::Backtest,
        PlanExecutionModel::NoExecution,
        PlanDriverBoundary::Backtest,
    )
}

fn paper_semantic(config: &BacktestConfig) -> PlanSemanticSummary {
    run(
        config,
        Mode::Paper,
        PlanExecutionModel::NoExecution,
        PlanDriverBoundary::PaperPersisted,
    )
}

fn int_field(value: &Json, key: &str) -> i64 {
    value.int_field(key).expect("integer field")
}

fn value_numeric(values: &Json, instance_id: &str) -> Option<Json> {
    values.as_array().and_then(|items| {
        items
            .iter()
            .find(|item| item.str_field("instance_id").ok() == Some(instance_id))
            .map(|item| item.get("value").expect("value").clone())
    })
}

fn numeric_of(value: &Json) -> Option<i128> {
    value
        .get("numeric")
        .and_then(Json::as_str)
        .and_then(|text| myrmeon_core::fixed::Cash::parse(text).ok())
        .map(|cash| cash.raw())
}

/// MC08/REP01-REP04: same artifact + visible events + initial state => identical
/// component trace, intents and economic semantics across Backtest and in-process Paper.
#[test]
fn three_scenarios_have_identical_semantic_digests_across_modes() {
    let scenarios = [
        "mc-a-zero-component.json",
        "mc-b-ema-spread.json",
        "mc-c-spot-perp-funding.json",
    ];
    let mut evidence_scenarios = Vec::new();
    for name in scenarios {
        let config = load_config(name);
        let backtest = backtest_semantic(&config);
        let paper = paper_semantic(&config);

        assert_eq!(
            backtest.component_digest, paper.component_digest,
            "{name}: component trace digest must be identical"
        );
        assert_eq!(
            backtest.intent_digest, paper.intent_digest,
            "{name}: decision intent digest must be identical"
        );
        assert_eq!(
            backtest.economic_digest, paper.economic_digest,
            "{name}: economic semantic digest must be identical"
        );
        assert_eq!(
            backtest.component_trace, paper.component_trace,
            "{name}: full component values per visible event must be identical"
        );
        assert_eq!(
            backtest.intent_trace, paper.intent_trace,
            "{name}: full intent trace must be identical"
        );
        assert_eq!(
            backtest.economic_trace, paper.economic_trace,
            "{name}: full economic admission trace must be identical"
        );
        assert_eq!(backtest.component_values, paper.component_values);
        assert_eq!(backtest.component_calls, paper.component_calls);

        let backtest_report = &backtest.report;
        let paper_report = &paper.report;
        for key in [
            "plan_digest",
            "manifest_digest",
            "program_digest",
            "artifact_digest",
            "visible_event_stream_digest",
            "source_digests",
            "market_events",
            "orders",
            "component_values",
            "component_calls",
        ] {
            assert_eq!(
                backtest_report.get(key),
                paper_report.get(key),
                "{name}: report field {key} must be mode-independent"
            );
        }
        assert_eq!(
            backtest_report.str_field("mode").unwrap(),
            "BACKTEST",
            "backtest run must record BACKTEST"
        );
        assert_eq!(
            paper_report.str_field("mode").unwrap(),
            "PAPER",
            "paper run must record PAPER"
        );
        evidence_scenarios.push(
            Json::object()
                .set("config", Json::str(config_path(name).display().to_string()))
                .set("scenario", Json::str(name))
                .set("plan_digest", Json::str(backtest.report.str_field("plan_digest").unwrap().to_string()))
                .set(
                    "manifest_digest",
                    Json::str(backtest.report.str_field("manifest_digest").unwrap().to_string()),
                )
                .set(
                    "visible_event_stream_digest",
                    Json::str(
                        backtest
                            .report
                            .str_field("visible_event_stream_digest")
                            .unwrap()
                            .to_string(),
                    ),
                )
                .set("component_digest", Json::str(backtest.component_digest.clone()))
                .set("intent_digest", Json::str(backtest.intent_digest.clone()))
                .set(
                    "economic_semantic_digest",
                    Json::str(backtest.economic_digest.clone()),
                )
                .set(
                    "paper_component_digest",
                    Json::str(paper.component_digest.clone()),
                )
                .set("paper_intent_digest", Json::str(paper.intent_digest.clone()))
                .set(
                    "paper_economic_semantic_digest",
                    Json::str(paper.economic_digest.clone()),
                )
                .set("equal", Json::Bool(true))
                .set("component_values", backtest.component_values.clone())
                .set("component_calls", backtest.component_calls.clone())
                .set("market_events", Json::int(int_field(backtest_report, "market_events")))
                .set("orders", Json::int(int_field(backtest_report, "orders"))),
        );
    }
    let report = Json::object()
        .set("schema", Json::str("myrmeon-mc-cross-mode-equivalence/1"))
        .set(
            "description",
            Json::str(
                "Same historical visible event stream + same plan/manifest/registry/engine/core; \
                 Backtest vs in-process Paper boundary; execution excluded.",
            ),
        )
        .set("scenarios", Json::array(evidence_scenarios));
    std::fs::write(
        candidate_root().join("evidence/mc-replay/equivalence-report.json"),
        report.canonical_string(),
    )
    .expect("equivalence evidence written");
}

/// REP04/MC05: execution results are allowed to differ while the component trace of the
/// same visible market input stays identical.
#[test]
fn execution_results_may_differ_without_changing_component_trace() {
    let config = load_config("mc-c-spot-perp-funding.json");
    let semantic = backtest_semantic(&config);
    let executed = run(
        &config,
        Mode::Backtest,
        PlanExecutionModel::SimulatedIoc,
        PlanDriverBoundary::Backtest,
    );
    assert_eq!(
        semantic.component_digest, executed.component_digest,
        "fills must not change the component-value trace for the same visible events"
    );
    // The archived B13 tick is binding. Both limit prices (101.0505) are off-grid.
    assert_eq!(int_field(&executed.report, "fills"), 0);
    let attempts = executed.report.get("orders_log").unwrap().as_array().unwrap();
    assert_eq!(attempts.len(), 2);
    assert!(attempts.iter().all(|row| row.str_field("venue_disposition").ok() == Some("PRICE_TICK")));
    assert_eq!(int_field(&executed.report, "orders"), 2);
    assert_eq!(
        int_field(&semantic.report, "fills"),
        0,
        "semantic segment performs no venue matching"
    );
    // Execution results (ledger/account state) do differ; that is explicitly allowed.
    assert_ne!(
        semantic.report.get("ledger_digest"),
        executed.report.get("ledger_digest"),
        "execution results may differ between runs"
    );
    // The mode-independent component digests still match the Paper run of the same input.
    let paper = paper_semantic(&config);
    assert_eq!(semantic.component_digest, paper.component_digest);
}

/// MC03: a zero-component raw-field strategy installs with no fast/slow EMA fields and
/// never calls any component; raw declared fields drive the decisions.
#[test]
fn zero_component_raw_field_strategy_runs_with_no_component_calls() {
    let config = load_config("mc-a-zero-component.json");
    let summary = backtest_semantic(&config);
    let calls = &summary.component_calls;
    assert_eq!(int_field(calls, "total_component_calls"), 0);
    // `plan_updates` counts the applied market facts through the plan path, not component
    // calls: every visible event was delivered exactly once.
    assert_eq!(
        int_field(calls, "plan_updates"),
        int_field(&summary.report, "market_events")
    );
    assert_eq!(
        int_field(calls, "unselected_component_calls"),
        0,
        "no undeclared/unselected component may be called"
    );
    assert_eq!(
        calls
            .get("instances")
            .and_then(Json::as_array)
            .map(Vec::len),
        Some(0)
    );
    assert_eq!(
        summary
            .component_values
            .as_array()
            .map(Vec::len),
        Some(0)
    );
    assert!(
        int_field(&summary.report, "orders") > 0,
        "declared raw fields must be able to drive orders without any component"
    );
    // Registry still exposes the full built-in catalogue; none of it was selected.
    let selected: Vec<bool> = calls
        .get("registry_components")
        .and_then(Json::as_array)
        .expect("registry components")
        .iter()
        .map(|item| item.bool_field("selected").expect("selected flag"))
        .collect();
    assert!(selected.len() >= 5, "built-in catalogue must be registered");
    assert!(selected.iter().all(|selected| !selected));
}

/// MC03: only declared component instances update, on their declared channels only.
#[test]
fn only_declared_components_update_on_declared_channels() {
    let config = load_config("mc-b-ema-spread.json");
    let summary = backtest_semantic(&config);
    let calls = &summary.component_calls;
    let instance_calls: Vec<(String, i64)> = calls
        .get("instances")
        .and_then(Json::as_array)
        .expect("instances")
        .iter()
        .map(|item| {
            (
                item.str_field("instance_id").unwrap().to_string(),
                int_field(item, "calls"),
            )
        })
        .collect();
    assert_eq!(
        instance_calls.iter().map(|(_, calls)| *calls).sum::<i64>(),
        int_field(calls, "total_component_calls")
    );
    // 600 book snapshots + 600 observations. Each component instance's compiled update
    // channels are narrowed to the channels its bound fields can arrive on, so the EMA
    // bound to Observation `close` is sampled exactly once per observation and the spread
    // component exactly once per book snapshot (never both on the same event).
    assert_eq!(instance_calls.len(), 2);
    for (instance, calls) in &instance_calls {
        match instance.as_str() {
            "ema" => assert_eq!(*calls, 600, "ema updates only on its bound observation"),
            "spread" => assert_eq!(*calls, 600, "spread updates only on book snapshots"),
            other => panic!("unexpected declared instance {other}"),
        }
    }
    // Registry components that the plan did not select are never instantiated/called.
    let registry = calls
        .get("registry_components")
        .and_then(Json::as_array)
        .expect("registry");
    let selected_count = registry
        .iter()
        .filter(|item| item.bool_field("selected").unwrap_or(false))
        .count();
    assert_eq!(selected_count, 2);
    assert!(registry.len() > selected_count);
}

/// MC05/REP02: the historical adapter never exposes a future Perp funding value to an
/// earlier Spot decision, and the plan engine leaves the value absent/UNKNOWN.
#[test]
fn future_perp_funding_is_unknown_at_an_earlier_spot_decision() {
    let config = load_config("mc-pit-visibility-negative.json");
    let summary = run(
        &config,
        Mode::Backtest,
        PlanExecutionModel::SimulatedIoc,
        PlanDriverBoundary::Backtest,
    );
    assert_eq!(int_field(&summary.report, "market_events"), 3);
    // Step 1 is the Spot book available at t=2s; the funding occurrence at t=1s is only
    // available at t=3s, so it must not exist as a component value yet.
    let first_values = summary.component_trace[0].get("values").expect("values");
    assert!(value_numeric(first_values, "funding").is_none());
    // The decision at t=2s must be a no-order admission (funding UNKNOWN -> Kleene UNKNOWN),
    // never a trade. `ACCEPTED_NO_ORDER` is the economic admission of `Action::NoOrder`.
    assert_eq!(summary.intent_trace[0].bool_field("decision").unwrap(), true);
    assert_eq!(int_field(&summary.economic_trace[0], "order_count"), 0);
    assert_eq!(
        summary.economic_trace[0].str_field("disposition").unwrap(),
        "ACCEPTED_NO_ORDER"
    );
    // The funding event itself is not a declared decision channel, so it never creates a
    // decision proposal (intent trace records one entry per visible step; decision=false).
    assert_eq!(summary.intent_trace.len(), 3);
    assert_eq!(summary.intent_trace[1].bool_field("decision").unwrap(), false);
    // Only after the funding value is visible (t=3s) does the t=3.5s Spot decision trade.
    assert_eq!(
        summary.economic_trace[1].str_field("disposition").unwrap(),
        "ACCEPTED_ORDERS"
    );
    assert_eq!(int_field(&summary.report, "orders"), 1);
}

/// MC05: stale cross-source data becomes UNKNOWN by declared freshness instead of being
/// silently reused, and the newer stale-age value is never replaced by a future one.
#[test]
fn stale_cross_source_funding_is_unknown_and_no_future_value_is_leaked() {
    let config = load_config("mc-c-spot-perp-funding.json");
    let summary = run(
        &config,
        Mode::Backtest,
        PlanExecutionModel::NoExecution,
        PlanDriverBoundary::Backtest,
    );
    let funding_values: Vec<Option<Json>> = summary
        .component_trace
        .iter()
        .map(|step| value_numeric(step.get("values").expect("values"), "funding"))
        .collect();
    // funding row 1 (+0.00015) is visible from t=3s; row 2 (-0.0002) only from t=14s.
    assert_eq!(
        funding_values[1].as_ref().and_then(numeric_of),
        Some(15_000),
        "t=5s book decision sees only the visible +0.00015 funding"
    );
    assert_eq!(
        funding_values[3].as_ref().and_then(numeric_of),
        Some(15_000),
        "t=13s decision still holds +0.00015: the t=10s occurrence is not yet available"
    );
    assert_ne!(
        funding_values[3].as_ref().and_then(numeric_of),
        Some(-20_000),
        "future funding must not leak into an earlier decision"
    );
    // The archival asks narrow from two levels to one. That independently suppresses
    // the original two-level trigger, even though the funding source still advances.
    assert_eq!(summary.economic_trace.len(), 2);
    let spread = value_numeric(summary.component_trace[3].get("values").unwrap(), "spread_ratio").unwrap();
    assert_ne!(spread.str_field("state").unwrap(), "READY");
    assert_eq!(
        funding_values[5].as_ref().and_then(numeric_of),
        Some(-20_000),
        "once available, the new funding row becomes the visible value"
    );
    // NoExecution has no inventory, so the negative-funding sell rule stays FALSE; the
    // t=5s and t=9s positive-funding buys were admitted (2 orders, 0 fills).
    // Isolate the funding-freshness rule using the same recorded bytes and a strategy
    // that explicitly requires only the visible best level throughout.
    let mut top_only = config.clone();
    for binding in &mut top_only.source_bindings {
        if binding.alias == "b13-spot-book" { binding.required_depth = 1; }
    }
    for source in &mut top_only.historical_feeds {
        if source.binding.alias == "b13-spot-book" { source.binding.required_depth = 1; }
    }
    let level_one = backtest_semantic(&top_only);
    assert_eq!(level_one.economic_trace.len(), 4);
    assert_eq!(level_one.economic_trace[2].str_field("disposition").unwrap(), "ACCEPTED_NO_ORDER");
    assert_eq!(level_one.economic_trace[3].str_field("disposition").unwrap(), "ACCEPTED_NO_ORDER");
    assert_eq!(int_field(&summary.report, "orders"), 2);
    assert_eq!(int_field(&summary.report, "fills"), 0);
}

fn binding(
    alias: &str,
    channel: ChannelKind,
    fields: &[&str],
    freshness_ns: i64,
) -> SourceBinding {
    SourceBinding {
        alias: alias.to_string(),
        venue: VenueId::new("sim-spot").unwrap(),
        product: Product::Spot,
        instrument: InstrumentId::new("BTCUSDT").unwrap(),
        channel,
        schema_version: "synthetic-spot/1".to_string(),
        required_fields: fields.iter().map(|field| field.to_string()).collect(),
        required_depth: 1,
        freshness_ns,
        authorized_scope: "data:spot:read".to_string(),
    }
}

fn instance(
    instance_id: &str,
    component_id: &str,
    parameters: Json,
    inputs: Vec<(&str, &str, &str)>,
) -> ComponentInstance {
    ComponentInstance {
        instance_id: instance_id.to_string(),
        component_id: component_id.to_string(),
        semantic_version: "1".to_string(),
        parameters,
        inputs: inputs
            .into_iter()
            .map(|(port, alias, field)| InputBinding {
                port: port.to_string(),
                source: InputSource::SourceField {
                    alias: alias.to_string(),
                    field: field.to_string(),
                },
            })
            .collect(),
    }
}

fn program_from(rules: &str) -> Program {
    Program::from_json(&Json::parse(rules).unwrap()).unwrap()
}

fn scope() -> ExecutionScope {
    ExecutionScope {
        venue: VenueId::new("sim-spot").unwrap(),
        instrument: InstrumentId::new("BTCUSDT").unwrap(),
        product: Product::Spot,
    }
}

/// MC03: unknown component/version, cycle, undeclared source, missing port, wrong
/// channel, undeclared rule operand and resource bound all fail before any event.
#[test]
fn mc03_plan_validation_rejects_invalid_plans() {
    let registry = builtins::registry().unwrap();
    let bindings = vec![
        binding(
            "spot-book",
            ChannelKind::BookSnapshot,
            &["bids", "asks", "best_bid", "best_ask"],
            0,
        ),
        binding(
            "spot-last",
            ChannelKind::Observation,
            &["close"],
            150_000_000,
        ),
    ];
    let program = program_from(
        r#"{"rules":[{"id":"buy","when":{"kind":"ALWAYS"},"action":{"kind":"BUY_IOC","cash_bps":100,"price_offset_bps":0}}]}"#,
    );
    let valid_plan = CalculationPlan {
        plan_id: "valid".into(),
        artifact_digest: myrmeon_core::ids::Digest::ZERO,
        instances: vec![instance(
            "ema",
            "ema.standard",
            Json::object().set("period", Json::int(3)),
            vec![("in", "spot-last", "close")],
        )],
        edges: vec![],
        max_nodes: 4,
        max_depth: 2,
    };
    // Sanity: the valid plan installs.
    let manifest = StrategyManifest::component_plan_manifest(
        "mc-validate",
        "1.0.0",
        valid_plan.clone(),
        bindings.clone(),
        vec![ChannelKind::Observation],
        Product::Spot,
        vec!["READ_MARKET".into(), "SPOT_IOC".into()],
        &registry,
    )
    .unwrap();
    validate_component_plan(
        &manifest,
        &valid_plan,
        &registry,
        ComponentLimits::default(),
        &program,
        Some(&scope()),
    )
    .unwrap();

    // 1. Unknown component/version is rejected at manifest build and at compile.
    assert!(StrategyManifest::component_plan_manifest(
        "mc-validate",
        "1.0.0",
        CalculationPlan {
            plan_id: "unknown".into(),
            artifact_digest: myrmeon_core::ids::Digest::ZERO,
            instances: vec![instance("x", "does.not.exist", Json::object(), vec![])],
            edges: vec![],
            max_nodes: 4,
            max_depth: 2,
        },
        bindings.clone(),
        vec![],
        Product::Spot,
        vec!["READ_MARKET".into(), "SPOT_IOC".into()],
        &registry,
    )
    .is_err());

    // 2. Cycle between two declared instances is rejected.
    let cycle_plan = CalculationPlan {
        plan_id: "cycle".into(),
        artifact_digest: myrmeon_core::ids::Digest::ZERO,
        instances: vec![
            instance(
                "a",
                "ema.standard",
                Json::object().set("period", Json::int(3)),
                vec![("in", "spot-last", "close")],
            ),
            instance(
                "b",
                "ema.standard",
                Json::object().set("period", Json::int(3)),
                vec![("in", "spot-last", "close")],
            ),
        ],
        edges: vec![("a".into(), "b".into()), ("b".into(), "a".into())],
        max_nodes: 4,
        max_depth: 2,
    };
    let cycle_error = StrategyManifest::component_plan_manifest(
        "mc-validate", "1.0.0", cycle_plan, bindings.clone(), vec![],
        Product::Spot, vec!["READ_MARKET".into(), "SPOT_IOC".into()], &registry,
    ).expect_err("manifest sizing must reject a cyclic graph before installation");
    assert!(cycle_error.to_string().contains("cycle"));

    // 3. Undeclared source alias / 4. missing required port / 5. wrong channel.
    let bad_binding_plan = CalculationPlan {
        plan_id: "bad-binding".into(),
        artifact_digest: myrmeon_core::ids::Digest::ZERO,
        instances: vec![instance(
            "spread",
            "spread",
            Json::object(),
            vec![("bid", "not-declared", "best_bid"), ("ask", "spot-book", "best_ask")],
        )],
        edges: vec![],
        max_nodes: 4,
        max_depth: 2,
    };
    let bad_manifest = StrategyManifest::component_plan_manifest(
        "mc-validate",
        "1.0.0",
        bad_binding_plan.clone(),
        bindings.clone(),
        vec![ChannelKind::BookSnapshot],
        Product::Spot,
        vec!["READ_MARKET".into(), "SPOT_IOC".into()],
        &registry,
    )
    .unwrap();
    assert!(validate_component_plan(
        &bad_manifest,
        &bad_binding_plan,
        &registry,
        ComponentLimits::default(),
        &program,
        Some(&scope()),
    )
    .is_err());

    let missing_port_plan = CalculationPlan {
        plan_id: "missing-port".into(),
        artifact_digest: myrmeon_core::ids::Digest::ZERO,
        instances: vec![instance(
            "spread",
            "spread",
            Json::object(),
            vec![("bid", "spot-book", "best_bid")],
        )],
        edges: vec![],
        max_nodes: 4,
        max_depth: 2,
    };
    let missing_port = StrategyManifest::component_plan_manifest(
        "mc-validate", "1.0.0", missing_port_plan, bindings.clone(), vec![ChannelKind::BookSnapshot],
        Product::Spot, vec!["READ_MARKET".into(), "SPOT_IOC".into()], &registry,
    ).expect_err("an unbound required input must fail at manifest sizing");
    assert!(missing_port.to_string().contains("port ask"));

    let wrong_channel_plan = CalculationPlan {
        plan_id: "wrong-channel".into(),
        artifact_digest: myrmeon_core::ids::Digest::ZERO,
        instances: vec![instance(
            "spread",
            "spread",
            Json::object(),
            vec![
                ("bid", "spot-last", "close"),
                ("ask", "spot-last", "close"),
            ],
        )],
        edges: vec![],
        max_nodes: 4,
        max_depth: 2,
    };
    let wrong_channel_manifest = StrategyManifest::component_plan_manifest(
        "mc-validate",
        "1.0.0",
        wrong_channel_plan.clone(),
        bindings.clone(),
        vec![ChannelKind::Observation],
        Product::Spot,
        vec!["READ_MARKET".into(), "SPOT_IOC".into()],
        &registry,
    )
    .unwrap();
    assert!(validate_component_plan(
        &wrong_channel_manifest,
        &wrong_channel_plan,
        &registry,
        ComponentLimits::default(),
        &program,
        Some(&scope()),
    )
    .is_err());

    // 6. Rule operand references an undeclared component instance.
    let ghost_program = program_from(
        r#"{"rules":[{"id":"ghost","when":{"kind":"COMPARE","left":{"kind":"COMPONENT","instance_id":"ghost"},"op":"GT","right":{"kind":"CONST","value":"0"}},"action":{"kind":"NO_ORDER"}}]}"#,
    );
    let ghost_plan = CalculationPlan {
        plan_id: "ghost".into(),
        artifact_digest: myrmeon_core::ids::Digest::ZERO,
        instances: vec![instance(
            "ema",
            "ema.standard",
            Json::object().set("period", Json::int(3)),
            vec![("in", "spot-last", "close")],
        )],
        edges: vec![],
        max_nodes: 4,
        max_depth: 2,
    };
    let ghost_manifest = StrategyManifest::component_plan_manifest(
        "mc-validate",
        "1.0.0",
        ghost_plan.clone(),
        bindings.clone(),
        vec![],
        Product::Spot,
        vec!["READ_MARKET".into()],
        &registry,
    )
    .unwrap();
    assert!(validate_component_plan(
        &ghost_manifest,
        &ghost_plan,
        &registry,
        ComponentLimits::default(),
        &ghost_program,
        Some(&scope()),
    )
    .is_err());

    // 7. Bounded node count is enforced.
    let too_many = CalculationPlan {
        plan_id: "nodes".into(),
        artifact_digest: myrmeon_core::ids::Digest::ZERO,
        instances: vec![
            instance(
                "a",
                "ema.standard",
                Json::object().set("period", Json::int(3)),
                vec![("in", "spot-last", "close")],
            ),
            instance(
                "b",
                "ema.standard",
                Json::object().set("period", Json::int(3)),
                vec![("in", "spot-last", "close")],
            ),
        ],
        edges: vec![],
        max_nodes: 4,
        max_depth: 2,
    };
    let too_many_manifest = StrategyManifest::component_plan_manifest(
        "mc-validate",
        "1.0.0",
        too_many.clone(),
        bindings,
        vec![],
        Product::Spot,
        vec!["READ_MARKET".into()],
        &registry,
    )
    .unwrap();
    let limited = ComponentLimits {
        max_nodes: 1,
        max_depth: 4,
        max_state_bytes_per_node: 4096,
    };
    match validate_component_plan(
        &too_many_manifest,
        &too_many,
        &registry,
        limited,
        &program,
        Some(&scope()),
    ) {
        Err(EconError::LimitExceeded { .. }) => {}
        other => panic!("expected node limit failure, got {other:?}"),
    }
}

/// REP03: repeated replay of the same visible input yields identical digests (virtual time
/// and PIT order are deterministic; no wall clock or unordered map leaks in).
#[test]
fn repeated_runs_are_deterministic() {
    for name in [
        "mc-a-zero-component.json",
        "mc-b-ema-spread.json",
        "mc-c-spot-perp-funding.json",
    ] {
        let config = load_config(name);
        let first = backtest_semantic(&config);
        let second = backtest_semantic(&config);
        assert_eq!(first.component_digest, second.component_digest, "{name}");
        assert_eq!(first.intent_digest, second.intent_digest, "{name}");
        assert_eq!(first.economic_digest, second.economic_digest, "{name}");
    }
}

#[test]
fn online_direction_training_drives_orders_and_restores_on_historical_replay() {
    let mut config = load_config("mc-b-ema-spread.json");
    let mut plan = config.component_plan.take().unwrap();
    plan.instances = vec![instance(
        "next_up", "online.direction_probability", Json::object(),
        vec![("in", "spot-last", "close")],
    )];
    config.manifest = StrategyManifest::component_plan_manifest(
        &config.strategy_id, &config.strategy_version, plan.clone(),
        config.source_bindings.clone(), config.decision_triggers.clone(),
        Product::Spot, config.authorized_capabilities.clone(), &builtins::registry().unwrap(),
    ).unwrap();
    config.program = program_from(r#"{"rules":[{"id":"learned_buy","when":{"kind":"COMPARE","left":{"kind":"COMPONENT","instance_id":"next_up"},"op":"GT","right":{"kind":"CONST","value":"0.6"}},"action":{"kind":"BUY_IOC","cash_bps":100,"price_offset_bps":0}}]}"#);
    config.component_plan = Some(plan);
    let backtest = backtest_semantic(&config);
    let recovered = paper_semantic(&config);
    assert_eq!(backtest.component_trace, recovered.component_trace);
    assert_eq!(backtest.intent_trace, recovered.intent_trace);
    assert_eq!(backtest.economic_trace, recovered.economic_trace);
    let orders = int_field(&backtest.report, "orders");
    let mut predictions = std::collections::BTreeSet::new();
    for step in &backtest.component_trace {
        if let Some(value) = value_numeric(step.get("values").unwrap(), "next_up") {
            if let Some(p) = numeric_of(&value) { predictions.insert(p); }
        }
    }
    assert!(predictions.len() > 3);
    assert!(predictions.first().unwrap() < &60_000_000 && predictions.last().unwrap() > &60_000_000);
    assert!(orders > 0);
    eprintln!("online model: {} distinct predictions, {} admitted orders, {} visible steps, restored trace {}", predictions.len(), orders, backtest.component_trace.len(), recovered.component_digest);
}
