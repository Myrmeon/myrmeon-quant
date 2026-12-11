//! MC/1 typed-dispatch evidence for the real `myrmeon-reader` process (task-9).
//!
//! Proves the Reader side of the market/IPC layer end-to-end through its real framed IPC
//! protocol:
//!
//! * a capability announcement is published first (exact channels/depth/schema/authorized
//!   data scope plus an honest qualification status);
//! * book channels are published as exact pinned `MARKET_CUT` frames, while every non-book
//!   channel (`TRADE`, `QUOTE`, `PERP_MARK`, `PERP_INDEX`, `PERP_FUNDING`) is delivered as a
//!   dedicated typed `MARKET_EVENT` relay frame carrying the exact cut boundary it was
//!   published against 鈥?not a funding-only patch, and never a fabricated cut;
//! * the real public-market connection path (connect + subscribe on every connect +
//!   reconnect + source-generation resnapshot + sequence-continuity gap marking) works over
//!   a real TCP endpoint, while qualification remains explicitly NOT live-public-qualified;
//! * a reconnect that replays the same underlying occurrence under a new source generation
//!   publishes it only once (cross-generation occurrence dedup).

use myrmeon_platform::ipc::{handshake_server, read_frame, set_timeouts};
use myrmeon_core::json::Json;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;
mod mc_support;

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

fn json_str(value: &str) -> Json {
    Json::str(value)
}

fn json_int(value: i64) -> Json {
    Json::int(value)
}

fn write_json(path: &Path, value: &Json) {
    std::fs::write(path, value.canonical_string()).expect("write json");
}

fn read_json(path: &Path) -> Json {
    let text = std::fs::read_to_string(path).expect("json file");
    Json::parse(&text).expect("canonical json")
}

#[allow(clippy::too_many_arguments)]
fn reader_config(
    dir: &Path,
    addr: &str,
    boot: &str,
    token: &str,
    venue: &str,
    instrument: &str,
    publish_depth: u32,
    wire_protocol: Option<&str>,
    public_addr: Option<&str>,
    subscribe: Option<&str>,
    limit: usize,
) -> PathBuf {
    let mut value = Json::object()
        .set("service_addr", json_str(addr))
        .set("token", json_str(token))
        .set(
            "boot_file",
            json_str(&dir.join("boot.txt").display().to_string()),
        )
        .set(
            "dataset",
            json_str(&dir.join("dataset.jsonl").display().to_string()),
        )
        .set("interval_ms", json_int(0))
        .set("limit", json_int(limit as i64))
        .set("loop", Json::Bool(false))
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
        .set("feed_mode", json_str("wire"))
        .set("authorized_scope", json_str("data:controlled:read"))
        .set("max_reconnects", json_int(8));
    if let Some(protocol) = wire_protocol {
        value = value.set("wire_protocol", json_str(protocol));
    }
    if let Some(public) = public_addr {
        value = value.set("wire_public_addr", json_str(public));
    }
    if let Some(document) = subscribe {
        value = value.set("wire_subscribe", json_str(document));
    }
    let config_path = dir.join("reader.json");
    write_json(&config_path, &value);
    std::fs::write(dir.join("boot.txt"), format!("{boot}\n")).unwrap();
    config_path
}

/// Collected reader frames: the capability announcement, `MARKET_CUT` frames and typed
/// `MARKET_EVENT` relay frames.
#[derive(Default)]
struct Collected {
    capability: Option<Json>,
    cuts: Vec<Json>,
    typed: Vec<Json>,
}

enum FrameClass {
    Capability(Json),
    Cut(Json),
    Typed(Json),
}

fn collect_frames(
    listener: TcpListener,
    token: String,
    boot: String,
) -> thread::JoinHandle<Collected> {
    thread::spawn(move || {
        let mut collected = Collected::default();
        let (mut stream, _) = listener.accept().expect("reader connect");
        set_timeouts(&stream, 30_000, 30_000).unwrap();
        handshake_server(&mut stream, &token, &boot).expect("reader handshake");
        // The Reader waits for WELCOME before announcing its capability.
        let welcome = Json::object().set("type", json_str("WELCOME"));
        myrmeon_platform::ipc::write_frame(&mut stream, &welcome).expect("welcome");
        while let Ok(frame) = read_frame(&mut stream) {
            let kind = frame.str_field("type").unwrap_or("");
            let class = match kind {
                myrmeon_runtime::protocol::READER_CAPABILITY => {
                    FrameClass::Capability(frame.clone())
                }
                myrmeon_runtime::protocol::MARKET_CUT => FrameClass::Cut(frame.clone()),
                myrmeon_runtime::protocol::MARKET_EVENT => FrameClass::Typed(frame.clone()),
                _ => continue,
            };
            match class {
                FrameClass::Capability(value) => collected.capability = Some(value),
                FrameClass::Cut(value) => collected.cuts.push(value),
                FrameClass::Typed(value) => collected.typed.push(value),
            }
        }
        collected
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

fn witness() -> String {
    // The Reader never claims live public-market qualification from fixtures/tests.
    "live_public_qualified".into()
}

#[test]
fn recorded_legacy_trade_roundtrips_without_assigning_a_granularity() {
    use myrmeon_core::{market::{MarketPayload, NormalizedMarketEvent}, strategy::builtins::field_value};
    use myrmeon_runtime::historical_adapter::{HistoricalFeedConfig, HistoricalFormat, LoadedHistoricalAdapter};
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/binance-legacy-trade.jsonl");
    let row = read_json(&path);
    let old = NormalizedMarketEvent::from_json(&row).unwrap();
    assert_eq!(old.to_json(), row);
    let mut feed = HistoricalFeedConfig {
        path, binding: old.binding.clone(), format: HistoricalFormat::NormalizedMarketEventJsonl,
        provenance: old.provenance.clone(), rules_version: old.rules_version.clone(),
        dataset_instrument: None, expected_evidence_origin: None,
    };
    let replay = LoadedHistoricalAdapter::load(feed.clone(), &old.logical_time.timeline_id, 0).unwrap();
    assert!(matches!(replay.events()[0].payload, MarketPayload::Trade { .. }));
    assert_eq!(field_value(&old, "trade_qty"), Some(50_000_000));
    assert_eq!(field_value(&old, "aggregate_trade_qty"), None);
    feed.binding.required_fields.push("aggregate_trade_qty".into());
    assert!(LoadedHistoricalAdapter::load(feed, &old.logical_time.timeline_id, 0)
        .err().unwrap().to_string().contains("lacks declared field aggregate_trade_qty"));
}

#[test]
fn spot_trade_granularity_survives_reader_components_and_parquet_replay() {
    use myrmeon_core::{ids::Product, market::{ChannelKind, NormalizedMarketEvent}, strategy::builtins::field_value};
    use myrmeon_runtime::historical_adapter::{HistoricalFeedConfig, HistoricalFormat, LoadedHistoricalAdapter};
    use myrmeon_runtime::protocol::market_event_from;

    let dir = work_dir("spot-trade-granularity");
    let aggregate = r#"{"stream":"btcusdt@aggTrade","data":{"e":"aggTrade","s":"BTCUSDT","a":42,"f":42,"l":44,"p":"100.25","q":"5","T":1700000003000,"m":false}}"#;
    let individual = |id, qty| format!(
        r#"{{"stream":"btcusdt@trade","data":{{"e":"trade","s":"BTCUSDT","t":{id},"p":"100.25","q":"{qty}","T":1700000003000,"m":false}}}}"#
    );
    let frames = [aggregate.to_owned(), individual(42, 1), individual(43, 2), individual(44, 2)];
    std::fs::write(dir.join("dataset.jsonl"), frames.join("\n")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let config = reader_config(&dir, &listener.local_addr().unwrap().to_string(), "test-boot",
        "test-token", "binance-spot", "BTCUSDT", 1, Some("binance-spot"), None, None, frames.len());
    let service = collect_frames(listener, "test-token".into(), "test-boot".into());
    let proc = run_reader(&config);
    assert!(proc.status.success(), "{}", String::from_utf8_lossy(&proc.stderr));
    let collected = service.join().unwrap();
    let mut events = Vec::new();
    for frame in collected.typed {
        events.extend(market_event_from(&frame).unwrap().0);
    }
    assert_eq!(events.len(), 4);
    assert_eq!(events[0].logical_occurrence(),
        r#"["binance-spot","SPOT","BTCUSDT","TRADE","trade:42"]"#);
    assert_eq!(events[1].logical_occurrence(),
        r#"["binance-spot","SPOT","BTCUSDT","INDIVIDUAL_TRADE","individual-trade:42"]"#);
    let range = events[0].payload.to_json();
    assert_eq!((range.int_field("first_trade_id").unwrap(), range.int_field("last_trade_id").unwrap()), (42,44));
    assert_eq!(field_value(&events[0], "aggregate_trade_qty"), Some(500_000_000));
    assert_eq!(field_value(&events[1], "aggregate_trade_qty"), None);
    let records = Json::array(events.iter().map(NormalizedMarketEvent::to_json).collect());
    write_json(&dir.join("ipc-records.json"), &records);

    let mut aggregate_binding = events[0].binding.clone();
    aggregate_binding.required_fields.push("trade_qty".into());
    let individual_binding = events[1].binding.clone();
    let calc = mc_support::plan([&aggregate_binding, &individual_binding].iter().map(|binding| {
        mc_support::instance(&binding.alias, "raw_field", Json::object().set("field", Json::str("trade_qty")),
            vec![("in".into(), &binding.alias, "trade_qty")])
    }).collect(), vec![]);
    let manifest = mc_support::component_manifest(calc.clone(), vec![aggregate_binding, individual_binding],
        vec![ChannelKind::Trade, ChannelKind::IndividualTrade], Product::Spot, vec!["READ_MARKET"]);
    let rules = mc_support::program(vec![mc_support::no_order_rule("observe",
        Json::object().set("kind", Json::str("ALWAYS")))]);
    let mut ambiguous = calc.clone();
    ambiguous.instances[0].inputs.clear();
    let result = myrmeon_core::strategy::plan_engine::validate_component_plan(&manifest, &ambiguous,
        &mc_support::registry(), myrmeon_core::component::ComponentLimits::default(), &rules, None);
    assert!(result.unwrap_err().to_string().contains("individual and aggregate prints overlap"));
    let mut engine = mc_support::engine(rules, &manifest, &calc);
    for event in &events { assert!(engine.apply_market_event(event).unwrap()); }
    assert_eq!(engine.component_calls("spot-trade"), 1);
    assert_eq!(engine.component_calls("spot-individual-trade"), 3);
    assert_eq!(engine.values()["spot-trade"].numeric, Some(500_000_000));
    assert_eq!(engine.values()["spot-individual-trade"].numeric, Some(200_000_000));

    let report = read_json(&dir.join("raw/reader-report.json"));
    assert_eq!(report.int_field("duplicate_occurrences_suppressed").unwrap(), 0);
    let archive = dir.join("raw").join(report.get("raw_archive").unwrap().str_field("file").unwrap());
    for first in [&events[0], &events[1]] {
        let parquet = dir.join(format!("{}.parquet", first.binding.alias));
        let mut feed = HistoricalFeedConfig {
            format: HistoricalFormat::NormalizedMarketEventJsonl, path: archive.clone(),
            binding: first.binding.clone(), provenance: first.provenance.clone(), rules_version: first.rules_version.clone(),
            dataset_instrument: None, expected_evidence_origin: None,
        };
        let request = Json::object().set("action", Json::str("normalize_parquet")).set("feed", feed.to_json())
            .set("reader_archive", Json::Bool(true)).set("output", Json::str(parquet.to_str().unwrap()));
        let mut child = Command::new(env!("CARGO_BIN_EXE_myrmeon-replay")).arg("--research")
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(request.canonical_string().as_bytes()).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        feed.path = parquet;
        feed.format = HistoricalFormat::NormalizedMarketEventParquet;
        let replay = LoadedHistoricalAdapter::load(feed, &first.logical_time.timeline_id, 0).unwrap();
        let expected: Vec<_> = events.iter().filter(|e| e.kind == first.kind).cloned().collect();
        assert_eq!(replay.events(), expected.as_slice());
        let qty: i128 = replay.events().iter().map(|e| field_value(e, "trade_qty").unwrap()).sum();
        assert_eq!(qty, 500_000_000);
        println!("{} prints={} volume=5 component_calls={} IPC/Parquet identical",
            first.binding.alias, expected.len(), engine.component_calls(&first.binding.alias));
    }
    println!("Evidence: {}", dir.display());
}

const PERP_SNAPSHOT: &str = r#"{"data":{"lastUpdateId":100,"bids":[["100.00000000","2.00000000"]],"asks":[["100.50000000","3.00000000"]]}}"#;
const PERP_DELTA: &str = r#"{"e":"depthUpdate","E":1700000001000,"s":"BTCUSDT","U":100,"u":105,"pu":99,"b":[["99.90000000","4.00000000"]],"a":[["100.40000000","2.00000000"]]}"#;
const PERP_MARK: &str = r#"{"e":"markPriceUpdate","E":1700000002000,"s":"BTCUSDT","p":"100.30000000","i":"100.20000000","r":"0.00010000","T":1700000100000}"#;
const PERP_TRADE: &str = r#"{"e":"aggTrade","E":1700000003000,"s":"BTCUSDT","a":42,"p":"100.25000000","q":"0.50000000","T":1700000003000,"m":false}"#;
const PERP_QUOTE: &str = r#"{"e":"bookTicker","E":1700000004000,"s":"BTCUSDT","u":400,"b":"100.10000000","B":"2.00000000","a":"100.20000000","A":"3.00000000"}"#;

fn ensure_evidence_dir() -> PathBuf {
    let evidence = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("evidence")
        .join("market-ipc");
    std::fs::create_dir_all(&evidence).expect("evidence dir");
    evidence
}

#[test]
fn real_reader_publishes_full_typed_dispatch_for_every_declared_channel() {
    let dir = work_dir("typed-perp");
    let token = "mc-typed-token".to_string();
    let boot = "mc-typed-boot".to_string();
    let dataset = dir.join("dataset.jsonl");
    std::fs::write(
        &dataset,
        [
            PERP_SNAPSHOT,
            PERP_DELTA,
            PERP_MARK,
            PERP_TRADE,
            PERP_QUOTE,
        ]
        .join("\n"),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    let addr = listener.local_addr().unwrap().to_string();
    let config = reader_config(
        &dir,
        &addr,
        &boot,
        &token,
        "binance-usdm",
        "BTCUSDT",
        3,
        Some("binance-usdm-perp"),
        None,
        None,
        0,
    );
    let stub = collect_frames(listener, token, boot);
    let output = run_reader(&config);
    assert!(
        output.status.success(),
        "reader failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let collected = stub.join().unwrap();

    // 1. Capability announcement first: exact declared channels/depth and honest status.
    let announcement = collected.capability.expect("capability announcement");
    let declared = myrmeon_runtime::protocol::reader_capability_from(&announcement)
        .expect("parse capability");
    for channel in [
        "BOOK_SNAPSHOT",
        "BOOK_DELTA",
        "TRADE",
        "QUOTE",
        "PERP_MARK",
        "PERP_INDEX",
        "PERP_FUNDING",
    ] {
        assert!(
            declared
                .capability
                .channels
                .iter()
                .any(|candidate| candidate.as_str() == channel),
            "capability declares {channel}"
        );
    }
    assert_eq!(declared.capability.max_depth, 3, "declared full depth");
    assert!(
        announcement
            .get("qualification")
            .and_then(|q| q.get(&witness()))
            .and_then(Json::as_bool)
            == Some(false),
        "fixture/controlled run never claims live public qualification"
    );
    assert_eq!(
        announcement
            .get("qualification")
            .and_then(|q| q.get("status"))
            .and_then(Json::as_str),
        Some("FIXTURE_DETERMINISTIC")
    );

    // 2. Book channels ride exact pinned cuts only.
    assert_eq!(collected.cuts.len(), 2, "perp snapshot + bridged delta cuts");
    let last_cut = myrmeon_core::event::MarketCut::from_json(
        collected.cuts[1].get("cut").expect("cut payload"),
    )
    .expect("valid cut");
    assert_eq!(last_cut.cut_ref.scope.as_str(), "binance-usdm-BTCUSDT");
    // The controlled fixture declares publish_depth=3, but this initial snapshot genuinely
    // carries exactly one bid level, so the bid side is certified to one level. The later
    // bid delta sits below the snapshot's seeded best bid (99.9 < 100) and therefore cannot
    // certify a deeper bid: the published cut must stay at the actual confirmed one level
    // and never pad or invent a second level. The improving ask delta (100.4 <= 100.5) does
    // certify two ask levels, so the cut reports exactly the certified depth per side.
    assert_eq!(
        last_cut.bids.len(),
        1,
        "one-level bid boundary: publish exactly the certified depth"
    );
    assert_eq!(
        last_cut.asks.len(),
        2,
        "improving ask delta certifies two ask levels"
    );

    // 3. Every non-book channel is relayed as a typed event with the exact cut boundary.
    let mut relayed_channels = Vec::new();
    for frame in &collected.typed {
        let (events, boundary, _account) =
            myrmeon_runtime::protocol::market_event_from(frame).expect("typed frame");
        assert!(!events.is_empty());
        let reference = boundary.expect("typed frame carries the exact cut boundary");
        assert_eq!(
            reference.scope.as_str(),
            "binance-usdm-BTCUSDT",
            "typed relay boundary is the exact published cut identity"
        );
        for event in &events {
            event.validate().expect("valid typed event");
            assert!(
                declared.supports(&event.binding).is_ok(),
                "relayed event {} is declared by the feed capability",
                event.binding.alias
            );
            relayed_channels.push(event.kind.as_str().to_string());
        }
    }
    assert_eq!(
        relayed_channels,
        vec![
            "PERP_MARK",
            "PERP_INDEX",
            "PERP_FUNDING",
            "TRADE",
            "QUOTE"
        ],
        "full typed dispatch in source order (no funding-only patch)"
    );

    // 4. Reader report records the typed relay and channel coverage.
    let report = read_json(&dir.join("raw").join("reader-report.json"));
    assert_eq!(report.str_field("mode").unwrap(), "wire-controlled");
    // The controlled fixture really configures publish_depth=3; capability and report must
    // agree with that config even where the recorded book itself is shallower.
    assert_eq!(
        report.int_field("publish_depth").unwrap(),
        3,
        "controlled fixture's actual publish_depth config"
    );
    assert_eq!(report.int_field("declared_max_depth").unwrap(), 3);
    assert_eq!(report.int_field("cuts_published").unwrap(), 2);
    assert_eq!(report.int_field("typed_frames").unwrap(), 5);
    assert_eq!(report.int_field("typed_events").unwrap(), 5);
    let channels = report.get("channels").expect("channel counters");
    assert_eq!(channels.int_field("PERP_MARK").unwrap(), 1);
    assert_eq!(channels.int_field("PERP_INDEX").unwrap(), 1);
    assert_eq!(channels.int_field("PERP_FUNDING").unwrap(), 1);
    assert_eq!(channels.int_field("TRADE").unwrap(), 1);
    assert_eq!(channels.int_field("QUOTE").unwrap(), 1);
    assert_eq!(
        report
            .get("qualification")
            .and_then(|q| q.get(&witness()))
            .and_then(Json::as_bool),
        Some(false)
    );
    assert!(report.get("bridge").is_some(), "sequence continuity facts reported");
    let evidence = ensure_evidence_dir();
    let _ = std::fs::copy(
        dir.join("raw").join("reader-report.json"),
        evidence.join("reader-typed-report.json"),
    );
}

/// Counterpart to the one-level boundary in the typed-dispatch test: a genuinely two-level
/// initial snapshot with the configured publish depth must publish both levels, best-first,
/// with their exact recorded prices/quantities (the shallow fixture can never show this).
const PERP_SNAPSHOT_TWO_LEVELS: &str = r#"{"data":{"lastUpdateId":100,"bids":[["100.00000000","2.00000000"],["99.90000000","4.00000000"]],"asks":[["100.50000000","3.00000000"],["100.60000000","1.00000000"]]}}"#;

#[test]
fn published_book_cut_keeps_every_level_the_initial_snapshot_covers() {
    let dir = work_dir("typed-depth-two-levels");
    let token = "mc-depth-token".to_string();
    let boot = "mc-depth-boot".to_string();
    std::fs::write(dir.join("dataset.jsonl"), PERP_SNAPSHOT_TWO_LEVELS).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    let addr = listener.local_addr().unwrap().to_string();
    // Actual publish_depth config for this controlled fixture: two levels.
    let config = reader_config(
        &dir,
        &addr,
        &boot,
        &token,
        "binance-usdm",
        "BTCUSDT",
        2,
        Some("binance-usdm-perp"),
        None,
        None,
        0,
    );
    let stub = collect_frames(listener, token, boot);
    let output = run_reader(&config);
    assert!(
        output.status.success(),
        "reader failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let collected = stub.join().unwrap();
    let announcement = collected.capability.expect("capability announcement");
    let declared =
        myrmeon_runtime::protocol::reader_capability_from(&announcement).expect("parse capability");
    assert_eq!(
        declared.capability.max_depth, 2,
        "configured publish_depth is declared in full"
    );
    assert_eq!(
        collected.cuts.len(),
        1,
        "the initial snapshot publishes exactly one cut"
    );
    let cut = myrmeon_core::event::MarketCut::from_json(
        collected.cuts[0].get("cut").expect("cut payload"),
    )
    .expect("valid cut");
    assert_eq!(cut.cut_ref.scope.as_str(), "binance-usdm-BTCUSDT");
    assert!(
        cut.bids.len() >= 2,
        "initial snapshot covers two bid levels, published {}",
        cut.bids.len()
    );
    assert!(
        cut.asks.len() >= 2,
        "initial snapshot covers two ask levels, published {}",
        cut.asks.len()
    );
    let levels = |levels: &[myrmeon_core::event::Level]| {
        levels
            .iter()
            .map(|level| (level.price.to_string(), level.qty.to_string()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        levels(&cut.bids),
        vec![("100".to_string(), "2".to_string()), ("99.9".to_string(), "4".to_string())],
        "two-level bid ladder published best-first with exact recorded values"
    );
    assert_eq!(
        levels(&cut.asks),
        vec![("100.5".to_string(), "3".to_string()), ("100.6".to_string(), "1".to_string())],
        "two-level ask ladder published best-first with exact recorded values"
    );
    let report = read_json(&dir.join("raw").join("reader-report.json"));
    assert_eq!(
        report.int_field("publish_depth").unwrap(),
        2,
        "controlled fixture's actual publish_depth config"
    );
    assert_eq!(report.int_field("declared_max_depth").unwrap(), 2);
    assert_eq!(report.int_field("cuts_published").unwrap(), 1);
}

/// Emulates a real public JSONL market feed: accepts connections, verifies the Reader's
/// subscribe document on every (re)connect, serves frames and drops the first connection to
/// exercise source-generation reconnect/resnapshot.
fn spawn_public_feed_stub(
    listener: TcpListener,
    frames: Vec<&'static str>,
    first_connection_frames: usize,
) -> thread::JoinHandle<Vec<String>> {
    thread::spawn(move || {
        let mut subscribes = Vec::new();
        for connection in 0..2 {
            let (mut socket, _) = listener.accept().expect("public feed connection");
            let _ = socket.set_read_timeout(Some(Duration::from_secs(5)));
            let mut reader = BufReader::new(socket.try_clone().expect("clone"));
            let mut subscribe = String::new();
            reader.read_line(&mut subscribe).expect("subscribe document");
            subscribes.push(subscribe.trim().to_string());
            let slice: &[&str] = if connection == 0 {
                &frames[..first_connection_frames]
            } else {
                &frames[first_connection_frames..]
            };
            for frame in slice {
                socket.write_all(frame.as_bytes()).unwrap();
                socket.write_all(b"\n").unwrap();
                socket.flush().unwrap();
                thread::sleep(Duration::from_millis(5));
            }
            if connection == 0 {
                drop(socket);
            } else {
                thread::sleep(Duration::from_millis(50));
                drop(socket);
            }
        }
        subscribes
    })
}

/// Minimal service stub for the public-path test: completes the handshake and drains frames
/// (this test asserts on the Reader's own report and the feed-stub subscribe behaviour).
fn drain_service(listener: TcpListener, token: String, boot: String) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("reader connect");
        set_timeouts(&stream, 30_000, 30_000).unwrap();
        handshake_server(&mut stream, &token, &boot).expect("reader handshake");
        let welcome = Json::object().set("type", json_str("WELCOME"));
        myrmeon_platform::ipc::write_frame(&mut stream, &welcome).expect("welcome");
        while read_frame(&mut stream).is_ok() {}
    })
}

#[test]
fn real_public_feed_path_subscribes_reconnects_and_dedups_cross_generation() {
    let dir = work_dir("public-feed");
    let token = "mc-public-token".to_string();
    let boot = "mc-public-boot".to_string();
    let service_listener = TcpListener::bind("127.0.0.1:0").expect("service listener");
    let service_addr = service_listener.local_addr().unwrap().to_string();
    let service = drain_service(service_listener, token.clone(), boot.clone());
    let listener = TcpListener::bind("127.0.0.1:0").expect("feed listener");
    let public_addr = listener.local_addr().unwrap().to_string();
    // Connection 1: book snapshot + delta + one trade. Reconnect: a delta forcing a
    // source-generation resnapshot, then the SAME trade occurrence replayed under the new
    // generation (must not be published twice).
    let frames = vec![
        PERP_SNAPSHOT,
        PERP_DELTA,
        PERP_TRADE,
        PERP_DELTA,
        PERP_TRADE,
    ];
    let feed = spawn_public_feed_stub(listener, frames, 3);
    let subscribe = r#"{"method":"SUBSCRIBE","params":["btcusdt@depth","btcusdt@aggTrade"],"id":1}"#;
    let config = reader_config(
        &dir,
        &service_addr,
        &boot,
        &token,
        "binance-usdm",
        "BTCUSDT",
        2,
        Some("binance-usdm-perp"),
        Some(&public_addr),
        Some(subscribe),
        // Process the replayed trade (5th wire event) and then stop deterministically.
        5,
    );
    let output = run_reader(&config);
    assert!(
        output.status.success(),
        "public-path reader failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    service.join().unwrap();
    let subscribes = feed.join().unwrap();
    assert_eq!(
        subscribes,
        vec![subscribe.to_string(), subscribe.to_string()],
        "subscribe document written on every (re)connect"
    );

    let report = read_json(&dir.join("raw").join("reader-report.json"));
    assert_eq!(report.str_field("mode").unwrap(), "wire-public-tcp");
    assert_eq!(
        report
            .get("qualification")
            .and_then(|q| q.get("status"))
            .and_then(Json::as_str),
        Some("PUBLIC_TCP_PATH_EXERCISED")
    );
    assert_eq!(
        report
            .get("qualification")
            .and_then(|q| q.get(&witness()))
            .and_then(Json::as_bool),
        Some(false),
        "implemented public path is not claimed as live public qualification"
    );
    assert_eq!(report.int_field("reconnects").unwrap(), 1);
    assert_eq!(report.int_field("events").unwrap(), 5);
    let bridge = report.get("bridge").expect("bridge continuity facts");
    assert!(bridge.int_field("gaps").unwrap() >= 1, "sequence gap reported");
    assert_eq!(report.int_field("typed_events").unwrap(), 2);
    let recent_gaps = report
        .get("recent_gaps")
        .and_then(Json::as_array)
        .expect("recent gap records");
    assert!(
        !recent_gaps.is_empty(),
        "explicit gap quality records are reported"
    );
    let gap = &recent_gaps[0];
    assert_eq!(gap.str_field("status").unwrap(), "GAP");
    assert!(!gap.str_field("reason").unwrap().is_empty(), "gap reason named");
    // Book cuts: snapshot + delta (gen1) + resnapshot repair (gen2).
    assert_eq!(report.int_field("cuts_published").unwrap(), 3);
    // The replayed identical trade occurrence must never be counted twice, even under the
    // new source generation (Reader-side dedup reports the suppression).
    let channels = report.get("channels").expect("channel counters");
    assert_eq!(channels.int_field("TRADE").unwrap(), 2, "decoded twice by the adapter");
    assert_eq!(
        report.int_field("typed_events").unwrap(),
        2,
        "only one TRADE occurrence + one explicit GAP frame are published"
    );
    assert!(
        report.int_field("duplicate_occurrences_suppressed").unwrap() >= 1,
        "cross-generation duplicate occurrence suppressed and counted"
    );
    let evidence = ensure_evidence_dir();
    let _ = std::fs::copy(
        dir.join("raw").join("reader-report.json"),
        evidence.join("reader-public-path-report.json"),
    );
}
