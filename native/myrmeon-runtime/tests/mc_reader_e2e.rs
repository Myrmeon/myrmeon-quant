//! MC-W2/MC01/MC02 real-process evidence: the actual `myrmeon-reader` binary runs the
//! controlled Binance Spot / USD-M Perp wire decoders over fixtures, applies updates to
//! the real paged COW ladder, publishes pinned compact cuts to the framed IPC service
//! stub, and archives Raw on the independent bounded background path.

use myrmeon_platform::ipc::{handshake_server, read_frame, set_timeouts, write_frame};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_myrmeon-reader")
}

fn work_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("mc-e2e")
        .join(format!("{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("work dir");
    dir
}

fn write_json(path: &Path, value: &myrmeon_core::json::Json) {
    std::fs::write(path, value.canonical_string()).expect("write json");
}

fn json_str(value: &str) -> myrmeon_core::json::Json {
    myrmeon_core::json::Json::str(value)
}

fn json_int(value: i64) -> myrmeon_core::json::Json {
    myrmeon_core::json::Json::int(value)
}

fn reader_config(
    dir: &Path,
    addr: &str,
    boot: &str,
    token: &str,
    dataset: &Path,
    venue: &str,
    instrument: &str,
    limit: usize,
    publish_depth: u32,
    feed_mode: &str,
    wire_protocol: Option<&str>,
) -> PathBuf {
    let value = myrmeon_core::json::Json::object()
        .set("service_addr", json_str(addr))
        .set("token", json_str(token))
        .set(
            "boot_file",
            json_str(&dir.join("boot.txt").display().to_string()),
        )
        .set("dataset", json_str(&dataset.display().to_string()))
        .set("interval_ms", json_int(0))
        .set("limit", json_int(limit as i64))
        .set("loop", myrmeon_core::json::Json::Bool(false))
        .set(
            "raw_dir",
            json_str(&dir.join("raw").display().to_string()),
        )
        .set(
            "ready_file",
            json_str(&dir.join("reader-ready.json").display().to_string()),
        )
        .set("venue", json_str(venue))
        .set("instrument", json_str(instrument))
        .set("timeline", json_str("mc-reader-timeline"))
        .set("source_generation", json_int(1))
        .set("start_sequence", json_int(1))
        .set("publish_depth", json_int(publish_depth as i64))
        .set("raw_queue", json_int(256))
        .set("feed_mode", json_str(feed_mode))
        .set("authorized_scope", json_str("data:controlled:read"));
    let value = match wire_protocol {
        Some(protocol) => value.set("wire_protocol", json_str(protocol)),
        None => value,
    };
    let config_path = dir.join("reader.json");
    write_json(&config_path, &value);
    std::fs::write(dir.join("boot.txt"), format!("{boot}\n")).unwrap();
    config_path
}

/// Controlled service stub: authenticated handshake then collect MARKET_CUT frames until
/// the real reader process closes the connection.
fn service_stub(
    listener: TcpListener,
    token: String,
    boot: String,
) -> thread::JoinHandle<Vec<myrmeon_core::json::Json>> {
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("reader connect");
        set_timeouts(&stream, 30_000, 30_000).unwrap();
        handshake_server(&mut stream, &token, &boot).expect("reader handshake");
        write_frame(
            &mut stream,
            &myrmeon_core::json::Json::object().set(
                "type",
                myrmeon_core::json::Json::str("WELCOME"),
            ),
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

fn run_reader(config: &Path) -> std::process::Output {
    Command::new(bin())
        .arg("--config")
        .arg(config)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run reader binary")
}

fn read_json(path: &Path) -> myrmeon_core::json::Json {
    let text = std::fs::read_to_string(path).expect("json file");
    myrmeon_core::json::Json::parse(&text).expect("canonical json")
}

fn legacy_rows(count: usize) -> Vec<String> {
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("datasets")
        .join("synthetic-spot-600.jsonl");
    std::fs::read_to_string(source)
        .expect("synthetic dataset")
        .lines()
        .filter(|line| !line.trim().is_empty())
        .take(count)
        .map(str::to_string)
        .collect()
}

#[test]
fn real_reader_publishes_pinned_cow_cuts_and_archives_raw() {
    let dir = work_dir("reader-legacy");
    let token = "mc-reader-e2e-token".to_string();
    let boot = "mc-reader-boot".to_string();
    let dataset = dir.join("rows.jsonl");
    std::fs::write(&dataset, legacy_rows(6).join("\n")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    let addr = listener.local_addr().unwrap().to_string();
    let config = reader_config(
        &dir,
        &addr,
        &boot,
        &token,
        &dataset,
        "sim",
        "BTCUSDT",
        6,
        3,
        "auto",
        None,
    );
    let stub = service_stub(listener, token, boot);
    let output = run_reader(&config);
    assert!(
        output.status.success(),
        "reader failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let cuts = stub.join().unwrap();
    assert_eq!(cuts.len(), 6, "one pinned cut per fixture row");
    for (index, message) in cuts.iter().enumerate() {
        let cut = myrmeon_core::event::MarketCut::from_json(
            message.get("cut").expect("cut payload"),
        )
        .expect("valid cut");
        // Cuts are pinned exact COW versions and bounded to the declared compact depth.
        assert_eq!(cut.bids.len(), 3, "publish_depth bounds bids");
        assert_eq!(cut.asks.len(), 3, "publish_depth bounds asks");
        assert_eq!(cut.cut_ref.scope.as_str(), "sim-BTCUSDT");
        assert_eq!(cut.cut_ref.source_generation, 1);
        assert_eq!(cut.cut_ref.apply_sequence, (index + 1) as u64);
        assert!(cut.last_price.is_some());
    }
    let report = read_json(&dir.join("raw").join("reader-report.json"));
    assert_eq!(report.str_field("mode").unwrap(), "legacy-historical-fixture");
    assert_eq!(report.int_field("cuts_published").unwrap(), 6);
    assert!(report.int_field("raw_accepted").unwrap() >= 6);
    let raw = raw_test_io::read(&dir.join("raw")).unwrap();
    let raw_lines = raw.lines().filter(|line| !line.trim().is_empty()).count();
    assert!(raw_lines >= 6, "raw archive has a private copy of every published fact");
    let first_raw = myrmeon_core::json::Json::parse(raw.lines().next().unwrap()).unwrap();
    assert_eq!(
        first_raw.str_field("schema").unwrap(),
        "myrmeon-raw-market-row/1"
    );
    let ready = read_json(&dir.join("reader-ready.json"));
    assert_eq!(ready.str_field("status").unwrap(), "READY");
    // Evidence capture: real process report and a bounded raw sample.
    let evidence = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("evidence")
        .join("mc")
        .join("reader-e2e");
    std::fs::create_dir_all(&evidence).unwrap();
    for (source, target) in [
        (dir.join("raw").join("reader-report.json"), "reader-report.json"),
        (raw_test_io::path(&dir.join("raw")), "raw-market.sample.jsonl.zst"),
    ] {
        if source.exists() {
            let _ = std::fs::copy(&source, evidence.join(target));
        }
    }
}

const SPOT_SNAPSHOT: &str = r#"{"stream":"btcusdt@depth20","data":{"lastUpdateId":100,"bids":[["100.00000000","2.00000000"],["99.50000000","1.00000000"]],"asks":[["100.50000000","3.00000000"],["101.00000000","1.50000000"]]}}"#;
const SPOT_DELTA_1: &str = r#"{"e":"depthUpdate","E":1700000001000,"s":"BTCUSDT","U":101,"u":105,"b":[["100.00000000","0.00000000"],["99.90000000","4.00000000"]],"a":[["100.40000000","2.00000000"]]}"#;
const SPOT_DELTA_2: &str = r#"{"e":"depthUpdate","E":1700000002000,"s":"BTCUSDT","U":106,"u":110,"b":[["99.80000000","3.00000000"]],"a":[["100.30000000","1.00000000"]]}"#;
const SPOT_TRADE: &str = r#"{"e":"aggTrade","E":1700000003000,"s":"BTCUSDT","a":42,"p":"100.25000000","q":"0.50000000","T":1700000003000,"m":false}"#;
const PERP_SNAPSHOT: &str = r#"{"data":{"lastUpdateId":100,"bids":[["100.00000000","2.00000000"]],"asks":[["100.50000000","3.00000000"]]}}"#;
const PERP_DELTA: &str = r#"{"e":"depthUpdate","E":1700000001000,"s":"BTCUSDT","U":100,"u":105,"pu":99,"b":[["99.90000000","4.00000000"]],"a":[["100.40000000","2.00000000"]]}"#;
const PERP_MARK: &str = r#"{"e":"markPriceUpdate","E":1700000002000,"s":"BTCUSDT","p":"100.30000000","i":"100.20000000","r":"0.00010000","T":1700000100000}"#;

#[test]
fn real_reader_decodes_spot_wire_cuts_cow_versions_and_raw_events() {
    let dir = work_dir("reader-wire-spot");
    let token = "mc-reader-spot-token".to_string();
    let boot = "mc-reader-spot-boot".to_string();
    let dataset = dir.join("wire.jsonl");
    std::fs::write(
        &dataset,
        [SPOT_SNAPSHOT, SPOT_DELTA_1, SPOT_DELTA_2, SPOT_TRADE].join("\n"),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    let addr = listener.local_addr().unwrap().to_string();
    let config = reader_config(
        &dir,
        &addr,
        &boot,
        &token,
        &dataset,
        "binance-spot",
        "BTCUSDT",
        0,
        2,
        "wire",
        Some("binance-spot"),
    );
    let stub = service_stub(listener, token, boot);
    let output = run_reader(&config);
    assert!(
        output.status.success(),
        "wire reader failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let cuts = stub.join().unwrap();
    assert_eq!(cuts.len(), 3, "snapshot + two bridged deltas publish pinned cuts");
    let first = myrmeon_core::event::MarketCut::from_json(
        cuts[0].get("cut").unwrap(),
    )
    .unwrap();
    assert_eq!(first.bids.len(), 2, "publish_depth=2 compact cut");
    assert_eq!(first.cut_ref.scope.as_str(), "binance-spot-BTCUSDT");
    let last = myrmeon_core::event::MarketCut::from_json(
        cuts[2].get("cut").unwrap(),
    )
    .unwrap();
    // The COW delta removed the best bid and added 99.9/99.8 levels.
    assert_eq!(
        last.bids[0].price,
        myrmeon_core::fixed::Price::parse("99.9").unwrap(),
        "published cut is the pinned post-delta COW ladder"
    );
    let report = read_json(&dir.join("raw").join("reader-report.json"));
    assert_eq!(report.str_field("mode").unwrap(), "wire-controlled");
    assert_eq!(report.int_field("cuts_published").unwrap(), 3);
    assert_eq!(report.int_field("events").unwrap(), 4);
    assert_eq!(report.int_field("bridge_gaps").unwrap(), 0);
    let channels = report.get("channels").expect("channel counters");
    assert_eq!(channels.int_field("BOOK_SNAPSHOT").unwrap(), 1);
    assert_eq!(channels.int_field("BOOK_DELTA").unwrap(), 2);
    assert_eq!(channels.int_field("TRADE").unwrap(), 1);
    let raw = raw_test_io::read(&dir.join("raw")).unwrap();
    assert!(raw.contains("myrmeon-raw-market-event/1"));
    assert!(
        report.int_field("publish_ns_max").unwrap() >= 0,
        "publish latency is measured"
    );
}

#[test]
fn real_reader_decodes_perp_product_specific_channels_to_raw() {
    let dir = work_dir("reader-wire-perp");
    let token = "mc-reader-perp-token".to_string();
    let boot = "mc-reader-perp-boot".to_string();
    let dataset = dir.join("wire-perp.jsonl");
    std::fs::write(
        &dataset,
        [PERP_SNAPSHOT, PERP_DELTA, PERP_MARK].join("\n"),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    let addr = listener.local_addr().unwrap().to_string();
    let config = reader_config(
        &dir,
        &addr,
        &boot,
        &token,
        &dataset,
        "binance-usdm",
        "BTCUSDT",
        0,
        2,
        "wire",
        Some("binance-usdm-perp"),
    );
    let stub = service_stub(listener, token, boot);
    let output = run_reader(&config);
    assert!(
        output.status.success(),
        "perp wire reader failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let cuts = stub.join().unwrap();
    assert_eq!(cuts.len(), 2, "perp book snapshot + bridged delta");
    let report = read_json(&dir.join("raw").join("reader-report.json"));
    assert_eq!(report.int_field("cuts_published").unwrap(), 2);
    let channels = report.get("channels").expect("channel counters");
    assert_eq!(channels.int_field("PERP_MARK").unwrap(), 1);
    assert_eq!(channels.int_field("PERP_INDEX").unwrap(), 1);
    assert_eq!(channels.int_field("PERP_FUNDING").unwrap(), 1);
    let raw = raw_test_io::read(&dir.join("raw")).unwrap();
    assert!(raw.contains("PERP_FUNDING"));
    assert!(raw.contains("PERP_MARK"));
    // The perp funding rate is carried as an exact Cash value in the typed payload.
    let funding_line = raw
        .lines()
        .find(|line| line.contains("PERP_FUNDING"))
        .expect("funding raw record");
    let record = myrmeon_core::json::Json::parse(funding_line).unwrap();
    let rate = record
        .get("event")
        .and_then(|event| event.get("payload"))
        .and_then(|payload| payload.get("rate"))
        .and_then(myrmeon_core::json::Json::as_str)
        .expect("typed funding rate");
    assert_eq!(
        myrmeon_core::fixed::Cash::parse(rate).unwrap(),
        myrmeon_core::fixed::Cash::parse("0.0001").unwrap()
    );
    let evidence = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("evidence")
        .join("mc")
        .join("reader-e2e");
    std::fs::create_dir_all(&evidence).unwrap();
    let _ = std::fs::copy(
        dir.join("raw").join("reader-report.json"),
        evidence.join("perp-reader-report.json"),
    );
    let _ = std::fs::copy(
        raw_test_io::path(&dir.join("raw")),
        evidence.join("perp-raw-market.sample.jsonl.zst"),
    );
}

#[path = "support/raw_test_io.rs"]
mod raw_test_io;
