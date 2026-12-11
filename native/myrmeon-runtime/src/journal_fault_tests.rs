//! Actual Journal sessions and PostgreSQL, with a test-only wire fault proxy.
//!
//! These tests are deliberately ignored by the ordinary unit suite. Run explicitly
//! against an isolated MYRMEON_TEST_PG_* database; missing configuration is a failure,
//! never a successful SKIP. The proxy forwards authentication without interpreting it.

use super::*;
use myrmeon_core::event::DomainEventType;
use myrmeon_core::ids::{LogicalRunId, RiskDomainId};
use myrmeon_core::time::{LogicalTime, MonoTime, TimelineId};
use myrmeon_platform::ipc::{handshake_client, PeerRole};
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static SERIAL: Mutex<()> = Mutex::new(());

fn pg_config() -> PgConfig {
    PgConfig {
        host: std::env::var("MYRMEON_TEST_PG_HOST").unwrap_or_else(|_| "127.0.0.1".into()),
        port: std::env::var("MYRMEON_TEST_PG_PORT")
            .expect("requires a disposable MYRMEON_TEST_PG_PORT; this is not an optional SKIP")
            .parse()
            .expect("test PG port"),
        user: std::env::var("MYRMEON_TEST_PG_USER").unwrap_or_else(|_| "myrmeon_c".into()),
        password: std::env::var("MYRMEON_TEST_PG_PASSWORD")
            .unwrap_or_else(|_| "myrmeon_c_test_pw".into()),
        database: std::env::var("MYRMEON_TEST_PG_DATABASE").unwrap_or_else(|_| "myrmeon_c_test".into()),
        application_name: "myrmeon-journal-repair-test".into(),
        connect_timeout_ms: 5_000,
    }
}

fn unique_tag() -> String {
    format!(
        "repair-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

fn event(sequence: u64, suffix: &str) -> DomainEvent {
    event_in_epoch(1, sequence, suffix)
}

fn event_in_epoch(epoch: u64, sequence: u64, suffix: &str) -> DomainEvent {
    DomainEvent::issue(
        RiskDomainId::new("journal-repair-test").unwrap(),
        epoch,
        sequence,
        DomainEventType::DecisionAccepted,
        Json::object()
            .set("decision_key", Json::str(format!("dk-{sequence}-{suffix}")))
            .set("payload_digest", Json::str("00".repeat(32))),
        None,
        None,
        None,
        None,
        LogicalRunId::new("journal-repair-test").unwrap(),
        1,
        sequence,
        Vec::new(),
        LogicalTime::new(
            TimelineId::new("journal-repair-test").unwrap(),
            sequence as i64,
        ),
        MonoTime::new("journal-repair-test", sequence as i64),
        "journal-repair-test",
    )
}

fn read_packet(stream: &mut TcpStream) -> io::Result<(u8, Vec<u8>)> {
    let mut kind = [0u8; 1];
    stream.read_exact(&mut kind)?;
    let mut size = [0u8; 4];
    stream.read_exact(&mut size)?;
    let len = u32::from_be_bytes(size) as usize;
    if !(4..=32 * 1024 * 1024).contains(&len) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid test PG packet",
        ));
    }
    let mut packet = vec![0u8; len + 1];
    packet[0] = kind[0];
    packet[1..5].copy_from_slice(&size);
    stream.read_exact(&mut packet[5..])?;
    Ok((kind[0], packet))
}

#[derive(Clone, Copy)]
enum Fault {
    BeforeCommit = 1,
    AfterCommitBeforeReply = 2,
    AfterEpochAdoptionBeforeReply = 3,
    BlackholeBeforeCommit = 4,
    BlackholeAfterCommit = 5,
}

/// One-shot fault applied only to the next Journal INSERT transaction. Backend
/// ReadyForQuery is consumed before the post-commit fault, so independent PG readback
/// can prove that COMMIT succeeded while the real Journal observed a driver error.
struct PgFaultProxy {
    address: SocketAddr,
    fault: Arc<AtomicU8>,
    stop: Arc<AtomicBool>,
    sockets: Arc<Mutex<Vec<TcpStream>>>,
    finished: mpsc::Receiver<()>,
    thread: Option<JoinHandle<()>>,
}

impl PgFaultProxy {
    fn start(upstream: PgConfig) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let fault = Arc::new(AtomicU8::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let sockets = Arc::new(Mutex::new(Vec::new()));
        let (done, finished) = mpsc::channel();
        let (worker_fault, worker_stop, worker_sockets) =
            (fault.clone(), stop.clone(), sockets.clone());
        let thread = thread::spawn(move || {
            let mut connections = Vec::new();
            while !worker_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((client, _)) => {
                        let server =
                            TcpStream::connect((upstream.host.as_str(), upstream.port)).unwrap();
                        for stream in [&client, &server] {
                            // Winsock accept inherits nonblocking from the listener.
                            // The relay uses blocking read_exact/write_all with timeouts.
                            stream.set_nonblocking(false).unwrap();
                            stream
                                .set_read_timeout(Some(Duration::from_secs(10)))
                                .unwrap();
                            stream
                                .set_write_timeout(Some(Duration::from_secs(10)))
                                .unwrap();
                            stream.set_nodelay(true).unwrap();
                        }
                        worker_sockets
                            .lock()
                            .unwrap()
                            .extend([client.try_clone().unwrap(), server.try_clone().unwrap()]);
                        let fault = worker_fault.clone();
                        let done = done.clone();
                        connections.push(thread::spawn(move || relay(client, server, fault, done)));
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(error) => panic!("test proxy accept: {error}"),
                }
            }
            for connection in connections {
                connection.join().expect("test proxy connection panicked");
            }
        });
        Self {
            address,
            fault,
            stop,
            sockets,
            finished,
            thread: Some(thread),
        }
    }

    fn arm(&self, fault: Fault) {
        assert_eq!(self.fault.swap(fault as u8, Ordering::SeqCst), 0);
    }

    fn wait_for_fault(&self) {
        self.finished
            .recv_timeout(Duration::from_secs(10))
            .expect("fault was not exercised");
    }
}

impl Drop for PgFaultProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Handles are kept only by this test fixture, so blocked relay reads can
        // always be cancelled before joining, including after a failed assertion.
        for stream in self.sockets.lock().unwrap().iter() {
            let _ = stream.shutdown(Shutdown::Both);
        }
        if let Some(handle) = self.thread.take() {
            let result = handle.join();
            if !thread::panicking() {
                result.expect("test PG proxy panicked");
            }
        }
    }
}

fn relay(
    mut client: TcpStream,
    mut server: TcpStream,
    fault: Arc<AtomicU8>,
    done: mpsc::Sender<()>,
) {
    // Startup has no type byte. NoTls normally skips SSL/GSS negotiation; refuse
    // either optional request explicitly if the driver's default changes.
    let startup = (|| -> io::Result<()> {
        loop {
            let mut size = [0u8; 4];
            client.read_exact(&mut size)?;
            let len = u32::from_be_bytes(size) as usize;
            if !(8..=1_048_576).contains(&len) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid PG startup",
                ));
            }
            let mut body = vec![0u8; len - 4];
            client.read_exact(&mut body)?;
            let code = u32::from_be_bytes(body[..4].try_into().unwrap());
            if len == 8 && (code == 80_877_103 || code == 80_877_104) {
                client.write_all(b"N")?;
                continue;
            }
            server.write_all(&size)?;
            server.write_all(&body)?;
            return Ok(());
        }
    })();
    if startup.is_err() {
        return;
    }

    let hide_reply = Arc::new(AtomicBool::new(false));
    let hide = hide_reply.clone();
    let blackhole = Arc::new(AtomicBool::new(false));
    let keep_open = blackhole.clone();
    let mut backend = server.try_clone().unwrap();
    let mut downstream = client.try_clone().unwrap();
    let backend_done = done.clone();
    let back = thread::spawn(move || {
        while let Ok((kind, packet)) = read_packet(&mut backend) {
            if hide.load(Ordering::SeqCst) {
                if kind == b'Z' {
                    let _ = backend_done.send(());
                    if !keep_open.load(Ordering::SeqCst) {
                        break;
                    }
                    // The real backend has reached ReadyForQuery after COMMIT.
                    // Deliberately keep both sockets open: only the CLIENT's
                    // response deadline may retire this connection.
                }
            } else if downstream.write_all(&packet).is_err() {
                break;
            }
        }
        let _ = downstream.shutdown(Shutdown::Both);
        let _ = backend.shutdown(Shutdown::Both);
    });
    while let Ok((kind, packet)) = read_packet(&mut client) {
        let sql = if kind == b'Q' {
            std::str::from_utf8(&packet[5..]).ok()
        } else {
            None
        };
        let is_append = sql.is_some_and(|sql| sql.contains("INSERT INTO myrmeon_journal.journal_events"));
        if is_append {
            match fault.swap(0, Ordering::SeqCst) {
                1 => {
                    let _ = done.send(());
                    break;
                }
                2 => hide_reply.store(true, Ordering::SeqCst),
                4 => {
                    // Keep the established sockets open, without forwarding SQL.
                    blackhole.store(true, Ordering::SeqCst);
                    let _ = done.send(());
                    continue;
                }
                5 => {
                    blackhole.store(true, Ordering::SeqCst);
                    hide_reply.store(true, Ordering::SeqCst);
                }
                _ => {}
            }
        } else if sql.is_some_and(|sql| sql.trim_end_matches('\0').trim() == "COMMIT")
            && fault
                .compare_exchange(3, 0, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            hide_reply.store(true, Ordering::SeqCst);
        }
        if server.write_all(&packet).is_err() {
            break;
        }
    }
    let _ = client.shutdown(Shutdown::Both);
    let _ = server.shutdown(Shutdown::Both);
    back.join().expect("test PG reply proxy panicked");
}

struct Session {
    socket: TcpStream,
    thread: Option<JoinHandle<Result<()>>>,
}

impl Session {
    fn open(config: JournalConfig, streams: JournalStreams) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let token = config.token.clone();
        let handle = thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            serve_session(socket, &config, "journal-repair-boot", streams, None)
        });
        let mut socket = TcpStream::connect(address).unwrap();
        set_timeouts(&socket, 10_000, 10_000).unwrap();
        handshake_client(
            &mut socket,
            PeerRole::Journal,
            &token,
            "journal-repair-boot",
            "repair-test",
        )
        .unwrap();
        Self {
            socket,
            thread: Some(handle),
        }
    }

    fn append(&mut self, stream_id: &str, events: &[DomainEvent]) {
        self.append_epoch(stream_id, 1, events);
    }

    fn append_epoch(&mut self, stream_id: &str, epoch: u64, events: &[DomainEvent]) {
        write_frame(
            &mut self.socket,
            &protocol::journal_append(stream_id, epoch, events),
        )
        .unwrap();
    }

    fn ack(&mut self) -> JournalAck {
        protocol::journal_ack_from(&read_frame(&mut self.socket).expect("Journal ACK")).unwrap()
    }

    fn finish(mut self) -> Result<()> {
        let _ = self.socket.shutdown(Shutdown::Both);
        self.thread
            .take()
            .unwrap()
            .join()
            .expect("Journal session panicked")
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn count_events(pg: &mut PgConnection, id: &str) -> u64 {
    let rows = pg
        .simple_query(&format!(
            "SELECT COUNT(*) FROM myrmeon_journal.journal_events WHERE stream_id={}",
            pg::quote_literal(id),
        ))
        .unwrap();
    rows[0][0].as_deref().unwrap().parse().unwrap()
}

fn cleanup(pg: &mut PgConnection, id: &str) {
    pg.simple_query(&format!(
        "DELETE FROM myrmeon_journal.journal_events WHERE stream_id={id}; DELETE FROM myrmeon_journal.journal_streams WHERE stream_id={id};",
        id=pg::quote_literal(id),
    )).unwrap();
}

fn exercise_connection_fault(fault: Fault) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let upstream = pg_config();
    let mut readback = PgConnection::connect(&upstream).expect("isolated PostgreSQL");
    ensure_schema(&mut readback).unwrap();
    let proxy = PgFaultProxy::start(upstream.clone());
    let stream_id = unique_tag();
    let dir = std::env::temp_dir().join(&stream_id);
    std::fs::create_dir_all(&dir).unwrap();
    let is_blackhole = matches!(fault, Fault::BlackholeBeforeCommit | Fault::BlackholeAfterCommit);
    let config = JournalConfig {
        bind: "127.0.0.1:0".into(),
        token: format!("test-{stream_id}"),
        boot_file: dir.join("boot"),
        state_dir: dir.clone(),
        ready_file: dir.join("ready.json"),
        pg: PgConfig {
            host: "127.0.0.1".into(),
            port: proxy.address.port(),
            connect_timeout_ms: if is_blackhole { 1_500 } else { upstream.connect_timeout_ms },
            ..upstream
        },
        max_received: 32,
        identity_index: IdentityIndexConfig::default(),
        rolling_prefix: false,
    };
    let streams: JournalStreams = Arc::new(Mutex::new(BTreeMap::new()));
    let first = event(1, "original");
    let second = event(2, "original");
    let mut old = Session::open(config.clone(), streams.clone());
    old.append(&stream_id, std::slice::from_ref(&first));
    assert_eq!(old.ack().durable_prefix, 1);

    proxy.arm(fault);
    let started = std::time::Instant::now();
    old.append(&stream_id, std::slice::from_ref(&second));
    proxy.wait_for_fault();
    let error = read_frame(&mut old.socket).expect("PG failure must be reported");
    assert_eq!(error.str_field("code").unwrap(), "PG_UNAVAILABLE");
    if is_blackhole {
        let elapsed = started.elapsed();
        assert!(error.str_field("detail").unwrap().contains("pg client response deadline exceeded (3000 ms)"), "must be the client deadline, not proxy EOF: {error:?}");
        assert!(elapsed >= Duration::from_millis(2_800) && elapsed < Duration::from_secs(8), "client deadline elapsed={elapsed:?}");
        eprintln!("PG_BLACKHOLE_CLIENT_DEADLINE_MS={} error={:?}", elapsed.as_millis(), error);
    }
    assert!(
        read_frame(&mut old.socket).is_err(),
        "failed batch must close the session, not ACK cached D"
    );
    assert!(
        old.finish().is_err(),
        "PG failure must not masquerade as a successful session"
    );
    let slot = streams.lock().unwrap().get(&stream_id).unwrap().clone();
    assert!(
        slot.lock().unwrap().is_none(),
        "all sessions must observe the invalidated cache"
    );
    assert_eq!(
        count_events(&mut readback, &stream_id),
        match fault {
            Fault::BeforeCommit | Fault::BlackholeBeforeCommit => 1,
            Fault::AfterCommitBeforeReply | Fault::BlackholeAfterCommit => 2,
            Fault::AfterEpochAdoptionBeforeReply => unreachable!("separate epoch-adoption fixture"),
        }
    );

    // Same Journal registry, same epoch, fresh PG client: this is not a restart.
    let mut recovered = Session::open(config, streams.clone());
    recovered.append(&stream_id, std::slice::from_ref(&second));
    let ack = recovered.ack();
    assert_eq!(
        (ack.durable_prefix, ack.verified_digest),
        (2, second.event_id)
    );
    assert_eq!(
        count_events(&mut readback, &stream_id),
        2,
        "unknown commit must not duplicate a row"
    );
    recovered.append(&stream_id, &[event(2, "conflicting-identity")]);
    let conflict = read_frame(&mut recovered.socket).unwrap();
    assert_eq!(conflict.str_field("code").unwrap(), "CONFLICT");
    assert_eq!(
        recovered.ack().verified_digest,
        second.event_id,
        "strict duplicate identity check remains active"
    );
    let mut mismatched = second.clone();
    mismatched.provenance = "different trace provenance".to_string();
    assert_eq!(mismatched.compute_event_id(), second.event_id);
    recovered.append(&stream_id, &[mismatched]);
    let conflict = read_frame(&mut recovered.socket).unwrap();
    assert_eq!(conflict.str_field("code").unwrap(), "CONFLICT");
    assert_eq!(recovered.ack().verified_digest, second.event_id);
    let third = event(3, "after-recovery");
    recovered.append(&stream_id, std::slice::from_ref(&third));
    assert_eq!(recovered.ack().durable_prefix, 3);
    recovered.finish().unwrap();
    cleanup(&mut readback, &stream_id);
    drop(proxy);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
#[ignore = "requires isolated PostgreSQL; run explicitly with MYRMEON_TEST_PG_* and --ignored"]
fn live_pg_disconnect_reconnects_without_restarting_journal() {
    exercise_connection_fault(Fault::BeforeCommit);
}

#[test]
#[ignore = "requires isolated PostgreSQL; run explicitly with MYRMEON_TEST_PG_* and --ignored"]
fn live_pg_commit_reply_loss_reloads_same_epoch_and_checks_identity() {
    exercise_connection_fault(Fault::AfterCommitBeforeReply);
}

#[test]
#[ignore = "requires isolated PostgreSQL; run explicitly with MYRMEON_TEST_PG_* and --ignored"]
fn live_pg_blackhole_before_commit_retires_connection_and_recovers() {
    exercise_connection_fault(Fault::BlackholeBeforeCommit);
}

#[test]
#[ignore = "requires isolated PostgreSQL; run explicitly with MYRMEON_TEST_PG_* and --ignored"]
fn live_pg_blackhole_after_commit_reloads_without_duplicate() {
    exercise_connection_fault(Fault::BlackholeAfterCommit);
}

#[test]
#[ignore = "requires isolated PostgreSQL; run explicitly with MYRMEON_TEST_PG_* and --ignored"]
fn live_pg_epoch_adoption_reply_loss_invalidates_previous_epoch_cache() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let upstream = pg_config();
    let mut readback = PgConnection::connect(&upstream).unwrap();
    ensure_schema(&mut readback).unwrap();
    let proxy = PgFaultProxy::start(upstream.clone());
    let stream_id = unique_tag();
    let dir = std::env::temp_dir().join(&stream_id);
    std::fs::create_dir_all(&dir).unwrap();
    let config = JournalConfig {
        bind: "127.0.0.1:0".into(),
        token: format!("test-{stream_id}"),
        boot_file: dir.join("boot"),
        state_dir: dir.clone(),
        ready_file: dir.join("ready.json"),
        pg: PgConfig {
            host: "127.0.0.1".into(),
            port: proxy.address.port(),
            ..upstream
        },
        max_received: 32,
        identity_index: IdentityIndexConfig::default(),
        rolling_prefix: false,
    };
    let streams: JournalStreams = Arc::new(Mutex::new(BTreeMap::new()));
    let mut old = Session::open(config.clone(), streams.clone());
    old.append(&stream_id, &[event(1, "epoch-one")]);
    assert_eq!(old.ack().durable_prefix, 1);
    proxy.arm(Fault::AfterEpochAdoptionBeforeReply);
    let second = event_in_epoch(2, 2, "epoch-two");
    old.append_epoch(&stream_id, 2, std::slice::from_ref(&second));
    proxy.wait_for_fault();
    assert!(read_frame(&mut old.socket).is_err());
    assert!(old.finish().is_err());
    assert!(streams
        .lock()
        .unwrap()
        .get(&stream_id)
        .unwrap()
        .lock()
        .unwrap()
        .is_none());
    let watermarks = load_watermarks(&mut readback, &stream_id).unwrap();
    assert!(
        watermarks
            .iter()
            .any(|(epoch, d, _)| *epoch == 2 && *d == 1),
        "new epoch really committed"
    );
    assert_eq!(
        count_events(&mut readback, &stream_id),
        1,
        "new event was not yet appended"
    );

    let mut recovered = Session::open(config, streams);
    recovered.append(&stream_id, &[event(2, "stale-epoch-one")]);
    assert_eq!(
        read_frame(&mut recovered.socket)
            .unwrap()
            .str_field("code")
            .unwrap(),
        "EPOCH_MISMATCH"
    );
    recovered.append_epoch(&stream_id, 2, std::slice::from_ref(&second));
    let ack = recovered.ack();
    assert_eq!(
        (ack.epoch, ack.durable_prefix, ack.verified_digest),
        (2, 2, second.event_id)
    );
    recovered.finish().unwrap();
    cleanup(&mut readback, &stream_id);
    drop(proxy);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
#[ignore = "requires isolated PostgreSQL; run explicitly with MYRMEON_TEST_PG_* and --ignored"]
fn live_stream_reload_waits_for_previous_transaction_but_other_stream_can_progress() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let config = pg_config();
    let mut old = PgConnection::connect(&config).unwrap();
    ensure_schema(&mut old).unwrap();
    let id = unique_tag();
    let other_id = format!("{id}-independent");
    let first = event(1, "initial");
    persist_batch(
        &mut old,
        &id,
        1,
        std::slice::from_ref(&first),
        1,
        &first.event_id,
        None,
    )
    .unwrap();
    old.simple_query(&stream_transaction_start(&id)).unwrap();
    let second = event(2, "old-backend");
    old.simple_query(&format!(
        "INSERT INTO myrmeon_journal.journal_events (stream_id,epoch,sequence,event_id,event_type,payload,logical_run,auth_generation,financial_revision) \
         VALUES ({},1,2,{},{},{}::jsonb,{},1,2);{}",
        pg::quote_literal(&id), pg::quote_literal(&second.event_id.hex()),
        pg::quote_literal(second.event_type.as_str()), pg::quote_literal(&second.to_json().canonical_string()),
        pg::quote_literal(second.logical_run.as_str()), watermark_sql(&id,1,2,&second.event_id),
    )).unwrap();

    let mut reload = PgConnection::connect(&config).unwrap();
    // A new snapshot after waiting for the lock is required even for such a role.
    reload
        .simple_query("SET default_transaction_isolation = 'repeatable read'")
        .unwrap();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (loaded_tx, loaded_rx) = mpsc::channel();
    let reload_id = id.clone();
    let thread = thread::spawn(move || {
        entered_tx.send(()).unwrap();
        let result = load_stream(&mut reload, &reload_id, 1, &IdentityIndexConfig::default())
            .map(|load| load.map(|load| (load.durable, load.durable_digest)));
        let _ = loaded_tx.send(result);
    });
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        matches!(
            loaded_rx.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ),
        "same-stream reload must wait until the old PG transaction ends"
    );
    let mut independent = PgConnection::connect(&config).unwrap();
    independent
        .set_query_timeout(Duration::from_millis(500))
        .unwrap();
    let other = event(1, "other-stream");
    persist_batch(
        &mut independent,
        &other_id,
        1,
        std::slice::from_ref(&other),
        1,
        &other.event_id,
        None,
    )
    .expect("an unrelated stream must not share the stalled stream's lock");
    old.simple_query("COMMIT").unwrap();
    assert_eq!(
        loaded_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap(),
        Some((2, second.event_id))
    );
    thread.join().unwrap();
    cleanup(&mut old, &id);
    cleanup(&mut old, &other_id);
}


/// Exercise the actual Journal protocol, PG authority, diagnostic corruption and
/// fresh in-memory registry. The two identities collided under the old sanitize rule.
#[test]
#[ignore = "requires isolated PostgreSQL; run explicitly with MYRMEON_TEST_PG_* and --ignored"]
fn round9_live_pg_diagnostic_restart_and_name_collision() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let upstream = pg_config();
    let mut pg = PgConnection::connect(&upstream).unwrap();
    ensure_schema(&mut pg).unwrap();
    let prefix = unique_tag();
    let a = format!("{prefix}:a/b");
    let b = format!("{prefix}:a_b");
    let dir = std::env::temp_dir().join(&prefix);
    std::fs::create_dir_all(&dir).unwrap();
    let config = JournalConfig { bind: "127.0.0.1:0".into(), token: format!("test-{prefix}"),
        boot_file: dir.join("boot"), state_dir: dir.clone(), ready_file: dir.join("ready.json"),
        pg: upstream, max_received: 32, identity_index: IdentityIndexConfig::default(), rolling_prefix: false };
    let registry = || Arc::new(Mutex::new(BTreeMap::new()));
    let a1 = event(1, "stream-a-first");
    let b1 = event(1, "stream-b-first");
    let mut before = Session::open(config.clone(), registry());
    before.append(&a, std::slice::from_ref(&a1));
    let ack = before.ack();
    assert_eq!((ack.durable_prefix, ack.verified_digest), (1, a1.event_id));
    before.append(&b, std::slice::from_ref(&b1));
    let ack = before.ack();
    assert_eq!((ack.durable_prefix, ack.verified_digest), (1, b1.event_id));
    before.finish().unwrap();
    let local = |id: &str| dir.join(format!("journal-{}.jsonl", Digest::of(id.as_bytes()).hex()));
    let a_path = local(&a);
    let b_path = local(&b);
    assert_ne!(a_path, b_path);
    assert!(a_path.is_file() && b_path.is_file());
    let b_original = std::fs::read(&b_path).unwrap();
    let mut corrupt = std::fs::read(&a_path).unwrap();
    corrupt.extend_from_slice(b"\n{broken-diagnostic-tail\n");
    std::fs::write(&a_path, &corrupt).unwrap();
    // No reuse of the previous JournalStreams registry. The PG prefix must be
    // authenticated independently before admitting the second absolute sequence.
    let mut restarted = Session::open(config, registry());
    let a2 = event(2, "stream-a-second");
    restarted.append(&a, std::slice::from_ref(&a2));
    let ack = restarted.ack();
    assert_eq!((ack.durable_prefix, ack.verified_digest), (2, a2.event_id));
    assert_eq!(std::fs::read(&a_path).unwrap(), corrupt);
    assert_eq!(std::fs::read(&b_path).unwrap(), b_original);
    let b2 = event(2, "stream-b-second");
    restarted.append(&b, std::slice::from_ref(&b2));
    let ack = restarted.ack();
    assert_eq!((ack.durable_prefix, ack.verified_digest), (2, b2.event_id));
    restarted.finish().unwrap();
    assert_eq!(count_events(&mut pg, &a), 2);
    assert_eq!(count_events(&mut pg, &b), 2);
    assert_eq!(std::fs::read(&a_path).unwrap(), corrupt);
    assert!(std::fs::read(&b_path).unwrap().starts_with(&b_original));
    assert!(std::fs::read_to_string(dir.join("errors.jsonl")).unwrap().contains("LOCAL_DIAGNOSTIC_OPEN_FAILED"));
    cleanup(&mut pg, &a);
    cleanup(&mut pg, &b);
    let _ = std::fs::remove_dir_all(dir);
}
