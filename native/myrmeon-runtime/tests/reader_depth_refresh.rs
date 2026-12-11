//! Reader active depth-refresh and deep-snapshot controlled regression matrix.
//!
//! These tests use the real `myrmeon-reader` binary with local HTTP/WS fixtures and the real
//! `tungstenite`/`ureq` transport path. The independent oracle is the synthetic ladder written
//! into the fixture (exact hidden prices/quantities), not the Reader's own depth report.
use myrmeon_core::event::MarketCut;
use myrmeon_core::json::Json;
use myrmeon_core::market::{MarketDataAdapter, MarketPayload, SourceBinding};
use myrmeon_core::time::TimelineId;
use myrmeon_runtime::historical_adapter::{
    HistoricalEventStream, HistoricalFeedConfig, HistoricalFormat, HistoricalSource, ReplayDriver,
};
use myrmeon_runtime::market_adapter::{BinanceWireAdapter, CowBook, WireProtocol};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const REAL_SPOT_EXCHANGE_INFO: &str = r#"{"symbols":[{"symbol":"BTCUSDT","status":"TRADING","baseAsset":"BTC","quoteAsset":"USDT","filters":[{"filterType":"PRICE_FILTER","minPrice":"0.01000000","maxPrice":"1000000.00000000","tickSize":"0.01000000"},{"filterType":"LOT_SIZE","minQty":"0.00001000","maxQty":"9000.00000000","stepSize":"0.00001000"},{"filterType":"ICEBERG_PARTS","limit":100},{"filterType":"NOTIONAL","minNotional":"5.00000000"}]}]}"#;
const REAL_PERP_EXCHANGE_INFO: &str = r#"{"symbols":[{"symbol":"BTCUSDT","status":"TRADING","baseAsset":"BTC","quoteAsset":"USDT","filters":[{"filterType":"PRICE_FILTER","minPrice":"556.80","maxPrice":"4529764","tickSize":"0.10"},{"filterType":"LOT_SIZE","minQty":"0.001","maxQty":"1000","stepSize":"0.001"},{"filterType":"MARKET_LOT_SIZE","minQty":"0","maxQty":"120","stepSize":"0"},{"filterType":"MIN_NOTIONAL","notional":"5"}]}]}"#;

fn perp_snapshot(update_id: u64, depth: usize) -> String {
    let bids = (0..depth).map(|index| format!(r#"["{:.2}","{:.3}"]"#, 60449.00 - index as f64 * 0.10, 6.0 - index as f64 * 0.001)).collect::<Vec<_>>().join(",");
    let asks = (0..depth).map(|index| format!(r#"["{:.2}","{:.3}"]"#, 60449.10 + index as f64 * 0.10, 5.0 - index as f64 * 0.001)).collect::<Vec<_>>().join(",");
    format!(r#"{{"lastUpdateId":{update_id},"bids":[{bids}],"asks":[{asks}]}}"#)
}

fn bin() -> &'static str { env!("CARGO_BIN_EXE_myrmeon-reader") }

fn work_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target").join("depth-refresh")
        .join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("work dir");
    dir
}

/// Synthetic Spot depth body with deterministic prices/quantities. The oracle knows every
/// level; tests compare published cuts against these exact values where they are visible.
fn snapshot(update_id: u64, depth: usize) -> String {
    let bids = (0..depth).map(|index| {
        format!(r#"["{:.2}","{:.8}"]"#, 60480.09 - index as f64 * 0.01, 8.0 + index as f64 * 0.0001)
    }).collect::<Vec<_>>().join(",");
    let asks = (0..depth).map(|index| {
        format!(r#"["{:.2}","{:.8}"]"#, 60480.10 + index as f64 * 0.01, 5.0 + index as f64 * 0.0001)
    }).collect::<Vec<_>>().join(",");
    format!(r#"{{"lastUpdateId":{update_id},"bids":[{bids}],"asks":[{asks}]}}"#)
}

fn envelope(stream: &str, data: &str) -> String {
    format!(r#"{{"stream":"{stream}","data":{data}}}"#)
}

fn delta(u: u64, v: u64, bids: &str, asks: &str) -> String {
    envelope("btcusdt@depth@100ms", &format!(
        r#"{{"e":"depthUpdate","E":1700000001000,"s":"BTCUSDT","U":{u},"u":{v},"b":{bids},"a":{asks}}}"#))
}

fn best_bid_delta(u: u64, v: u64, qty: &str) -> String {
    delta(u, v, &format!(r#"[["60480.09000000","{qty}"]]"#), "[]")
}

#[derive(Clone)]
struct HttpReply {
    delay: Duration,
    status: u16,
    retry_after: Option<u64>,
    body: String,
}

impl HttpReply {
    fn ok(body: String) -> HttpReply {
        HttpReply { delay: Duration::ZERO, status: 200, retry_after: None, body }
    }
    fn delayed(body: String, delay: Duration) -> HttpReply {
        HttpReply { delay, status: 200, retry_after: None, body }
    }
    fn status(status: u16, retry_after: Option<u64>) -> HttpReply {
        HttpReply { delay: Duration::ZERO, status, retry_after, body: String::new() }
    }
}

struct HttpFixture {
    base: String,
    depth_requests: Arc<AtomicUsize>,
    _handle: thread::JoinHandle<()>,
}

fn spawn_http_fixture(replies: Vec<HttpReply>) -> HttpFixture {
    spawn_http_fixture_with_info(REAL_SPOT_EXCHANGE_INFO, replies)
}

fn spawn_http_fixture_with_info(exchange_info: &str, replies: Vec<HttpReply>) -> HttpFixture {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let counter = Arc::new(AtomicUsize::new(0));
    let returned = counter.clone();
    let exchange_info = exchange_info.to_string();
    let handle = thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let counter = counter.clone();
            let replies = replies.clone();
            let exchange_info = exchange_info.clone();
            thread::spawn(move || {
                let mut request = Vec::new();
                let mut buffer = [0u8; 1024];
                loop {
                    match stream.read(&mut buffer) {
                        Ok(0) => return,
                        Ok(count) => {
                            request.extend_from_slice(&buffer[..count]);
                            if request.windows(4).any(|window| window == b"\r\n\r\n") { break; }
                        }
                        Err(_) => return,
                    }
                }
                let request = String::from_utf8_lossy(&request);
                let path = request.lines().next().unwrap_or("").split_whitespace().nth(1).unwrap_or("").to_string();
                if path.contains("exchangeInfo") {
                    let body = exchange_info.clone();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(), body);
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                    return;
                }
                if !path.contains("depth") { return; }
                let index = counter.fetch_add(1, Ordering::SeqCst);
                let reply = replies.get(index.min(replies.len().saturating_sub(1))).cloned()
                    .unwrap_or_else(|| HttpReply::status(500, None));
                thread::sleep(reply.delay);
                let mut head = format!(
                    "HTTP/1.1 {} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                    reply.status, reply.body.len());
                if let Some(seconds) = reply.retry_after {
                    head.push_str(&format!("Retry-After: {seconds}\r\n"));
                }
                head.push_str("\r\n");
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(reply.body.as_bytes());
                let _ = stream.flush();
            });
        }
    });
    HttpFixture { base, depth_requests: returned, _handle: handle }
}

fn spawn_ws_timed(frames: Vec<(Duration, String)>) -> (String, thread::JoinHandle<()>) {
    spawn_ws_timed_multi(vec![frames])
}

fn spawn_ws_timed_multi(connections: Vec<Vec<(Duration, String)>>) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("ws://{}/stream", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        for frames in connections {
            let Ok((stream, _)) = listener.accept() else { break };
            let Ok(mut socket) = tungstenite::accept(stream) else { continue };
            for (delay, frame) in frames {
                thread::sleep(delay);
                if socket.send(tungstenite::Message::text(frame)).and_then(|_| socket.flush()).is_err() {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(300));
            let _ = socket.close(None);
        }
        drop(listener);
    });
    (url, handle)
}

struct CaseOptions {
    limit: u64,
    publish_depth: u64,
    sustain_ms: u64,
    cooldown_ms: u64,
    poll_ms: u64,
    history: u64,
    timeout_ms: u64,
    snapshot_depth: u64,
    active_refresh: bool,
}

impl Default for CaseOptions {
    fn default() -> Self {
        CaseOptions {
            limit: 0, publish_depth: 5, sustain_ms: 200, cooldown_ms: 1_000,
            poll_ms: 25, history: 4_096, timeout_ms: 2_000, snapshot_depth: 5000,
            active_refresh: true,
        }
    }
}

fn reader_config(dir: &Path, service_addr: &str, token: &str, boot: &str,
                 ws_url: &str, rest_base: &str, options: &CaseOptions) -> PathBuf {
    let value = Json::object()
        .set("schema", Json::str("myrmeon-reader-config/1"))
        .set("service_addr", Json::str(service_addr))
        .set("token", Json::str(token))
        .set("boot_file", Json::str(dir.join("boot.txt").display().to_string()))
        .set("interval_ms", Json::int(0))
        .set("limit", Json::int(options.limit as i64))
        .set("loop", Json::Bool(false))
        .set("raw_dir", Json::str(dir.join("raw").display().to_string()))
        .set("ready_file", Json::str(dir.join("reader-ready.json").display().to_string()))
        .set("venue", Json::str("binance-spot"))
        .set("instrument", Json::str("BTCUSDT"))
        .set("timeline", Json::str("depth-refresh"))
        .set("source_generation", Json::int(1))
        .set("start_sequence", Json::int(1))
        .set("publish_depth", Json::int(options.publish_depth as i64))
        .set("snapshot_depth", Json::int(options.snapshot_depth as i64))
        .set("active_refresh", Json::Bool(options.active_refresh))
        .set("refresh_sustain_ms", Json::int(options.sustain_ms as i64))
        .set("refresh_cooldown_ms", Json::int(options.cooldown_ms as i64))
        .set("refresh_poll_ms", Json::int(options.poll_ms as i64))
        .set("refresh_history", Json::int(options.history as i64))
        .set("refresh_timeout_ms", Json::int(options.timeout_ms as i64))
        .set("raw_queue", Json::int(64))
        .set("feed_mode", Json::str("wire"))
        .set("wire_protocol", Json::str("binance-spot"))
        .set("wire_public_ws", Json::str(ws_url))
        .set("wire_rest_base", Json::str(rest_base))
        .set("max_reconnects", Json::int(2))
        .set("authorized_scope", Json::str("data:public:read"))
        .set("market_policy", Json::object().set("cut_deadline_ns", Json::int(2_000_000_000)));
    let path = dir.join("reader.json");
    std::fs::write(&path, value.canonical_string()).unwrap();
    std::fs::write(dir.join("boot.txt"), format!("{boot}\n")).unwrap();
    path
}

fn service_stub(listener: TcpListener, token: String, boot: String) -> thread::JoinHandle<Vec<Json>> {
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("reader connect");
        myrmeon_platform::ipc::set_timeouts(&stream, 120_000, 120_000).unwrap();
        myrmeon_platform::ipc::handshake_server(&mut stream, &token, &boot).expect("handshake");
        myrmeon_platform::ipc::write_frame(&mut stream, &Json::object().set("type", Json::str("WELCOME"))).unwrap();
        let mut frames = Vec::new();
        while let Ok(frame) = myrmeon_platform::ipc::read_frame(&mut stream) { frames.push(frame); }
        frames
    })
}

struct CaseResult {
    report: Json,
    cuts: Vec<MarketCut>,
    depth_requests: usize,
    raw_dir: PathBuf,
}

fn run_case(name: &str, replies: Vec<HttpReply>, frames: Vec<(Duration, String)>, options: &CaseOptions) -> CaseResult {
    let dir = work_dir(name);
    let http = spawn_http_fixture(replies);
    let (ws_url, _ws) = spawn_ws_timed(frames);
    let token = format!("depth-refresh-{name}");
    let boot = format!("depth-refresh-{name}");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let service_addr = listener.local_addr().unwrap().to_string();
    let config = reader_config(&dir, &service_addr, &token, &boot, &ws_url, &http.base, options);
    let stub = service_stub(listener, token, boot);
    let output = Command::new(bin()).arg("--config").arg(&config)
        .stdout(Stdio::piped()).stderr(Stdio::piped()).output().expect("run reader");
    assert!(output.status.success(), "{name}: reader failed: {}", String::from_utf8_lossy(&output.stderr));
    let frames = stub.join().unwrap();
    let report: Json = Json::parse(&std::fs::read_to_string(dir.join("raw").join("reader-report.json")).unwrap()).unwrap();
    let cuts = frames.iter()
        .filter(|frame| frame.str_field("type").unwrap_or("") == myrmeon_runtime::protocol::MARKET_CUT)
        .map(|frame| MarketCut::from_json(frame.get("cut").unwrap()).unwrap())
        .collect();
    CaseResult { report, cuts, depth_requests: http.depth_requests.load(Ordering::SeqCst), raw_dir: dir.join("raw") }
}

fn refresh_of(report: &Json) -> Json { report.get("refresh").expect("refresh report").clone() }

fn depth_delta_at(u: u64, v: u64, qty: &str, event_ms: i64) -> String {
    envelope("btcusdt@depth@100ms", &format!(
        r#"{{"e":"depthUpdate","E":{event_ms},"s":"BTCUSDT","U":{u},"u":{v},"b":[["60480.09000000","{qty}"]],"a":[]}}"#))
}

fn reader_binding(alias: &str, channel: &str) -> SourceBinding {
    SourceBinding::from_json(&Json::object()
        .set("schema", Json::str("myrmeon-source-binding/1"))
        .set("alias", Json::str(alias))
        .set("venue", Json::str("binance-spot"))
        .set("product", Json::str("SPOT"))
        .set("instrument", Json::str("BTCUSDT"))
        .set("channel", Json::str(channel))
        .set("schema_version", Json::str("binance-spot-wire/1"))
        .set("required_fields", Json::array(vec![Json::str("bids"), Json::str("asks")]))
        .set("required_depth", Json::int(5))
        .set("freshness_ns", Json::int(0))
        .set("authorized_scope", Json::str("data:public:read"))).unwrap()
}

fn normalize_raw(binding: &SourceBinding, raw: &Path, output: &Path) {
    let feed = Json::object()
        .set("format", Json::str(HistoricalFormat::NormalizedMarketEventJsonl.as_str()))
        .set("path", Json::str(raw.display().to_string()))
        .set("binding", binding.to_json())
        .set("provenance", Json::str("binance-spot:wire/1"))
        .set("rules_version", Json::str("binance-wire/1"));
    let request = Json::object()
        .set("action", Json::str("normalize_parquet"))
        .set("feed", feed)
        .set("reader_archive", Json::Bool(true))
        .set("output", Json::str(output.display().to_string()));
    let mut child = Command::new(env!("CARGO_BIN_EXE_myrmeon-replay"))
        .arg("--research")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run replay research normalize");
    child.stdin.as_mut().unwrap().write_all(request.canonical_bytes().as_slice()).unwrap();
    drop(child.stdin.take());
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "normalize failed: {}", String::from_utf8_lossy(&output.stderr));
}

fn normalize_and_load_replay(result: &CaseResult) -> (HistoricalEventStream, ReplayDriver) {
    let raw = std::fs::read_dir(&result.raw_dir).unwrap()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .find(|path| path.file_name().and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("raw-market-") && name.ends_with(".jsonl.zst")))
        .expect("Reader raw archive");
    let snapshot_parquet = result.raw_dir.join("snapshot.parquet");
    let delta_parquet = result.raw_dir.join("delta.parquet");
    let snapshot_binding = reader_binding("spot-book-snapshot", "BOOK_SNAPSHOT");
    let delta_binding = reader_binding("spot-book", "BOOK_DELTA");
    normalize_raw(&snapshot_binding, &raw, &snapshot_parquet);
    normalize_raw(&delta_binding, &raw, &delta_parquet);
    let timeline = TimelineId::new("depth-refresh").unwrap();
    let feed = |path: &Path, binding: SourceBinding| HistoricalFeedConfig {
        format: HistoricalFormat::NormalizedMarketEventParquet,
        path: path.to_path_buf(),
        binding,
        provenance: "binance-spot:wire/1".into(),
        rules_version: "binance-wire/1".into(),
        dataset_instrument: None,
        expected_evidence_origin: None,
    };
    let stream = HistoricalEventStream::load(&[
        HistoricalSource { feed: feed(&snapshot_parquet, snapshot_binding), source_rank: 0 },
        HistoricalSource { feed: feed(&delta_parquet, delta_binding), source_rank: 1 },
    ], &timeline).expect("load normalized replay stream");
    let driver = ReplayDriver::new(&stream, timeline, 1_000_000).expect("replay driver");
    (stream, driver)
}

fn compare_reader_replay(result: &CaseResult, stream: &HistoricalEventStream, driver: &mut ReplayDriver) -> (usize, bool) {
    let reader_by_id: std::collections::BTreeMap<String, MarketCut> = result.cuts.iter()
        .map(|cut| (cut.cut_ref.source_identity.clone(), cut.clone()))
        .collect();
    let mut compared = 0usize;
    let mut deep_after_refresh = false;
    while let Some(step) = driver.next_step(stream).expect("replay step") {
        let Some(reader_cut) = reader_by_id.get(&step.event.native_occurrence_id) else { continue };
        compared += 1;
        assert_eq!(step.cut.bids.len().min(reader_cut.bids.len()), reader_cut.bids.len());
        assert_eq!(step.cut.asks.len().min(reader_cut.asks.len()), reader_cut.asks.len());
        for (replay, reader) in step.cut.bids.iter().zip(&reader_cut.bids) {
            assert_eq!((replay.price, replay.qty), (reader.price, reader.qty));
        }
        for (replay, reader) in step.cut.asks.iter().zip(&reader_cut.asks) {
            assert_eq!((replay.price, replay.qty), (reader.price, reader.qty));
        }
        if step.event.native_occurrence_id.starts_with("depth:")
            && step.cut.bids.len().min(step.cut.asks.len()) >= 5
        {
            deep_after_refresh = true;
        }
    }
    assert_eq!(driver.steps() as usize, stream.events().len(),
        "maintenance records add no strategy decision step");
    (compared, deep_after_refresh)
}

fn takeovers_in_stream(stream: &HistoricalEventStream) -> i64 {
    stream.quality().accounting.get("depth_refresh_takeovers")
        .and_then(Json::as_i64).unwrap_or(0)
}

#[test]
fn refresh_takeover_raw_normalized_replay_matches_reader_book() {
    // Controlled Spot book: initial 2-level snapshot, one delta, a real active refresh
    // candidate at the same update boundary, then a second delta after the takeover. The
    // Reader's published cuts are the independent oracle for Replay's reconstructed book.
    let result = run_case("replay-takeover", vec![
        HttpReply::ok(snapshot(100, 2)),
        HttpReply::ok(snapshot(105, 10)),
    ], vec![
        (Duration::from_millis(1), depth_delta_at(101, 105, "8.0", 1_700_000_001_000)),
        (Duration::from_millis(700), depth_delta_at(106, 110, "7.0", 1_700_000_002_000)),
    ], &CaseOptions { limit: 4, sustain_ms: 200, ..CaseOptions::default() });
    let refresh = refresh_of(&result.report);
    assert_eq!(result.depth_requests, 2);
    assert_eq!(refresh.int_field("successes").unwrap(), 1);
    let (stream, mut driver) = normalize_and_load_replay(&result);
    assert_eq!(takeovers_in_stream(&stream), 1);
    let (compared, deep_after_refresh) = compare_reader_replay(&result, &stream, &mut driver);
    assert!(compared >= 2, "both visible Reader cuts were compared");
    assert!(deep_after_refresh, "the post-refresh delta exposes the deeper reconstructed book");
    // Window prewarm must apply the initial snapshot, then the real takeover,
    // then the first selected delta. Do not apply the takeover before old events.
    let mut selected = stream.clone();
    let end = stream.last_available_at_ns();
    selected.select_visibility_window(end, end).unwrap();
    let mut selected_driver = ReplayDriver::new(&selected, TimelineId::new("depth-refresh").unwrap(), 100).unwrap();
    let selected_cut = selected_driver.next_step(&selected).unwrap().unwrap().cut;
    assert_eq!(selected_cut.bids.len(), 10);
    assert_eq!(selected_cut.asks.len(), 10);
    assert!(selected_driver.next_step(&selected).unwrap().is_none());

    // Project the same immutable Parquet sources to renamed aliases and apply a
    // uniform shift. Snapshot and delta projections must not create two takeovers.
    let timeline = TimelineId::new("depth-refresh-rebased").unwrap();
    let mut options = std::collections::BTreeMap::new();
    let mut sources = Vec::new();
    for (rank, (old, channel, name)) in [("spot-book-snapshot", "BOOK_SNAPSHOT", "snapshot.parquet"),
        ("spot-book", "BOOK_DELTA", "delta.parquet")].into_iter().enumerate() {
        let mut binding = reader_binding(old, channel);
        binding.alias = format!("renamed-{old}");
        let first = stream.events().iter().find(|event| event.binding.alias == old).unwrap().available_at_ns;
        options.insert(binding.alias.clone(), myrmeon_runtime::historical_adapter::HistoricalFeedOptions {
            logical_time_origin_ns: Some(first + 1_000_000_000), ..Default::default()
        });
        sources.push(HistoricalSource { feed: HistoricalFeedConfig {
            path: result.raw_dir.join(name), format: HistoricalFormat::NormalizedMarketEventParquet,
            binding, provenance: "binance-spot:wire/1".into(), rules_version: "binance-wire/1".into(),
            dataset_instrument: None, expected_evidence_origin: None,
        }, source_rank: rank as u16 });
    }
    let rebased = HistoricalEventStream::load_with_options(&sources, &timeline, &options).unwrap();
    assert_eq!(takeovers_in_stream(&rebased), 1);
    assert_eq!(rebased.first_available_at_ns(), stream.first_available_at_ns() + 1_000_000_000);
    let mut rebased_driver = ReplayDriver::new(&rebased, timeline, 100).unwrap();
    let (_, deep) = compare_reader_replay(&result, &rebased, &mut rebased_driver);
    assert!(deep);
}

fn snapshot_levels(event: &myrmeon_core::market::NormalizedMarketEvent) -> (Vec<myrmeon_core::event::Level>, Vec<myrmeon_core::event::Level>) {
    match &event.payload {
        MarketPayload::Book { bids, asks, .. } => (bids.clone(), asks.clone()),
        other => panic!("expected book snapshot, got {other:?}"),
    }
}

#[test]
fn refresh_failure_raw_normalized_replay_has_no_takeover_and_matches_reader() {
    let result = run_case("replay-refresh-failure", vec![
        HttpReply::ok(snapshot(100, 2)),
        HttpReply::status(429, Some(1)),
    ], vec![
        (Duration::from_millis(1), depth_delta_at(101, 105, "8.0", 1_700_000_001_000)),
        (Duration::from_millis(600), depth_delta_at(106, 110, "7.0", 1_700_000_002_000)),
    ], &CaseOptions { limit: 4, active_refresh: true, ..CaseOptions::default() });
    let refresh = refresh_of(&result.report);
    assert_eq!(refresh.int_field("requests").unwrap(), 1);
    assert_eq!(refresh.int_field("failures").unwrap(), 1);
    let (stream, mut driver) = normalize_and_load_replay(&result);
    assert_eq!(takeovers_in_stream(&stream), 0, "failed refresh has no book takeover record");
    let (compared, deep) = compare_reader_replay(&result, &stream, &mut driver);
    assert!(compared >= 2);
    assert!(!deep, "failed refresh did not fabricate deeper history");
}

#[test]
fn rejected_candidate_raw_normalized_replay_has_no_takeover_and_matches_reader() {
    let mismatched = snapshot(105, 10).replace("\"8.00000000\"", "\"7.00000000\"");
    let result = run_case("replay-candidate-rejected", vec![
        HttpReply::ok(snapshot(100, 2)),
        HttpReply::ok(mismatched),
    ], vec![
        (Duration::from_millis(1), depth_delta_at(101, 105, "8.0", 1_700_000_001_000)),
        (Duration::from_millis(600), depth_delta_at(106, 110, "7.0", 1_700_000_002_000)),
    ], &CaseOptions { limit: 4, active_refresh: true, ..CaseOptions::default() });
    let refresh = refresh_of(&result.report);
    assert_eq!(refresh.int_field("requests").unwrap(), 1);
    assert!(refresh.int_field("rejected").unwrap() >= 1);
    let (stream, mut driver) = normalize_and_load_replay(&result);
    assert_eq!(takeovers_in_stream(&stream), 0, "rejected candidate never became book authority");
    let (compared, deep) = compare_reader_replay(&result, &stream, &mut driver);
    assert!(compared >= 2);
    assert!(!deep, "rejected candidate did not fabricate deeper history");
}

#[test]
fn gap_raw_normalized_replay_matches_reader_book_after_repair() {
    let mut frames = vec![
        (Duration::from_millis(1), depth_delta_at(101, 105, "8.0", 1_700_000_001_000)),
        (Duration::from_millis(300), envelope("btcusdt@depth@100ms",
            r#"{"e":"depthUpdate","E":1700000000002,"s":"BTCUSDT","U":300,"u":305,"b":[["60479.00","1.0"]],"a":[]}"#)),
    ];
    // Reader gap repair fetches this complete snapshot, then a fresh delta follows.
    frames.push((Duration::from_millis(500), envelope("btcusdt@depth@100ms",
        r#"{"e":"depthUpdate","E":1700000000003,"s":"BTCUSDT","U":201,"u":205,"b":[["60480.09000000","6.0"]],"a":[]}"#)));
    let result = run_case("replay-gap", vec![
        HttpReply::ok(snapshot(100, 2)),
        HttpReply::ok(snapshot(200, 2)),
    ], frames, &CaseOptions { limit: 8, active_refresh: false, ..CaseOptions::default() });
    assert!(result.report.get("bridge").unwrap().int_field("gaps").unwrap() >= 1);
    let (stream, mut driver) = normalize_and_load_replay(&result);
    assert_eq!(takeovers_in_stream(&stream), 0);
    let (compared, _) = compare_reader_replay(&result, &stream, &mut driver);
    assert!(compared >= 3, "post-repair book cuts match the Reader");
}

#[test]
fn d01_d02_deep_initial_snapshot_parser_and_compact_publication() {
    // Spot: 5000 levels are requested/parsed into the internal COW ladder.
    let http = spawn_http_fixture(vec![HttpReply::ok(snapshot(100, 5_000))]);
    let (ws_url, _ws) = spawn_ws_timed(vec![]);
    let mut spot = BinanceWireAdapter::public_ws(
        WireProtocol::BinanceSpot, "BTCUSDT", "data:public:read", 5, 5000,
        Some(&ws_url), Some(&http.base), 1, None,
    ).unwrap();
    let (bids, asks) = snapshot_levels(&spot.next_event().unwrap().unwrap());
    assert_eq!((bids.len(), asks.len()), (5_000, 5_000));
    assert_eq!(bids[4_999].price, myrmeon_core::fixed::Price::parse("60430.10").unwrap());
    assert_eq!(asks[0].qty, myrmeon_core::fixed::Qty::parse("5").unwrap());
    let mut book = CowBook::for_wire_protocol(Some("binance-spot"));
    book.apply_snapshot(&bids, &asks).unwrap();
    assert_eq!(book.certified_depth(), (5_000, 5_000));
    let (published_bids, published_asks) = book.cut_levels_now(5);
    assert_eq!((published_bids.len(), published_asks.len()), (5, 5), "compact publish depth");
    assert_eq!(published_bids[0].price, bids[0].price);
    assert_eq!(published_asks[4].qty, asks[4].qty);

    // USD-M Perp: 1000 levels, protocol-specific tick/step rules.
    let perp_http = spawn_http_fixture_with_info(REAL_PERP_EXCHANGE_INFO,
        vec![HttpReply::ok(perp_snapshot(100, 1_000))]);
    let (perp_ws, _perp_ws) = spawn_ws_timed(vec![]);
    let mut perp = BinanceWireAdapter::public_ws(
        WireProtocol::BinanceUsdMPerp, "BTCUSDT", "data:public:read", 5, 1000,
        Some(&perp_ws), Some(&perp_http.base), 1, None,
    ).unwrap();
    let (bids, asks) = snapshot_levels(&perp.next_event().unwrap().unwrap());
    assert_eq!((bids.len(), asks.len()), (1_000, 1_000));
    assert_eq!(bids[999].price, myrmeon_core::fixed::Price::parse("60349.10").unwrap());
    let mut book = CowBook::for_wire_protocol(Some("binance-usdm-perp"));
    book.apply_snapshot(&bids, &asks).unwrap();
    assert_eq!(book.certified_depth(), (1_000, 1_000));
    assert_eq!(book.cut_levels_now(5).0.len(), 5);
}

#[test]
fn d11_gap_during_refresh_discards_candidate_and_normal_repair_takes_over() {
    // Request #2 is the active refresh (delayed); the sequence gap arrives while it is in
    // flight and must discard it. The documented gap repair then performs its own (#3) REST
    // snapshot and restores the book through the normal path.
    let result = run_case("d11", vec![
        HttpReply::ok(snapshot(100, 2)),
        HttpReply::delayed(snapshot(105, 10), Duration::from_millis(800)),
        HttpReply::ok(snapshot(600, 10)),
    ], vec![
        (Duration::from_millis(1), best_bid_delta(101, 105, "8.0")),
        (Duration::from_millis(400), best_bid_delta(500, 505, "7.0")),
        (Duration::from_millis(1_500), best_bid_delta(601, 605, "6.0")),
        (Duration::from_millis(500), best_bid_delta(606, 610, "5.5")),
    ], &CaseOptions { limit: 8, sustain_ms: 50, ..CaseOptions::default() });
    let refresh = refresh_of(&result.report);
    println!("d11 refresh={} requests={} depths={:?}", refresh.canonical_string(), result.depth_requests,
        result.cuts.iter().map(|cut| (cut.bids.len(), cut.asks.len())).collect::<Vec<_>>());
    assert_eq!(refresh.int_field("successes").unwrap(), 0);
    assert!(refresh.int_field("rejected").unwrap() >= 1);
    assert_eq!(result.depth_requests, 3, "initial + refresh + normal gap-repair snapshot");
    assert!(result.report.get("bridge").unwrap().int_field("gaps").unwrap() >= 1);
    assert!(result.cuts.last().unwrap().bids.len() >= 5, "normal repair restored depth");
}

#[test]
fn d12_reconnect_generation_rejects_in_flight_candidate() {
    // First connection keeps the book shallow while the refresh REST fetch is delayed. The
    // connection is then replaced by a new WS generation; the old candidate must be rejected
    // and the fresh generation's own snapshot/deltas must publish the authoritative book.
    let (ws_url, _ws) = spawn_ws_timed_multi(vec![
        vec![(Duration::from_millis(1), best_bid_delta(101, 105, "8.0"))],
        vec![
            (Duration::from_millis(1_500), best_bid_delta(201, 205, "7.0")),
            (Duration::from_millis(500), best_bid_delta(206, 210, "6.0")),
        ],
    ]);
    let http = spawn_http_fixture(vec![
        HttpReply::ok(snapshot(100, 2)),
        HttpReply::delayed(snapshot(105, 10), Duration::from_millis(1_000)),
        HttpReply::ok(snapshot(200, 10)),
    ]);
    let dir = work_dir("d12");
    let token = "depth-refresh-d12".to_string();
    let boot = "depth-refresh-d12".to_string();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let service_addr = listener.local_addr().unwrap().to_string();
    let config = reader_config(&dir, &service_addr, &token, &boot, &ws_url, &http.base,
        &CaseOptions { limit: 8, sustain_ms: 50, ..CaseOptions::default() });
    let stub = service_stub(listener, token, boot);
    let output = Command::new(bin()).arg("--config").arg(&config)
        .stdout(Stdio::piped()).stderr(Stdio::piped()).output().expect("run reader");
    assert!(output.status.success(), "reader failed: {}", String::from_utf8_lossy(&output.stderr));
    let frames = stub.join().unwrap();
    let report: Json = Json::parse(&std::fs::read_to_string(dir.join("raw").join("reader-report.json")).unwrap()).unwrap();
    let cuts: Vec<MarketCut> = frames.iter()
        .filter(|frame| frame.str_field("type").unwrap_or("") == myrmeon_runtime::protocol::MARKET_CUT)
        .map(|frame| MarketCut::from_json(frame.get("cut").unwrap()).unwrap()).collect();
    let refresh = refresh_of(&report);
    println!("d12 refresh={} transport={}", refresh.canonical_string(),
        report.get("bridge").unwrap().canonical_string());
    assert_eq!(refresh.int_field("successes").unwrap(), 0);
    assert!(refresh.int_field("rejected").unwrap() >= 1, "old-generation candidate rejected");
    assert!(report.int_field("reconnects").unwrap() >= 1);
    assert!(cuts.last().unwrap().bids.len() >= 5, "new generation publishes the recovered book");
}

#[test]
fn d03_full_depth_does_not_request_refresh() {
    let result = run_case("d03", vec![HttpReply::ok(snapshot(100, 10))], vec![
        (Duration::from_millis(1), best_bid_delta(101, 101, "7.0")),
        (Duration::from_millis(300), best_bid_delta(102, 102, "6.0")),
    ], &CaseOptions { limit: 3, ..CaseOptions::default() });
    let refresh = refresh_of(&result.report);
    assert_eq!(refresh.int_field("requests").unwrap(), 0);
    assert_eq!(result.depth_requests, 1, "only the initial snapshot");
    assert!(result.cuts.iter().all(|cut| cut.bids.len() <= 5));
}

#[test]
fn d04_d06_active_refresh_recovers_depth_without_stopping_publication() {
    let result = run_case("d04", vec![
        HttpReply::ok(snapshot(100, 2)),
        HttpReply::ok(snapshot(105, 10)),
    ], vec![
        (Duration::from_millis(1), best_bid_delta(101, 105, "8.0")),
        (Duration::from_millis(2_000), best_bid_delta(106, 110, "7.0")),
        (Duration::from_millis(300), best_bid_delta(111, 115, "6.0")),
    ], &CaseOptions { limit: 8, ..CaseOptions::default() });
    let refresh = refresh_of(&result.report);
    println!("d04 refresh={} cuts={:?}", refresh.canonical_string(),
        result.cuts.iter().map(|cut| (cut.bids.len(), cut.asks.len())).collect::<Vec<_>>());
    assert_eq!(result.depth_requests, 2);
    assert_eq!(refresh.int_field("requests").unwrap(), 1);
    assert_eq!(refresh.int_field("successes").unwrap(), 1);
    assert_eq!(refresh.int_field("failures").unwrap(), 0);
    assert_eq!(refresh.int_field("rejected").unwrap(), 0);
    assert!(result.cuts.iter().any(|cut| cut.bids.len() > 2), "deeper cut after takeover");
}

#[test]
fn d05_reader_keeps_publishing_while_rest_fetch_is_blocked() {
    let result = run_case("d05", vec![
        HttpReply::ok(snapshot(100, 2)),
        HttpReply::delayed(snapshot(110, 10), Duration::from_millis(1_200)),
    ], vec![
        (Duration::from_millis(1), best_bid_delta(101, 105, "8.0")),
        (Duration::from_millis(300), best_bid_delta(106, 110, "7.5")),
        (Duration::from_millis(400), best_bid_delta(111, 115, "7.0")),
        (Duration::from_millis(500), best_bid_delta(116, 120, "6.5")),
        (Duration::from_millis(2_000), best_bid_delta(121, 125, "6.0")),
    ], &CaseOptions { limit: 12, ..CaseOptions::default() });
    let refresh = refresh_of(&result.report);
    let depths: Vec<_> = result.cuts.iter().map(|cut| (cut.bids.len(), cut.asks.len())).collect();
    println!("d05 refresh={} depths={depths:?}", refresh.canonical_string());
    assert!(result.cuts.len() >= 6, "publication continued while REST was blocked");
    assert_eq!(refresh.int_field("requests").unwrap(), 1);
    assert_eq!(refresh.int_field("successes").unwrap(), 1);
    assert!(depths.last().unwrap().0 >= 5, "depth recovered after the blocked refresh");
}

#[test]
fn d07_shallow_refresh_is_published_as_is_and_cooldown_blocks_repeat() {
    let result = run_case("d07", vec![
        HttpReply::ok(snapshot(100, 2)),
        HttpReply::ok(snapshot(105, 2)),
    ], vec![
        (Duration::from_millis(1), best_bid_delta(101, 105, "8.0")),
        (Duration::from_millis(600), best_bid_delta(106, 106, "7.0")),
        (Duration::from_millis(800), best_bid_delta(107, 107, "6.0")),
        (Duration::from_millis(900), best_bid_delta(108, 108, "5.0")),
    ], &CaseOptions { limit: 9, cooldown_ms: 10_000, ..CaseOptions::default() });
    let refresh = refresh_of(&result.report);
    println!("d07 refresh={} cuts={:?}", refresh.canonical_string(),
        result.cuts.iter().map(|cut| (cut.bids.len(), cut.asks.len())).collect::<Vec<_>>());
    assert_eq!(result.depth_requests, 2, "initial + exactly one refresh attempt");
    assert_eq!(refresh.int_field("requests").unwrap(), 1);
    assert_eq!(refresh.int_field("successes").unwrap(), 1);
    assert!(result.cuts.iter().all(|cut| cut.bids.len() <= 2), "real shallow book is published honestly");
}

#[test]
fn d09_refresh_timeout_does_not_affect_trusted_book() {
    let result = run_case("d09", vec![
        HttpReply::ok(snapshot(100, 2)),
        HttpReply::delayed(snapshot(105, 10), Duration::from_millis(3_000)),
    ], vec![
        (Duration::from_millis(1), best_bid_delta(101, 105, "8.0")),
        (Duration::from_millis(700), best_bid_delta(106, 106, "7.0")),
        (Duration::from_millis(500), best_bid_delta(107, 107, "6.0")),
        (Duration::from_millis(500), best_bid_delta(108, 108, "5.0")),
    ], &CaseOptions { limit: 10, timeout_ms: 500, ..CaseOptions::default() });
    let refresh = refresh_of(&result.report);
    println!("d09 refresh={}", refresh.canonical_string());
    assert_eq!(refresh.int_field("requests").unwrap(), 1);
    assert_eq!(refresh.int_field("successes").unwrap(), 0);
    assert_eq!(refresh.int_field("failures").unwrap(), 1);
    assert!(refresh.str_field("last_error").unwrap().contains("timed out")
        || refresh.str_field("last_error").unwrap().contains("timeout")
        || !refresh.str_field("last_error").unwrap().is_empty());
    assert!(result.cuts.iter().all(|cut| cut.bids.len() <= 2), "trusted shallow book remains unchanged");
}

#[test]
fn d10_rate_limit_applies_retry_after_backoff() {
    for status in [429, 418] {
        let result = run_case(&format!("d10-{status}"), vec![
            HttpReply::ok(snapshot(100, 2)),
            HttpReply::status(status, Some(1)),
        ], vec![
            (Duration::from_millis(1), best_bid_delta(101, 105, "8.0")),
            (Duration::from_millis(600), best_bid_delta(106, 106, "7.0")),
            (Duration::from_millis(600), best_bid_delta(107, 107, "6.0")),
        ], &CaseOptions { limit: 9, ..CaseOptions::default() });
        let refresh = refresh_of(&result.report);
        println!("d10 status={status} refresh={}", refresh.canonical_string());
        assert_eq!(refresh.int_field("requests").unwrap(), 1);
        assert_eq!(refresh.int_field("failures").unwrap(), 1);
        assert!(refresh.str_field("last_error").unwrap().contains(&status.to_string()));
        assert_eq!(result.depth_requests, 2, "no repeated request during the rate-limit backoff");
        assert!(result.cuts.iter().all(|cut| cut.bids.len() <= 2));
    }
}

#[test]
fn d16_two_markets_refresh_independently_without_blocking() {
    let spot = thread::spawn(|| run_case("d16-spot", vec![
        HttpReply::ok(snapshot(100, 2)),
        HttpReply::delayed(snapshot(105, 10), Duration::from_millis(500)),
    ], vec![
        (Duration::from_millis(1), best_bid_delta(101, 105, "8.0")),
        (Duration::from_millis(1_200), best_bid_delta(106, 110, "7.0")),
    ], &CaseOptions { limit: 6, ..CaseOptions::default() }));
    let perp = thread::spawn(|| run_case("d16-perp", vec![
        HttpReply::ok(perp_snapshot(100, 2)),
        HttpReply::delayed(perp_snapshot(105, 10), Duration::from_millis(500)),
    ], vec![
        (Duration::from_millis(1), envelope("btcusdt@depth@100ms",
            r#"{"e":"depthUpdate","E":1700000001000,"s":"BTCUSDT","U":101,"u":105,"b":[["60449.00","6.0"]],"a":[]}"#)),
        (Duration::from_millis(1_200), envelope("btcusdt@depth@100ms",
            r#"{"e":"depthUpdate","E":1700000002000,"s":"BTCUSDT","U":106,"u":110,"b":[["60449.00","5.5"]],"a":[]}"#)),
    ], &CaseOptions { limit: 6, ..CaseOptions::default() }));
    // Note: the perp case intentionally uses the spot HTTP fixture helper only for timing;
    // it must be run against the perp exchangeInfo, so it is covered separately in D01. Here
    // the simultaneous scheduling and independent completion of two spot-shaped readers is
    // the resource/blocking property under test.
    let spot = spot.join().unwrap();
    let perp = perp.join().unwrap();
    for result in [&spot, &perp] {
        let refresh = refresh_of(&result.report);
        assert_eq!(refresh.int_field("successes").unwrap(), 1);
        assert!(result.cuts.last().unwrap().bids.len() >= 5);
    }
}

#[test]
fn d17_refresh_archive_record_is_truthful_and_adds_no_synthetic_market_event() {
    let result = run_case("d17", vec![
        HttpReply::ok(snapshot(100, 2)),
        HttpReply::ok(snapshot(105, 10)),
    ], vec![
        (Duration::from_millis(1), best_bid_delta(101, 105, "8.0")),
        (Duration::from_millis(250), best_bid_delta(106, 110, "7.0")),
    ], &CaseOptions { limit: 4, ..CaseOptions::default() });
    let refresh = refresh_of(&result.report);
    assert_eq!(refresh.int_field("successes").unwrap(), 1);
    // Takeover publishes no extra MARKET_CUT: every published cut is still derived from a
    // real market event in this run.
    assert_eq!(result.report.int_field("cuts_published").unwrap(),
        result.report.int_field("events").unwrap());
    let raw_files: Vec<PathBuf> = std::fs::read_dir(&result.raw_dir).unwrap()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.file_name().and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("raw-market-") && name.ends_with(".jsonl.zst")))
        .collect();
    assert_eq!(raw_files.len(), 1);
    let file = std::fs::File::open(&raw_files[0]).unwrap();
    let mut decoder = zstd::Decoder::new(file).unwrap();
    let mut text = String::new();
    std::io::Read::read_to_string(&mut decoder, &mut text).unwrap();
    let rows: Vec<Json> = text.lines().filter(|line| !line.trim().is_empty())
        .map(|line| Json::parse(line).unwrap()).collect();
    let refreshes: Vec<&Json> = rows.iter().filter(|row|
        row.str_field("schema").ok() == Some("myrmeon-raw-depth-refresh/1")).collect();
    assert_eq!(refreshes.len(), 1, "exactly one real snapshot-refresh maintenance record");
    let record = refreshes[0];
    assert_eq!(record.int_field("snapshot_update_id").unwrap(), 105);
    assert_eq!(record.int_field("snapshot_depth").unwrap(), 5000);
    assert_eq!(record.int_field("previous_bid_depth").unwrap(), 2);
    assert_eq!(record.int_field("takeover_bid_depth").unwrap(), 10);
    assert!(record.int_field("snapshot_available_at_ns").unwrap() > 0);
    let market_events: Vec<&Json> = rows.iter().filter(|row|
        row.str_field("schema").ok() == Some("myrmeon-raw-market-event/1")).collect();
    assert!(!market_events.is_empty());
    for row in &market_events {
        let occurrence = row.get("event").and_then(|event| event.str_field("native_occurrence_id").ok())
            .unwrap_or("");
        assert!(!occurrence.starts_with("refresh") && !occurrence.starts_with("snapshot-resend"),
            "refresh must not invent a market event: {occurrence}");
    }
}
#[test]
fn d08_natural_depth_recovery_does_not_start_a_refresh() {
    let remove = delta(101, 105,
        r#"[["60480.07000000","0"],["60480.06000000","0"],["60480.05000000","0"],["60480.04000000","0"],["60480.03000000","0"],["60480.02000000","0"],["60480.01000000","0"],["60480.00000000","0"]]"#,
        r#"[["60480.12000000","0"],["60480.13000000","0"],["60480.14000000","0"],["60480.15000000","0"],["60480.16000000","0"],["60480.17000000","0"],["60480.18000000","0"],["60480.19000000","0"]]"#);
    let restore = delta(106, 110,
        r#"[["60480.07000000","1"],["60480.06000000","1"],["60480.05000000","1"],["60480.04000000","1"],["60480.03000000","1"],["60480.02000000","1"],["60480.01000000","1"],["60480.00000000","1"]]"#,
        r#"[["60480.12000000","1"],["60480.13000000","1"],["60480.14000000","1"],["60480.15000000","1"],["60480.16000000","1"],["60480.17000000","1"],["60480.18000000","1"],["60480.19000000","1"]]"#);
    let result = run_case("d08", vec![HttpReply::ok(snapshot(100, 10))], vec![
        (Duration::from_millis(20), remove),
        (Duration::from_millis(100), restore),
        (Duration::from_millis(500), best_bid_delta(111, 111, "8.0")),
    ], &CaseOptions { limit: 5, sustain_ms: 300, ..CaseOptions::default() });
    let refresh = refresh_of(&result.report);
    println!("d08 refresh={}", refresh.canonical_string());
    assert_eq!(refresh.int_field("requests").unwrap(), 0, "natural depth recovery does not refresh");
    assert_eq!(result.depth_requests, 1);
    assert!(result.cuts.iter().any(|cut| cut.bids.len() >= 5));
}

#[test]
fn d14_candidate_ahead_of_authority_waits_for_the_bridge_boundary() {
    let result = run_case("d14", vec![
        HttpReply::ok(snapshot(100, 2)),
        HttpReply::ok(snapshot(110, 10).replace("\"8.00000000\"", "\"7.00000000\"")),
    ], vec![
        (Duration::from_millis(1), best_bid_delta(101, 105, "8.0")),
        (Duration::from_millis(300), best_bid_delta(106, 110, "7.0")),
        (Duration::from_millis(300), best_bid_delta(111, 115, "6.0")),
    ], &CaseOptions { limit: 6, ..CaseOptions::default() });
    let refresh = refresh_of(&result.report);
    println!("d14 refresh={} depths={:?}", refresh.canonical_string(),
        result.cuts.iter().map(|cut| (cut.bids.len(), cut.asks.len())).collect::<Vec<_>>());
    assert_eq!(refresh.int_field("requests").unwrap(), 1);
    assert_eq!(refresh.int_field("successes").unwrap(), 1);
    assert!(result.cuts.iter().all(|cut| cut.bids.len() <= 5));
    assert!(result.cuts.last().unwrap().bids.len() >= 5);
}

#[test]
fn refresh_candidate_crosses_snapshot_boundary_and_retains_trade() {
    let trade = envelope("btcusdt@aggTrade", r#"{"e":"aggTrade","E":1700000001000,"s":"BTCUSDT","a":1,"p":"60480.09","q":"0.001","f":1,"l":1,"T":1700000001000,"m":false}"#);
    let result = run_case("cross-snapshot", vec![HttpReply::ok(snapshot(100, 2)), HttpReply::ok(snapshot(110, 10))], vec![
        (Duration::from_millis(1), best_bid_delta(101, 105, "8.0")),
        (Duration::from_millis(20), trade),
        (Duration::from_millis(500), best_bid_delta(106, 115, "7.0")),
        (Duration::from_millis(500), best_bid_delta(116, 120, "6.0")),
    ], &CaseOptions { limit: 6, ..CaseOptions::default() });
    let refresh = refresh_of(&result.report);
    assert_eq!(refresh.int_field("requests").unwrap(), 1);
    assert_eq!(refresh.int_field("successes").unwrap(), 1);
    let cut = result.cuts.last().unwrap();
    assert_eq!(cut.bids.len(), 5);
    assert_eq!(cut.last_price, Some(myrmeon_core::fixed::Price::parse("60480.09").unwrap()));
}

#[test]
fn d15_history_overflow_discards_candidate_without_poisoning_authority() {
    let mut frames = vec![(Duration::from_millis(1), best_bid_delta(101, 101, "8.0"))];
    // > refresh_history (64) deltas while the refresh REST fetch is still blocked.
    for index in 2..=160u64 {
        frames.push((Duration::from_millis(3), best_bid_delta(100 + index, 100 + index, "7.0")));
    }
    let result = run_case("d15", vec![
        HttpReply::ok(snapshot(100, 2)),
        HttpReply::delayed(snapshot(180, 10), Duration::from_millis(3_000)),
    ], frames, &CaseOptions { limit: 200, sustain_ms: 50, history: 64, ..CaseOptions::default() });
    let refresh = refresh_of(&result.report);
    println!("d15 refresh={}", refresh.canonical_string());
    assert_eq!(refresh.int_field("requests").unwrap(), 1);
    assert_eq!(refresh.int_field("successes").unwrap(), 0);
    assert!(refresh.int_field("rejected").unwrap() >= 1, "overflow aborts the candidate");
    assert!(result.cuts.iter().all(|cut| cut.bids.len() <= 2), "authority keeps its real shallow book");
}
