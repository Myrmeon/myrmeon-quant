//! Task-14 real multi-process Paper vs Backtest joint-validation comparator.
//!
//! The comparator consumes the diagnostics trace of the REAL multi-process Paper chain
//! (`MYRMEON_TRACE_DIR/worker-trace.jsonl` + `service-trace.jsonl` produced by
//! `myrmeon-trading-service`/`myrmeon-strategy-worker`) and the report of the REAL `myrmeon-replay`
//! binary run over the same visible inputs/initial state/component versions, then compares
//! the execution-independent semantic projections:
//!
//! * per visible step component values (state/unit/exact numeric/reason),
//! * decision intents (kind/side/venue/instrument/product/price),
//! * economic admission classes and order counts,
//! * component versions/plan digest/call counts and trace completeness.
//!
//! Execution results (fills, fees, ledger, economic revisions, order ids, timestamps) are
//! deliberately excluded: execution may differ while component and economic *semantics*
//! must match.
//!
//! Set `MYRMEON_RP2_JOINT_DIR` to a captured joint-run directory to execute the evidence
//! comparison; without it only the comparator logic tests run.

use myrmeon_core::json::Json;
use myrmeon_runtime::backtest::{
    admission_class_of_receipt, admission_class_of_tag, project_admission,
    project_component_step, project_intent, semantic_digest,
};
use std::path::{Path, PathBuf};

fn read_text(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

fn read_json(path: &Path) -> Json {
    Json::parse(&read_text(path)).unwrap_or_else(|e| panic!("cannot parse {}: {e}", path.display()))
}

fn read_jsonl(path: &Path) -> Vec<Json> {
    read_text(path)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| Json::parse(line).unwrap_or_else(|e| panic!("bad JSONL line in {}: {e}", path.display())))
        .collect()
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

fn object<'a>(value: &'a Json, key: &str) -> Option<&'a Json> {
    value.get(key).filter(|item| matches!(item, Json::Object(_)))
}

fn bool_field(value: &Json, key: &str) -> Option<bool> {
    value.get(key).and_then(Json::as_bool)
}

/// One traced Paper visible step (one MARKET_CUT in the fixture chain).
struct PaperStep {
    ordinal: u64,
    /// Decision logical time = the cut's `available_at_ns` as carried on the component
    /// values. Note: for the legacy fixture Reader the compact cut's `logical_time` field
    /// is sequence-ticked, so it is NOT used for alignment; the actual decision clock is
    /// the cut availability.
    decision_logical_ns: Option<i64>,
    /// Derived typed events the cut carried (book + observation for the joint fixture).
    events_applied: u64,
    projection: Json,
}

/// Extract the Paper side semantic sequence from the worker/service trace.
struct PaperTrace {
    /// Visible steps in ordinal order.
    components: Vec<PaperStep>,
    /// Decision intents by ordinal: (ordinal, decision projection, full projection).
    intents: Vec<(u64, Json, Json)>,
    /// Admission receipt classes in arrival order.
    admissions: Vec<(String, u64)>,
    decision_keys: Vec<String>,
    events_total: u64,
    trace_dropped: u64,
    report: Option<Json>,
}

fn load_paper_trace(worker_trace: &Path, worker_report: Option<&Path>) -> PaperTrace {
    let lines = read_jsonl(worker_trace);
    let mut steps: Vec<PaperStep> = Vec::new();
    let mut intent_actions: std::collections::BTreeMap<u64, Vec<Json>> =
        std::collections::BTreeMap::new();
    let mut receipts: Vec<(String, String, u64)> = Vec::new();
    for line in &lines {
        match str_field(line, "kind") {
            "EVENT" | "TYPED_EVENT" => {
                let ordinal = int_field(line, "ordinal") as u64;
                let values = array_field(line, "values").to_vec();
                let decision_logical_ns = values
                    .first()
                    .and_then(|item| item.get("value"))
                    .and_then(|value| value.get("available_at_ns"))
                    .and_then(Json::as_i64);
                steps.push(PaperStep {
                    ordinal,
                    decision_logical_ns,
                    events_applied: int_field(line, "events_applied").max(0) as u64,
                    projection: project_component_step(&values),
                });
            }
            "INTENT" => {
                let ordinal = int_field(line, "ordinal") as u64;
                let actions = array_field(line, "actions").to_vec();
                intent_actions.insert(ordinal, actions);
            }
            "RECEIPT" => {
                let decision = str_field(line, "decision").to_string();
                let disposition = line.get("disposition").cloned().unwrap_or(Json::Null);
                let orders = int_field(line, "orders").max(0) as u64;
                receipts.push((
                    decision,
                    admission_class_of_receipt(&disposition, orders),
                    orders,
                ));
            }
            _ => {}
        }
    }
    steps.sort_by_key(|step| step.ordinal);
    let mut intents = Vec::new();
    for step in &steps {
        if let Some(actions) = intent_actions.get(&step.ordinal) {
            intents.push((
                step.ordinal,
                project_intent(true, actions, false),
                project_intent(true, actions, true),
            ));
        }
    }
    let mut decision_keys = Vec::new();
    let mut admissions = Vec::new();
    for (decision, class, orders) in receipts {
        decision_keys.push(decision);
        admissions.push((class, orders));
    }
    let report = worker_report.map(read_json);
    let trace_dropped = report
        .as_ref()
        .and_then(|report| report.get("trace"))
        .map(|trace| int_field(trace, "dropped").max(0) as u64)
        .unwrap_or(0);
    PaperTrace {
        events_total: steps.len() as u64,
        components: steps,
        intents,
        admissions,
        decision_keys,
        trace_dropped,
        report,
    }
}

/// One comparison section result.
fn section(pass: bool, equal: bool, detail: Json) -> Json {
    Json::object()
        .set("pass", Json::Bool(pass))
        .set("equal", Json::Bool(equal))
        .set("detail", detail)
}

fn compare(
    worker_trace: &Path,
    worker_report: Option<&Path>,
    service_trace: Option<&Path>,
    replay_report: &Path,
) -> Json {
    let paper = load_paper_trace(worker_trace, worker_report);
    let replay = read_json(replay_report);
    let replay_components = array_field(&replay, "component_trace");
    let replay_intents = array_field(&replay, "intent_trace");
    let replay_admissions = array_field(&replay, "economic_trace");
    assert!(
        !replay_components.is_empty() && !replay_intents.is_empty(),
        "replay report carries no semantic trace (include_semantic_trace must be true)"
    );

    // ---- Structural mapping: one Paper visible step (one MARKET_CUT) carries a fixed
    // number of derived typed events (`events_applied`); the replay trace carries one
    // component/intent entry per visible event. The mapping is therefore by step-group,
    // not by trace wall-clock fields (the legacy Reader's compact-cut logical tick is a
    // sequence, while the actual decision clock is the cut availability, which the replay
    // clock is rebased to).
    let mut structural_issues: Vec<Json> = Vec::new();
    let events_per_step: u64 = paper
        .components
        .first()
        .map(|step| step.events_applied)
        .unwrap_or(0);
    if events_per_step == 0 {
        structural_issues.push(
            Json::object().set("issue", Json::str("PAPER_STEPS_CARRY_NO_TYPED_EVENTS")),
        );
    }
    if paper
        .components
        .iter()
        .any(|step| step.events_applied != events_per_step)
    {
        structural_issues.push(
            Json::object().set("issue", Json::str("PAPER_STEPS_HAVE_DIFFERENT_EVENT_COUNTS")),
        );
    }
    let expected_replay_events = paper.components.len() as u64 * events_per_step;
    let replay_event_count_matches = replay_components.len() as u64 == expected_replay_events;
    if !replay_event_count_matches {
        structural_issues.push(
            Json::object()
                .set("issue", Json::str("REPLAY_EVENT_COUNT_DIFFERS"))
                .set("expected", Json::int(expected_replay_events as i64))
                .set("observed", Json::int(replay_components.len() as i64)),
        );
    }

    // ---- Component values: compare each Paper step with the replay state after the last
    // visible event of the same step group (i.e. after the same visible cut).
    let mut component_mismatches: Vec<Json> = Vec::new();
    let mut paper_component_seq: Vec<Json> = Vec::new();
    let mut replay_component_seq: Vec<Json> = Vec::new();
    let mut logical_time_mismatches = 0u64;
    let mut alignment_checked = 0u64;
    if events_per_step > 0 && replay_event_count_matches {
        for (index, step) in paper.components.iter().enumerate() {
            let group_end = (index as u64 + 1) * events_per_step;
            let last = &replay_components[group_end as usize - 1];
            let replay_values = project_component_step(array_field(last, "values"));
            paper_component_seq.push(step.projection.clone());
            replay_component_seq.push(replay_values.clone());
            if let Some(paper_logical) = step.decision_logical_ns {
                alignment_checked += 1;
                let replay_logical = int_field(last, "logical_ns");
                if replay_logical != paper_logical {
                    logical_time_mismatches += 1;
                    if component_mismatches.len() < 16 {
                        component_mismatches.push(
                            Json::object()
                                .set("ordinal", Json::int(step.ordinal as i64))
                                .set("issue", Json::str("LOGICAL_TIME_NOT_ALIGNED"))
                                .set("paper_decision_logical_ns", Json::int(paper_logical))
                                .set("replay_logical_ns", Json::int(replay_logical)),
                        );
                    }
                }
            }
            if step.projection != replay_values && component_mismatches.len() < 16 {
                component_mismatches.push(
                    Json::object()
                        .set("ordinal", Json::int(step.ordinal as i64))
                        .set("issue", Json::str("COMPONENT_VALUES_DIFFER"))
                        .set("paper", step.projection.clone())
                        .set("replay", replay_values),
                );
            }
        }
    }
    let components_equal = component_mismatches.is_empty() && structural_issues.is_empty();
    let paper_component_digest = semantic_digest(&paper_component_seq);
    let replay_component_digest = semantic_digest(&replay_component_seq);

    // ---- Intent sequence: compare the decision on the last visible event of each Paper
    // step group; every replay decision event must be covered by a Paper intent.
    let mut intent_mismatches: Vec<Json> = Vec::new();
    let mut paper_decision_seq: Vec<Json> = Vec::new();
    let mut replay_decision_seq: Vec<Json> = Vec::new();
    let mut full_mismatches: Vec<Json> = Vec::new();
    if events_per_step > 0 && replay_intents.len() as u64 >= expected_replay_events {
        for (index, step) in paper.components.iter().enumerate() {
            let group_end = (index as u64 + 1) * events_per_step;
            let last = &replay_intents[group_end as usize - 1];
            let paper_intent = paper
                .intents
                .iter()
                .find(|(ordinal, _, _)| *ordinal == step.ordinal);
            match paper_intent {
                Some((_, paper_decision, paper_full)) => {
                    if !bool_field(last, "decision").unwrap_or(false) {
                        intent_mismatches.push(
                            Json::object()
                                .set("ordinal", Json::int(step.ordinal as i64))
                                .set("issue", Json::str("REPLAY_HAS_NO_DECISION_WHERE_PAPER_DID")),
                        );
                        continue;
                    }
                    let replay_decision =
                        project_intent(true, array_field(last, "actions"), false);
                    let replay_full = project_intent(true, array_field(last, "actions"), true);
                    paper_decision_seq.push(paper_decision.clone());
                    replay_decision_seq.push(replay_decision.clone());
                    if *paper_decision != replay_decision && intent_mismatches.len() < 16 {
                        intent_mismatches.push(
                            Json::object()
                                .set("ordinal", Json::int(step.ordinal as i64))
                                .set("issue", Json::str("INTENT_ACTIONS_DIFFER"))
                                .set("paper", paper_decision.clone())
                                .set("replay", replay_decision),
                        );
                    }
                    if *paper_full != replay_full && full_mismatches.len() < 16 {
                        full_mismatches.push(
                            Json::object()
                                .set("ordinal", Json::int(step.ordinal as i64))
                                .set("issue", Json::str("ACCOUNT_DERIVED_QTY_DIFFERS"))
                                .set("paper", paper_full.clone())
                                .set("replay", replay_full),
                        );
                    }
                }
                None => {
                    if bool_field(last, "decision").unwrap_or(false) {
                        intent_mismatches.push(
                            Json::object()
                                .set("ordinal", Json::int(step.ordinal as i64))
                                .set(
                                    "issue",
                                    Json::str("REPLAY_DECISION_NOT_PRESENT_IN_PAPER"),
                                ),
                        );
                    }
                }
            }
        }
    }
    let mut replay_decision_count = 0usize;
    for (index, entry) in replay_intents.iter().enumerate() {
        if !bool_field(entry, "decision").unwrap_or(false) {
            continue;
        }
        replay_decision_count += 1;
        if events_per_step == 0 {
            continue;
        }
        let step_index = index as u64 / events_per_step;
        let covered = paper.components.iter().enumerate().any(|(i, step)| {
            i as u64 == step_index
                && paper
                    .intents
                    .iter()
                    .any(|(ordinal, _, _)| *ordinal == step.ordinal)
        });
        if !covered && intent_mismatches.len() < 16 {
            intent_mismatches.push(
                Json::object()
                    .set("index", Json::int(index as i64))
                    .set("issue", Json::str("REPLAY_DECISION_NOT_COVERED_BY_PAPER_STEP")),
            );
        }
    }
    if replay_decision_count as u64 != paper.intents.len() as u64 {
        intent_mismatches.push(
            Json::object()
                .set("issue", Json::str("DECISION_COUNT_DIFFERS"))
                .set("paper", Json::int(paper.intents.len() as i64))
                .set("replay", Json::int(replay_decision_count as i64)),
        );
    }
    let intents_equal = intent_mismatches.is_empty();
    let paper_intent_digest = semantic_digest(&paper_decision_seq);
    let replay_intent_digest = semantic_digest(&replay_decision_seq);
    let full_equal = full_mismatches.is_empty();

    // ---- Economic admission: same classes/counts in the same decision order.
    let mut replay_admission_seq: Vec<Json> = Vec::new();
    for entry in replay_admissions {
        let class = admission_class_of_tag(str_field(entry, "disposition"));
        let orders = int_field(entry, "order_count").max(0) as u64;
        replay_admission_seq.push(project_admission(&class, orders));
    }
    let mut paper_admission_seq: Vec<Json> = Vec::new();
    for (class, orders) in &paper.admissions {
        paper_admission_seq.push(project_admission(class, *orders));
    }
    let mut admission_mismatches: Vec<Json> = Vec::new();
    if paper_admission_seq.len() != replay_admission_seq.len() {
        admission_mismatches.push(
            Json::object()
                .set("issue", Json::str("ADMISSION_COUNT_DIFFERS"))
                .set("paper", Json::int(paper_admission_seq.len() as i64))
                .set("replay", Json::int(replay_admission_seq.len() as i64)),
        );
    }
    for (index, (paper_entry, replay_entry)) in paper_admission_seq
        .iter()
        .zip(replay_admission_seq.iter())
        .enumerate()
    {
        if paper_entry != replay_entry && admission_mismatches.len() < 16 {
            admission_mismatches.push(
                Json::object()
                    .set("index", Json::int(index as i64))
                    .set("issue", Json::str("ADMISSION_CLASS_DIFFERS"))
                    .set("paper", paper_entry.clone())
                    .set("replay", replay_entry.clone()),
            );
        }
    }
    let admission_equal = admission_mismatches.is_empty();
    let paper_admission_digest = semantic_digest(&paper_admission_seq);
    let replay_admission_digest = semantic_digest(&replay_admission_seq);

    // ---- Trace completeness/accounting.
    let mut trace_issues: Vec<Json> = Vec::new();
    if paper.trace_dropped > 0 {
        trace_issues.push(
            Json::object()
                .set("issue", Json::str("WORKER_TRACE_RECORDS_DROPPED"))
                .set("dropped", Json::int(paper.trace_dropped as i64)),
        );
    }
    if paper.events_total == 0 {
        trace_issues.push(
            Json::object().set("issue", Json::str("NO_PAPER_EVENTS_TRACED")),
        );
    }
    if paper.admissions.len() != paper.intents.len() {
        trace_issues.push(
            Json::object()
                .set("issue", Json::str("RECEIPTS_DO_NOT_COVER_ALL_INTENTS"))
                .set("intents", Json::int(paper.intents.len() as i64))
                .set("receipts", Json::int(paper.admissions.len() as i64)),
        );
    }
    // Optional service-side admission trace cross-check (same decision keys/order).
    if let Some(service_trace) = service_trace {
        let lines = read_jsonl(service_trace);
        let mut service_decisions: Vec<String> = Vec::new();
        for line in &lines {
            let kind = str_field(line, "kind");
            if kind == "ADMIT" || kind == "ADMIT_REJECTED" || kind == "REFUSE" {
                service_decisions.push(str_field(line, "decision").to_string());
            }
        }
        if service_decisions.len() != paper.decision_keys.len() {
            trace_issues.push(
                Json::object()
                    .set("issue", Json::str("SERVICE_TRACE_DECISION_COUNT_DIFFERS"))
                    .set("service", Json::int(service_decisions.len() as i64))
                    .set("worker_receipts", Json::int(paper.decision_keys.len() as i64)),
            );
        } else {
            for (index, (service_decision, worker_decision)) in service_decisions
                .iter()
                .zip(paper.decision_keys.iter())
                .enumerate()
            {
                if service_decision != worker_decision {
                    trace_issues.push(
                        Json::object()
                            .set("issue", Json::str("SERVICE_WORKER_DECISION_MISMATCH"))
                            .set("index", Json::int(index as i64)),
                    );
                    break;
                }
            }
        }
    }
    let trace_complete = trace_issues.is_empty();

    // ---- Component versions / call accounting.
    let replay_plan_digest = str_field(&replay, "plan_digest");
    let mut version_issues = Vec::new();
    let mut worker_plan_digest = String::new();
    let mut worker_updates = -1i64;
    let mut replay_updates = int_field(
        object(&replay, "component_calls").unwrap_or(&Json::Null),
        "plan_updates",
    );
    if replay_updates < 0 {
        replay_updates = -1;
    }
    let mut calls_equal = true;
    let mut call_detail = Json::Null;
    if let Some(report) = &paper.report {
        worker_plan_digest = str_field(report, "plan_digest").to_string();
        worker_updates = int_field(report, "updates");
        if worker_plan_digest != replay_plan_digest {
            version_issues.push(
                Json::object()
                    .set("issue", Json::str("PLAN_DIGEST_DIFFERS"))
                    .set("paper", Json::str(worker_plan_digest.clone()))
                    .set("replay", Json::str(replay_plan_digest.to_string())),
            );
        }
        if worker_updates != replay_updates {
            version_issues.push(
                Json::object()
                    .set("issue", Json::str("PLAN_UPDATE_COUNT_DIFFERS"))
                    .set("paper", Json::int(worker_updates))
                    .set("replay", Json::int(replay_updates)),
            );
        }
        let worker_calls = object(report, "component_calls").cloned().unwrap_or(Json::Null);
        let mut replay_instance_calls = Json::Object(std::collections::BTreeMap::new());
        if object(&replay, "component_calls")
            .and_then(|calls| calls.get("instances"))
            .and_then(Json::as_array)
            .is_some()
        {
            let instances = array_field(
                object(&replay, "component_calls").unwrap(),
                "instances",
            );
            let mut map = std::collections::BTreeMap::new();
            for instance in instances {
                map.insert(
                    str_field(instance, "instance_id").to_string(),
                    Json::int(int_field(instance, "calls")),
                );
            }
            replay_instance_calls = Json::Object(map);
        }
        calls_equal = worker_calls == replay_instance_calls;
        call_detail = Json::object()
            .set("paper", worker_calls)
            .set("replay", replay_instance_calls);
        if !calls_equal {
            version_issues.push(
                Json::object()
                    .set("issue", Json::str("COMPONENT_CALL_COUNTS_DIFFER"))
                    .set("detail", call_detail.clone()),
            );
        }
    } else {
        version_issues.push(
            Json::object().set("issue", Json::str("MISSING_WORKER_REPORT")),
        );
    }
    let versions_equal = version_issues.is_empty();

    let pass = components_equal && intents_equal && admission_equal && trace_complete && versions_equal;
    let verdict = if pass { "PASS" } else { "FAIL" };
    let mut notes = Vec::new();
    notes.push(Json::str(
        "component values, decision intents and admission classes are execution/transport-identity-independent and must match",
    ));
    notes.push(Json::str(
        "fill prices/quantities, fees, ledger state, economic revisions, order ids and timestamps are execution results and are compared separately/allowed to differ",
    ));
    if !full_equal {
        notes.push(Json::str(
            "strict intent quantities (account-derived) differ; this is reported as an execution-derived difference, not a semantic mismatch",
        ));
    }
    Json::object()
        .set("schema", Json::str("myrmeon-replay-paper-joint-comparison/1"))
        .set("verdict", Json::str(verdict))
        .set(
            "reason",
            Json::str(if pass {
                "COMPONENT_VALUES_INTENT_SEQUENCE_AND_ADMISSION_SEMANTICS_MATCH"
            } else {
                "SEMANTIC_MISMATCH"
            }),
        )
        .set(
            "inputs",
            Json::object()
                .set(
                    "worker_trace",
                    Json::str(worker_trace.display().to_string()),
                )
                .set(
                    "replay_report",
                    Json::str(replay_report.display().to_string()),
                )
                .set(
                    "worker_report",
                    Json::str(
                        worker_report
                            .map(|path| path.display().to_string())
                            .unwrap_or_default(),
                    ),
                )
                .set(
                    "service_trace",
                    Json::str(
                        service_trace
                            .map(|path| path.display().to_string())
                            .unwrap_or_default(),
                    ),
                ),
        )
        .set(
            "summary",
            Json::object()
                .set("paper_visible_steps", Json::int(paper.events_total as i64))
                .set("paper_intents", Json::int(paper.intents.len() as i64))
                .set("paper_receipts", Json::int(paper.admissions.len() as i64))
                .set(
                    "replay_visible_events",
                    Json::int(replay_components.len() as i64),
                )
                .set(
                    "replay_decisions",
                    Json::int(replay_decision_count as i64),
                ),
        )
        .set(
            "component_values",
            section(
                components_equal,
                paper_component_digest == replay_component_digest,
                Json::object()
                    .set("paper_digest", Json::str(paper_component_digest))
                    .set("replay_digest", Json::str(replay_component_digest))
                    .set("steps_compared", Json::int(paper.components.len() as i64))
                    .set(
                        "derived_events_per_step",
                        Json::int(events_per_step as i64),
                    )
                    .set(
                        "replay_event_count_expected",
                        Json::int(expected_replay_events as i64),
                    )
                    .set(
                        "replay_event_count_observed",
                        Json::int(replay_components.len() as i64),
                    )
                    .set(
                        "alignment_checks",
                        Json::int(alignment_checked as i64),
                    )
                    .set(
                        "logical_time_mismatches",
                        Json::int(logical_time_mismatches as i64),
                    )
                    .set("structural_issues", Json::array(structural_issues))
                    .set("mismatches", Json::array(component_mismatches)),
            ),
        )
        .set(
            "intent_decision_sequence",
            section(
                intents_equal,
                paper_intent_digest == replay_intent_digest,
                Json::object()
                    .set("paper_digest", Json::str(paper_intent_digest))
                    .set("replay_digest", Json::str(replay_intent_digest))
                    .set("decisions_compared", Json::int(paper.intents.len() as i64))
                    .set(
                        "strict_qty_equal",
                        Json::Bool(full_equal),
                    )
                    .set("mismatches", Json::array(intent_mismatches))
                    .set(
                        "strict_qty_mismatches",
                        Json::array(full_mismatches),
                    ),
            ),
        )
        .set(
            "economic_admission",
            section(
                admission_equal,
                paper_admission_digest == replay_admission_digest,
                Json::object()
                    .set("paper_digest", Json::str(paper_admission_digest))
                    .set("replay_digest", Json::str(replay_admission_digest))
                    .set(
                        "classes_compared",
                        Json::int(paper.admissions.len() as i64),
                    )
                    .set("mismatches", Json::array(admission_mismatches)),
            ),
        )
        .set(
            "component_versions_and_calls",
            section(
                versions_equal,
                calls_equal,
                Json::object()
                    .set("paper_plan_digest", Json::str(worker_plan_digest))
                    .set("replay_plan_digest", Json::str(replay_plan_digest.to_string()))
                    .set("paper_updates", Json::int(worker_updates))
                    .set("replay_updates", Json::int(replay_updates))
                    .set("calls", call_detail)
                    .set("issues", Json::array(version_issues)),
            ),
        )
        .set(
            "trace_completeness",
            section(trace_complete, trace_complete, Json::object()
                .set("issues", Json::array(trace_issues))
                .set("worker_trace_dropped", Json::int(paper.trace_dropped as i64))),
        )
        .set(
            "execution_differences_allowed",
            Json::object()
                .set("strict_intent_qty_equal", Json::Bool(full_equal))
                .set(
                    "note",
                    Json::str(
                        "fills/fees/ledger/revisions/order ids/timestamps are intentionally excluded from the semantic comparison",
                    ),
                ),
        )
        .set("notes", Json::array(notes))
}

fn write_report(run_dir: &Path, report: &Json) -> PathBuf {
    let out = run_dir.join("joint-comparison.json");
    std::fs::write(&out, report.canonical_bytes()).expect("write comparison report");
    out
}

#[test]
fn comparator_accepts_matching_traces_and_detects_execution_only_differences() {
    let dir = unique_dir("joint-comparator-unit");
    let paper = dir.join("worker-trace.jsonl");
    std::fs::write(
        &paper,
        concat!(
            r#"{"kind":"EVENT","ordinal":1,"logical_ns":100,"events_applied":1,"values":[{"instance_id":"ema","value":{"state":"NOT_READY","numeric":null,"unit":"PRICE","reason":"warm","cut_digest":"aa","available_at_ns":100}}]}"#,
            "\n",
            r#"{"kind":"EVENT","ordinal":2,"logical_ns":200,"events_applied":1,"values":[{"instance_id":"ema","value":{"state":"READY","numeric":"1.00000000","unit":"PRICE","reason":"","cut_digest":"bb","available_at_ns":200}}]}"#,
            "\n",
            r#"{"kind":"INTENT","ordinal":2,"actions":[{"kind":"PLACE_IOC","side":"BUY","price":"1.00010000","qty":"10.00000000","venue":"sim","instrument":"BTCUSDT","product":"SPOT"}]}"#,
            "\n",
            r#"{"kind":"RECEIPT","decision":"d1","disposition":{"disposition":"ACCEPTED","code":null},"orders":1,"economic_revision":5,"accepted_cursor":9}"#,
            "\n",
        ),
    )
    .unwrap();
    let worker_report = dir.join("worker-report.json");
    std::fs::write(
        &worker_report,
        r#"{"plan_digest":"plan-a","updates":2,"component_calls":{"ema":2},"trace":{"dropped":0}}"#,
    )
    .unwrap();
    let replay = dir.join("replay-report.json");
    std::fs::write(
        &replay,
        concat!(
            r#"{"plan_digest":"plan-a","component_calls":{"plan_updates":2,"instances":[{"instance_id":"ema","calls":2}]},"#,
            r#""component_trace":[{"ordinal":1,"logical_ns":100,"values":[{"instance_id":"ema","value":{"state":"NOT_READY","numeric":null,"unit":"PRICE","reason":"warm","cut_digest":"cc","available_at_ns":100}}]},"#,
            r#"{"ordinal":2,"logical_ns":200,"values":[{"instance_id":"ema","value":{"state":"READY","numeric":"1.00000000","unit":"PRICE","reason":"","cut_digest":"dd","available_at_ns":200}}]}],"#,
            r#""intent_trace":[{"ordinal":1,"logical_ns":100,"decision":false,"actions":[]},"#,
            r#"{"ordinal":2,"logical_ns":200,"decision":true,"actions":[{"kind":"PLACE_IOC","side":"BUY","price":"1.00010000","qty":"10.10000000","venue":"sim","instrument":"BTCUSDT","product":"SPOT"}]}],"#,
            r#""economic_trace":[{"ordinal":2,"disposition":"ACCEPTED_ORDERS","economic_revision":7,"predecessor_revision":3,"order_count":1}]}"#,
        ),
    )
    .unwrap();
    let report = compare(&paper, Some(&worker_report), None, &replay);
    assert_eq!(str_field(&report, "verdict"), "PASS", "{}", report.canonical_string());
    let strict = report
        .get("execution_differences_allowed")
        .and_then(|block| block.get("strict_intent_qty_equal"))
        .and_then(Json::as_bool);
    assert_eq!(strict, Some(false));

    // A component-value divergence is a semantic failure.
    let broken = dir.join("replay-report-broken.json");
    let value: Json = read_json(&replay);
    // Rewrite the second component value numeric.
    let text = value.canonical_string().replace("\"1.00000000\"", "\"1.00000001\"");
    std::fs::write(&broken, text).unwrap();
    let report = compare(&paper, Some(&worker_report), None, &broken);
    assert_eq!(str_field(&report, "verdict"), "FAIL");
    assert_eq!(
        report
            .get("component_values")
            .and_then(|section| section.get("pass"))
            .and_then(Json::as_bool),
        Some(false)
    );

    // An admission-class divergence is a semantic failure.
    let broken = dir.join("replay-report-admission.json");
    let text = read_json(&replay)
        .canonical_string()
        .replace("ACCEPTED_ORDERS", "REJECTED:RISK_LIMIT");
    std::fs::write(&broken, text).unwrap();
    let report = compare(&paper, Some(&worker_report), None, &broken);
    assert_eq!(str_field(&report, "verdict"), "FAIL");
    let _ = value.as_i64();
    std::fs::remove_dir_all(&dir).ok();
}

fn unique_dir(tag: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("candidate root")
        .join("evidence")
        .join("replay-paper")
        .join("runs")
        .join("_unit");
    let dir = root.join(format!(
        "{}-{}-{}",
        tag,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("unit dir");
    dir
}

/// Real evidence comparison. Run with:
/// `MYRMEON_RP2_JOINT_DIR=<run dir> cargo test -p myrmeon-runtime --test replay_joint_validation
///  joint_validation_evidence -- --ignored --nocapture`
#[test]
#[ignore = "requires an executed multi-process joint run (MYRMEON_RP2_JOINT_DIR)"]
fn joint_validation_evidence() {
    let Ok(run_dir) = std::env::var("MYRMEON_RP2_JOINT_DIR") else {
        eprintln!("MYRMEON_RP2_JOINT_DIR not set; evidence comparison skipped");
        return;
    };
    let run_dir = PathBuf::from(run_dir);
    let worker_trace = run_dir.join("trace").join("worker-trace.jsonl");
    let service_trace = run_dir.join("trace").join("service-trace.jsonl");
    let worker_report = run_dir.join("state").join("worker-report.json");
    let replay_report = run_dir.join("replay").join("replay-report.json");
    assert!(worker_trace.exists(), "missing {}", worker_trace.display());
    assert!(replay_report.exists(), "missing {}", replay_report.display());
    let report = compare(
        &worker_trace,
        Some(&worker_report),
        if service_trace.exists() {
            Some(&service_trace)
        } else {
            None
        },
        &replay_report,
    );
    let out = match std::env::var("MYRMEON_RP2_JOINT_OUT") {
        Ok(path) => {
            let path = PathBuf::from(path);
            std::fs::write(&path, report.canonical_bytes()).expect("write comparison report");
            path
        }
        Err(_) => write_report(&run_dir, &report),
    };
    println!("joint comparison written to {}", out.display());
    println!("{}", report.canonical_string());
    assert_eq!(
        str_field(&report, "verdict"),
        "PASS",
        "joint Paper vs Backtest semantic comparison failed: {}",
        report.canonical_string()
    );
}
