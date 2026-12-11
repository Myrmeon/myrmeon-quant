//! R1 I01 counterexamples: faithful, independent Raw archival.
//!
//! These are real-path regressions for the R1 `I01` work order:
//!
//! * a paused **actual sink** (the same writer thread/drain semantics production uses)
//!   must only create backlog: N unique occurrences are all written after resume, and a
//!   component state/intent baseline is unchanged by the pause;
//! * a real open/write failure is observed, recoverable records are re-written, and a
//!   persistent failure reports the exact unwritten sequence ranges instead of claiming
//!   completeness;
//! * a partial/corrupt trailing line from a previous crash is repaired before appending, so
//!   a retry can never duplicate a partial copy;
//! * the actual `myrmeon-reader` binary archives every occurrence through the unbounded FIFO
//!   with a verified file readback (the old bounded `try_send` implementation could drop).

mod mc_support;

use myrmeon_core::component::CalculationPlan;
use myrmeon_core::fixed::{Price, Qty};
use myrmeon_core::ids::{Product, VenueId};
use myrmeon_core::json::Json;
use myrmeon_core::market::{
    ChannelKind, Continuity, MarketPayload, NormalizedMarketEvent, SourceBinding,
};
use myrmeon_core::strategy::{ComponentPlanEngine, Program, StrategyManifest};
use myrmeon_core::time::{LogicalTime, TimelineId};
use myrmeon_platform::ipc::{handshake_server, read_frame, set_timeouts, write_frame};
use myrmeon_runtime::market_adapter::RawArchive;
use mc_support::*;
use std::fs::OpenOptions;
use std::io::Write;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

fn work_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("r1-raw-archive")
        .join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("work dir");
    dir
}

fn write_json(path: &Path, value: &Json) {
    std::fs::write(path, value.canonical_string()).expect("write json");
}

fn read_json(path: &Path) -> Json {
    let text = std::fs::read_to_string(path).expect("read json");
    Json::parse(&text).expect("parse json")
}

fn raw_record(index: i64) -> Json {
    Json::object()
        .set("schema", Json::str("myrmeon-raw-test/1"))
        .set("n", Json::int(index))
}

fn wait_until(label: &str, timeout: Duration, mut predicate: impl FnMut() -> bool) {
    let started = Instant::now();
    while started.elapsed() < timeout {
        if predicate() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("timed out waiting for {label}");
}

// ---------------------------------------------------------------------------------------
// Component-state baseline used to prove the paused sink never changes the calculation path.
// ---------------------------------------------------------------------------------------

struct ObservationEnv {
    plan: CalculationPlan,
    manifest: StrategyManifest,
    program: Program,
    binding: SourceBinding,
}

fn observation_env() -> ObservationEnv {
    let observation = binding(
        "spot-obs",
        SPOT,
        Product::Spot,
        ChannelKind::Observation,
        &["close"],
        0,
        "data:spot:read",
    );
    let plan = plan(
        vec![instance(
            "ema",
            "ema.standard",
            Json::object().set("period", Json::int(3)),
            vec![("in".into(), "spot-obs", "close")],
        )],
        vec![],
    );
    let manifest = component_manifest(
        plan.clone(),
        vec![observation.clone()],
        vec![ChannelKind::Observation],
        Product::Spot,
        vec!["READ_MARKET"],
    );
    let program = program(vec![no_order_rule(
        "no-order",
        Json::object().set("kind", Json::str("ALWAYS")),
    )]);
    ObservationEnv {
        plan,
        manifest,
        program,
        binding: observation,
    }
}

fn observation_engine(env: &ObservationEnv) -> ComponentPlanEngine {
    let binding = env.binding.clone();
    let mut engine = ComponentPlanEngine::new(env.program.clone()).unwrap();
    engine
        .set_execution_scope(myrmeon_core::strategy::ExecutionScope {
            venue: VenueId::new("binance-spot").unwrap(),
            instrument: myrmeon_core::ids::InstrumentId::new("BTCUSDT").unwrap(),
            product: Product::Spot,
        })
        .unwrap();
    engine
        .install_component_plan(&env.manifest, &env.plan, &registry(), Default::default())
        .unwrap();
    let _ = binding;
    engine
}

fn observation_event(binding: &SourceBinding, sequence: u64, close_micros: i64) -> NormalizedMarketEvent {
    NormalizedMarketEvent {
        binding: binding.clone(),
        kind: ChannelKind::Observation,
        schema_version: binding.schema_version.clone(),
        native_occurrence_id: format!("obs:{sequence}"),
        source_sequence: sequence,
        source_generation: 1,
        occurred_at_ns: Some(sequence as i64),
        received_at_ns: sequence as i64,
        available_at_ns: sequence as i64,
        logical_time: LogicalTime::new(TimelineId::new(TIMELINE).unwrap(), sequence as i64),
        provenance: "r1-raw-test".into(),
        rules_version: "rules/1".into(),
        continuity: Continuity::complete(),
        payload: MarketPayload::Observation {
            close: Price::from_raw(close_micros),
            volume: Some(Qty::parse("1").unwrap()),
        },
    }
}

fn engine_state(engine: &ComponentPlanEngine) -> String {
    let values: Vec<Json> = engine
        .values()
        .iter()
        .map(|(instance_id, value)| {
            Json::object()
                .set("instance_id", Json::str(instance_id.clone()))
                .set("value", value.to_json())
        })
        .collect();
    Json::object()
        .set("updates", Json::int(engine.updates() as i64))
        .set(
            "total_component_calls",
            Json::int(engine.total_component_calls() as i64),
        )
        .set("values", Json::array(values))
        .canonical_string()
}

/// The counterexample: pause the actual sink, emit N unique occurrences (N well beyond the
/// old configured capacity), resume/stop/drain, read the file back and compare strategy state
/// against an unpaused baseline.
#[test]
fn paused_actual_sink_loses_no_occurrence_and_does_not_change_calculation_state() {
    const N: u64 = 5_000;
    let dir = work_dir("paused-sink");
    let raw_path = dir.join("raw-market.jsonl");
    let env = observation_env();
    // Baseline: no archive at all, same declared input stream.
    let mut baseline = observation_engine(&env);
    for sequence in 1..=N {
        baseline
            .apply_market_event(&observation_event(&env.binding, sequence, sequence as i64 * 7))
            .unwrap();
    }
    let baseline_state = engine_state(&baseline);

    // Paused real sink: the closure is the actual sink the production writer thread calls.
    let gate = Arc::new((Mutex::new(true), Condvar::new()));
    let writer_gate = gate.clone();
    let writer_path = raw_path.clone();
    let archive = RawArchive::spawn_with_sink(move |line: &str| {
        let (lock, condvar) = &*writer_gate;
        let mut paused = lock.lock().unwrap();
        while *paused {
            paused = condvar.wait(paused).unwrap();
        }
        drop(paused);
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&writer_path)?;
        writeln!(file, "{line}")?;
        Ok(())
    })
    .unwrap();

    let mut paused_engine = observation_engine(&env);
    let enqueue_started = Instant::now();
    for sequence in 1..=N {
        archive.append(&raw_record(sequence as i64)).unwrap();
        paused_engine
            .apply_market_event(&observation_event(&env.binding, sequence, sequence as i64 * 7))
            .unwrap();
    }
    let enqueue_elapsed = enqueue_started.elapsed();
    // The publish/Reader-side path never waits for the paused disk sink.
    assert!(
        enqueue_elapsed < Duration::from_secs(5),
        "enqueue path waited for the paused sink: {enqueue_elapsed:?}"
    );
    assert_eq!(archive.enqueued(), N, "accepted count is not a written count");
    assert_eq!(archive.written(), 0, "nothing can be confirmed written while paused");
    assert_eq!(archive.failed(), 0, "ordinary backlog is never dropped");
    // The calculation path was unaffected by the paused archive.
    assert_eq!(engine_state(&paused_engine), baseline_state);

    // Resume, stop input and drain.
    {
        let (lock, condvar) = &*gate;
        let mut paused = lock.lock().unwrap();
        *paused = false;
        condvar.notify_all();
    }
    let report = archive.finish();
    assert_eq!(report.enqueued, N);
    assert_eq!(report.written, N, "report={}", report.to_json().canonical_string());
    assert_eq!(report.failed, 0);
    assert_eq!(report.residual, 0);
    assert_eq!(report.write_errors, 0);
    // An injected closure sink has no path to read back, so the archive honestly reports
    // UNVERIFIED rather than claiming completeness from counters. The real readback is done
    // independently below (the same file-check a file sink would perform).
    assert_eq!(report.integrity, "UNVERIFIED");
    assert!(report.readback.is_none());

    // Independent readback of the actual file: every ordered ID/digest present exactly once.
    let text = std::fs::read_to_string(&raw_path).unwrap();
    let lines: Vec<&str> = text.lines().filter(|line| !line.trim().is_empty()).collect();
    assert_eq!(lines.len() as u64, N);
    for (index, line) in lines.iter().enumerate() {
        let value = Json::parse(line).unwrap();
        assert_eq!(value.int_field("raw_seq").unwrap(), (index + 1) as i64);
        assert_eq!(value.int_field("n").unwrap(), index as i64 + 1);
        assert_eq!(
            value.str_field("raw_session").unwrap(),
            report.session.as_str()
        );
    }
    // Strategy state/intent against the no-pause baseline is identical.
    assert_eq!(engine_state(&paused_engine), baseline_state);
    assert_eq!(
        report.to_json().int_field("enqueued").unwrap(),
        report.to_json().int_field("written").unwrap()
    );
    assert_eq!(
        report.to_json().str_field("integrity").unwrap(),
        "UNVERIFIED",
        "a closure sink without a readable path is never claimed COMPLETE"
    );
}

/// A real file-open failure is observed (not swallowed), the recovered records are written,
/// and the final copy is verified complete including the earlier failed attempts.
#[test]
fn real_open_failure_is_observed_then_recovered() {
    let dir = work_dir("open-failure-recovery");
    let path = dir.join("raw-as-directory");
    std::fs::create_dir_all(&path).unwrap(); // a directory cannot be opened as an append file
    let archive = RawArchive::spawn(path.clone(), 16).unwrap();
    for index in 1..=12i64 {
        archive.append(&raw_record(index)).unwrap();
    }
    wait_until("first observed open failure", Duration::from_secs(10), || {
        archive.write_errors() >= 1
    });
    assert!(archive.last_error().is_some(), "the real error is retained");
    assert_eq!(archive.written(), 0, "nothing written yet");
    // Recover the real sink: remove the blocking directory; the retained records are retried.
    std::fs::remove_dir(&path).unwrap();
    wait_until("recovered writes", Duration::from_secs(10), || {
        archive.written() >= 12
    });
    let report = archive.finish();
    assert_eq!(report.enqueued, 12);
    assert_eq!(report.written, 12);
    assert_eq!(report.failed, 0);
    assert_eq!(report.residual, 0);
    assert!(report.write_errors >= 1, "the failure is recorded, not hidden");
    assert!(report.complete(), "integrity={}", report.integrity);
    let readback = report.readback.as_ref().unwrap();
    assert_eq!(readback.unique_records, 12);
    assert!(readback.gap_ranges.is_empty());
}

/// A persistent real sink failure must report the exact unwritten ranges and never claim
/// `written` for records that were not written.
#[test]
fn persistent_sink_failure_reports_exact_unwritten_ranges() {
    let dir = work_dir("persistent-failure");
    let path = dir.join("raw-as-directory");
    std::fs::create_dir_all(&path).unwrap();
    let archive = RawArchive::spawn(path, 16).unwrap();
    for index in 1..=7i64 {
        archive.append(&raw_record(index)).unwrap();
    }
    wait_until("observed write failure", Duration::from_secs(10), || {
        archive.write_errors() >= 1
    });
    let report = archive.finish();
    assert_eq!(report.enqueued, 7);
    assert_eq!(report.written, 0, "failed writes are never counted as written");
    assert_eq!(report.failed + report.residual, 7);
    let residual = report.residual_range.as_ref().expect("exact residual range");
    assert_eq!(residual.first_seq, 1);
    assert_eq!(residual.last_seq, 7);
    assert_eq!(residual.count, 7);
    assert!(!report.complete(), "a failing archive cannot claim completeness");
    assert_eq!(report.integrity, "GAPS");
    assert!(!report.errors.is_empty());
    // The quality report (produced by the reader) would carry the same facts.
    let json = report.to_json();
    assert_eq!(json.str_field("integrity").unwrap(), "GAPS");
    assert_eq!(
        json.get("residual_range")
            .and_then(|range| range.int_field("count").ok())
            .unwrap(),
        7
    );
}

/// A crash can leave a partial trailing line or a flushed-but-corrupt final line. Both must be
/// detected and repaired before append, and prior complete sessions must be distinguished from
/// the current session instead of being counted as duplicates.
#[test]
fn tail_corruption_is_repaired_and_prior_session_is_distinguished() {
    let dir = work_dir("tail-corruption");
    let path = dir.join("raw-market.jsonl");
    // Prior complete session line + a partial trailing line without the newline.
    std::fs::write(
        &path,
        "{\"schema\":\"myrmeon-raw-test/1\",\"raw_session\":\"prior-valid\",\"raw_seq\":1,\"n\":0}\n{\"schema\":\"myrmeon-raw-tes",
    )
    .unwrap();
    let archive = RawArchive::spawn(path.clone(), 16).unwrap();
    for index in 1..=5i64 {
        archive.append(&raw_record(index)).unwrap();
    }
    let report = archive.finish();
    assert_eq!(report.tail_repairs, 1, "partial trailing line repaired report={}", report.to_json().canonical_string());
    assert_eq!(report.written, 5);
    assert!(report.complete(), "integrity={}", report.integrity);
    let readback = report.readback.as_ref().unwrap();
    assert_eq!(readback.records, 5);
    assert_eq!(readback.other_session_records, 1);
    assert_eq!(readback.duplicates, 0);
    assert_eq!(readback.first_seq, Some(1));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains("myrmeon-raw-tes\n"), "no partial line survives");
    let lines: Vec<&str> = text.lines().filter(|line| !line.trim().is_empty()).collect();
    assert_eq!(lines.len(), 6, "prior complete line + 5 new records");
    for line in &lines {
        Json::parse(line).expect("every retained line is valid JSON");
    }

    // A fully flushed but unparseable final line is content corruption (not a partial tail).
    let dir2 = work_dir("corrupt-complete-line");
    let path2 = dir2.join("raw-market.jsonl");
    std::fs::write(&path2, "{\"ok\":true}\nnot-json-at-all\n").unwrap();
    let archive2 = RawArchive::spawn(path2.clone(), 16).unwrap();
    archive2.append(&raw_record(1)).unwrap();
    let report2 = archive2.finish();
    assert_eq!(report2.tail_repairs, 1, "corrupt complete line repaired");
    // The prior well-formed JSON has no archive-session identity. Keep it for
    // forensics, but completeness cannot be asserted for a file with unknown rows.
    assert_eq!(report2.integrity, "GAPS");
    assert_eq!(report2.readback.as_ref().unwrap().malformed, 1);
    assert_eq!(report2.readback.as_ref().unwrap().records, 1);
    let text2 = std::fs::read_to_string(&path2).unwrap();
    assert!(!text2.contains("not-json-at-all"));
}

// ---------------------------------------------------------------------------------------
// Real `myrmeon-reader` process: unbounded Raw FIFO + verified readback at scale.
// ---------------------------------------------------------------------------------------

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_myrmeon-reader")
}

fn spot_snapshot() -> String {
    r#"{"lastUpdateId":100,"bids":[["100.00000000","2.00000000"],["99.50000000","1.00000000"]],"asks":[["100.50000000","3.00000000"],["101.00000000","1.50000000"]]}"#.to_string()
}

fn spot_delta(first: u64, last: u64) -> String {
    format!(
        r#"{{"e":"depthUpdate","E":{},"s":"BTCUSDT","U":{first},"u":{last},"b":[["100.00000000","0.00000000"],["99.90000000","4.00000000"]],"a":[["100.40000000","2.00000000"]]}}"#,
        1_700_000_000_000i64 + last as i64
    )
}

fn reader_config(
    dir: &Path,
    addr: &str,
    boot: &str,
    token: &str,
    dataset: &Path,
    limit: usize,
    raw_queue: usize,
) -> PathBuf {
    let value = Json::object()
        .set("service_addr", Json::str(addr))
        .set("token", Json::str(token))
        .set(
            "boot_file",
            Json::str(dir.join("boot.txt").display().to_string()),
        )
        .set("dataset", Json::str(dataset.display().to_string()))
        .set("interval_ms", Json::int(0))
        .set("limit", Json::int(limit as i64))
        .set("loop", Json::Bool(false))
        .set("raw_dir", Json::str(dir.join("raw").display().to_string()))
        .set(
            "ready_file",
            Json::str(dir.join("reader-ready.json").display().to_string()),
        )
        .set("venue", Json::str("binance-spot"))
        .set("instrument", Json::str("BTCUSDT"))
        .set("timeline", Json::str("r1-raw-timeline"))
        .set("source_generation", Json::int(1))
        .set("start_sequence", Json::int(1))
        .set("publish_depth", Json::int(3))
        .set("raw_queue", Json::int(raw_queue as i64))
        .set("feed_mode", Json::str("wire"))
        .set("wire_protocol", Json::str("binance-spot"))
        .set("authorized_scope", Json::str("data:controlled:read"))
        // I08 boundary: declared market-workspace schedule boundary, not a generic 5s.
        .set(
            "market_policy",
            Json::object().set("cut_deadline_ns", Json::int(2_000_000_000)),
        );
    let config_path = dir.join("reader.json");
    write_json(&config_path, &value);
    std::fs::write(dir.join("boot.txt"), format!("{boot}\n")).unwrap();
    config_path
}

/// Controlled service stub: authenticated handshake then collect MARKET_CUT frames until the
/// real reader process closes the connection.
fn service_stub(
    listener: TcpListener,
    token: String,
    boot: String,
) -> std::thread::JoinHandle<Vec<Json>> {
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("reader connect");
        set_timeouts(&stream, 30_000, 30_000).unwrap();
        handshake_server(&mut stream, &token, &boot).expect("reader handshake");
        write_frame(
            &mut stream,
            &Json::object().set("type", Json::str("WELCOME")),
        )
        .unwrap();
        let mut cuts = Vec::new();
        while let Ok(frame) = read_frame(&mut stream) {
            if frame.str_field("type").unwrap_or("") == myrmeon_runtime::protocol::MARKET_CUT {
                cuts.push(frame);
            }
        }
        cuts
    })
}

#[test]
fn real_reader_archives_every_occurrence_with_verified_readback() {
    const N: u64 = 1_200;
    let dir = work_dir("reader-scale");
    let token = "r1-raw-token".to_string();
    let boot = "r1-raw-boot".to_string();
    let dataset = dir.join("wire.jsonl");
    let mut frames = vec![spot_snapshot()];
    for index in 0..N {
        frames.push(spot_delta(101 + index * 2, 102 + index * 2));
    }
    std::fs::write(&dataset, frames.join("\n")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    let addr = listener.local_addr().unwrap().to_string();
    // The configured queue is far smaller than the occurrence count: the old bounded
    // try_send path was allowed to drop here; the unbounded FIFO retains everything.
    let config = reader_config(&dir, &addr, &boot, &token, &dataset, 0, 8);
    let stub = service_stub(listener, token, boot);
    let output = Command::new(bin())
        .arg("--config")
        .arg(&config)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run reader binary");
    assert!(
        output.status.success(),
        "reader failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let cuts = stub.join().unwrap();
    assert_eq!(cuts.len() as u64, N + 1, "snapshot + every delta publishes a cut");
    // I08: the declared market workspace boundary is used, not a hardcoded 5s product value.
    let first_cut = myrmeon_core::event::MarketCut::from_json(cuts[0].get("cut").unwrap()).unwrap();
    assert_eq!(
        first_cut.cut_ref.original_deadline_ns,
        first_cut.cut_ref.available_at_ns + 2_000_000_000,
        "declared market_policy.cut_deadline_ns is applied"
    );
    let report = read_json(&dir.join("raw").join("reader-report.json"));
    assert_eq!(report.str_field("raw_fifo").unwrap(), "unbounded");
    assert_eq!(report.str_field("dataset_quality").unwrap(), "COMPLETE");
    assert_eq!(report.str_field("status").unwrap(), "READY");
    let expected_records = 2 * (N + 1); // original business message and normalized occurrence
    let archive = report.get("raw_archive").expect("raw archive report");
    assert_eq!(archive.int_field("enqueued").unwrap() as u64, expected_records);
    assert_eq!(archive.int_field("written").unwrap() as u64, expected_records);
    assert_eq!(archive.int_field("failed").unwrap(), 0);
    assert_eq!(archive.int_field("residual").unwrap(), 0);
    let readback = archive.get("readback").expect("readback");
    assert_eq!(readback.int_field("records").unwrap() as u64, expected_records);
    assert_eq!(readback.int_field("unique_records").unwrap() as u64, expected_records);
    assert_eq!(readback.int_field("duplicates").unwrap(), 0);
    assert_eq!(readback.int_field("malformed").unwrap(), 0);
    assert_eq!(
        readback.str_field("schema").unwrap(),
        "myrmeon-raw-readback/1"
    );
    // Raw quality artifact for dataset/MCP/backtest consumers.
    let quality = read_json(&dir.join("raw").join("raw-quality.json"));
    assert_eq!(quality.str_field("raw_integrity").unwrap(), "COMPLETE");
    assert_eq!(
        quality.str_field("schema").unwrap(),
        "myrmeon-market-data-quality/1"
    );
    // Independent parse of the actual raw file: ordered unique session sequence 1..=N+1.
    let raw = raw_test_io::read(&dir.join("raw")).unwrap();
    let lines: Vec<&str> = raw.lines().filter(|line| !line.trim().is_empty()).collect();
    assert_eq!(lines.len() as u64, expected_records);
    let mut seen = std::collections::BTreeSet::new();
    let mut normalized=0usize;
    let mut raw_rows=0usize;
    for (index, line) in lines.iter().enumerate() {
        let value = Json::parse(line).unwrap();
        match value.str_field("schema").unwrap() {
            "myrmeon-raw-wire/1" => {
                assert_eq!(value.str_field("text").unwrap(),frames[raw_rows]);
                raw_rows+=1;
            }
            "myrmeon-raw-market-event/1" => {
                let event=myrmeon_core::market::NormalizedMarketEvent::from_json(value.get("event").unwrap()).unwrap();
                assert_eq!(event.digest().hex(),value.str_field("event_digest").unwrap());
                normalized+=1;
            }
            other=>panic!("unexpected raw schema: {other}"),
        }
        let seq = value.int_field("raw_seq").unwrap() as u64;
        assert_eq!(seq, (index + 1) as u64, "archival order matches publish order");
        assert!(seen.insert(seq), "no duplicate raw sequence");
    }
    assert_eq!((raw_rows,normalized),(frames.len(),frames.len()));
    // Persist bounded evidence under the R1 evidence tree.
    let evidence = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("evidence")
        .join("r1-market");
    std::fs::create_dir_all(&evidence).unwrap();
    let _ = std::fs::copy(
        dir.join("raw").join("reader-report.json"),
        evidence.join("i01-reader-scale-report.json"),
    );
    let _ = std::fs::copy(
        dir.join("raw").join("raw-quality.json"),
        evidence.join("i01-reader-scale-raw-quality.json"),
    );
}

#[path = "support/raw_test_io.rs"]
mod raw_test_io;
