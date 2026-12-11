//! R1 I03 evidence: the Service-facing `JournalOutbox` contract under real failures.
//!
//! These tests are a *service-equivalent harness*: a `ServiceView` owns a [`JournalOutbox`]
//! exactly as the merge-ready service wiring does (the outbox is the only trusted
//! P/R/D + retained-raw-copy owner; the transport thread only moves frames; `apply_ack_frame`
//! is the only path that validates an ACK and releases raw copies; the service-visible
//! R/D/pending/credit are updated *only* from a validated [`AckProgress`]). The harness drives
//! the REAL independent `myrmeon-journal` process (spawned from this test binary, killed and
//! restarted mid-test) and a REAL PostgreSQL cluster with `fsync=on`,
//! `synchronous_commit=on`, `wal_level=replica` (disposable cluster owned by the WSL login
//! user; see `evidence/r1-journal/pg-wsl/` and `evidence/r1-journal/run-evidence.ps1`).
//!
//! Covered counterexamples (TEST-SCENARIOS I03):
//! - produce P, R>D, then a real PostgreSQL outage + Journal death while the Service lives;
//!   the restart reads the real PG durable prefix D and the byte-identical D+1..P raw events
//!   are retransmitted; final continuous PG readback; an independent real venue sees no new
//!   order because of the economic resend;
//! - injected invalid ACKs (wrong stream/epoch/session, beyond P, D regression, R<D, R
//!   regression, digest conflict, malformed) never move the trusted watermarks, never change
//!   the retained raw copies and never clear the fail-closed block; only a legal D releases
//!   exactly its prefix;
//! - a durable commit whose ACK is lost (ACK unknown) is proven by exact readback on the next
//!   session, releasing exactly the committed raw events once (no duplicate rows);
//! - the original REV03 R=100/D=90 counterexample through the production ACK-handler path:
//!   only the verified D=90 prefix is released, the 91..=100 raw bytes stay retained and are
//!   released byte-identically only by the PG readback D=100;
//! - capacity/lag: the bound limits NEW risk only; already-retained raw copies (including
//!   late/partial fill, terminal, cancel and control facts) are never truncated;
//! - multi-failure across runtime epochs: absolute economic sequence is preserved, retransmit
//!   is idempotent and the complete PG readback has no lost/duplicated event.
//!
//! Requires a disposable PostgreSQL:
//!   MYRMEON_TEST_PG_PORT / MYRMEON_TEST_PG_HOST / MYRMEON_TEST_PG_USER / MYRMEON_TEST_PG_PASSWORD /
//!   MYRMEON_TEST_PG_DATABASE
//! Without `MYRMEON_TEST_PG_PORT` every test prints SKIP and returns (same convention as
//! `journal::tests`). These tests serialize on `--test-threads=1` and an internal mutex.
//! The PG-outage test also needs WSL (`wsl -d Ubuntu-24.04 -- bash <pg scripts>`), overridable
//! with `MYRMEON_TEST_WSL_DISTRO` / `MYRMEON_TEST_WSL_HOME` / `MYRMEON_TEST_WSL_HOME_UNC`.

use myrmeon_core::error::EconError;
use myrmeon_core::event::{DomainEvent, DomainEventType, JournalAck, Level};
use myrmeon_core::fixed::{Price, Qty};
use myrmeon_core::ids::{Digest, LogicalRunId, RiskDomainId, Side};
use myrmeon_core::json::Json;
use myrmeon_core::time::{LogicalTime, MonoTime, TimelineId};
use myrmeon_platform::clock::boot_namespace;
use myrmeon_platform::ipc::{handshake_client, read_frame, set_timeouts, write_frame, PeerRole};
use myrmeon_platform::pg::{self, PgConfig, PgConnection};
use myrmeon_runtime::adapter::{VenueAdapter, VenueAdapterConfig, VenueAdapterEvent};
use myrmeon_runtime::journal::{AckProgress, AckReject, JournalOutbox};
use myrmeon_runtime::jsonutil;
use myrmeon_runtime::protocol;
use std::collections::BTreeMap;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// -----------------------------------------------------------------------------------
// Real PostgreSQL tests in this binary are serialized: the Journal process spawning and
// the abrupt PG outage must not race inside one test binary.
// -----------------------------------------------------------------------------------
static SERIAL_PG: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial_pg() -> std::sync::MutexGuard<'static, ()> {
    SERIAL_PG
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// -----------------------------------------------------------------------------------
// Environment / paths / PostgreSQL lifecycle
// -----------------------------------------------------------------------------------

fn pg_config() -> Option<PgConfig> {
    let port = std::env::var("MYRMEON_TEST_PG_PORT").ok()?.parse::<u16>().ok()?;
    Some(PgConfig {
        host: std::env::var("MYRMEON_TEST_PG_HOST").unwrap_or_else(|_| "127.0.0.1".into()),
        port,
        user: std::env::var("MYRMEON_TEST_PG_USER").unwrap_or_else(|_| "myrmeon_c".into()),
        password: std::env::var("MYRMEON_TEST_PG_PASSWORD")
            .unwrap_or_else(|_| "myrmeon_c_test_pw".into()),
        database: std::env::var("MYRMEON_TEST_PG_DATABASE")
            .unwrap_or_else(|_| "myrmeon_c_jr_test".into()),
        application_name: "myrmeon-c-journal-r1i03-test".into(),
        connect_timeout_ms: 3_000,
    })
}

fn candidate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("native")
        .parent()
        .expect("candidate")
        .to_path_buf()
}

fn target_dir() -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .expect("crate dir")
                .join("target")
        })
}

fn unique_tag(test: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("{}-{}-{nanos}", std::process::id(), test)
}

fn temp_dir(test: &str) -> PathBuf {
    let dir = target_dir()
        .join("r1-jr-i03-tests")
        .join(unique_tag(test));
    std::fs::create_dir_all(&dir).expect("test dir");
    dir
}

fn pg_alive(pg: &PgConfig) -> bool {
    PgConnection::connect(pg).is_ok()
}

/// Boot the WSL VM (a stopped VM makes `\\wsl.localhost\...` unreachable). Runs `wsl ... true`
/// directly instead of through bash so a non-zero status cannot be mistaken for a failing
/// shell script.
fn wsl_boot() -> bool {
    Command::new("wsl")
        .arg("-d")
        .arg(wsl_distro())
        .arg("--")
        .arg("true")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn wsl_distro() -> String {
    std::env::var("MYRMEON_TEST_WSL_DISTRO").unwrap_or_else(|_| "Ubuntu-24.04".into())
}

/// WSL-side directory of the disposable PG clusters scripts (persistent home, not /tmp).
///
/// Set `MYRMEON_TEST_WSL_HOME` / `MYRMEON_TEST_WSL_HOME_UNC` for a real WSL user; the
/// defaults below are placeholders, so the PG-outage test skips when WSL is not
/// configured (the rest of this file skips when no disposable PostgreSQL is reachable).
fn wsl_home() -> String {
    std::env::var("MYRMEON_TEST_WSL_HOME").unwrap_or_else(|_| "/home/<test-user>/myrmeon-r1-jr".into())
}

fn wsl_home_unc(distro: &str) -> PathBuf {
    std::env::var("MYRMEON_TEST_WSL_HOME_UNC").map(PathBuf::from).unwrap_or_else(|_| {
        PathBuf::from(format!(
            "\\\\wsl.localhost\\{distro}\\home\\<test-user>\\myrmeon-r1-jr"
        ))
    })
}

/// Run one bash script inside WSL. Stdio is captured for diagnostics on failure (a script
/// never keeps a pipe open: `pg_ctl` redirects the daemon's own output to its log file).
fn wsl_run(script: &str) -> bool {
    let distro = wsl_distro();
    match Command::new("wsl")
        .arg("-d")
        .arg(&distro)
        .arg("--")
        .arg("bash")
        .arg(script)
        .stdin(Stdio::null())
        .output()
    {
        Ok(output) => {
            if !output.status.success() {
                eprintln!(
                    "note: wsl script {script} exited with {:?}; stdout={:?} stderr={:?}",
                    output.status,
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            output.status.success()
        }
        Err(error) => {
            eprintln!("note: cannot spawn wsl for {script}: {error}");
            false
        }
    }
}

/// Copy the canonical PG lifecycle scripts into the WSL home and start the disposable
/// cluster if it is not already reachable. Returns true when the cluster is alive.
fn ensure_pg(pg: &PgConfig) -> bool {
    let distro = wsl_distro();
    let home = wsl_home();
    // A stopped WSL VM makes `\\wsl.localhost\...` unreachable: boot it first.
    let _ = wsl_boot();
    let unc = wsl_home_unc(&distro);
    let src = candidate_root().join("evidence/r1-journal/pg-wsl");
    // Always refresh the lifecycle scripts: they live in the persistent WSL home and a WSL
    // restart / concurrent cleanup must not turn the real-PG counterexamples into a
    // different failure mode.
    let mut created = false;
    for _ in 0..40 {
        match std::fs::create_dir_all(&unc) {
            Ok(()) => {
                created = true;
                break;
            }
            Err(error) => {
                eprintln!("note: create_dir_all({unc:?}) attempt failed: {error}");
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    if !created {
        eprintln!("note: cannot create {unc:?}; cannot provision the disposable PG cluster");
        return pg_alive(pg);
    }
    for name in ["init.sh", "start.sh", "stop-abrupt.sh", "status.sh"] {
        if let Err(error) = std::fs::copy(src.join(name), unc.join(name)) {
            eprintln!("note: cannot copy PG lifecycle script {name} to {unc:?}: {error}");
        }
    }
    if pg_alive(pg) {
        return true;
    }
    let init_ok = wsl_run(&format!("{home}/init.sh"));
    let start_ok = wsl_run(&format!("{home}/start.sh"));
    eprintln!("note: PG provisioning init_ok={init_ok} start_ok={start_ok}");
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        if pg_alive(pg) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    false
}

fn pg_stop_abrupt() -> bool {
    let home = wsl_home();
    wsl_run(&format!("{home}/stop-abrupt.sh"))
}

fn pg_start() -> bool {
    let home = wsl_home();
    wsl_run(&format!("{home}/start.sh"))
}

/// Guard that restores the disposable PG cluster even when an assertion panics mid-outage.
struct PgOutageGuard {
    restored: bool,
}

impl PgOutageGuard {
    fn new() -> PgOutageGuard {
        PgOutageGuard { restored: false }
    }
    fn restore(&mut self) {
        let _ = pg_start();
        self.restored = true;
    }
}

impl Drop for PgOutageGuard {
    fn drop(&mut self) {
        if !self.restored {
            let _ = pg_start();
        }
    }
}

fn wait_until(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    predicate()
}

// -----------------------------------------------------------------------------------
// Real myrmeon-journal process (same shape as `tests/journal_batch_ack.rs`)
// -----------------------------------------------------------------------------------

struct JournalProcess {
    child: Child,
    dir: PathBuf,
    config_path: PathBuf,
    ready_path: PathBuf,
    token: String,
    boot: String,
    addr: String,
    stderr_path: PathBuf,
}

impl JournalProcess {
    fn start(dir: &Path, pg_config: &PgConfig) -> JournalProcess {
        std::fs::create_dir_all(dir).expect("journal dir");
        let token = format!("r1i03-token-{}", unique_tag("token"));
        let boot_file = dir.join("boot-namespace.txt");
        let boot = boot_namespace(&boot_file).expect("boot namespace");
        let ready_path = dir.join("journal-ready.json");
        let config_path = dir.join("journal.json");
        let pg_json = Json::object()
            .set("host", Json::str(pg_config.host.clone()))
            .set("port", Json::int(pg_config.port as i64))
            .set("user", Json::str(pg_config.user.clone()))
            .set("password", Json::str(pg_config.password.clone()))
            .set("database", Json::str(pg_config.database.clone()));
        let config = Json::object()
            .set("bind", Json::str("127.0.0.1:0"))
            .set("token", Json::str(token.clone()))
            .set(
                "boot_file",
                Json::str(boot_file.to_string_lossy().to_string()),
            )
            .set(
                "state_dir",
                Json::str(dir.join("journal-state").to_string_lossy().to_string()),
            )
            .set(
                "ready_file",
                Json::str(ready_path.to_string_lossy().to_string()),
            )
            .set("max_received", Json::int(10_000))
            .set("pg", pg_json);
        jsonutil::save(&config_path, &config).expect("journal config");
        let stderr_path = dir.join("journal-stderr.log");
        let mut journal = JournalProcess {
            child: Self::spawn(&config_path, &stderr_path),
            dir: dir.to_path_buf(),
            config_path,
            ready_path,
            token,
            boot,
            addr: String::new(),
            stderr_path,
        };
        journal.wait_ready();
        journal
    }

    fn spawn(config_path: &Path, stderr_path: &Path) -> Child {
        let stderr = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(stderr_path)
            .expect("journal stderr log");
        Command::new(env!("CARGO_BIN_EXE_myrmeon-journal"))
            .arg("--config")
            .arg(config_path)
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr))
            .spawn()
            .expect("spawn myrmeon-journal")
    }

    fn wait_ready(&mut self) {
        for _ in 0..500 {
            if let Ok(value) = jsonutil::load(&self.ready_path) {
                if value.str_field("status").unwrap_or("") == "READY" {
                    self.addr = value.str_field("bind").expect("journal bind").to_string();
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!(
            "journal did not become READY; stderr: {}",
            std::fs::read_to_string(&self.stderr_path).unwrap_or_default()
        );
    }

    fn connect(&self) -> (TcpStream, Json) {
        let mut stream = TcpStream::connect(&self.addr).expect("connect journal");
        set_timeouts(&stream, 10_000, 10_000).expect("journal socket timeouts");
        let welcome = handshake_client(
            &mut stream,
            PeerRole::Journal,
            &self.token,
            &self.boot,
            "r1i03-service-harness",
        )
        .expect("journal handshake");
        assert_eq!(welcome.str_field("type").unwrap(), protocol::WELCOME);
        assert!(
            !welcome.str_field("session").unwrap_or("").is_empty(),
            "journal WELCOME must carry the session id"
        );
        (stream, welcome)
    }

    fn restart(&mut self) {
        self.kill();
        let _ = std::fs::remove_file(&self.ready_path);
        self.child = Self::spawn(&self.config_path, &self.stderr_path);
        self.wait_ready();
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for JournalProcess {
    fn drop(&mut self) {
        self.kill();
    }
}

// -----------------------------------------------------------------------------------
// Real myrmeon-sim-venue process (independent order-count witness)
// -----------------------------------------------------------------------------------

struct VenueProcess {
    child: Child,
    ready_path: PathBuf,
    tape_path: PathBuf,
    addr: String,
    token: String,
    boot: String,
}

impl VenueProcess {
    fn start(dir: &Path) -> VenueProcess {
        Self::start_with_product(dir, "SPOT")
    }

    fn start_with_product(dir: &Path, product: &str) -> VenueProcess {
        std::fs::create_dir_all(dir).expect("venue dir");
        let boot_file = dir.join("venue-boot-namespace.txt");
        let boot = boot_namespace(&boot_file).expect("venue boot namespace");
        let token = format!("r1i03-venue-token-{}", unique_tag("venue"));
        let ready_path = dir.join("venue-ready.json");
        let config_path = dir.join("venue.json");
        let tape_path = dir.join("venue-tape.jsonl");
        let config = Json::object()
            .set("bind", Json::str("127.0.0.1:0"))
            .set("token", Json::str(token.clone()))
            .set(
                "boot_file",
                Json::str(boot_file.to_string_lossy().to_string()),
            )
            .set("venue", Json::str("sim"))
            .set("product", Json::str(product))
            .set(
                "account",
                Json::str(if product == "PERP" {
                    "acct-sim"
                } else {
                    "r1i03-custody-acct"
                }),
            )
            .set(
                "instrument",
                Json::str(if product == "PERP" {
                    "BTCUSDT-PERP"
                } else {
                    "BTCUSDT"
                }),
            )
            .set("base", Json::str("BTC"))
            .set("quote", Json::str("USDT"))
            .set("base_liquidity", Json::str("1000"))
            .set("quote_liquidity", Json::str("1000000"))
            .set("fee_bps", Json::int(10))
            .set(
                "tape_path",
                Json::str(tape_path.to_string_lossy().to_string()),
            )
            .set(
                "ready_file",
                Json::str(ready_path.to_string_lossy().to_string()),
            )
            .set("timeline", Json::str("r1i03-venue-timeline"))
            .set("reject_first_orders", Json::int(0));
        jsonutil::save(&config_path, &config).expect("venue config");
        let child = Command::new(env!("CARGO_BIN_EXE_myrmeon-sim-venue"))
            .arg("--config")
            .arg(&config_path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn myrmeon-sim-venue");
        let mut venue = VenueProcess {
            child,
            ready_path,
            tape_path,
            addr: String::new(),
            token,
            boot,
        };
        venue.wait_ready();
        venue
    }

    fn wait_ready(&mut self) {
        for _ in 0..500 {
            if let Ok(value) = jsonutil::load(&self.ready_path) {
                if value.str_field("status").unwrap_or("") == "READY" {
                    self.addr = value.str_field("bind").expect("venue bind").to_string();
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("venue did not become READY");
    }

    fn tape_len(&self) -> usize {
        std::fs::read_to_string(&self.tape_path)
            .map(|text| text.lines().filter(|line| !line.trim().is_empty()).count())
            .unwrap_or(0)
    }
}

impl Drop for VenueProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// -----------------------------------------------------------------------------------
// PostgreSQL verification readback (the Journal is the only production writer)
// -----------------------------------------------------------------------------------

fn pg_connect(pg: &PgConfig) -> PgConnection {
    PgConnection::connect(pg).expect("live pg connect")
}

fn pg_row(pg: &PgConfig, sql: &str) -> Vec<Option<String>> {
    let mut connection = pg_connect(pg);
    connection
        .simple_query(sql)
        .expect("pg readback")
        .into_iter()
        .next()
        .unwrap_or_default()
}

fn clean_stream(pg: &PgConfig, stream_id: &str) {
    let mut connection = pg_connect(pg);
    let _ = connection.simple_query(&format!(
        "DELETE FROM myrmeon_journal.journal_events WHERE stream_id = {}; DELETE FROM myrmeon_journal.journal_streams WHERE stream_id = {};",
        pg::quote_literal(stream_id),
        pg::quote_literal(stream_id)
    ));
}

fn count_events(pg: &PgConfig, stream_id: &str) -> u64 {
    pg_row(
        pg,
        &format!(
            "SELECT COUNT(*) FROM myrmeon_journal.journal_events WHERE stream_id = {}",
            pg::quote_literal(stream_id)
        ),
    )
    .first()
    .and_then(|value| value.as_deref())
    .and_then(|value| value.parse::<u64>().ok())
    .unwrap_or(0)
}

fn stored_sequences(pg: &PgConfig, stream_id: &str) -> Vec<u64> {
    let mut connection = pg_connect(pg);
    connection
        .simple_query(&format!(
            "SELECT sequence FROM myrmeon_journal.journal_events WHERE stream_id = {} ORDER BY sequence",
            pg::quote_literal(stream_id)
        ))
        .expect("read journal sequences")
        .iter()
        .filter_map(|row| row[0].as_deref().and_then(|v| v.parse::<u64>().ok()))
        .collect()
}

/// `(sequence, event_id)` readback in sequence order: the PG identity of the raw events.
fn stored_identities(pg: &PgConfig, stream_id: &str) -> Vec<(u64, String)> {
    let mut connection = pg_connect(pg);
    connection
        .simple_query(&format!(
            "SELECT sequence, event_id FROM myrmeon_journal.journal_events WHERE stream_id = {} ORDER BY sequence",
            pg::quote_literal(stream_id)
        ))
        .expect("read journal identities")
        .iter()
        .filter_map(|row| {
            let sequence = row[0].as_deref().and_then(|v| v.parse::<u64>().ok())?;
            Some((sequence, row[1].clone().unwrap_or_default()))
        })
        .collect()
}

/// `(epoch, durable_prefix, durable_digest)` rows ordered by epoch.
fn stored_watermarks(pg: &PgConfig, stream_id: &str) -> Vec<(u64, u64, String)> {
    let mut connection = pg_connect(pg);
    connection
        .simple_query(&format!(
            "SELECT epoch, durable_prefix, durable_digest FROM myrmeon_journal.journal_streams WHERE stream_id = {} ORDER BY epoch",
            pg::quote_literal(stream_id)
        ))
        .expect("read watermarks")
        .iter()
        .map(|row| {
            (
                row[0]
                    .as_deref()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0),
                row[1]
                    .as_deref()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0),
                row[2].clone().unwrap_or_default(),
            )
        })
        .collect()
}

fn max_durable(pg: &PgConfig, stream_id: &str) -> u64 {
    pg_row(
        pg,
        &format!(
            "SELECT MAX(durable_prefix) FROM myrmeon_journal.journal_streams WHERE stream_id = {}",
            pg::quote_literal(stream_id)
        ),
    )
    .first()
    .and_then(|value| value.as_deref())
    .and_then(|value| value.parse::<u64>().ok())
    .unwrap_or(0)
}

/// The absolute durable prefix and its digest as a restarted Service reads it from PG.
fn recovery_watermark(pg: &PgConfig, stream_id: &str) -> (u64, Digest) {
    let mut connection = pg_connect(pg);
    let rows = connection
        .simple_query(&format!(
            "SELECT epoch, durable_prefix, durable_digest FROM myrmeon_journal.journal_streams WHERE stream_id = {} ORDER BY durable_prefix DESC, epoch DESC LIMIT 1",
            pg::quote_literal(stream_id)
        ))
        .expect("read recovery watermark");
    let Some(row) = rows.first() else {
        return (0, Digest::ZERO);
    };
    let prefix = row[1]
        .as_deref()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    let digest = row[2]
        .as_deref()
        .and_then(|v| Digest::parse_hex(v).ok())
        .unwrap_or(Digest::ZERO);
    (prefix, digest)
}

// -----------------------------------------------------------------------------------
// Economic events (the Core is the only economic sequence issuer; the harness only
// models what the Service receives from `core.drain_events()`).
// -----------------------------------------------------------------------------------

fn domain_of(stream_id: &str) -> &str {
    stream_id.strip_prefix("domain:").unwrap_or(stream_id)
}

fn event(
    stream_id: &str,
    epoch: u64,
    sequence: u64,
    event_type: DomainEventType,
    tag: &str,
) -> DomainEvent {
    let timeline = TimelineId::new("tl-r1i03").unwrap();
    DomainEvent::issue(
        RiskDomainId::new(domain_of(stream_id)).unwrap(),
        epoch,
        sequence,
        event_type,
        Json::object()
            .set("decision_key", Json::str(format!("dk-{epoch}-{sequence}-{tag}")))
            .set("payload_digest", Json::str("00".repeat(32))),
        None,
        None,
        None,
        None,
        LogicalRunId::new("run-r1i03").unwrap(),
        1,
        sequence,
        Vec::new(),
        LogicalTime::new(timeline.clone(), sequence as i64 * 1_000),
        MonoTime::new("boot-r1i03", sequence as i64 * 1_000),
        "r1-i03-test",
    )
}

fn events(
    stream_id: &str,
    epoch: u64,
    sequences: std::ops::RangeInclusive<u64>,
) -> Vec<DomainEvent> {
    sequences
        .map(|sequence| event(stream_id, epoch, sequence, DomainEventType::DecisionAccepted, "risk"))
        .collect()
}

fn typed_events(
    stream_id: &str,
    epoch: u64,
    sequences: std::ops::RangeInclusive<u64>,
    event_types: &[DomainEventType],
) -> Vec<DomainEvent> {
    sequences
        .zip(event_types.iter().cycle())
        .map(|(sequence, event_type)| {
            event(stream_id, epoch, sequence, *event_type, event_type.as_str())
        })
        .collect()
}

fn canonical_bytes(event: &DomainEvent) -> String {
    event.to_json().canonical_string()
}

fn canonical_bytes_hashes(events: &[DomainEvent]) -> Vec<String> {
    events
        .iter()
        .map(|event| Digest::of(canonical_bytes(event).as_bytes()).hex())
        .collect()
}

// -----------------------------------------------------------------------------------
// Service-equivalent ACK-handler path over the real Journal transport
// -----------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct Snapshot {
    durable_prefix: u64,
    received_prefix: u64,
    retained_prefixes: Vec<u64>,
    pending_events: usize,
    pending_bytes: u64,
    /// The Service's own pending counter (updated only from `AckProgress.released_events`).
    service_pending_events: usize,
    released_events_total: u64,
}

#[derive(Debug)]
enum Pump {
    Acked(AckProgress),
    Rejected(AckReject),
    Idle,
    NoSession,
    TransportLost,
    NoAck,
}

/// Service-side owner of the journal contract. The outbox is the only trusted P/R/D and
/// retained-raw-copy owner; the service-visible values are derived from validated progress.
struct ServiceView {
    stream_id: String,
    outbox: JournalOutbox,
    /// The economic events the Service received from the Core (model of `core.drain_events()`).
    produced: Vec<DomainEvent>,
    stream: Option<TcpStream>,
    welcome: Option<Json>,
    session: Option<String>,
    /// Service-visible mirror: updated ONLY from a validated `AckProgress`.
    received_prefix: u64,
    durable_prefix: u64,
    pending_events: usize,
    /// Named journal backpressure reasons; `credit_blocked` gates new risk admission.
    journal_blocked: bool,
    credit_blocked: bool,
    released_events_total: usize,
    rejections: BTreeMap<&'static str, u64>,
    frames_sent: u64,
    acks_validated: u64,
    journal_error_frames: u64,
    last_released: Vec<DomainEvent>,
}

impl ServiceView {
    fn new(stream_id: &str, epoch: u64, max_retained: Option<usize>) -> ServiceView {
        let outbox = match max_retained {
            Some(max) => JournalOutbox::new(stream_id.to_string(), epoch).with_max_retained(max),
            None => JournalOutbox::new(stream_id.to_string(), epoch),
        };
        ServiceView {
            stream_id: stream_id.to_string(),
            outbox,
            produced: Vec::new(),
            stream: None,
            welcome: None,
            session: None,
            received_prefix: 0,
            durable_prefix: 0,
            pending_events: 0,
            journal_blocked: true,
            credit_blocked: true,
            released_events_total: 0,
            rejections: BTreeMap::new(),
            frames_sent: 0,
            acks_validated: 0,
            journal_error_frames: 0,
            last_released: Vec::new(),
        }
    }

    /// Service start: seed the outbox from the PG-verified durable prefix read by recovery.
    fn resume(&mut self, durable_prefix: u64, durable_digest: Digest) -> &mut ServiceView {
        self.outbox
            .resume_from_durable(durable_prefix, durable_digest)
            .expect("outbox resume before produce");
        self.durable_prefix = durable_prefix;
        self.received_prefix = durable_prefix;
        self
    }

    fn connect(&mut self, journal: &JournalProcess) -> usize {
        let (stream, welcome) = journal.connect();
        let session = welcome.str_field("session").expect("session").to_string();
        let retransmit = self
            .outbox
            .session_started(&welcome)
            .expect("session_started(WELCOME)");
        self.stream = Some(stream);
        self.welcome = Some(welcome);
        self.session = Some(session);
        self.journal_blocked = false;
        self.received_prefix = self.outbox.received_prefix();
        self.durable_prefix = self.outbox.durable_prefix();
        self.credit_blocked = self.outbox.capacity_blocked();
        retransmit
    }

    /// Service `Event::JournalSessionLost` handling.
    fn transport_lost(&mut self) {
        self.stream = None;
        self.welcome = None;
        self.session = None;
        let _ = self.outbox.session_lost();
        self.received_prefix = self.outbox.received_prefix();
        self.durable_prefix = self.outbox.durable_prefix();
        self.journal_blocked = true;
        self.credit_blocked = true;
    }

    /// The only origin of retained raw copies. `P` advances only when the outbox retained the
    /// complete batch; on error nothing is retained and the caller keeps the events.
    fn produce(&mut self, batch: &[DomainEvent]) -> Result<usize, EconError> {
        let retained = self.outbox.produce(batch)?;
        self.produced.extend_from_slice(batch);
        self.pending_events = self.pending_events.saturating_add(retained);
        self.credit_blocked = self.journal_blocked || self.outbox.capacity_blocked();
        Ok(retained)
    }

    /// One transport cycle: write the current `append_message`, read the reply frame(s), and
    /// route the ACK through the single trusted `apply_ack_frame` validation path.
    fn pump(&mut self) -> Pump {
        let Some(frame) = self.outbox.append_message() else {
            return if self.stream.is_some() {
                Pump::Idle
            } else {
                Pump::NoSession
            };
        };
        let Some(mut stream) = self.stream.take() else {
            return Pump::NoSession;
        };
        self.frames_sent += 1;
        if write_frame(&mut stream, &frame).is_err() {
            self.transport_lost();
            return Pump::TransportLost;
        }
        for _ in 0..4 {
            let reply = match read_frame(&mut stream) {
                Ok(reply) => reply,
                Err(_) => {
                    self.transport_lost();
                    return Pump::TransportLost;
                }
            };
            let kind = reply.str_field("type").unwrap_or("");
            if kind == protocol::JOURNAL_ACK {
                self.stream = Some(stream);
                self.acks_seen();
                return match self.outbox.apply_ack_frame(&reply) {
                    Ok(progress) => {
                        self.apply_progress(&progress);
                        Pump::Acked(progress)
                    }
                    Err(reject) => {
                        self.note_reject(&reject);
                        Pump::Rejected(reject)
                    }
                };
            }
            if kind == protocol::ERROR {
                self.journal_error_frames += 1;
                continue;
            }
            // Unknown frame: keep the session but report a protocol anomaly.
            self.journal_error_frames += 1;
        }
        self.stream = Some(stream);
        Pump::NoAck
    }

    /// Loop until the retained prefix is empty (or a bounded number of rounds). Returns the
    /// number of ACKs that advanced/confirmed progress.
    fn drain(&mut self, max_rounds: usize) -> usize {
        let mut rounds = 0usize;
        while self.outbox.retained_count() > 0 && rounds < max_rounds {
            match self.pump() {
                Pump::Acked(_) => rounds += 1,
                Pump::Idle => break,
                Pump::NoSession => break,
                Pump::Rejected(_) | Pump::TransportLost | Pump::NoAck => {
                    rounds += 1;
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
        rounds
    }

    /// Feed a frame into the same handler the Service uses for an ACK (`apply_ack_frame`).
    /// This is the production ACK handler path for fault-injected ACKs, not an isolated
    /// `validate_ack` call.
    fn inject_frame(&mut self, frame: &Json) -> Result<AckProgress, AckReject> {
        let result = self.outbox.apply_ack_frame(frame);
        match &result {
            Ok(progress) => {
                let progress = progress.clone();
                self.apply_progress(&progress);
                Ok(progress)
            }
            Err(reject) => {
                let reject = reject.clone();
                self.note_reject(&reject);
                Err(reject)
            }
        }
    }

    fn inject_ack(&mut self, ack: &JournalAck) -> Result<AckProgress, AckReject> {
        let frame = protocol::journal_ack_message(ack);
        self.inject_frame(&frame)
    }

    fn apply_progress(&mut self, progress: &AckProgress) {
        assert!(
            self.pending_events as u64 >= progress.released_events as u64,
            "service pending counter underflow: {} < {}",
            self.pending_events,
            progress.released_events
        );
        self.pending_events -= progress.released_events;
        self.released_events_total += progress.released_events;
        self.received_prefix = progress.received_prefix;
        self.durable_prefix = progress.durable_prefix;
        self.last_released = self.outbox.take_released();
        assert_eq!(
            self.pending_events,
            self.outbox.pending_events(),
            "service pending must equal the trusted outbox retained count"
        );
        self.journal_blocked = false;
        self.credit_blocked = self.outbox.capacity_blocked();
    }

    fn acks_seen(&mut self) {
        self.acks_validated += 1;
    }

    fn note_reject(&mut self, reject: &AckReject) {
        *self.rejections.entry(reject.code()).or_insert(0) += 1;
        // A rejected ACK must never clear a block: fail closed until a validated ACK.
        self.journal_blocked = true;
        self.credit_blocked = true;
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            durable_prefix: self.outbox.durable_prefix(),
            received_prefix: self.outbox.received_prefix(),
            retained_prefixes: self.outbox.retained_prefixes(),
            pending_events: self.outbox.pending_events(),
            pending_bytes: self.outbox.pending_bytes(),
            service_pending_events: self.pending_events,
            released_events_total: self.outbox.released_events_total(),
        }
    }

    fn status_json(&self) -> Json {
        self.outbox
            .watermarks_json()
            .set("service_pending_events", Json::int(self.pending_events as i64))
            .set("credit_blocked", Json::Bool(self.credit_blocked))
            .set("journal_blocked", Json::Bool(self.journal_blocked))
            .set("released_events_total", Json::int(self.released_events_total as i64))
            .set("frames_sent", Json::int(self.frames_sent as i64))
            .set("acks_validated", Json::int(self.acks_validated as i64))
            .set(
                "journal_error_frames",
                Json::int(self.journal_error_frames as i64),
            )
    }

    fn welcome_session(&self) -> &str {
        self.session.as_deref().expect("active journal session")
    }

    fn epoch(&self) -> u64 {
        self.outbox.epoch()
    }

    fn event_at(&self, sequence: u64) -> &DomainEvent {
        self.produced
            .iter()
            .find(|event| event.sequence == sequence)
            .expect("produced event at sequence")
    }

    fn digest_at(&self, sequence: u64) -> Digest {
        if let Some(event) = self.produced.iter().find(|event| event.sequence == sequence) {
            return event.event_id;
        }
        self.outbox.durable_digest()
    }

    /// A well-formed ACK for the current session/stream/epoch with explicit prefixes.
    fn ack(&self, received: u64, durable: u64) -> JournalAck {
        JournalAck {
            session_id: self.welcome_session().to_string(),
            stream_id: self.stream_id.clone(),
            epoch: self.epoch(),
            received_prefix: received,
            durable_prefix: durable,
            verified_digest: self.digest_at(durable),
        }
    }

    /// The captured byte-identical raw copy of retained `D+1..=P`.
    fn retained_raw_bytes(&self) -> Vec<String> {
        self.outbox
            .retained_events()
            .iter()
            .map(canonical_bytes)
            .collect()
    }
}

// -----------------------------------------------------------------------------------
// Environment probe (diagnostic only; the PG-outage counterexample needs WSL to stop/start
// the disposable cluster). Run: cargo test --test journal_r1_i03 diag_wsl_probe -- --nocapture
// -----------------------------------------------------------------------------------
#[test]
fn diag_wsl_probe() {
    eprintln!("cwd={:?}", std::env::current_dir());
    eprintln!(
        "user={:?} session={:?}",
        std::env::var("USERNAME"),
        std::env::var("SESSIONNAME")
    );
    let output = Command::new("wsl")
        .args(["-d", "Ubuntu-24.04", "--", "bash", "-lc", "echo WSL_OK"])
        .stdin(Stdio::null())
        .output();
    match output {
        Ok(output) => {
            let stdout: Vec<u8> = output.stdout.clone();
            let utf16: String = stdout
                .chunks(2)
                .filter(|chunk| chunk.len() == 2)
                .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
                .map(|unit| char::from_u32(unit as u32).unwrap_or('?'))
                .collect();
            eprintln!(
                "wsl status={:?} raw_len={} utf16={:?} stderr={:?}",
                output.status,
                output.stdout.len(),
                utf16,
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Err(error) => eprintln!("wsl spawn error: {error}"),
    }
    let unc = wsl_home_unc(&wsl_distro());
    eprintln!("unc create_dir_all({unc:?}) = {:?}", std::fs::create_dir_all(&unc));
    if let Ok(entries) = std::fs::read_dir(&unc) {
        let names: Vec<String> = entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect();
        eprintln!("unc entries={names:?}");
    } else {
        eprintln!("unc read_dir failed: {:?}", std::fs::read_dir(&unc).err());
    }
}

// -----------------------------------------------------------------------------------
// I03.1 — R>D, real PostgreSQL outage + Journal death, D+1..P byte-identical resend,
// continuous PG readback, independent venue order count unchanged.
// -----------------------------------------------------------------------------------

#[test]
fn i03_pg_and_journal_outage_recover_exact_tail_without_venue_orders() {
    let _serial = serial_pg();
    let Some(pg_config) = pg_config() else {
        eprintln!("SKIP i03_pg_and_journal_outage...: MYRMEON_TEST_PG_PORT not set");
        return;
    };
    if !ensure_pg(&pg_config) {
        eprintln!("SKIP i03_pg_and_journal_outage...: disposable PG not reachable and WSL start unavailable");
        return;
    }
    if !wsl_home_unc(&wsl_distro()).join("stop-abrupt.sh").is_file() {
        eprintln!("SKIP i03_pg_and_journal_outage...: WSL PG lifecycle scripts are not available (\\\\wsl.localhost write failed)");
        return;
    }
    eprintln!("LIVE_PG i03::pg_and_journal_outage starting");
    let dir = temp_dir("pg-journal-outage");
    let stream_id = format!("domain:r1i03-outage-{}", unique_tag("stream"));
    clean_stream(&pg_config, &stream_id);
    let mut journal = JournalProcess::start(&dir.join("journal"), &pg_config);
    let mut service = ServiceView::new(&stream_id, 1, None);
    service.resume(0, Digest::ZERO);
    assert_eq!(service.connect(&journal), 0);

    // 1..=90 are durably committed and validated (D=R=90).
    service.produce(&events(&stream_id, 1, 1..=90)).unwrap();
    let rounds = service.drain(16);
    assert!(rounds >= 1);
    assert_eq!(service.durable_prefix, 90);
    assert_eq!(service.received_prefix, 90);
    assert_eq!(service.pending_events, 0);
    assert_eq!(count_events(&pg_config, &stream_id), 90);

    // Produce 91..=100, then the Journal reports R=100 but only a PG-verified D=90 (the
    // REV03 shape): R is session progress and releases nothing; the 91..=100 raw copies stay.
    service.produce(&events(&stream_id, 1, 91..=100)).unwrap();
    eprintln!(
        "service status before injected R>D: {}",
        service.status_json().canonical_string()
    );
    let r_gt_d = service.ack(100, 90);
    let progress = service
        .inject_ack(&r_gt_d)
        .expect("R>D ACK with a verified D is legal");
    assert_eq!(progress.released_events, 0, "R alone never releases raw copies");
    assert!(!progress.duplicate, "an R-only ACK is not a duplicate (R advanced)");
    assert_eq!(progress.durable_advanced, 0, "D did not advance");
    assert_eq!(service.durable_prefix, 90);
    assert_eq!(service.received_prefix, 100);
    assert_eq!(service.pending_events, 10);
    assert_eq!(service.outbox.retained_prefixes(), (91..=100).collect::<Vec<_>>());
    let tail_bytes = service.retained_raw_bytes();
    let tail_hashes = canonical_bytes_hashes(&service.outbox.retained_events());
    eprintln!(
        "R>D retained tail: {} events, {} bytes, hashes {:?}",
        tail_bytes.len(),
        tail_bytes.iter().map(String::len).sum::<usize>(),
        tail_hashes
    );

    // Independent real venue witness: no economic event has been, or will be, submitted.
    let mut venue = VenueProcess::start(&dir.join("venue"));
    let (report_tx, report_rx) = mpsc::channel::<VenueAdapterEvent>();
    let adapter = VenueAdapter::connect(
        &VenueAdapterConfig::new(
            venue.addr.clone(),
            venue.token.clone(),
            venue.boot.clone(),
            "r1i03-venue-witness",
        ),
        Box::new(move |event| report_tx.send(event).is_ok()),
    )
    .expect("venue adapter connect");
    // Keep the report sink receiver alive for the whole test: a dropped receiver makes the
    // adapter reader stop and would also stop the query stub replies.
    let _report_rx = report_rx;
    let venue_orders_before = venue.tape_len();
    let probe_client = "r1i03probe-1";
    assert!(!adapter.query_order(probe_client).expect("venue query").known);

    // 2. Real PostgreSQL outage while the producer lives: abrupt stop (crash-like), verified
    //    from the Windows side, then the Journal process is killed too.
    let mut pg_guard = PgOutageGuard::new();
    assert!(pg_stop_abrupt(), "abrupt PG stop command failed");
    assert!(
        wait_until(Duration::from_secs(20), || !pg_alive(&pg_config)),
        "real PostgreSQL must be unreachable during the outage"
    );
    journal.kill();
    service.transport_lost();
    assert_eq!(service.durable_prefix, 90, "verified D survives the outage");
    assert_eq!(
        service.received_prefix, 90,
        "a dead session's R resets to the verified D"
    );
    assert_eq!(service.pending_events, 10);
    assert_eq!(
        service.outbox.retained_prefixes(),
        (91..=100).collect::<Vec<_>>()
    );
    assert!(service.outbox.append_message().is_none(), "no send without a session");
    eprintln!(
        "during outage: durable D={} (real PG down), retained={:?}, pending={}",
        service.durable_prefix,
        service.outbox.retained_prefixes(),
        service.pending_events
    );

    // 3. Restart the real PostgreSQL server, verify the committed durable prefix D=90 is
    //    still there, then restart the Journal which must read that absolute D.
    pg_guard.restore();
    assert!(
        wait_until(Duration::from_secs(60), || pg_alive(&pg_config)),
        "real PostgreSQL must come back"
    );
    assert_eq!(count_events(&pg_config, &stream_id), 90);
    assert_eq!(max_durable(&pg_config, &stream_id), 90);
    let (recovered_d, recovered_digest) = recovery_watermark(&pg_config, &stream_id);
    assert_eq!(recovered_d, 90);
    assert_eq!(recovered_digest, service.event_at(90).event_id);
    let watermarks = stored_watermarks(&pg_config, &stream_id);
    eprintln!(
        "PG readback after restart: rows={} max_durable={} watermarks={:?}",
        count_events(&pg_config, &stream_id),
        max_durable(&pg_config, &stream_id),
        watermarks
    );

    journal.restart();
    let retransmit = service.connect(&journal);
    assert_eq!(retransmit, 10, "the whole D+1..=P tail must be retransmitted");
    let resend_frame = service.outbox.append_message().expect("resend frame");
    let resent_tail: Vec<DomainEvent> = protocol::journal_append_from(&resend_frame)
        .expect("resend frame parses")
        .2;
    assert_eq!(resent_tail.len(), 10);
    assert_eq!(
        canonical_bytes_hashes(&resent_tail),
        tail_hashes,
        "D+1..=P retransmission must be byte-identical to the retained raw copies"
    );
    assert_eq!(
        resent_tail
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        (91..=100).collect::<Vec<_>>()
    );
    let pump = service.pump();
    let progress = match pump {
        Pump::Acked(progress) => progress,
        other => panic!("restart readback did not ACK: {other:?}"),
    };
    assert_eq!(progress.durable_prefix, 100);
    assert_eq!(progress.released_events, 10);
    assert_eq!(
        service.last_released,
        service.produced[90..100].to_vec(),
        "exactly the previously retained raw events are released"
    );
    assert_eq!(service.pending_events, 0);
    assert_eq!(service.credit_blocked, false);

    // 4. Final continuous PG readback: 1..=100 once, absolute prefix 100 at the exact digest.
    assert_eq!(count_events(&pg_config, &stream_id), 100);
    let sequences = stored_sequences(&pg_config, &stream_id);
    assert_eq!(sequences, (1..=100).collect::<Vec<_>>(), "continuous PG row range");
    let identities = stored_identities(&pg_config, &stream_id);
    assert_eq!(identities.len(), 100);
    for (sequence, event_id) in &identities {
        assert_eq!(
            event_id.as_str(),
            service.event_at(*sequence).event_id.hex().as_str(),
            "PG identity must equal the economic event identity at {sequence}"
        );
    }
    let watermarks = stored_watermarks(&pg_config, &stream_id);
    assert_eq!(watermarks.len(), 1);
    assert_eq!(watermarks[0].1, 100);
    assert_eq!(watermarks[0].2, service.event_at(100).event_id.hex());
    eprintln!(
        "PASS outage recovery: rows={} max_durable={} watermark={:?} venue_orders_before={}",
        count_events(&pg_config, &stream_id),
        max_durable(&pg_config, &stream_id),
        watermarks,
        venue_orders_before
    );

    // 5. The independent venue saw no order from the resend; one explicit legal order (a
    //    separate gateway action, not a journal retransmit) is the only new order.
    assert_eq!(venue.tape_len(), venue_orders_before, "resend must not create venue orders");
    assert!(!adapter.query_order(probe_client).expect("venue query").known);
    let bids = [Level {
        price: Price::parse("100").unwrap(),
        qty: Qty::parse("5").unwrap(),
    }];
    let asks = [Level {
        price: Price::parse("101").unwrap(),
        qty: Qty::parse("5").unwrap(),
    }];
    adapter
        .publish_market(1, &bids, &asks, Some(Price::parse("100").unwrap()))
        .expect("publish market to independent venue");
    adapter
        .transport()
        .send_order(
            &protocol::venue_order(
                probe_client,
                "r1i03logical-1",
                Side::Buy,
                Price::parse("101").unwrap(),
                Qty::parse("1").unwrap(),
                "r1i03attempt-1",
            ),
            &mut |write| write(),
        )
        .expect("real venue order send");
    assert!(
        wait_until(Duration::from_secs(10), || {
            adapter
                .query_order(probe_client)
                .map(|result| result.known)
                .unwrap_or(false)
        }),
        "explicit gateway order must reach the independent venue"
    );
    assert!(
        venue.tape_len() > venue_orders_before,
        "explicit order must be recorded on the independent venue tape"
    );
    assert_eq!(venue.tape_len(), venue_orders_before + 1);
    eprintln!(
        "PASS independent venue witness: before={} after_explicit_order={} journal_resend_added=0",
        venue_orders_before,
        venue.tape_len()
    );

    clean_stream(&pg_config, &stream_id);
    drop(journal);
    drop(venue);
    let _ = std::fs::remove_dir_all(&dir);
}

// -----------------------------------------------------------------------------------
// I03.2 — injected invalid ACKs never move watermarks / retained copies / blocks
// -----------------------------------------------------------------------------------

#[test]
fn i03_invalid_acks_never_move_watermarks_or_release_or_clear_blocks() {
    let _serial = serial_pg();
    let Some(pg_config) = pg_config() else {
        eprintln!("SKIP i03_invalid_acks...: MYRMEON_TEST_PG_PORT not set");
        return;
    };
    if !ensure_pg(&pg_config) {
        eprintln!("SKIP i03_invalid_acks...: disposable PG not reachable");
        return;
    }
    eprintln!("LIVE_PG i03::invalid_acks starting");
    let dir = temp_dir("invalid-acks");
    let stream_id = format!("domain:r1i03-acks-{}", unique_tag("stream"));
    clean_stream(&pg_config, &stream_id);
    let journal = JournalProcess::start(&dir.join("journal"), &pg_config);
    let mut service = ServiceView::new(&stream_id, 1, None);
    service.resume(0, Digest::ZERO);
    service.connect(&journal);
    // 1..=5 are durably committed through the real Journal (D=R=5). Then 6..=10 are produced
    // and retained (P=10): the injected-ACK counterexamples operate on that trusted state.
    service.produce(&events(&stream_id, 1, 1..=5)).unwrap();
    service.drain(8);
    assert_eq!(service.durable_prefix, 5);
    assert_eq!(count_events(&pg_config, &stream_id), 5);
    service.produce(&events(&stream_id, 1, 6..=10)).unwrap();
    assert_eq!(service.pending_events, 5);
    assert_eq!(service.outbox.retained_prefixes(), (6..=10).collect::<Vec<_>>());

    // A stale session: the Journal serves one session at a time, so close the service
    // session, open/close a throwaway session, then let the service authenticate again. An
    // ACK carrying the throwaway session can never count.
    service.transport_lost();
    let (old_stream, old_welcome) = journal.connect();
    let old_session = old_welcome.str_field("session").unwrap().to_string();
    drop(old_stream);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        service.connect(&journal),
        5,
        "the new session is told to retransmit the retained tail"
    );
    assert_ne!(service.welcome_session(), old_session.as_str());
    let baseline = service.snapshot();
    assert_eq!(baseline.durable_prefix, 5);
    assert_eq!(baseline.received_prefix, 5);
    assert_eq!(baseline.retained_prefixes, (6..=10).collect::<Vec<_>>());

    let assert_rejected = |service: &mut ServiceView,
                           label: &str,
                           ack: JournalAck,
                           expected: &str,
                           baseline: &Snapshot| {
        let result = service.inject_ack(&ack);
        match result {
            Err(reject) => {
                assert_eq!(reject.code(), expected, "reject code for {label}: {reject:?}");
            }
            Ok(progress) => panic!("{label} ACK must be rejected, got {progress:?}"),
        }
        let after = service.snapshot();
        assert_eq!(&after, baseline, "invalid ACK ({label}) must not move trusted state");
        assert!(
            service.credit_blocked,
            "invalid ACK ({label}) must fail closed, not clear the block"
        );
    };

    // Wrong stream.
    let mut wrong_stream = service.ack(10, 10);
    wrong_stream.stream_id = "domain:other-risk-domain".into();
    assert_rejected(&mut service, "wrong stream", wrong_stream, "STREAM_MISMATCH", &baseline);

    // Wrong runtime epoch.
    let mut wrong_epoch = service.ack(10, 10);
    wrong_epoch.epoch += 1;
    assert_rejected(&mut service, "wrong epoch", wrong_epoch, "EPOCH_MISMATCH", &baseline);

    // ACK of a replaced (old) session.
    let mut stale = service.ack(10, 10);
    stale.session_id = old_session;
    assert_rejected(&mut service, "stale session", stale, "STALE_SESSION", &baseline);

    // Forged beyond P.
    let mut ahead_durable = service.ack(11, 11);
    ahead_durable.verified_digest = Digest::of(b"ahead");
    assert_rejected(
        &mut service,
        "durable ahead of produced",
        ahead_durable,
        "DURABLE_AHEAD_OF_PRODUCED",
        &baseline,
    );
    let received_ahead = service.ack(11, 5);
    assert_rejected(
        &mut service,
        "received ahead of produced",
        received_ahead,
        "RECEIVED_AHEAD_OF_PRODUCED",
        &baseline,
    );
    // A durable prefix in front of the claimed received prefix is causally inconsistent
    // (this is also the R<D shape: a received prefix that does not cover D).
    let durable_ahead_received = service.ack(6, 7);
    assert_rejected(
        &mut service,
        "durable ahead of received",
        durable_ahead_received,
        "DURABLE_AHEAD_OF_RECEIVED",
        &baseline,
    );
    // A durable prefix that is not backed by the retained raw copy (digest conflict).
    let mut digest_conflict = service.ack(10, 7);
    digest_conflict.verified_digest = Digest::of(b"forged-digest");
    assert_rejected(
        &mut service,
        "digest conflict",
        digest_conflict,
        "DURABLE_DIGEST_MISMATCH",
        &baseline,
    );
    // D back below the already verified durable prefix.
    let regression = service.ack(10, 4);
    assert_rejected(
        &mut service,
        "durable regression",
        regression,
        "DURABLE_REGRESSION",
        &baseline,
    );
    // Malformed/foreign frame is not an ACK.
    let malformed = protocol::message(protocol::JOURNAL_ACK).set("ack", Json::str("nope"));
    match service.inject_frame(&malformed) {
        Err(reject) => assert_eq!(reject.code(), "MALFORMED_ACK"),
        Ok(progress) => panic!("malformed frame must be rejected, got {progress:?}"),
    }
    assert_eq!(service.snapshot(), baseline);
    assert!(service.credit_blocked);

    // A legal non-advancing ACK may progress R (session receive progress) but releases
    // nothing: D=5, R jumps to 10, the retained 6..=10 stay retained.
    let received_only = service.ack(10, 5);
    let progress = service.inject_ack(&received_only).expect("legal R-only ACK");
    assert!(!progress.duplicate);
    assert_eq!(progress.released_events, 0, "R alone never releases raw copies");
    assert_eq!(service.received_prefix, 10);
    assert_eq!(service.durable_prefix, 5);
    assert!(service.last_released.is_empty());
    assert_eq!(service.outbox.retained_prefixes(), (6..=10).collect::<Vec<_>>());
    let after_received_only = service.snapshot();

    // R regression within one authenticated session (R=7 < received R=10) is rejected.
    let received_regression = service.ack(7, 5);
    let result = service.inject_ack(&received_regression);
    assert_eq!(result.unwrap_err().code(), "RECEIVED_REGRESSION");
    assert_eq!(service.snapshot(), after_received_only);

    // A duplicate of the trusted D/R state is a legal no-op and releases nothing.
    let duplicate = service.ack(10, 5);
    let progress = service.inject_ack(&duplicate).expect("duplicate ACK is legal");
    assert!(progress.duplicate);
    assert_eq!(progress.released_events, 0);
    assert!(service.last_released.is_empty());
    assert_eq!(service.outbox.retained_prefixes(), (6..=10).collect::<Vec<_>>());

    // Only the real Protocol round-trip and its PG-verified D=10 release the retained 6..=10
    // prefix (the exact D-covered prefix, nothing above it).
    service.drain(8);
    assert_eq!(service.durable_prefix, 10);
    assert_eq!(service.pending_events, 0);
    assert_eq!(service.last_released, service.produced[5..10].to_vec());
    assert_eq!(count_events(&pg_config, &stream_id), 10);
    assert_eq!(
        stored_sequences(&pg_config, &stream_id),
        (1..=10).collect::<Vec<_>>()
    );
    assert!(!service.credit_blocked, "a validated ACK clears the fail-closed block");
    assert!(
        service.rejections.len() >= 9,
        "all injected invalid ACKs are counted: {:?}",
        service.rejections
    );
    eprintln!(
        "PASS invalid ACKs: rejections={:?} final={}",
        service.rejections,
        service.status_json().canonical_string()
    );

    clean_stream(&pg_config, &stream_id);
    drop(journal);
    let _ = std::fs::remove_dir_all(&dir);
}

// -----------------------------------------------------------------------------------
// I03.3 — ACK loss after a real durable commit (ACK unknown) is proven by exact readback
// -----------------------------------------------------------------------------------

#[test]
fn i03_ack_loss_after_commit_is_recovered_by_exact_readback_without_duplicates() {
    let _serial = serial_pg();
    let Some(pg_config) = pg_config() else {
        eprintln!("SKIP i03_ack_loss...: MYRMEON_TEST_PG_PORT not set");
        return;
    };
    if !ensure_pg(&pg_config) {
        eprintln!("SKIP i03_ack_loss...: disposable PG not reachable");
        return;
    }
    eprintln!("LIVE_PG i03::ack_loss starting");
    let dir = temp_dir("ack-loss");
    let stream_id = format!("domain:r1i03-ackloss-{}", unique_tag("stream"));
    clean_stream(&pg_config, &stream_id);
    let mut journal = JournalProcess::start(&dir.join("journal"), &pg_config);
    let mut service = ServiceView::new(&stream_id, 1, None);
    service.resume(0, Digest::ZERO);
    service.connect(&journal);
    service.produce(&events(&stream_id, 1, 1..=5)).unwrap();
    let tail_hashes = canonical_bytes_hashes(&service.outbox.retained_events());
    // The Journal commits durably and its ACK frame arrives, but the ACK is lost: the
    // service never routes it through the trusted handler.
    let frame = service.outbox.append_message().expect("append");
    let Some(mut stream) = service.stream.take() else {
        panic!("session")
    };
    write_frame(&mut stream, &frame).expect("write append");
    let ack_frame = read_frame(&mut stream).expect("read committed ACK");
    let real_ack = protocol::journal_ack_from(&ack_frame).expect("ACK parses");
    assert_eq!(real_ack.durable_prefix, 5, "the Journal really committed 1..=5");
    assert_eq!(service.durable_prefix, 0, "the service never validated the ACK");
    assert_eq!(service.pending_events, 5);
    drop(stream);
    service.transport_lost();

    // A new session proves the committed prefix by exact readback: the byte-identical
    // retained raw copies are retransmitted and the ACK releases them exactly once.
    journal.restart();
    let retransmit = service.connect(&journal);
    assert_eq!(retransmit, 5);
    assert_eq!(
        canonical_bytes_hashes(&service.outbox.retained_events()),
        tail_hashes,
        "retained raw copies survive the ACK loss"
    );
    service.drain(8);
    assert_eq!(service.durable_prefix, 5);
    assert_eq!(service.pending_events, 0);
    assert_eq!(service.last_released, service.produced[0..5].to_vec());
    assert_eq!(count_events(&pg_config, &stream_id), 5, "no duplicate rows");
    assert_eq!(stored_sequences(&pg_config, &stream_id), (1..=5).collect::<Vec<_>>());
    assert_eq!(max_durable(&pg_config, &stream_id), 5);
    // The dead session's ACK is stale and can never move anything.
    let mut stale = service.ack(5, 5);
    stale.session_id = "journal-dead-session".into();
    let result = service.inject_ack(&stale);
    assert_eq!(result.unwrap_err().code(), "STALE_SESSION");
    eprintln!(
        "PASS ack loss: rows={} watermark={:?}",
        count_events(&pg_config, &stream_id),
        stored_watermarks(&pg_config, &stream_id)
    );

    clean_stream(&pg_config, &stream_id);
    drop(journal);
    let _ = std::fs::remove_dir_all(&dir);
}

// -----------------------------------------------------------------------------------
// I03.4 — REV03 R=100/D=90: only the verified D prefix releases; 91..=100 bytes stay
// retained and are released byte-identically only by the real PG readback D=100.
// -----------------------------------------------------------------------------------

#[test]
fn i03_rev03_r100_d90_releases_only_verified_prefix_and_91_100_bytes_after_readback() {
    let _serial = serial_pg();
    let Some(pg_config) = pg_config() else {
        eprintln!("SKIP i03_rev03...: MYRMEON_TEST_PG_PORT not set");
        return;
    };
    if !ensure_pg(&pg_config) {
        eprintln!("SKIP i03_rev03...: disposable PG not reachable");
        return;
    }
    eprintln!("LIVE_PG i03::rev03 starting");
    let dir = temp_dir("rev03");
    let stream_id = format!("domain:r1i03-rev03-{}", unique_tag("stream"));
    clean_stream(&pg_config, &stream_id);
    let mut journal = JournalProcess::start(&dir.join("journal"), &pg_config);
    let mut service = ServiceView::new(&stream_id, 1, None);
    service.resume(0, Digest::ZERO);
    service.connect(&journal);
    service.produce(&events(&stream_id, 1, 1..=100)).unwrap();
    // The real Journal commits and reports D=100. REV03's counterexample state is the ACK
    // shape R=100 / D=90 (received prefix ahead of the PG-verified durable prefix), routed
    // through the same production ACK-handler path the Service uses.
    let frame = service.outbox.append_message().expect("append");
    let Some(mut stream) = service.stream.take() else {
        panic!("session")
    };
    write_frame(&mut stream, &frame).expect("write append");
    let committed_ack = protocol::journal_ack_from(&read_frame(&mut stream).expect("ACK")).expect("ack");
    assert_eq!(committed_ack.durable_prefix, 100, "real journal committed 1..=100");
    service.stream = Some(stream);

    let rev03 = service.ack(100, 90);
    let progress = service
        .inject_ack(&rev03)
        .expect("R=100/D=90 with the real digest at 90 is a legal ACK");
    assert!(!progress.duplicate, "R advanced even though D did not reach P");
    assert_eq!(progress.durable_advanced, 90);
    assert_eq!(
        progress.released_events, 90,
        "only the verified D=90 prefix releases; R=100 never releases 91..=100"
    );
    assert_eq!(service.durable_prefix, 90);
    assert_eq!(service.received_prefix, 100);
    assert_eq!(service.pending_events, 10);
    let released_prefix = service.last_released.clone();
    assert_eq!(
        released_prefix,
        service.produced[0..90].to_vec(),
        "exactly the verified 1..=90 raw copies are released"
    );
    assert_eq!(service.outbox.retained_prefixes(), (91..=100).collect::<Vec<_>>());
    let retained_mid = service.outbox.retained_events();
    let retained_hashes = canonical_bytes_hashes(&retained_mid);
    let retained_bytes: usize = retained_mid.iter().map(|event| canonical_bytes(event).len()).sum();
    assert_eq!(service.outbox.pending_bytes(), retained_bytes as u64);
    let committed_prefix_bytes: u64 = service.produced[0..90]
        .iter()
        .map(|event| canonical_bytes(event).len() as u64)
        .sum();
    assert_eq!(service.outbox.released_bytes_total(), committed_prefix_bytes);
    assert_eq!(service.outbox.released_events_total(), 90);
    eprintln!(
        "REV03 state: D=90 R=100 retained={:?} retained_bytes={} released_events={} released_bytes={}",
        service.outbox.retained_prefixes(),
        retained_bytes,
        service.outbox.released_events_total(),
        service.outbox.released_bytes_total()
    );

    // A legal D=90 advancing ACK releases exactly the verified prefix: 1..=90, never 91..100.
    // (Constructed from the same production handler; the discard path above already showed a
    // non-advancing ACK releases nothing.)
    service.transport_lost();
    // The real Journal already committed 1..=100. Its restart reads the absolute D=100 from
    // PG; the exact readback is the only thing that may release the retained 91..=100 bytes.
    let _ = journal.restart();
    let retransmit = service.connect(&journal);
    assert_eq!(retransmit, 10, "D+1..=P must be retransmitted byte-identically");
    let resent = protocol::journal_append_from(&service.outbox.append_message().expect("resend"))
        .expect("resend parses")
        .2;
    assert_eq!(canonical_bytes_hashes(&resent), retained_hashes);
    let progress = match service.pump() {
        Pump::Acked(progress) => progress,
        other => panic!("readback did not ACK: {other:?}"),
    };
    assert_eq!(progress.durable_prefix, 100);
    assert_eq!(progress.released_events, 10, "exactly the 91..=100 bytes are released");
    let released_tail = service.last_released.clone();
    assert_eq!(released_tail, service.produced[90..100].to_vec());
    assert_eq!(canonical_bytes_hashes(&released_tail), retained_hashes);
    assert_eq!(service.outbox.pending_bytes(), 0);
    assert_eq!(service.outbox.released_events_total(), 100);
    assert_eq!(service.pending_events, 0);
    assert!(!service.credit_blocked);
    assert_eq!(count_events(&pg_config, &stream_id), 100);
    assert_eq!(stored_sequences(&pg_config, &stream_id), (1..=100).collect::<Vec<_>>());
    let watermarks = stored_watermarks(&pg_config, &stream_id);
    assert_eq!(watermarks[0].1, 100);
    assert_eq!(watermarks[0].2, service.event_at(100).event_id.hex());
    eprintln!(
        "PASS REV03: rows={} watermark={:?} released_tail_bytes={}",
        count_events(&pg_config, &stream_id),
        watermarks,
        released_tail.iter().map(|event| canonical_bytes(event).len()).sum::<usize>()
    );

    clean_stream(&pg_config, &stream_id);
    drop(journal);
    let _ = std::fs::remove_dir_all(&dir);
}

// -----------------------------------------------------------------------------------
// I03.5 — capacity/lag: the bound limits NEW risk only; existing obligation facts and
// already-retained raw copies are never truncated.
// -----------------------------------------------------------------------------------

#[test]
fn i03_capacity_lag_limits_new_risk_but_keeps_existing_obligation_facts() {
    let _serial = serial_pg();
    let Some(pg_config) = pg_config() else {
        eprintln!("SKIP i03_capacity...: MYRMEON_TEST_PG_PORT not set");
        return;
    };
    if !ensure_pg(&pg_config) {
        eprintln!("SKIP i03_capacity...: disposable PG not reachable");
        return;
    }
    eprintln!("LIVE_PG i03::capacity starting");
    let dir = temp_dir("capacity");
    let stream_id = format!("domain:r1i03-capacity-{}", unique_tag("stream"));
    clean_stream(&pg_config, &stream_id);
    let journal = JournalProcess::start(&dir.join("journal"), &pg_config);
    let mut service = ServiceView::new(&stream_id, 1, Some(8));
    service.resume(0, Digest::ZERO);
    service.connect(&journal);
    // Six new-risk decisions consumed from the Core.
    service.produce(&events(&stream_id, 1, 1..=6)).unwrap();
    assert_eq!(service.outbox.remaining_capacity(), 2);
    assert!(!service.outbox.capacity_blocked());
    // The two remaining reserved slots carry REAL existing-obligation facts: a late partial
    // fill, a terminal, a cancel/release and a control STOP fact. They must be retained (the
    // capacity bound protects existing responsibility space), not dropped.
    service
        .produce(&typed_events(
            &stream_id,
            1,
            7..=8,
            &[DomainEventType::FillApplied, DomainEventType::OrderTerminal],
        ))
        .unwrap();
    assert_eq!(service.outbox.retained_prefixes(), (1..=8).collect::<Vec<_>>());
    assert!(service.outbox.capacity_blocked());
    assert!(service.credit_blocked, "capacity must block NEW risk admission");
    // A new-risk decision is refused atomically: P/retained copies are unchanged.
    let before = service.snapshot();
    let refused = service.produce(&events(&stream_id, 1, 9..=9));
    assert!(
        matches!(refused, Err(EconError::LimitExceeded { .. })),
        "new risk must be refused at the retained bound: {refused:?}"
    );
    assert_eq!(service.snapshot(), before);
    assert_eq!(service.outbox.produced_prefix(), 8);
    // A validated durable ACK releases the retained copies and frees capacity; only then is
    // a new-risk decision accepted and journalled.
    service.drain(8);
    assert_eq!(service.durable_prefix, 8);
    assert_eq!(service.outbox.pending_bytes(), 0);
    assert!(!service.credit_blocked);
    assert_eq!(service.outbox.remaining_capacity(), 8);
    service
        .produce(&typed_events(
            &stream_id,
            1,
            9..=9,
            &[DomainEventType::ReservationReleased],
        ))
        .unwrap();
    service.drain(8);
    assert_eq!(service.durable_prefix, 9);
    let identities = stored_identities(&pg_config, &stream_id);
    assert_eq!(identities.len(), 9);
    let mut connection = pg_connect(&pg_config);
    let type_rows = connection
        .simple_query(&format!(
            "SELECT event_type, COUNT(*) FROM myrmeon_journal.journal_events WHERE stream_id = {} GROUP BY event_type ORDER BY event_type",
            pg::quote_literal(&stream_id)
        ))
        .expect("read event types");
    let types: Vec<String> = type_rows
        .iter()
        .map(|row| {
            format!(
                "{}={}",
                row[0].clone().unwrap_or_default(),
                row[1].clone().unwrap_or_default()
            )
        })
        .collect();
    assert!(types.contains(&"FILL_APPLIED=1".to_string()), "late fill retained: {types:?}");
    assert!(types.contains(&"ORDER_TERMINAL=1".to_string()), "terminal retained: {types:?}");
    assert!(
        types.contains(&"RESERVATION_RELEASED=1".to_string()),
        "cancel/release retained: {types:?}"
    );
    eprintln!("PASS capacity/lag: event_types={:?}", types);

    clean_stream(&pg_config, &stream_id);
    drop(journal);
    let _ = std::fs::remove_dir_all(&dir);
}

// -----------------------------------------------------------------------------------
// I03.6 — multi-failure across runtime epochs: absolute economic sequence preserved,
// complete idempotent retransmission, no lost/duplicated PG row.
// -----------------------------------------------------------------------------------

#[test]
fn i03_multi_failure_cross_epoch_preserves_absolute_sequence_and_copies() {
    let _serial = serial_pg();
    let Some(pg_config) = pg_config() else {
        eprintln!("SKIP i03_multi_failure...: MYRMEON_TEST_PG_PORT not set");
        return;
    };
    if !ensure_pg(&pg_config) {
        eprintln!("SKIP i03_multi_failure...: disposable PG not reachable");
        return;
    }
    eprintln!("LIVE_PG i03::multi_failure starting");
    let dir = temp_dir("multi-failure");
    let stream_id = format!("domain:r1i03-multi-{}", unique_tag("stream"));
    clean_stream(&pg_config, &stream_id);
    let mut journal = JournalProcess::start(&dir.join("journal"), &pg_config);

    // Epoch 1: 1..=5 durable. Then commit 6..=8 but lose the ACK, and lose the Journal.
    let mut service = ServiceView::new(&stream_id, 1, None);
    service.resume(0, Digest::ZERO);
    service.connect(&journal);
    service.produce(&events(&stream_id, 1, 1..=5)).unwrap();
    service.drain(8);
    assert_eq!(service.durable_prefix, 5);
    let mut all = service.produced.clone();

    service
        .produce(&typed_events(
            &stream_id,
            1,
            6..=8,
            &[
                DomainEventType::OrderInstalled,
                DomainEventType::FillApplied,
                DomainEventType::OrderTerminal,
            ],
        ))
        .unwrap();
    let frame = service.outbox.append_message().expect("append");
    let Some(mut stream) = service.stream.take() else {
        panic!("session")
    };
    write_frame(&mut stream, &frame).expect("write append");
    let lost_ack = protocol::journal_ack_from(&read_frame(&mut stream).expect("ACK")).expect("ack");
    assert_eq!(lost_ack.durable_prefix, 8);
    drop(stream);
    journal.kill();
    service.transport_lost();
    assert_eq!(service.outbox.retained_prefixes(), vec![6, 7, 8]);

    // Journal restart reads the real PG D=8 and the identical tail is retransmitted.
    journal.restart();
    assert_eq!(service.connect(&journal), 3);
    service.drain(8);
    assert_eq!(service.durable_prefix, 8);
    all.extend(service.last_released.clone());

    // Service restart on runtime epoch 2: recovery reads the real PG absolute D=8. The old
    // service incarnation is detached first (the real Journal serves one session at a time).
    service.transport_lost();
    std::thread::sleep(Duration::from_millis(100));
    let (recovered_d, recovered_digest) = recovery_watermark(&pg_config, &stream_id);
    assert_eq!(recovered_d, 8);
    let mut epoch2 = ServiceView::new(&stream_id, 2, None);
    epoch2.resume(recovered_d, recovered_digest);
    epoch2.connect(&journal);
    epoch2
        .produce(&typed_events(
            &stream_id,
            2,
            9..=12,
            &[
                DomainEventType::DecisionAccepted,
                DomainEventType::OrderInstalled,
                DomainEventType::FillApplied,
                DomainEventType::OrderTerminal,
            ],
        ))
        .unwrap();
    epoch2.drain(8);
    assert_eq!(epoch2.durable_prefix, 12);
    all.extend(epoch2.produced.clone());

    // Crash again mid-commit: 13..=14 committed but the ACK is unknown, Journal dies.
    epoch2.produce(&events(&stream_id, 2, 13..=14)).unwrap();
    let frame = epoch2.outbox.append_message().expect("append");
    let Some(mut stream) = epoch2.stream.take() else {
        panic!("session")
    };
    write_frame(&mut stream, &frame).expect("write append");
    let lost_ack = protocol::journal_ack_from(&read_frame(&mut stream).expect("ACK")).expect("ack");
    assert_eq!(lost_ack.durable_prefix, 14);
    drop(stream);
    journal.kill();
    epoch2.transport_lost();
    assert_eq!(epoch2.outbox.retained_prefixes(), vec![13, 14]);
    journal.restart();
    assert_eq!(epoch2.connect(&journal), 2);
    epoch2.drain(8);
    assert_eq!(epoch2.durable_prefix, 14);
    all.extend(epoch2.last_released.clone());

    // A third failure after a legal ACK proves the absolute sequence keeps growing.
    epoch2.produce(&events(&stream_id, 2, 15..=16)).unwrap();
    epoch2.drain(8);
    assert_eq!(epoch2.durable_prefix, 16);
    all.extend(epoch2.last_released.clone());
    epoch2.transport_lost();
    journal.kill();
    journal.restart();
    let mut restarted = ServiceView::new(&stream_id, 2, None);
    let (recovered_d, recovered_digest) = recovery_watermark(&pg_config, &stream_id);
    assert_eq!(recovered_d, 16);
    restarted.resume(recovered_d, recovered_digest);
    let retransmit = restarted.connect(&journal);
    assert_eq!(retransmit, 0, "no unacknowledged tail after the legal ACK");

    // Final PG readback: absolute 1..=16 once, identity-preserving, watermarks per runtime
    // epoch remain absolute and monotone.
    assert_eq!(count_events(&pg_config, &stream_id), 16);
    assert_eq!(stored_sequences(&pg_config, &stream_id), (1..=16).collect::<Vec<_>>());
    let identities = stored_identities(&pg_config, &stream_id);
    let produced_by_sequence: BTreeMap<u64, &DomainEvent> =
        all.iter().map(|event| (event.sequence, event)).collect();
    for (sequence, event_id) in &identities {
        let expected = produced_by_sequence
            .get(sequence)
            .unwrap_or_else(|| panic!("no produced event for PG row {sequence}"));
        assert_eq!(
            event_id.as_str(),
            expected.event_id.hex().as_str(),
            "absolute sequence {sequence} must preserve its economic identity"
        );
    }
    let watermarks = stored_watermarks(&pg_config, &stream_id);
    assert_eq!(watermarks.len(), 2, "one absolute watermark per runtime epoch");
    assert_eq!(watermarks[0].0, 1);
    assert_eq!(watermarks[1].0, 2);
    assert_eq!(watermarks[1].1, 16);
    assert_eq!(max_durable(&pg_config, &stream_id), 16);
    let mut connection = pg_connect(&pg_config);
    let duplicates = connection
        .simple_query(&format!(
            "SELECT COUNT(*) FROM (SELECT epoch, sequence FROM myrmeon_journal.journal_events WHERE stream_id = {} GROUP BY epoch, sequence HAVING COUNT(*) > 1) d",
            pg::quote_literal(&stream_id)
        ))
        .expect("duplicate check");
    assert_eq!(duplicates[0][0].as_deref(), Some("0"), "no duplicate PG row");
    eprintln!(
        "PASS multi-failure cross-epoch: rows={} watermarks={:?} max_durable={}",
        count_events(&pg_config, &stream_id),
        watermarks,
        max_durable(&pg_config, &stream_id)
    );

    clean_stream(&pg_config, &stream_id);
    drop(journal);
    let _ = std::fs::remove_dir_all(&dir);
}

#[path = "../../myrmeon-core/tests/common/mod.rs"]
mod f01_fixture;

/// A committed FILL_APPLIED prefix must stand on its own if ORDER_TERMINAL is lost.
#[test]
fn f01_late_fill_survives_journal_restart_and_duplicate_delivery() {
    use myrmeon_core::core::EconomicCore;
    use myrmeon_core::event::{VenueReport, VenueReportKind};
    use myrmeon_core::fixed::Cash;
    use myrmeon_core::ids::Product;
    use myrmeon_platform::durable::DurableLog;
    use myrmeon_runtime::recovery::{restore, RecoveryConfig};
    use f01_fixture::{asset, fill_report, make_proposal};

    let Some(pg) = pg_config() else {
        eprintln!("SKIP f01_late_fill: requires MYRMEON_TEST_PG_PORT");
        return;
    };
    let _serial = serial_pg();
    let domain = unique_tag("f01");
    let stream = format!("domain:{domain}");
    let dir = temp_dir("f01");
    let mut f = f01_fixture::spot_core();
    let mut config = f01_fixture::config(Product::Spot, "BTCUSDT");
    config.descriptor.risk_domain = RiskDomainId::new(&domain).unwrap();
    f.core = EconomicCore::new(config, f.timeline.clone()).unwrap();
    let cash = |s: &str| Cash::parse(s).unwrap();
    f.core
        .install_balance(&asset("USDT"), cash("6000"))
        .unwrap();
    f.core
        .allocate(&f.strategy, &asset("USDT"), cash("6000"))
        .unwrap();
    f.core.install_balance(&asset("BTC"), cash("1")).unwrap();
    f.core
        .allocate_inventory(&f.strategy, &asset("BTC"), cash("1"), cash("100"))
        .unwrap();
    let opening = f.core.to_state_json();
    let a = make_proposal(
        &f,
        &f.strategy,
        0,
        Side::Buy,
        "100",
        "1",
        Product::Spot,
        "BTCUSDT",
    );
    let a = f
        .core
        .admit(&a, &f.logical, &f.mono, None)
        .unwrap()
        .order_refs[0]
        .clone();
    let late = fill_report(
        &f,
        &a,
        VenueReportKind::Filled,
        "1",
        "100",
        "0.1",
        "late",
        "BTCUSDT",
    );
    let cancel = |report: &VenueReport| VenueReport {
        kind: VenueReportKind::Canceled,
        qty: Qty::ZERO,
        fee: Cash::ZERO,
        native_trade_id: None,
        ..report.clone()
    };
    f.core
        .apply_report(&cancel(&late), &f.logical, &f.mono)
        .unwrap();
    let b = make_proposal(
        &f,
        &f.strategy,
        1,
        Side::Buy,
        "100",
        "59",
        Product::Spot,
        "BTCUSDT",
    );
    let b = f
        .core
        .admit(&b, &f.logical, &f.mono, None)
        .unwrap()
        .order_refs[0]
        .clone();
    f.core.apply_report(&late, &f.logical, &f.mono).unwrap();
    let mut batch = f.core.drain_events();
    let terminal = batch.pop().unwrap();
    assert_eq!(terminal.event_type, DomainEventType::OrderTerminal);
    assert_eq!(
        batch.last().unwrap().event_type,
        DomainEventType::FillApplied
    );

    let tape = dir.join("venue-tape.jsonl");
    let trade = Json::object()
        .set("client_order_id", Json::str(&late.client_order_id))
        .set("venue_order_id", Json::str(&late.venue_order_id))
        .set("native_trade_id", Json::str("late"))
        .set("side", Json::str("BUY"))
        .set("qty", Json::str("1"))
        .set("price", Json::str("100"))
        .set("fee", Json::str("0.1"))
        .set("at_ns", Json::int(1000));
    DurableLog::open(&tape)
        .unwrap()
        .append(&trade, true)
        .unwrap();
    let mut journal = JournalProcess::start(&dir.join("journal"), &pg);
    let mut writer = ServiceView::new(&stream, 1, None);
    writer.connect(&journal);
    writer.produce(&batch).unwrap();
    writer.drain(5);
    assert_eq!(writer.durable_prefix, batch.last().unwrap().sequence);
    journal.restart();
    writer.transport_lost();
    writer.connect(&journal);
    let recovery = RecoveryConfig {
        pg: pg.clone(),
        stream_id: stream.clone(),
        replay_through_epoch: Some(1),
        venue_tape: Some(tape),
        timeline: f.timeline.as_str().into(),
        boot_file: dir.join("recovery-boot"),
        max_events: 100,
    };
    let mut rebuilt = EconomicCore::from_state_json(&opening).unwrap();
    let cut = restore(&recovery, &mut rebuilt).unwrap();
    assert_eq!(cut.durable_prefix, writer.durable_prefix);
    assert!(!cut.restore_complete);
    assert!(rebuilt.settlement_blocked(&f.strategy));
    let book = rebuilt.ledger().strategy(&f.strategy).unwrap();
    assert_eq!(
        book.assets.balance(&asset("USDT")).settlement_due,
        cash("6")
    );
    assert_eq!(book.assets.balance(&asset("USDT")).reserved, cash("5905.9"));
    assert_eq!(
        book.assets.balance(&asset("USDT")).total().unwrap(),
        cash("5899.9")
    );
    assert_eq!(book.assets.balance(&asset("BTC")).free, cash("2"));
    assert_eq!(book.fees_paid, cash("0.1"));
    assert_eq!(book.lot_qty(&asset("BTC")).unwrap(), cash("2"));
    assert_eq!(rebuilt.metrics().fills, 1);
    let at_cut = rebuilt.semantic_digest();
    rebuilt.apply_report(&late, &f.logical, &f.mono).unwrap();
    assert!(rebuilt.drain_events().is_empty());
    assert_eq!(rebuilt.semantic_digest(), at_cut);
    println!("PG stream={stream} D={} digest={} due=6 reserved=5905.9 net_quote=5899.9 BTC=2 fees=0.1 fills=1",
        cut.durable_prefix, cut.durable_digest.hex());

    let b_report = fill_report(
        &f,
        &b,
        VenueReportKind::Canceled,
        "0",
        "100",
        "0",
        "b",
        "BTCUSDT",
    );
    f.core
        .apply_report(&cancel(&b_report), &f.logical, &f.mono)
        .unwrap();
    let mut tail = vec![terminal];
    tail.extend(f.core.drain_events());
    writer.produce(&tail).unwrap();
    writer.drain(5);
    let mut final_core = EconomicCore::from_state_json(&opening).unwrap();
    let final_cut = restore(&recovery, &mut final_core).unwrap();
    assert!(final_cut.restore_complete, "{:?}", final_cut.diagnostics);
    assert_eq!(final_cut.durable_prefix, f.core.seq());
    assert_eq!(final_cut.durable_digest, f.core.last_event_id().unwrap());
    // Replay reproduces the old durable writer exactly. restore then deliberately
    // adopts the next writer epoch, which is included in the full semantic digest.
    assert_eq!(f.core.stream_epoch(), 1);
    assert_eq!(final_cut.replay.semantic_digest, f.core.semantic_digest());
    assert_eq!(final_core.stream_epoch(), 2);
    let mut expected_recovered = EconomicCore::from_state_json(&f.core.to_state_json()).unwrap();
    expected_recovered.set_stream_epoch(2);
    assert_eq!(final_core.semantic_snapshot(), expected_recovered.semantic_snapshot());
    assert_ne!(final_core.semantic_digest(), f.core.semantic_digest());
    assert_eq!(count_events(&pg, &stream), f.core.seq());
    assert!(!final_core.settlement_blocked(&f.strategy));
    let quote = final_core
        .ledger()
        .strategy(&f.strategy)
        .unwrap()
        .assets
        .balance(&asset("USDT"));
    assert_eq!(
        (quote.free, quote.reserved, quote.settlement_due),
        (cash("5899.9"), Cash::ZERO, Cash::ZERO)
    );
    let digest = final_core.semantic_digest();
    final_core.apply_report(&late, &f.logical, &f.mono).unwrap();
    assert_eq!(digest, final_core.semantic_digest());
    println!(
        "PG D={} digest={} free_quote=5899.9 due=0 reserved=0 recovered_semantic_digest={}",
        final_cut.durable_prefix,
        final_cut.durable_digest.hex(),
        digest.hex()
    );
    let mut excessive = late.clone();
    excessive.native_trade_id = Some("late-excess".into());
    assert!(f.core.apply_report(&excessive, &f.logical, &f.mono).is_err());
    let pending = f.core.drain_events();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].payload.get("report"), Some(&excessive.to_json()));
    writer.produce(&pending).unwrap();
    writer.drain(5);
    journal.restart();
    let mut reopened = EconomicCore::from_state_json(&opening).unwrap();
    let unresolved = restore(&recovery, &mut reopened).unwrap();
    assert_eq!(unresolved.durable_prefix, pending[0].sequence);
    assert!(!unresolved.restore_complete);
    assert!(reopened.settlement_blocked(&f.strategy));
    assert_eq!(reopened.metrics().fills, 1);
    assert_eq!(reopened.ledger(), final_core.ledger());
    assert_eq!(f.core.stream_epoch(), 1);
    assert_eq!(unresolved.replay.semantic_digest, f.core.semantic_digest());
    assert_eq!(reopened.stream_epoch(), 2);
    let mut expected_pending = EconomicCore::from_state_json(&f.core.to_state_json()).unwrap();
    expected_pending.set_stream_epoch(2);
    assert_eq!(reopened.semantic_snapshot(), expected_pending.semantic_snapshot());
    assert_ne!(reopened.semantic_digest(), f.core.semantic_digest());
    excessive.provenance = "query after restart".into();
    assert!(reopened.apply_report(&excessive, &f.logical, &f.mono).is_err());
    assert!(reopened.drain_events().is_empty());
    println!("PG pending D={} fill_count=1 assets_unchanged=true duplicate_events=0",
        unresolved.durable_prefix);
}

#[test]
fn f05_controlled_perp_wire_enforces_reduction_after_reconnect() {
    use myrmeon_core::event::{ApprovedOrderRef, VenueReportKind};
    use myrmeon_core::fixed::Cash;
    use myrmeon_core::ids::{ClientOrderId, Product};
    use myrmeon_core::perp::PerpOrderOptions;
    use f01_fixture::{asset, make_proposal};

    let dir = temp_dir("f05-venue");
    let venue = VenueProcess::start_with_product(&dir, "PERP");
    let connect = |venue: &VenueProcess| {
        let (tx, rx) = mpsc::channel();
        let adapter = VenueAdapter::connect(
            &VenueAdapterConfig::new(
                venue.addr.clone(),
                venue.token.clone(),
                venue.boot.clone(),
                "f05-writer",
            ),
            Box::new(move |event| tx.send(event).is_ok()),
        )
        .unwrap();
        assert!(adapter.perp_reduce_ioc);
        (adapter, rx)
    };
    let (adapter, rx) = connect(&venue);
    let mut f = f01_fixture::perp_core();
    f.core
        .allocate(&f.strategy, &asset("USDT"), Cash::parse("10000").unwrap())
        .unwrap();
    let mut a = make_proposal(
        &f,
        &f.strategy,
        0,
        Side::Buy,
        "101",
        "1",
        Product::Perpetual,
        "BTCUSDT-PERP",
    );
    let opening = f
        .core
        .admit(&a, &f.logical, &f.mono, None)
        .unwrap()
        .order_refs[0]
        .clone();
    let send = |adapter: &VenueAdapter,
                rx: &mpsc::Receiver<VenueAdapterEvent>,
                order: &ApprovedOrderRef,
                seq: u64| {
        let level = |price: &str| Level {
            price: Price::parse(price).unwrap(),
            qty: Qty::parse("10").unwrap(),
        };
        adapter
            .publish_market(
                seq,
                &[level("99")],
                &[level("100")],
                Some(Price::parse("100").unwrap()),
            )
            .unwrap();
        let wire = protocol::approved_venue_order(order, "controlled-attempt");
        adapter
            .transport()
            .send_order(&wire, &mut |write| write())
            .unwrap();
        match rx.recv_timeout(Duration::from_secs(4)).unwrap() {
            VenueAdapterEvent::Reports(r) => r,
            other => panic!("unexpected venue response {other:?}"),
        }
    };
    let apply = |f: &mut f01_fixture::Fixture, reports: &[myrmeon_core::event::VenueReport]| {
        for report in reports {
            // Use this test account's actual scope in the fixture below.
            f.core.apply_report(report, &f.logical, &f.mono).unwrap();
        }
    };
    let reports = send(&adapter, &rx, &opening, 1);
    assert!(reports
        .iter()
        .any(|r| !r.qty.is_zero() && r.native_trade_id.is_some()));
    apply(&mut f, &reports);
    a = make_proposal(
        &f,
        &f.strategy,
        1,
        Side::Sell,
        "99",
        "0.6",
        Product::Perpetual,
        "BTCUSDT-PERP",
    );
    let reduce = f
        .core
        .admit_perp(
            &a,
            &f.logical,
            &f.mono,
            None,
            &[PerpOrderOptions::reduce_only()],
        )
        .unwrap()
        .order_refs[0]
        .clone();
    assert!(reduce.perp_options.reduce_only);
    let reports = send(&adapter, &rx, &reduce, 2);
    apply(&mut f, &reports);
    drop(adapter);
    // Exercise the independent venue's own guard, even if an inconsistent reference
    // were delivered. This message is sent only to the loopback test process.
    drop(venue);
    std::fs::remove_file(dir.join("venue-ready.json")).unwrap();
    let venue = VenueProcess::start_with_product(&dir, "PERP");
    let (adapter, rx) = connect(&venue);
    let mut over = reduce.clone();
    over.client_order_id = ClientOrderId::new("f05-wire", 3).unwrap();
    let refused = send(&adapter, &rx, &over, 3);
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0].kind, VenueReportKind::Rejected);
    assert_eq!(refused[0].provenance, "venue:position-constraint");
    let tape = myrmeon_runtime::recovery::read_venue_tape(&venue.tape_path).unwrap();
    assert_eq!(tape.len(), 2);
    assert!(tape.iter().all(|t| t.fee_asset == Some(asset("USDT"))));
    let observed = myrmeon_core::core::ObservedVenueState {
        trades: tape,
        open_client_order_ids: vec![],
    };
    assert!(
        f.core
            .reconcile(&observed, &f.logical, &f.mono)
            .unwrap()
            .can_send
    );
    assert_eq!(
        f.core.perp().signed_qty(&f.strategy, &opening.instrument),
        Cash::parse("0.4").unwrap()
    );
    println!(
        "loopback PERP: opened 1, reduced 0.6, rejected next 0.6, tape=2, reconciled position=0.4"
    );
}
