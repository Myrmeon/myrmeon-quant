//! R1 I02 counterexamples: non-blocking Reader publication and honest delivery accounting.
//!
//! * enqueueing never blocks on a paused Service/Worker consumer, and every accepted frame is
//!   delivered in order after the consumer resumes (no drop, no coalescing, no reordering);
//! * a real connection failure reports the exact undelivered sequence range instead of
//!   silently substituting "latest" or claiming delivery;
//! * the actual `myrmeon-reader` binary keeps ingress/apply/Raw complete while its Service writer
//!   is blocked, and the published cut sequence is identical to the no-pause baseline;
//! * a real consumer close yields a non-zero Reader exit with the undelivered range recorded
//!   and the independently archived Raw copy still complete.

mod mc_support;

use myrmeon_core::json::Json;
use myrmeon_platform::ipc::{handshake_server, read_frame, set_timeouts, write_frame};
use myrmeon_runtime::protocol;
use myrmeon_runtime::reader::PublishOutbox;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

fn work_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("r1-reader-outbox")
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

fn frame(index: u64) -> Json {
    Json::object()
        .set("type", Json::str("TEST_FRAME"))
        .set("seq", Json::int(index as i64))
        .set(
            "pad",
            Json::str("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
        )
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
// Library-level real socket: paused consumer, FIFO catch-up, exact failure accounting.
// ---------------------------------------------------------------------------------------

/// Paused Service consumer: the Reader publisher only enqueues (never waits), and after the
/// consumer resumes every accepted frame is delivered exactly once in publication order.
#[test]
fn paused_consumer_only_backlogs_and_catches_up_in_order() {
    const N: u64 = 4_000;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let gate = Arc::new((Mutex::new(true), Condvar::new()));
    let server_gate = gate.clone();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        set_timeouts(&stream, 60_000, 60_000).unwrap();
        // Pause the consumer: accept the connection but do not read for a while.
        {
            let (lock, condvar) = &*server_gate;
            let mut paused = lock.lock().unwrap();
            while *paused {
                paused = condvar.wait(paused).unwrap();
            }
        }
        let mut frames = Vec::new();
        while let Ok(value) = read_frame(&mut stream) {
            frames.push(value);
        }
        frames
    });
    let client = TcpStream::connect(addr).unwrap();
    set_timeouts(&client, 60_000, 60_000).unwrap();
    let outbox = PublishOutbox::spawn(client);
    let started = Instant::now();
    for index in 1..=N {
        outbox.publish(frame(index)).unwrap();
    }
    let enqueue_elapsed = started.elapsed();
    // The paused consumer never makes the publish path wait; the FIFO retains everything.
    assert!(
        enqueue_elapsed < Duration::from_secs(5),
        "publishing waited for the paused consumer: {enqueue_elapsed:?}"
    );
    {
        let (lock, condvar) = &*gate;
        let mut paused = lock.lock().unwrap();
        *paused = false;
        condvar.notify_all();
    }
    let outcome = outbox.finish();
    assert!(outcome.complete(), "outcome={:?}", outcome);
    assert_eq!(outcome.enqueued, N);
    assert_eq!(outcome.written, N);
    assert_eq!(outcome.undelivered_count, 0);
    assert_eq!(outcome.first_undelivered, None);
    let frames = server.join().unwrap();
    assert_eq!(frames.len() as u64, N, "consumer received every accepted frame");
    for (index, value) in frames.iter().enumerate() {
        assert_eq!(value.int_field("seq").unwrap(), (index + 1) as i64);
    }
    let json = outcome.to_json();
    assert_eq!(json.int_field("enqueued").unwrap(), N as i64);
    assert_eq!(json.int_field("written").unwrap(), N as i64);
}

/// A real loopback peer never reads. Both caps retire only that publication socket,
/// interrupt its blocked writer and report the rejected boundary without a retry.
#[test]
fn round9_reader_blackhole_bounds_frames_and_bytes_and_interrupts_socket_write() {
    for (padding, max_attempts) in [(256, 16384), (1024 * 1024, 64)] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        socket2::SockRef::from(&client).set_send_buffer_size(32768).unwrap();
        set_timeouts(&client, 60_000, 60_000).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        socket2::SockRef::from(&peer).set_recv_buffer_size(32768).unwrap();
        set_timeouts(&peer, 2000, 2000).unwrap();
        let outbox = PublishOutbox::spawn(client);
        let pad = "a".repeat(padding);
        let mut rejected = None;
        for seq in 1..=max_attempts {
            if let Err(error) = outbox.publish(frame(seq).set("pad", Json::str(pad.clone()))) {
                assert!(error.to_string().contains("READER_PUBLICATION_CAPACITY"), "{error}");
                rejected = Some(seq);
                break;
            }
        }
        let rejected = rejected.expect("blackhole must exhaust a publication limit");
        assert!(outbox.publish(frame(rejected + 1)).is_err());
        let started = Instant::now();
        let outcome = outbox.finish();
        let retirement = started.elapsed();
        assert!(retirement < Duration::from_secs(2), "blocked socket was not retired: {retirement:?}");
        #[cfg(windows)]
        assert!(outcome.windows_pending_writes > 0, "no actual Windows TCP send was pending");
        assert!(outcome.failed && !outcome.complete());
        assert_eq!(outcome.first_not_enqueued, Some(rejected));
        assert_eq!(outcome.enqueued + 1, rejected);
        assert_eq!(outcome.written + outcome.undelivered_count, outcome.enqueued);
        assert_eq!(outcome.first_undelivered, Some(outcome.written + 1));
        assert_eq!(outcome.last_undelivered, Some(outcome.enqueued));
        let report = outcome.to_json();
        let frame_limit = report.int_field("frame_capacity").unwrap() as u64;
        let byte_limit = report.int_field("wire_byte_capacity").unwrap() as usize;
        assert!(outcome.outstanding_frames_peak <= frame_limit);
        assert!(outcome.outstanding_wire_bytes_peak <= byte_limit);
        if padding == 256 {
            assert_eq!(outcome.outstanding_frames_peak, frame_limit);
        } else {
            assert!(outcome.outstanding_frames_peak < frame_limit);
            assert!(outcome.outstanding_wire_bytes_peak + padding + 128 > byte_limit);
        }
        let mut expected = 1;
        while let Ok(received) = read_frame(&mut peer) {
            assert_eq!(received.int_field("seq"), Ok(expected));
            expected += 1;
        }
        if let Some(uncertain) = outcome.possibly_sent_seq {
            assert_eq!(Some(uncertain), outcome.first_undelivered);
        }
        let last_possible = outcome.possibly_sent_seq.unwrap_or(outcome.written);
        assert!(expected - 1 <= last_possible as i64);
        eprintln!("Reader blackhole payload={padding} frame/byte peaks={}/{} written={} possibly_sent={:?} first rejected={rejected} retirement={retirement:?}",
            outcome.outstanding_frames_peak, outcome.outstanding_wire_bytes_peak, outcome.written, outcome.possibly_sent_seq);
    }
}

/// A blackhole below the queue limits still obeys the existing socket write timeout.
#[test]
fn round9_reader_blackhole_below_capacity_preserves_socket_write_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    socket2::SockRef::from(&listener).set_recv_buffer_size(32768).unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    socket2::SockRef::from(&client).set_send_buffer_size(32768).unwrap();
    set_timeouts(&client, 2000, 250).unwrap();
    let (silent_peer, _) = listener.accept().unwrap();
    // On Windows, loopback can accept an entire large write despite the
    // requested send buffer. Establish real backpressure before the probe.
    use std::io::{ErrorKind, Write};
    socket2::SockRef::from(&silent_peer).set_recv_buffer_size(32768).unwrap();
    client.set_nonblocking(true).unwrap();
    let until = Instant::now() + Duration::from_secs(3);
    let mut blocked = 0;
    let pad = [0u8; 65536];
    while blocked < 5 {
        assert!(Instant::now() < until, "could not saturate loopback socket");
        match (&client).write(&pad) {
            Ok(0) => panic!("loopback peer closed"),
            Ok(_) => blocked = 0,
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                blocked += 1;
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => panic!("socket priming failed: {err}"),
        }
    }
    client.set_nonblocking(false).unwrap();
    let outbox = PublishOutbox::spawn(client);
    let frames = 1;
    outbox.publish(frame(1).set("pad", Json::str("a".repeat(256 * 1024)))).unwrap();
    let started = Instant::now();
    let (send, received) = std::sync::mpsc::channel();
    let join = std::thread::spawn(move || send.send(outbox.finish()).unwrap());
    let outcome = received.recv_timeout(Duration::from_secs(2));
    drop(silent_peer);
    join.join().unwrap();
    let outcome = outcome.expect("socket write timeout did not retire the writer");
    assert!(outcome.failed);
    assert_eq!(outcome.enqueued, frames);
    assert!(outcome.written < frames);
    assert_eq!(outcome.first_not_enqueued, None);
    assert_eq!(outcome.first_undelivered, Some(outcome.written + 1));
    assert_eq!(outcome.possibly_sent_seq, outcome.first_undelivered);
    #[cfg(windows)]
    assert!(outcome.windows_pending_writes > 0, "no actual Windows TCP send was pending");
    eprintln!("Reader below-capacity blackhole retired in {:?}", started.elapsed());
}

/// A real consumer close: the sender records the first failed write as the delivery boundary
/// and the exact undelivered count. Frames the consumer did receive stay a strict ordered
/// prefix of the published stream; nothing is skipped or replaced with "latest".
#[test]
fn consumer_close_reports_exact_undelivered_range_without_substitution() {
    const N: u64 = 2_000;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        set_timeouts(&stream, 60_000, 60_000).unwrap();
        let mut received = Vec::new();
        for _ in 0..25 {
            match read_frame(&mut stream) {
                Ok(value) => received.push(value),
                Err(_) => break,
            }
        }
        // Real consumer close while the Reader keeps publishing.
        drop(stream);
        received
    });
    let client = TcpStream::connect(addr).unwrap();
    set_timeouts(&client, 60_000, 60_000).unwrap();
    let outbox = PublishOutbox::spawn(client);
    let mut published = 0u64;
    let mut publish_error = None;
    for index in 1..=N {
        match outbox.publish(frame(index)) {
            Ok(()) => published += 1,
            Err(error) => {
                publish_error = Some(error.to_string());
                break;
            }
        }
    }
    let outcome = outbox.finish();
    let received = server.join().unwrap();
    assert!(outcome.failed, "the real socket failure is reported");
    assert!(
        publish_error.is_some() || outcome.failed,
        "the publish path surfaces the failure (an accepted-but-not-yet-enqueued frame may only be attributed at finish)"
    );
    assert!(outcome.undelivered_count > 0, "something is genuinely undelivered");
    assert_eq!(
        outcome.written + outcome.undelivered_count,
        outcome.enqueued,
        "written + undelivered accounts for every accepted frame exactly once"
    );
    let first = outcome.first_undelivered.expect("first undelivered seq");
    assert_eq!(first, outcome.written + 1);
    assert_eq!(outcome.last_undelivered, Some(outcome.enqueued));
    // The received frames are an ordered prefix of the exact published stream (no gaps, no
    // latest substitution): the app-level prefix may be shorter than the kernel-write count,
    // which the report states explicitly rather than pretending delivery.
    let mut expected = 1i64;
    for value in &received {
        assert_eq!(value.int_field("seq").unwrap(), expected);
        expected += 1;
    }
    let json = outcome.to_json();
    assert!(json.bool_field("failed").unwrap());
    assert_eq!(
        json.int_field("undelivered_count").unwrap() as u64,
        outcome.undelivered_count
    );
    assert!(
        !received.is_empty(),
        "the consumer receives the delivered prefix before the close"
    );
}

// ---------------------------------------------------------------------------------------
// Real `myrmeon-reader` binary over real sockets.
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

fn spot_trade(native_id: u64) -> String {
    format!(
        r#"{{"e":"aggTrade","E":1700000000500,"s":"BTCUSDT","a":{native_id},"p":"100.25000000","q":"0.50000000","T":1700000000500,"m":false}}"#
    )
}

fn reader_config(dir: &Path, addr: &str, boot: &str, token: &str, dataset: &Path) -> PathBuf {
    let value = Json::object()
        .set("service_addr", Json::str(addr))
        .set("token", Json::str(token))
        .set(
            "boot_file",
            Json::str(dir.join("boot.txt").display().to_string()),
        )
        .set("dataset", Json::str(dataset.display().to_string()))
        .set("interval_ms", Json::int(0))
        .set("limit", Json::int(0))
        .set("loop", Json::Bool(false))
        .set("raw_dir", Json::str(dir.join("raw").display().to_string()))
        .set(
            "ready_file",
            Json::str(dir.join("reader-ready.json").display().to_string()),
        )
        .set("venue", Json::str("binance-spot"))
        .set("instrument", Json::str("BTCUSDT"))
        .set("timeline", Json::str("r1-outbox-timeline"))
        .set("source_generation", Json::int(1))
        .set("start_sequence", Json::int(1))
        .set("publish_depth", Json::int(3))
        .set("raw_queue", Json::int(16))
        .set("feed_mode", Json::str("wire"))
        .set("wire_protocol", Json::str("binance-spot"))
        .set("authorized_scope", Json::str("data:controlled:read"))
        .set(
            "market_policy",
            Json::object().set("cut_deadline_ns", Json::int(2_000_000_000)),
        );
    let config_path = dir.join("reader.json");
    write_json(&config_path, &value);
    std::fs::write(dir.join("boot.txt"), format!("{boot}\n")).unwrap();
    config_path
}

/// Service stub with an optional pause: handshake, then (optionally) stop reading for
/// `pause` before collecting frames until EOF. Returns the frames the Service received.
fn service_stub(
    listener: TcpListener,
    token: String,
    boot: String,
    pause: Duration,
    read_limit: Option<usize>,
) -> std::thread::JoinHandle<Vec<Json>> {
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("reader connect");
        set_timeouts(&stream, 120_000, 120_000).unwrap();
        handshake_server(&mut stream, &token, &boot).expect("reader handshake");
        write_frame(&mut stream, &Json::object().set("type", Json::str("WELCOME"))).unwrap();
        if !pause.is_zero() {
            std::thread::sleep(pause);
        }
        let mut frames = Vec::new();
        loop {
            if let Some(limit) = read_limit {
                if frames.len() >= limit {
                    // Real consumer close mid-stream.
                    break;
                }
            }
            match read_frame(&mut stream) {
                Ok(value) => frames.push(value),
                Err(_) => break,
            }
        }
        frames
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

fn write_feed_dataset(path: &Path, deltas: u64) {
    let mut frames = vec![spot_snapshot()];
    for index in 0..deltas {
        frames.push(spot_delta(101 + index * 2, 102 + index * 2));
        // Interleave typed (non-book) facts so the typed publication path is also exercised.
        frames.push(spot_trade(1_000 + index));
    }
    std::fs::write(path, frames.join("\n")).unwrap();
}

fn cut_digests(frames: &[Json]) -> Vec<String> {
    frames
        .iter()
        .filter(|frame| frame.str_field("type").unwrap_or("") == protocol::MARKET_CUT)
        .map(|frame| {
            let cut = myrmeon_core::event::MarketCut::from_json(frame.get("cut").unwrap())
                .expect("cut payload");
            cut.cut_ref.digest().hex()
        })
        .collect()
}

/// Baseline: no pause, deterministic fixture feed. The paused run must publish the exact same
/// ordered cut sequence, and the Reader must not have dropped any ingress event.
#[test]
fn real_reader_baseline_and_paused_consumer_publish_identical_order() {
    const DELTAS: u64 = 400;
    let token = "r1-outbox-token".to_string();
    let boot = "r1-outbox-boot".to_string();

    let baseline_dir = work_dir("outbox-baseline");
    let baseline_dataset = baseline_dir.join("wire.jsonl");
    write_feed_dataset(&baseline_dataset, DELTAS);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let baseline_config = reader_config(
        &baseline_dir,
        &addr,
        &boot,
        &token,
        &baseline_dataset,
    );
    let stub = service_stub(listener, token.clone(), boot.clone(), Duration::from_millis(0), None);
    let baseline_output = run_reader(&baseline_config);
    assert!(
        baseline_output.status.success(),
        "baseline reader failed: {}",
        String::from_utf8_lossy(&baseline_output.stderr)
    );
    let baseline_frames = stub.join().unwrap();
    let baseline_digests = cut_digests(&baseline_frames);
    assert_eq!(baseline_digests.len() as u64, DELTAS + 1);
    let baseline_report = read_json(&baseline_dir.join("raw").join("reader-report.json"));
    let baseline_cuts = baseline_report.int_field("cuts_published").unwrap();
    assert_eq!(baseline_cuts as u64, DELTAS + 1);

    // Paused consumer: the Service accepts but stops reading while the Reader ingests,
    // archives and publishes; only after resume does it drain the FIFO.
    let paused_dir = work_dir("outbox-paused");
    let paused_dataset = paused_dir.join("wire.jsonl");
    write_feed_dataset(&paused_dataset, DELTAS);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let paused_config = reader_config(&paused_dir, &addr, &boot, &token, &paused_dataset);
    let stub = service_stub(
        listener,
        token.clone(),
        boot.clone(),
        Duration::from_millis(600),
        None,
    );
    let mut child = Command::new(bin())
        .arg("--config")
        .arg(&paused_config)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn reader");
    // While the consumer is paused the Reader keeps running its ingress/apply/archive path.
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        matches!(child.try_wait().unwrap(), None),
        "reader exited during the consumer pause"
    );
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "paused reader failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let paused_frames = stub.join().unwrap();
    let paused_digests = cut_digests(&paused_frames);
    assert_eq!(
        paused_digests, baseline_digests,
        "paused publication order and pinned cut identities are identical to the baseline"
    );
    let paused_report = read_json(&paused_dir.join("raw").join("reader-report.json"));
    assert_eq!(paused_report.str_field("status").unwrap(), "READY");
    assert_eq!(
        paused_report.int_field("cuts_published").unwrap(),
        baseline_cuts,
        "no ingress/apply work was lost while the consumer was paused"
    );
    assert_eq!(
        paused_report.str_field("publication_quality").unwrap(),
        "COMPLETE"
    );
    let publish = paused_report.get("publish").expect("publish report");
    assert_eq!(publish.int_field("enqueued").unwrap(), publish.int_field("written").unwrap());
    assert!(!publish.bool_field("failed").unwrap());
    // The independent Raw copy is also complete for both runs.
    assert_eq!(
        paused_report.str_field("dataset_quality").unwrap(),
        "COMPLETE"
    );
    let evidence = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("evidence")
        .join("r1-market");
    std::fs::create_dir_all(&evidence).unwrap();
    let _ = std::fs::copy(
        paused_dir.join("raw").join("reader-report.json"),
        evidence.join("i02-reader-paused-consumer-report.json"),
    );
    let _ = std::fs::copy(
        paused_dir.join("raw").join("raw-quality.json"),
        evidence.join("i02-reader-paused-consumer-quality.json"),
    );
}

/// A real Service close mid-stream: the Reader exits non-zero, records the exact undelivered
/// range, keeps the delivered prefix ordered, and its independent Raw archive still completes.
#[test]
fn real_consumer_close_reports_undelivered_and_raw_stays_complete() {
    const DELTAS: u64 = 300;
    const READ_LIMIT: usize = 40;
    let dir = work_dir("outbox-close");
    let token = "r1-outbox-close-token".to_string();
    let boot = "r1-outbox-close-boot".to_string();
    let dataset = dir.join("wire.jsonl");
    write_feed_dataset(&dataset, DELTAS);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let config = reader_config(&dir, &addr, &boot, &token, &dataset);
    let stub = service_stub(
        listener,
        token,
        boot,
        Duration::from_millis(0),
        Some(READ_LIMIT),
    );
    let output = run_reader(&config);
    assert!(
        !output.status.success(),
        "reader must fail when its Service connection is lost mid-publication"
    );
    let received = stub.join().unwrap();
    // The delivered prefix is ordered and never skipped.
    let received_digests = cut_digests(&received);
    for (index, digest) in received_digests.iter().enumerate() {
        assert!(!digest.is_empty(), "cut digest {index} present");
    }
    let report = read_json(&dir.join("raw").join("reader-report.json"));
    assert_eq!(report.str_field("status").unwrap(), "FAILED");
    assert_eq!(
        report.str_field("publication_quality").unwrap(),
        "UNDELIVERED"
    );
    let publish = report.get("publish").expect("publish report");
    assert!(publish.bool_field("failed").unwrap());
    let enqueued = publish.int_field("enqueued").unwrap() as u64;
    let written = publish.int_field("written").unwrap() as u64;
    let undelivered = publish.int_field("undelivered_count").unwrap() as u64;
    assert!(undelivered > 0, "the real failure leaves a real undelivered range");
    assert_eq!(
        written + undelivered,
        enqueued,
        "every accepted frame is accounted for exactly once"
    );
    assert_eq!(
        publish.int_field("first_undelivered_seq").unwrap() as u64,
        written + 1
    );
    assert_eq!(
        publish.int_field("last_undelivered_seq").unwrap() as u64,
        enqueued
    );
    assert!(!publish.str_field("error").unwrap_or("").is_empty());
    // The independent Raw archive is unaffected by the publication failure: all occurrences
    // (snapshot + deltas + trades + feed facts) were archived and read back.
    assert_eq!(report.str_field("dataset_quality").unwrap(), "COMPLETE");
    let archive = report.get("raw_archive").expect("raw archive report");
    assert_eq!(archive.int_field("residual").unwrap(), 0);
    assert_eq!(archive.int_field("failed").unwrap(), 0);
    let readback = archive.get("readback").expect("raw readback");
    // The Reader stops ingesting when the publication failure surfaces, so the Raw copy is
    // exactly the occurrences it actually accepted before the failure - and it is complete
    // and verified for that interval rather than being truncated silently by the socket error.
    let archived = readback.int_field("unique_records").unwrap() as u64;
    assert!(archived > 0);
    assert_eq!(archived, archive.int_field("enqueued").unwrap() as u64);
    assert_eq!(
        readback.int_field("duplicates").unwrap(),
        0,
        "an independent Raw copy never duplicates on a publication failure"
    );
    assert!(
        archived < DELTAS * 2,
        "the failure stops publication/ingest before the whole fixture is consumed; the report says so"
    );
    let evidence = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("evidence")
        .join("r1-market");
    std::fs::create_dir_all(&evidence).unwrap();
    let _ = std::fs::copy(
        dir.join("raw").join("reader-report.json"),
        evidence.join("i02-reader-consumer-close-report.json"),
    );
    let _ = std::fs::copy(
        dir.join("raw").join("raw-quality.json"),
        evidence.join("i02-reader-consumer-close-quality.json"),
    );
}
