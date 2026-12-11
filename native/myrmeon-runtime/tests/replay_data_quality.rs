//! Task-14 replay/backtest data-quality, ABORTED-outcome and capability evidence tests.
//!
//! These tests exercise the real `myrmeon-replay` code path (`backtest::run`, the production
//! historical adapter/ReplayDriver) against the portable audit fixtures under
//! `tests/fixtures/replay-paper/` (shipped with this test crate). They prove:
//!
//! * recorded defects (cadence gaps, unknown fields, depth shortfall, short history) are
//!   propagated into the result metadata and are never silently repaired/deleted;
//! * incomplete input is refused unless the Agent explicitly accepted the exact issues,
//!   and an accepted incomplete input can never be presented as complete;
//! * deliberate early termination / resource limits produce `outcome.status = ABORTED`,
//!   never success;
//! * strategy economic performance and real-time capability are reported separately and
//!   virtual replay time is never claimed as live throughput evidence;
//! * a uniform logical-time rebase preserves PIT order and visible values exactly;
//! * a no-future-leak fixture keeps an unavailable funding value invisible to an earlier
//!   decision;
//! * the legacy dataset path consumes every row of a rising-then-falling dataset (losing
//!   periods are not filtered out of the report).

use myrmeon_core::component::CalculationPlan;
use myrmeon_core::json::Json;
use myrmeon_runtime::backtest;
use myrmeon_runtime::historical_adapter::{HistoricalFeedConfig, HistoricalFormat, HistoricalSource};
use myrmeon_core::market::{ChannelKind, SourceBinding};
use myrmeon_core::strategy::Program;
use myrmeon_core::time::TimelineId;
use std::path::{Path, PathBuf};

fn candidate_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("candidate root")
        .to_path_buf()
}

/// The portable audit-fixture root shipped with this test crate. These are self-contained
/// synthetic controlled fixtures, not private `evidence/` workspace output.
fn fixture_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("replay-paper")
}

fn config_path(name: &str) -> PathBuf {
    fixture_root().join("configs").join(name)
}

fn fixtures_dir() -> PathBuf {
    fixture_root().join("fixtures")
}

fn temp_output(tag: &str) -> PathBuf {
    // Keep test outputs inside the crate target directory: the isolated harness may not be
    // allowed to write to the system temp directory.
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("replay-paper-runs")
        .join("_unit")
        .join(format!(
            "{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
    std::fs::create_dir_all(&dir).expect("test output dir");
    dir.join("report.json")
}

fn run_config(name: &str, tag: &str) -> Json {
    let config = config_path(name);
    assert!(config.exists(), "missing config {}", config.display());
    let out = temp_output(tag);
    let report = backtest::run(&config, Some(&out)).expect("replay should complete");
    assert!(out.exists(), "report output missing for {tag}");
    report
}

fn str_field<'a>(value: &'a Json, key: &str) -> &'a str {
    value.get(key).and_then(Json::as_str).unwrap_or("")
}

fn int_field(value: &Json, key: &str) -> i64 {
    value.get(key).and_then(Json::as_i64).unwrap_or(-1)
}

fn array_field<'a>(value: &'a Json, key: &str) -> &'a [Json] {
    value
        .get(key)
        .and_then(Json::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn codes_contain(value: &Json, key: &str, code: &str) -> bool {
    array_field(value, key).iter().any(|item| match item {
        Json::Str(text) => text == code,
        _ => str_field(item, "code") == code,
    })
}

#[test]
fn gap_unknown_fields_and_depth_are_recorded_and_never_repaired() {
    let report = run_config("replay-gap-accepted.json", "gap-accepted");
    let quality = report.get("data_quality").expect("data_quality block");
    // The result must not claim complete continuous history.
    assert_eq!(str_field(quality, "status"), "INCOMPLETE");
    assert!(codes_contain(quality, "issue_codes", "DATASET_TIME_GAP"));
    assert!(codes_contain(quality, "issue_codes", "UNKNOWN_FIELDS"));
    assert_eq!(
        quality
            .get("result_may_be_presented_as_complete")
            .and_then(Json::as_bool),
        Some(false)
    );
    let acceptance = quality.get("acceptance").expect("acceptance block");
    assert_eq!(
        acceptance.get("incomplete_data_used").and_then(Json::as_bool),
        Some(true)
    );
    assert_eq!(str_field(acceptance, "accepted_by"), "AGENT");
    // Exact gap metadata: rows 100..102 removed from a 100 ms cadence -> 300 ms missing.
    let books = array_field(quality, "sources")
        .iter()
        .find(|source| str_field(source, "alias") == "spot-book")
        .expect("book source metadata");
    assert_eq!(int_field(books, "input_rows_total"), 597);
    assert_eq!(int_field(books, "consumed_events"), 597);
    let cadence = books.get("cadence").expect("cadence block");
    assert_eq!(int_field(cadence, "gap_count"), 1);
    assert_eq!(int_field(cadence, "gap_ns_total"), 300_000_000);
    let gap = &array_field(cadence, "gaps")[0];
    assert_eq!(int_field(gap, "after_sequence"), 100);
    assert_eq!(int_field(gap, "before_sequence"), 101);
    assert_eq!(int_field(gap, "delta_ns"), 400_000_000);
    assert_eq!(int_field(gap, "gap_ns"), 300_000_000);
    // Unknown column is named, never dropped silently.
    assert_eq!(int_field(books, "unknown_field_rows"), 1);
    assert!(books
        .get("unknown_fields")
        .and_then(|value| value.get("unknown_volatility_field"))
        .and_then(Json::as_i64)
        .unwrap_or(0)
        >= 1);
    // Declared-depth shortfall is reported as a warning, never padded.
    let depth = books.get("depth").expect("depth block");
    assert_eq!(int_field(depth, "required"), 5);
    assert!(int_field(depth, "shortfall_events") >= 1);
    assert!(codes_contain(quality, "warning_codes", "DECLARED_DEPTH_SHORTFALL"));
    // Accounting: every decoded row is consumed, including rows after the gap.
    let accounting = quality.get("accounting").expect("accounting block");
    assert_eq!(int_field(accounting, "input_rows_total"), 2 * 597);
    assert_eq!(int_field(accounting, "consumed_events"), 2 * 597);
    // The replay itself consumed every visible event.
    let outcome = report.get("outcome").expect("outcome");
    assert_eq!(str_field(outcome, "status"), "COMPLETE");
    assert_eq!(int_field(report.get("input").expect("input"), "stream_events"), 1194);
    assert_eq!(int_field(&report, "market_events"), 1194);
}

#[test]
fn unaccepted_incomplete_dataset_fails_closed() {
    let config = config_path("replay-gap-rejected.json");
    let out = temp_output("gap-rejected");
    let error = backtest::run(&config, Some(&out)).expect_err("must refuse incomplete input");
    let text = error.to_string();
    assert!(
        text.contains("DATA_QUALITY_NOT_ACCEPTED"),
        "unexpected error: {text}"
    );
    assert!(text.contains("DATASET_TIME_GAP"), "unexpected error: {text}");
    assert!(
        !out.exists(),
        "a refused run must not leave a report claiming a result"
    );
}

#[test]
fn short_history_is_reported_and_component_stays_not_ready() {
    let report = run_config("replay-short-history.json", "short-history");
    let quality = report.get("data_quality").expect("data_quality block");
    assert_eq!(str_field(quality, "status"), "INCOMPLETE");
    let issues = array_field(quality, "issues");
    let short = issues
        .iter()
        .find(|issue| str_field(issue, "code") == "SHORT_HISTORY")
        .expect("short history issue");
    assert_eq!(str_field(short, "instance_id"), "ema");
    assert_eq!(int_field(short, "visible_events"), 6);
    assert_ne!(str_field(short, "state"), "READY");
    assert!(!str_field(short, "reason").is_empty());
    // The component must not be silently defaulted to READY/0.
    let values = array_field(&report, "component_values");
    assert_eq!(values.len(), 1);
    let value = values[0].get("value").expect("component value");
    assert_ne!(str_field(value, "state"), "READY");
}

#[test]
fn early_termination_and_resource_limits_are_aborted_never_success() {
    let report = run_config("replay-event-limit.json", "event-limit");
    let outcome = report.get("outcome").expect("outcome");
    assert_eq!(str_field(outcome, "status"), "ABORTED");
    assert_eq!(str_field(outcome, "reason"), "EVENT_LIMIT");
    assert_eq!(
        outcome.get("aborted").and_then(Json::as_bool),
        Some(true)
    );
    assert_eq!(int_field(&report, "market_events"), 50);
    assert_eq!(int_field(report.get("input").expect("input"), "stream_events"), 1200);
    // Even an aborted result carries the bounded semantic projection it did compute.
    assert!(report.get("semantic_projection").is_some());

    let report = run_config("replay-decision-limit.json", "decision-limit");
    let outcome = report.get("outcome").expect("outcome");
    assert_eq!(str_field(outcome, "status"), "ABORTED");
    assert_eq!(str_field(outcome, "reason"), "DECISION_LIMIT");
    assert!(int_field(&report, "decisions") >= 1);
}

#[test]
fn event_limit_reports_complete_at_end_of_visible_window() {
    let root = candidate_root();
    let mut config = backtest::BacktestConfig::load(&root.join("configs/backtest-ema.json")).unwrap();
    let catalog = Json::parse(&std::fs::read_to_string(root.join("mcp/research-catalog.json")).unwrap()).unwrap();
    let dataset = array_field(&catalog, "datasets")
        .iter()
        .find(|item| str_field(item, "id") == "synthetic-spot-600")
        .unwrap();
    let source = SourceBinding::from_json(dataset.get("binding").unwrap()).unwrap();
    config.component_plan = Some(CalculationPlan::empty());
    config.program = Program { rules: Vec::new() };
    config.source_bindings = vec![source.clone()];
    config.decision_triggers = vec![ChannelKind::BookSnapshot];
    config.authorized_capabilities = vec!["READ_MARKET".into()];
    config.historical_feeds = vec![HistoricalFeedConfig {
        format: HistoricalFormat::SyntheticSpotBookJsonl,
        path: root.join("datasets/synthetic-spot-600.jsonl"),
        binding: source,
        provenance: "CONTROLLED_SYNTHETIC".into(),
        rules_version: "synthetic-spot/1".into(),
        dataset_instrument: None,
        expected_evidence_origin: None,
    }];
    // Rows 2 through 4 are visible. Row 1 is a preroll and later rows are outside the window.
    config.research_window = Some((1_700_000_000_100_000_000, 1_700_000_000_300_000_000));
    for (limit, processed, status, reason) in [
        (2, 2, "ABORTED", "EVENT_LIMIT"),
        (3, 3, "COMPLETE", "NONE"),
        (4, 3, "COMPLETE", "NONE"),
    ] {
        config.event_limit = Some(limit);
        let summary = backtest::run_plan(
            &config,
            config.mode,
            backtest::PlanExecutionModel::NoExecution,
            backtest::PlanDriverBoundary::Backtest,
        )
        .unwrap();
        let outcome = summary.report.get("outcome").unwrap();
        assert_eq!(int_field(&summary.report, "market_events"), processed);
        assert_eq!(str_field(outcome, "status"), status);
        assert_eq!(str_field(outcome, "reason"), reason);
    }
}

#[test]
fn economic_performance_and_real_time_capability_are_separate() {
    let report = run_config("replay-joint-dataset.json", "joint-clean");
    let capabilities = report.get("capabilities").expect("capabilities block");
    let economic = capabilities
        .get("economic_performance")
        .expect("economic performance");
    assert_eq!(
        str_field(economic, "measured_over"),
        "RECORDED_VISIBLE_INPUT_ONLY"
    );
    assert!(economic.get("ledger_digest").is_some());
    assert!(economic.get("realized_pnl").is_some());
    let realtime = capabilities
        .get("real_time_capability")
        .expect("real-time capability");
    assert_eq!(
        realtime
            .get("live_throughput_evidence")
            .and_then(Json::as_bool),
        Some(false)
    );
    assert_eq!(
        realtime.get("virtual_time").and_then(Json::as_bool),
        Some(true)
    );
    assert_eq!(str_field(realtime, "evidence"), "NONE");
    assert!(str_field(realtime, "note").contains("virtual time"));
    // The clean joint dataset must be reported COMPLETE with no accepted defects.
    let quality = report.get("data_quality").expect("data_quality");
    assert_eq!(str_field(quality, "status"), "COMPLETE");
    assert!(array_field(quality, "issue_codes").is_empty());
    assert_eq!(
        quality
            .get("result_may_be_presented_as_complete")
            .and_then(Json::as_bool),
        Some(true)
    );
    // The deterministic two-run replay stays COMPLETE.
    assert_eq!(
        report.get("deterministic").and_then(Json::as_bool),
        Some(true)
    );
    let outcome = report.get("outcome").expect("outcome");
    assert_eq!(str_field(outcome, "status"), "COMPLETE");
    assert_eq!(int_field(&report, "market_events"), 1200);
}

#[test]
fn no_future_funding_value_is_visible_to_an_earlier_decision() {
    let report = run_config("replay-no-future-leak.json", "no-future-leak");
    let trace = array_field(&report, "component_trace");
    assert_eq!(trace.len(), 3, "three visible events expected");
    // Step 1: the Spot book at t=2s. The funding row occurred at t=1s but is only
    // available at t=3s, so at t=2s the funding component has no value at all (it is
    // absent, never defaulted to 0 or to the future value).
    let first = &trace[0];
    assert_eq!(int_field(first, "logical_ns"), 1_767_225_602_000_000_000);
    assert!(
        array_field(first, "values").is_empty(),
        "funding value existed before its availability"
    );
    let economic = array_field(&report, "economic_trace");
    assert!(!economic.is_empty(), "expected admission trace");
    assert_eq!(int_field(&economic[0], "ordinal"), 1);
    assert_eq!(str_field(&economic[0], "disposition"), "ACCEPTED_NO_ORDER");
    // Step 2: funding becomes visible at t=3s and is READY with the recorded rate.
    let second = &trace[1];
    assert_eq!(int_field(second, "logical_ns"), 1_767_225_603_000_000_000);
    let second_value = array_field(second, "values")
        .first()
        .expect("step2 component values");
    let value = second_value.get("value").expect("component value");
    assert_eq!(str_field(value, "state"), "READY");
    assert_eq!(int_field(value, "available_at_ns"), 1_767_225_603_000_000_000);
    // Every trace step is at or after its visibility time (virtual clock never leads).
    for step in trace {
        let logical = int_field(step, "logical_ns");
        for item in array_field(step, "values") {
            let availability = item
                .get("value")
                .and_then(|value| value.get("available_at_ns"))
                .and_then(Json::as_i64)
                .unwrap_or(0);
            assert!(availability <= logical, "future value exposed");
        }
    }
}

fn feed_config(
    format: HistoricalFormat,
    alias: &str,
    channel: &str,
    fixture: &str,
) -> HistoricalFeedConfig {
    let binding_json = Json::object()
        .set("schema", Json::str("myrmeon-source-binding/1"))
        .set("alias", Json::str(alias))
        .set("venue", Json::str("sim"))
        .set("product", Json::str("SPOT"))
        .set("instrument", Json::str("BTCUSDT"))
        .set("channel", Json::str(channel))
        .set("schema_version", Json::str("synthetic-spot-book/1"))
        .set(
            "required_fields",
            Json::array(vec![Json::str("bids"), Json::str("asks")]),
        )
        .set("required_depth", Json::int(5))
        .set("freshness_ns", Json::int(0))
        .set("authorized_scope", Json::str("data:controlled:read"));
    HistoricalFeedConfig {
        format,
        path: fixtures_dir().join(fixture),
        binding: SourceBinding::from_json(&binding_json).expect("binding"),
        provenance: "replay-paper-test".into(),
        rules_version: "synthetic-rules/1".into(),
        dataset_instrument: None,
        expected_evidence_origin: None,
    }
}

#[test]
fn uniform_rebase_preserves_order_and_visible_values() {
    use myrmeon_runtime::historical_adapter::{HistoricalFeedOptions, HistoricalEventStream};
    use std::collections::BTreeMap;
    let timeline = TimelineId::new("rp2-rebase-test").expect("timeline");
    let feeds = vec![HistoricalSource {
        feed: feed_config(
            HistoricalFormat::SyntheticSpotBookJsonl,
            "spot-book",
            "BOOK_SNAPSHOT",
            "joint-dataset.jsonl",
        ),
        source_rank: 0,
    }];
    let recorded = HistoricalEventStream::load_with_options(&feeds, &timeline, &BTreeMap::new())
        .expect("recorded stream");
    let origin = 1_600_000_000_000_000_000i64;
    let mut options = BTreeMap::new();
    options.insert(
        "spot-book".to_string(),
        HistoricalFeedOptions {
            expected_interval_ns: Some(100_000_000),
            logical_time_origin_ns: Some(origin),
            ..Default::default()
        },
    );
    let rebased =
        HistoricalEventStream::load_with_options(&feeds, &timeline, &options).expect("rebased stream");
    assert_eq!(recorded.len(), rebased.len());
    let recorded_events = recorded.events();
    let rebased_events = rebased.events();
    assert_eq!(rebased_events[0].available_at_ns, origin);
    for (left, right) in recorded_events.iter().zip(rebased_events.iter()) {
        // Same source identity/order.
        assert_eq!(left.source_sequence, right.source_sequence);
        assert_eq!(left.native_occurrence_id, right.native_occurrence_id);
        // Same relative timestamps (uniform shift only).
        assert_eq!(
            right.available_at_ns - origin,
            left.available_at_ns - recorded_events[0].available_at_ns
        );
        // Same visible payload.
        assert_eq!(
            left.payload.to_json().canonical_string(),
            right.payload.to_json().canonical_string()
        );
        assert_eq!(right.logical_time.ticks_ns, right.available_at_ns);
    }
    // The rebase is reported, never silently applied.
    let quality = rebased.quality().sources[0].to_json();
    let logical = quality.get("logical_time").expect("logical time block");
    assert_eq!(int_field(logical, "origin_ns"), origin);
    assert_eq!(int_field(logical, "shift_ns"), origin - recorded_events[0].available_at_ns);
    assert_eq!(str_field(logical, "rebase_summary"), "UNIFORM_REBASE_TO_DECLARED_ORIGIN");
    assert_eq!(str_field(&quality, "status"), "COMPLETE");
}

#[test]
fn legacy_losing_period_is_fully_accounted_and_reported() {
    let report = run_config("replay-legacy-losses.json", "legacy-losses");
    let outcome = report.get("outcome").expect("outcome");
    assert_eq!(str_field(outcome, "status"), "COMPLETE");
    let input = report.get("input").expect("input");
    assert_eq!(int_field(input, "dataset_rows_total"), 240);
    assert_eq!(int_field(input, "processed_events"), 240);
    assert_eq!(int_field(input, "dataset_rows"), 240);
    let quality = report.get("data_quality").expect("data_quality");
    assert_eq!(str_field(quality, "status"), "COMPLETE");
    // Both halves of the dataset participated: fills exist before and after the midpoint.
    let midpoint_ns = 1_700_000_000_000_000_000i64 + 120 * 100_000_000;
    let fills = array_field(&report, "fills_log");
    assert!(!fills.is_empty(), "expected real fills");
    let first_half = fills
        .iter()
        .filter(|fill| int_field(fill, "at_ns") < midpoint_ns)
        .count();
    let second_half = fills
        .iter()
        .filter(|fill| int_field(fill, "at_ns") >= midpoint_ns)
        .count();
    assert!(first_half > 0, "rising period fills missing from the report");
    assert!(
        second_half > 0,
        "falling/losing period fills missing from the report (filtered?)"
    );
    assert_eq!(first_half + second_half, fills.len());
    // The ledger is reported for the whole run (including the losing period).
    let strategies = array_field(report.get("ledger").expect("ledger"), "strategies");
    assert_eq!(strategies.len(), 1);
    assert!(strategies[0].get("realized_pnl").is_some());
}

#[test]
fn semantic_projections_ignore_transport_identity_only() {
    use myrmeon_runtime::backtest::{
        admission_class_of_receipt, admission_class_of_tag, project_component_step,
        project_intent, semantic_digest,
    };
    let value = |numeric: &str, digest: &str| {
        Json::object()
            .set("state", Json::str("READY"))
            .set("numeric", Json::str(numeric))
            .set("unit", Json::str("PRICE"))
            .set("reason", Json::str(""))
            .set("cut_digest", Json::str(digest))
            .set("available_at_ns", Json::int(123))
    };
    let step_a = Json::array(vec![Json::object()
        .set("instance_id", Json::str("ema"))
        .set("value", value("1.00000000", "aaaa"))]);
    let step_b = Json::array(vec![Json::object()
        .set("instance_id", Json::str("ema"))
        .set("value", value("1.00000000", "bbbb"))]);
    let projection_a = project_component_step(step_a.as_array().unwrap());
    let projection_b = project_component_step(step_b.as_array().unwrap());
    assert_eq!(
        semantic_digest(&[projection_a.clone()]),
        semantic_digest(&[projection_b.clone()])
    );
    let step_c = Json::array(vec![Json::object()
        .set("instance_id", Json::str("ema"))
        .set("value", value("1.00000001", "aaaa"))]);
    let projection_c = project_component_step(step_c.as_array().unwrap());
    assert_ne!(
        semantic_digest(&[projection_a]),
        semantic_digest(&[projection_c])
    );
    // Intent decision projection excludes the execution-derived qty; full projection keeps it.
    let action = Json::object()
        .set("kind", Json::str("PLACE_IOC"))
        .set("side", Json::str("BUY"))
        .set("price", Json::str("1.00010000"))
        .set("qty", Json::str("49.99000000"));
    let decision = project_intent(true, std::slice::from_ref(&action), false);
    let full = project_intent(true, std::slice::from_ref(&action), true);
    assert!(!decision.canonical_string().contains("qty"));
    assert!(full.canonical_string().contains("qty"));
    assert_eq!(admission_class_of_tag("ACCEPTED_ORDERS"), "ACCEPTED_ORDERS");
    assert_eq!(admission_class_of_tag("REJECTED:RISK_LIMIT"), "REJECTED:RISK_LIMIT");
    let disposition = Json::object()
        .set("disposition", Json::str("ACCEPTED"))
        .set("code", Json::Null);
    assert_eq!(
        admission_class_of_receipt(&disposition, 1),
        "ACCEPTED_ORDERS"
    );
    assert_eq!(
        admission_class_of_receipt(&disposition, 0),
        "ACCEPTED_NO_ORDER"
    );
    let rejected = Json::object()
        .set("disposition", Json::str("REJECTED"))
        .set("code", Json::str("RISK_LIMIT"));
    assert_eq!(
        admission_class_of_receipt(&rejected, 0),
        "REJECTED:RISK_LIMIT"
    );
}
