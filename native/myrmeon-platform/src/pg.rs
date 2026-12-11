//! PostgreSQL client for the candidate's durable economic journal.
//!
//! The previous revision carried a hand-written PostgreSQL v3 frontend/backend wire
//! client together with its own SCRAM-SHA-256 / MD5 / base64 implementation. That code
//! is replaced by the mature `postgres` crate (v0.19): connection establishment, message
//! framing, authentication (SCRAM-SHA-256 is implemented by `postgres-protocol` on top
//! of the vetted `sha2`, `hmac`, `pbkdf2` and `md-5` crates), prepared/typed errors and
//! transaction state are owned by the crate. This module keeps only the small
//! string-oriented query surface used by the independent Journal, so the Journal's
//! P/R/D, resend and per-epoch semantics are unchanged.
//!
//! Deliberately no TLS feature: the candidate talks only to a loopback/private test
//! PostgreSQL, so `NoTls` keeps the dependency set minimal (no OpenSSL/ring).
//! Use the already locked tokio-postgres driver on a per-connection current-thread
//! runtime. The public interface stays synchronous for the independent Journal and
//! Recovery. A client deadline expires the actual connection, not a detached query
//! waiter. A lost response is NOT evidence of rollback.

use postgres::{NoTls, SimpleQueryMessage, SimpleQueryRow};
use tokio::runtime::{Builder, Runtime};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_postgres::Client;
use std::collections::BTreeMap;
use std::time::Duration;
use futures_core::Stream;

#[derive(Debug)]
pub enum PgError {
    Io(std::io::Error),
    Protocol(String),
    Auth(String),
    Server {
        code: String,
        message: String,
        detail: String,
    },
    Driver(String),
    DeadlineExceeded {
        phase: &'static str,
        timeout_ms: u64,
    },
    /// One `simple_query`/`execute` response exceeded its row or byte budget. The
    /// in-flight response was abandoned and the connection retired. If the statement
    /// wrote, its outcome is UNKNOWN — it must not be treated as a rollback.
    ResultBudgetExceeded {
        rule: &'static str,
        limit: u64,
        observed: u64,
    },
}

impl std::fmt::Display for PgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PgError::Io(e) => write!(f, "pg io: {e}"),
            PgError::Protocol(m) => write!(f, "pg protocol: {m}"),
            PgError::Auth(m) => write!(f, "pg auth: {m}"),
            PgError::Server {
                code,
                message,
                detail,
            } => write!(f, "pg server {code}: {message} ({detail})"),
            PgError::Driver(m) => write!(f, "pg driver: {m}"),
            PgError::DeadlineExceeded { phase, timeout_ms } =>
                write!(f, "pg client {phase} deadline exceeded ({timeout_ms} ms); outcome unknown, connection retired"),
            PgError::ResultBudgetExceeded {
                rule,
                limit,
                observed,
            } => write!(
                f,
                "pg simple_query result {rule} budget exceeded (limit {limit}, observed {observed}); in-flight response abandoned, connection retired; a write outcome is UNKNOWN, not a rollback"
            ),
        }
    }
}

/// Fail-closed row/byte budget for one `simple_query`/`execute` response.
///
/// The PostgreSQL simple-query protocol delivers a whole response; this client drains the
/// driver stream itself (`simple_query_raw`) and stops as soon as a limit would be crossed,
/// so the driver never materializes an unbounded `Vec` first. Exceeding a budget abandons
/// the in-flight response and retires the connection: a write whose response was in flight
/// is then UNKNOWN (never interpreted as a rollback).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryBudget {
    pub max_rows: usize,
    pub max_bytes: usize,
}

impl QueryBudget {
    pub const fn new(max_rows: usize, max_bytes: usize) -> QueryBudget {
        QueryBudget {
            max_rows,
            max_bytes,
        }
    }

    /// Scalar/health lookups (watermark row, current settings, ping).
    pub const SMALL: QueryBudget = QueryBudget::new(256, 1 << 20);

    /// One authoritative-history page on the 07/exception path: the existing 1024-row page
    /// with a bounded byte ceiling per page.
    pub const RECOVERY_PAGE: QueryBudget = QueryBudget::new(1_025, 32 << 20);

    /// Conservative default applied to every ordinary `simple_query`/`execute`: generous
    /// enough that existing small queries are unchanged, small enough that a pathological
    /// result fails closed instead of exhausting memory.
    pub const DEFAULT: QueryBudget = QueryBudget::new(1_048_576, 128 << 20);

    fn validate(self) -> Result<()> {
        if self.max_rows == 0 || self.max_bytes == 0 {
            return Err(PgError::Protocol(
                "query result budget must have positive row and byte limits".into(),
            ));
        }
        Ok(())
    }
}

/// Exact upper bound on the materialized bytes of one simple-query row: every cell text
/// (plus an 8-byte length/ownership allowance) and a fixed per-row allowance. This is used
/// only for the fail-closed budget, never as a semantic value.
fn simple_row_bytes_upper_bound(row: &SimpleQueryRow) -> usize {
    let mut bytes = 32usize;
    for index in 0..row.len() {
        bytes = bytes.saturating_add(row.get(index).map_or(1, str::len) + 8);
    }
    bytes
}

impl std::error::Error for PgError {}

impl From<std::io::Error> for PgError {
    fn from(value: std::io::Error) -> Self {
        PgError::Io(value)
    }
}

pub type Result<T> = std::result::Result<T, PgError>;

/// Map a `postgres` error onto the candidate's stable `PgError` surface. Server errors
/// keep the SQLSTATE code/message/detail so the Journal's error log stays readable.
fn map_error(error: postgres::Error) -> PgError {
    if let Some(db_error) = error.as_db_error() {
        PgError::Server {
            code: db_error.code().code().to_string(),
            message: db_error.message().to_string(),
            detail: db_error.detail().unwrap_or_default().to_string(),
        }
    } else {
        PgError::Driver(error.to_string())
    }
}

/// The previous hand-written client refused embedded NUL bytes before touching the wire
/// protocol; keep that guard so a malformed generated statement cannot truncate SQL.
fn check_sql(sql: &str) -> Result<()> {
    if sql.as_bytes().contains(&0) {
        return Err(PgError::Protocol("NUL byte in SQL".into()));
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct PgConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub database: String,
    pub application_name: String,
    pub connect_timeout_ms: u64,
}

impl PgConfig {
    pub fn loopback(port: u16, user: &str, password: &str, database: &str) -> PgConfig {
        PgConfig {
            host: "127.0.0.1".into(),
            port,
            user: user.into(),
            password: password.into(),
            database: database.into(),
            application_name: "myrmeon-c-journal".into(),
            connect_timeout_ms: 5_000,
        }
    }
}

/// Existing connect_timeout_ms still bounds server statements. A separate whole
/// simple-query response budget is derived from it: twice that value, at least 1s.
/// This allows ordinary statement_timeout errors to arrive before a client timeout.
/// No new config field; this is a deliberate, documented bound on a complete batch.
fn response_budget_ms(statement_ms: u64) -> u64 {
    statement_ms.max(1).saturating_mul(2).max(1_000)
}

pub struct PgConnection {
    client: Option<Client>,
    driver: Option<JoinHandle<std::result::Result<(), tokio_postgres::Error>>>,
    runtime: Runtime,
    response_timeout_ms: u64,
    result_budget: QueryBudget,
    pub parameters: BTreeMap<String, String>,
    pub backend_pid: i32,
}

impl PgConnection {
    pub fn connect(config: &PgConfig) -> Result<PgConnection> {
        if config.host.is_empty() {
            return Err(PgError::Protocol("empty PostgreSQL host".into()));
        }
        let mut pg_config = tokio_postgres::Config::new();
        pg_config
            .host(&config.host)
            .port(config.port)
            .user(&config.user)
            .password(config.password.clone())
            .dbname(&config.database)
            .application_name(&config.application_name)
            .connect_timeout(Duration::from_millis(config.connect_timeout_ms.max(1)));
        let connect_ms = config.connect_timeout_ms.max(1);
        let runtime = Builder::new_current_thread().enable_all().build()?;
        // Include authentication/startup, not just TCP connect. The timeout is
        // created inside this runtime, with the timer driver enabled.
        let result = runtime.block_on(async {
            timeout(Duration::from_millis(connect_ms), pg_config.connect(NoTls)).await
        });
        let (client, wire) = match result {
            Ok(Ok(pair)) => pair,
            Ok(Err(error)) => {
                // A timed-out OS DNS lookup can be a spawn_blocking task. Do not
                // join that uncancellable OS call here. No PG driver was installed.
                runtime.shutdown_background();
                return Err(map_error(error));
            }
            Err(_) => {
                runtime.shutdown_background();
                return Err(PgError::DeadlineExceeded { phase: "connect", timeout_ms: connect_ms });
            }
        };
        let driver = runtime.spawn(wire);
        let mut connection = PgConnection {
            client: Some(client),
            driver: Some(driver),
            runtime,
            response_timeout_ms: response_budget_ms(connect_ms),
            result_budget: QueryBudget::DEFAULT,
            parameters: BTreeMap::new(),
            backend_pid: 0,
        };
        connection.refresh_parameters()?;
        connection.set_query_timeout(Duration::from_millis(connect_ms))?;
        Ok(connection)
    }

    fn refresh_parameters(&mut self) -> Result<()> {
        let rows = self.simple_query(
            "SELECT current_setting('server_version'), current_setting('server_encoding'), pg_backend_pid()",
        )?;
        if let Some(row) = rows.first() {
            if let Some(Some(version)) = row.first() {
                self.parameters
                    .insert("server_version".into(), version.clone());
            }
            if let Some(Some(encoding)) = row.get(1) {
                self.parameters
                    .insert("server_encoding".into(), encoding.clone());
            }
            if let Some(pid) = row
                .get(2)
                .and_then(|value| value.as_ref())
                .and_then(|value| value.parse::<i32>().ok())
            {
                self.backend_pid = pid;
            }
        }
        Ok(())
    }

    /// Bound every subsequent statement server-side (`statement_timeout`, in ms).
    pub fn set_query_timeout(&mut self, timeout: Duration) -> Result<()> {
        let millis = timeout.as_millis().clamp(1, u32::MAX as u128);
        self.simple_query(&format!("SET statement_timeout = {millis}"))?;
        // Raising the server-side timeout must not leave a shorter response
        // budget. Lowering it does not shorten an established transport budget.
        self.response_timeout_ms = self.response_timeout_ms.max(response_budget_ms(millis as u64));
        Ok(())
    }

    fn retire(&mut self) {
        // The Connection future owns the real TCP socket. Drop the request handle,
        // abort its driver, and await task termination on the owning runtime. This
        // is asynchronous I/O cancellation, not a blocked OS send/read or detached
        // thread. Do not issue another SQL statement (including ROLLBACK) here: an
        // abandoned in-flight response has an UNKNOWN outcome, not a known rollback.
        self.client.take();
        if let Some(driver) = self.driver.take() {
            driver.abort();
            let _ = self.runtime.block_on(driver);
        }
    }

    /// Current fail-closed response budget for ordinary `simple_query`/`execute` calls.
    pub fn result_budget(&self) -> QueryBudget {
        self.result_budget
    }

    /// Replace the fail-closed default response budget (e.g. a caller with known small
    /// results tightens it, or the 07 loader sets one page's explicit bound).
    pub fn set_result_budget(&mut self, budget: QueryBudget) -> Result<()> {
        budget.validate()?;
        self.result_budget = budget;
        Ok(())
    }

    /// Execute one or more statements and materialize the response while enforcing `budget`
    /// row by row. Returns the same text rows as `simple_query`; exceeding the budget
    /// abandons the response and retires the connection.
    fn run_simple_query(&mut self, sql: &str, budget: QueryBudget) -> Result<Vec<SimpleQueryMessage>> {
        check_sql(sql)?;
        budget.validate()?;
        let client = self.client.as_ref().ok_or_else(|| PgError::Driver("PG connection retired; reconnect required".into()))?;
        let timeout_ms = self.response_timeout_ms;
        let result = self.runtime.block_on(async {
            let drain = async {
                let stream = client.simple_query_raw(sql).await.map_err(map_error)?;
                let mut stream = std::pin::pin!(stream);
                let mut messages: Vec<SimpleQueryMessage> = Vec::new();
                let mut rows = 0usize;
                let mut bytes = 0usize;
                let mut pending_error: Option<PgError> = None;
                let mut discarded = 0usize;
                loop {
                    let message = std::future::poll_fn(|context| stream.as_mut().poll_next(context)).await;
                    match message {
                        None => break,
                        Some(Ok(SimpleQueryMessage::Row(row))) => {
                            if pending_error.is_some() {
                                // Resynchronize after a server error without materializing
                                // anything; the response ends with ReadyForQuery.
                                discarded = discarded.saturating_add(1);
                                if discarded > 8_192 {
                                    return Err(PgError::Protocol(
                                        "server kept sending rows after an error response".into(),
                                    ));
                                }
                                continue;
                            }
                            rows = rows.saturating_add(1);
                            bytes = bytes.saturating_add(simple_row_bytes_upper_bound(&row));
                            if rows > budget.max_rows {
                                return Err(PgError::ResultBudgetExceeded {
                                    rule: "rows",
                                    limit: budget.max_rows as u64,
                                    observed: rows as u64,
                                });
                            }
                            if bytes > budget.max_bytes {
                                return Err(PgError::ResultBudgetExceeded {
                                    rule: "bytes",
                                    limit: budget.max_bytes as u64,
                                    observed: bytes as u64,
                                });
                            }
                            messages.push(SimpleQueryMessage::Row(row));
                        }
                        Some(Ok(message)) => {
                            if pending_error.is_none() {
                                messages.push(message);
                            }
                        }
                        Some(Err(error)) => {
                            // A server SQLSTATE error ends this statement but the protocol
                            // still delivers ReadyForQuery, so the existing "normal SQLSTATE
                            // error does not retire the connection" contract is preserved by
                            // draining to resynchronize. Anything else is a transport/protocol
                            // failure: the socket cannot be reused and the caller retires it.
                            let mapped = map_error(error);
                            let fatal = !matches!(mapped, PgError::Server { .. });
                            if pending_error.is_none() {
                                pending_error = Some(mapped);
                            }
                            if fatal {
                                return Err(pending_error.take().expect("pending error"));
                            }
                        }
                    }
                }
                match pending_error {
                    Some(error) => Err(error),
                    None => Ok(messages),
                }
            };
            timeout(Duration::from_millis(timeout_ms), drain).await
        });
        match result {
            Ok(Ok(messages)) => Ok(messages),
            Ok(Err(error)) => {
                // Ordinary SQLSTATE errors keep the established transaction/rollback path.
                // Transport, protocol and budget failures retire the socket; a budget abort
                // is an UNKNOWN outcome for any write in that response, never a rollback.
                if !matches!(&error, PgError::Server { .. }) {
                    self.retire();
                }
                Err(error)
            }
            Err(_) => {
                self.retire();
                Err(PgError::DeadlineExceeded { phase: "response", timeout_ms })
            }
        }
    }

    fn rows(messages: Vec<SimpleQueryMessage>) -> Vec<Vec<Option<String>>> {
        let mut rows = Vec::new();
        for message in messages {
            if let SimpleQueryMessage::Row(row) = message {
                let mut values = Vec::with_capacity(row.len());
                for index in 0..row.len() {
                    values.push(row.get(index).map(str::to_string));
                }
                rows.push(values);
            }
        }
        rows
    }

    /// Execute one or more statements with the simple query protocol. Every returned row
    /// is rendered in PostgreSQL's text format, matching the Journal's existing use.
    /// The response is materialized only up to the connection's fail-closed result budget.
    pub fn simple_query(&mut self, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
        let budget = self.result_budget;
        self.run_simple_query(sql, budget).map(Self::rows)
    }

    /// Bounded variant for affected 07/exception lookup paths: the caller states the exact
    /// row/byte ceiling for this response (e.g. one 1024-row history page).
    pub fn simple_query_bounded(&mut self, sql: &str, budget: QueryBudget) -> Result<Vec<Vec<Option<String>>>> {
        self.run_simple_query(sql, budget).map(Self::rows)
    }

    /// Execute a statement and return the affected row count when the server reports one.
    pub fn execute(&mut self, sql: &str) -> Result<u64> {
        let budget = self.result_budget;
        let messages = self.run_simple_query(sql, budget)?;
        for message in messages.into_iter().rev() {
            if let SimpleQueryMessage::CommandComplete(affected) = message {
                return Ok(affected);
            }
        }
        Ok(0)
    }

    /// Bounded variant of [`PgConnection::execute`].
    pub fn execute_bounded(&mut self, sql: &str, budget: QueryBudget) -> Result<u64> {
        let messages = self.run_simple_query(sql, budget)?;
        for message in messages.into_iter().rev() {
            if let SimpleQueryMessage::CommandComplete(affected) = message {
                return Ok(affected);
            }
        }
        Ok(0)
    }

    pub fn ping(&mut self) -> Result<()> {
        let budget = self.result_budget;
        self.run_simple_query("SELECT 1", budget)?;
        Ok(())
    }
}

impl Drop for PgConnection {
    fn drop(&mut self) {
        self.retire();
    }
}

/// Quote a string literal for standard_conforming_strings=on servers.
pub fn quote_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Quote an identifier (table/column name).
pub fn quote_ident(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_quoting_is_safe() {
        assert_eq!(quote_literal("a'b"), "'a''b'");
        assert_eq!(quote_ident("x\"y"), "\"x\"\"y\"");
    }

    #[test]
    fn nul_byte_is_rejected_before_reaching_the_server() {
        // The old hand-written client refused embedded NUL bytes; keep that guard.
        assert!(check_sql("SELECT 1").is_ok());
        assert!(matches!(check_sql("SELECT 1\0"), Err(PgError::Protocol(_))));
    }

    /// A server that is not listening must surface as a clean, bounded error: recovery
    /// relies on this to keep the durable prefix unchanged when PostgreSQL is down.
    #[test]
    fn unreachable_server_is_a_clean_error() {
        let config = PgConfig {
            host: "127.0.0.1".into(),
            port: 1,
            user: "nobody".into(),
            password: "nothing".into(),
            database: "none".into(),
            application_name: "myrmeon-c-pg-test".into(),
            connect_timeout_ms: 500,
        };
        let error = match PgConnection::connect(&config) {
            Ok(_) => panic!("unexpected connection to port 1"),
            Err(error) => error,
        };
        assert!(!error.to_string().is_empty());
    }

    #[test]
    fn startup_blackhole_has_client_deadline() {
        use std::net::TcpListener;
        use std::sync::mpsc;
        use std::time::Instant;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (release, wait) = mpsc::channel();
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let limit = Instant::now() + Duration::from_secs(5);
            let _socket = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < limit =>
                        std::thread::sleep(Duration::from_millis(5)),
                    Err(_) => return false,
                }
            };
            // TCP is established but startup/authentication gets no response.
            // The fixture does not close until the client has returned; its
            // longer watchdog bounds a failing regression rather than making it pass.
            wait.recv_timeout(Duration::from_secs(5)).is_ok()
        });
        let mut config = PgConfig::loopback(port, "unused", "unused", "unused");
        config.connect_timeout_ms = 250;
        let start = Instant::now();
        let result = PgConnection::connect(&config);
        let elapsed = start.elapsed();
        let _ = release.send(());
        assert!(server.join().unwrap(), "fixture closed before client deadline");
        assert!(matches!(result, Err(PgError::DeadlineExceeded { phase: "connect", timeout_ms: 250 })));
        assert!(elapsed >= Duration::from_millis(200) && elapsed < Duration::from_secs(3), "startup deadline elapsed={elapsed:?}");
    }

    /// Live round-trip against a real PostgreSQL, enabled only when the test environment
    /// provides one (`MYRMEON_TEST_PG_PORT`). Uses its own isolated schema and never touches
    /// the candidate `myrmeon_journal` schema.
    #[test]
    fn live_server_roundtrip_when_configured() {
        let Ok(port_text) = std::env::var("MYRMEON_TEST_PG_PORT") else {
            eprintln!("SKIP live_server_roundtrip_when_configured: MYRMEON_TEST_PG_PORT not set");
            return;
        };
        let port = port_text.parse::<u16>().expect("MYRMEON_TEST_PG_PORT");
        eprintln!("LIVE_PG pg::live_server_roundtrip_when_configured starting");
        let user = std::env::var("MYRMEON_TEST_PG_USER").unwrap_or_else(|_| "myrmeon_c".into());
        let password =
            std::env::var("MYRMEON_TEST_PG_PASSWORD").unwrap_or_else(|_| "myrmeon_c_test_pw".into());
        let database =
            std::env::var("MYRMEON_TEST_PG_DATABASE").unwrap_or_else(|_| "myrmeon_c_test".into());
        let config = PgConfig {
            host: std::env::var("MYRMEON_TEST_PG_HOST").unwrap_or_else(|_| "127.0.0.1".into()),
            port,
            user,
            password,
            database,
            application_name: "myrmeon-c-pg-live-test".into(),
            connect_timeout_ms: 5_000,
        };
        let mut connection = PgConnection::connect(&config).expect("live pg connect");
        assert!(connection.backend_pid > 0, "authenticated SCRAM session");
        assert!(!connection.parameters.is_empty());
        let schema = format!("myrmeon_pgtest_{}", std::process::id());
        connection
            .simple_query(&format!(
                "DROP SCHEMA IF EXISTS {} CASCADE; CREATE SCHEMA {};",
                quote_ident(&schema),
                quote_ident(&schema)
            ))
            .expect("create isolated schema");
        connection
            .simple_query(&format!(
                "CREATE TABLE {}.t (id bigint PRIMARY KEY, payload text NOT NULL);",
                quote_ident(&schema)
            ))
            .expect("create table");
        let affected = connection
            .execute(&format!(
                "INSERT INTO {}.t (id, payload) VALUES (1, {}), (2, {});",
                quote_ident(&schema),
                quote_literal("a"),
                quote_literal("b")
            ))
            .expect("insert");
        assert_eq!(affected, 2);
        let rows = connection
            .simple_query(&format!(
                "SELECT id, payload FROM {}.t ORDER BY id;",
                quote_ident(&schema)
            ))
            .expect("select");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][0].as_deref(), Some("1"));
        assert_eq!(rows[1][1].as_deref(), Some("b"));
        // Server errors keep SQLSTATE so the Journal can log them precisely.
        match connection.simple_query("SELECT * FROM myrmeon_pgtest_no_such_table;") {
            Err(PgError::Server { code, .. }) => assert_eq!(code, "42P01"),
            other => panic!("expected SQLSTATE server error, got {other:?}"),
        }
        connection
            .simple_query(&format!("DROP SCHEMA {} CASCADE", quote_ident(&schema)))
            .expect("drop isolated schema");
        connection.ping().expect("connection still healthy");
        // A normal server-side timeout remains an ordinary SQLSTATE error, not
        // an unknown transport outcome. The connection must remain usable.
        connection.set_query_timeout(Duration::from_millis(150)).unwrap();
        match connection.simple_query("SELECT pg_sleep(0.5)") {
            Err(PgError::Server { code, .. }) => assert_eq!(code, "57014"),
            other => panic!("expected server statement timeout, got {other:?}"),
        }
        connection.ping().expect("SQLSTATE timeout must not retire a healthy driver");
    }

    // ---------------------------------------------------------------------------------
    // T15 PG capacity evidence (real isolated PostgreSQL; gated by MYRMEON_TEST_PG_PORT)
    // ---------------------------------------------------------------------------------

    use std::time::Instant;

    /// Serialize the live capacity measurements so RSS deltas are not polluted by another
    /// live test running in parallel in the same test binary.
    static LIVE_PG_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn pg_capacity_serial() -> std::sync::MutexGuard<'static, ()> {
        LIVE_PG_SERIAL
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn live_connection() -> Option<PgConnection> {
        let Ok(port_text) = std::env::var("MYRMEON_TEST_PG_PORT") else {
            eprintln!("SKIP live PG capacity: MYRMEON_TEST_PG_PORT not set");
            return None;
        };
        let config = PgConfig {
            host: std::env::var("MYRMEON_TEST_PG_HOST").unwrap_or_else(|_| "127.0.0.1".into()),
            port: port_text.parse().expect("MYRMEON_TEST_PG_PORT"),
            user: std::env::var("MYRMEON_TEST_PG_USER").unwrap_or_else(|_| "myrmeon_c".into()),
            password: std::env::var("MYRMEON_TEST_PG_PASSWORD").unwrap_or_else(|_| "myrmeon_c_test_pw".into()),
            database: std::env::var("MYRMEON_TEST_PG_DATABASE").unwrap_or_else(|_| "myrmeon_c_test".into()),
            application_name: "myrmeon-c-pg-t15-capacity".into(),
            connect_timeout_ms: 5_000,
        };
        Some(PgConnection::connect(&config).expect("live isolated pg connect"))
    }

    fn unique_schema(label: &str) -> String {
        format!("myrmeon_pgtest_t15_{}_{}", std::process::id(), label)
    }

    fn create_capacity_fixture(connection: &mut PgConnection, schema: &str) -> String {
        let table = format!("{}.journal_events", quote_ident(schema));
        connection
            .simple_query(&format!(
                "DROP SCHEMA IF EXISTS {} CASCADE; CREATE SCHEMA {}; \
                 CREATE TABLE {table} (stream_id text NOT NULL, epoch integer NOT NULL, sequence bigint NOT NULL, payload text NOT NULL, \
                 PRIMARY KEY (stream_id, epoch, sequence));",
                quote_ident(schema),
                quote_ident(schema)
            ))
            .expect("create isolated composite-PK fixture");
        table
    }

    /// Current/peak working set of this test process (Windows only; None elsewhere).
    #[cfg(windows)]
    fn process_memory_bytes() -> Option<(u64, u64)> {
        #[repr(C)]
        #[derive(Default)]
        struct ProcessMemoryCounters {
            cb: u32,
            page_fault_count: u32,
            peak_working_set_size: usize,
            working_set_size: usize,
            quota_peak_paged_pool_usage: usize,
            quota_paged_pool_usage: usize,
            quota_peak_non_paged_pool_usage: usize,
            quota_non_paged_pool_usage: usize,
            pagefile_usage: usize,
            peak_pagefile_usage: usize,
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentProcess() -> isize;
            fn K32GetProcessMemoryInfo(
                process: isize,
                counters: *mut ProcessMemoryCounters,
                cb: u32,
            ) -> i32;
        }
        let mut counters = ProcessMemoryCounters {
            cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
            ..Default::default()
        };
        // SAFETY: the counter struct matches PROCESS_MEMORY_COUNTERS and `cb` is its size.
        let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
        (ok != 0).then_some((counters.working_set_size as u64, counters.peak_working_set_size as u64))
    }

    #[cfg(not(windows))]
    fn process_memory_bytes() -> Option<(u64, u64)> {
        None
    }

    #[test]
    fn query_budget_validation_and_unknown_semantics_are_explicit() {
        assert!(QueryBudget::new(1, 1).validate().is_ok());
        assert!(matches!(QueryBudget::new(0, 1).validate(), Err(PgError::Protocol(_))));
        assert!(matches!(QueryBudget::new(1, 0).validate(), Err(PgError::Protocol(_))));
        // The default ceiling is generous for existing small queries but materially bounded.
        assert!(QueryBudget::DEFAULT.max_rows >= QueryBudget::RECOVERY_PAGE.max_rows);
        assert!(QueryBudget::DEFAULT.max_bytes >= QueryBudget::RECOVERY_PAGE.max_bytes);
        assert!(QueryBudget::RECOVERY_PAGE.max_rows >= 1_025);
        // A budget abort is a distinct fail-closed error, never a SQLSTATE/rollback claim.
        let error = PgError::ResultBudgetExceeded {
            rule: "rows",
            limit: 100,
            observed: 101,
        };
        assert!(!matches!(error, PgError::Server { .. }));
        let text = error.to_string();
        assert!(text.contains("UNKNOWN"), "{text}");
        assert!(text.contains("not a rollback"), "{text}");
        assert!(text.contains("connection retired"), "{text}");
    }

    #[test]
    fn live_result_budget_retires_connection_and_is_not_a_rollback() {
        let _serial = pg_capacity_serial();
        let Some(mut connection) = live_connection() else { return };
        let schema = unique_schema("budget");
        let table = create_capacity_fixture(&mut connection, &schema);
        connection
            .execute(&format!(
                "INSERT INTO {table} SELECT 'stream:budget', 1, g, repeat('x', 120) FROM generate_series(1, 400) AS g;"
            ))
            .expect("insert committed rows");
        // The generous default budget leaves the ordinary 400-row query unchanged.
        let rows = connection
            .simple_query(&format!("SELECT stream_id, epoch, sequence, payload FROM {table} ORDER BY sequence"))
            .expect("default budget keeps small queries unchanged");
        assert_eq!(rows.len(), 400);
        // A tight explicit budget fails closed while the response is streaming.
        let error = connection
            .simple_query_bounded(
                &format!("SELECT stream_id, epoch, sequence, payload FROM {table} ORDER BY sequence"),
                QueryBudget::new(100, 1 << 20),
            )
            .expect_err("row budget must abort the oversized response");
        match error {
            PgError::ResultBudgetExceeded { rule, limit, observed } => {
                assert_eq!(rule, "rows");
                assert_eq!(limit, 100);
                assert_eq!(observed, 101, "the crossing row is observed, not materialized");
            }
            other => panic!("expected result budget error, got {other:?}"),
        }
        // The abandoned response retires the connection; no SQL (and no ROLLBACK) is issued.
        assert!(matches!(connection.ping(), Err(PgError::Driver(_))), "connection must be retired");
        drop(connection);
        // Retire is not a rollback: the earlier autocommit INSERT is still committed.
        let mut verify = live_connection().expect("reconnect");
        let count = verify
            .simple_query(&format!("SELECT count(*) FROM {table}"))
            .expect("verify committed rows");
        assert_eq!(count[0][0].as_deref(), Some("400"));
        verify
            .simple_query(&format!("DROP SCHEMA {} CASCADE", quote_ident(&schema)))
            .expect("drop isolated schema");
    }

    #[test]
    fn live_large_healthy_batch_reports_rows_bytes_and_rss() {
        let _serial = pg_capacity_serial();
        let Some(mut connection) = live_connection() else { return };
        let schema = unique_schema("healthy");
        let table = create_capacity_fixture(&mut connection, &schema);
        connection
            .execute(&format!(
                "INSERT INTO {table} SELECT 'stream:healthy', 1, g, repeat('y', 160) FROM generate_series(1, 20000) AS g;"
            ))
            .expect("insert healthy batch");
        let (rss_before, peak_before) = process_memory_bytes().unwrap_or((0, 0));
        let start = Instant::now();
        let rows = connection
            .simple_query_bounded(
                &format!("SELECT sequence, payload FROM {table} WHERE stream_id = 'stream:healthy' ORDER BY sequence"),
                QueryBudget::new(25_000, 64 << 20),
            )
            .expect("healthy batch within budget");
        let elapsed = start.elapsed();
        let (rss_after, peak_after) = process_memory_bytes().unwrap_or((0, 0));
        assert_eq!(rows.len(), 20_000);
        let bytes: usize = rows
            .iter()
            .map(|row| row.iter().map(|value| value.as_deref().map_or(0, str::len) + 8).sum::<usize>() + 32)
            .sum();
        assert!(bytes > 3_000_000, "bytes={bytes}");
        assert_eq!(rows[0][1].as_deref().map(str::len), Some(160));
        eprintln!(
            "PG_T15_HEALTHY rows={} bytes={} elapsed_ms={} rss_before={} rss_after={} rss_delta={} peak_before={} peak_after={}",
            rows.len(),
            bytes,
            elapsed.as_millis(),
            rss_before,
            rss_after,
            rss_after.saturating_sub(rss_before),
            peak_before,
            peak_after
        );
        // Materialization is bounded by the result itself, not a multiple of it.
        assert!(
            rss_after.saturating_sub(rss_before) < (bytes as u64).saturating_mul(4) + (64 << 20),
            "RSS must stay proportional to the bounded result"
        );
        connection
            .simple_query(&format!("DROP SCHEMA {} CASCADE", quote_ident(&schema)))
            .expect("drop isolated schema");
    }

    #[test]
    fn live_over_budget_result_aborts_with_bounded_rss_and_retires() {
        let _serial = pg_capacity_serial();
        let Some(mut connection) = live_connection() else { return };
        let schema = unique_schema("overbudget");
        let table = create_capacity_fixture(&mut connection, &schema);
        connection
            .execute(&format!(
                "INSERT INTO {table} SELECT 'stream:over', 1, g, repeat('z', 160) FROM generate_series(1, 20000) AS g;"
            ))
            .expect("insert oversized batch");
        let (rss_before, peak_before) = process_memory_bytes().unwrap_or((0, 0));
        let error = connection
            .simple_query_bounded(
                &format!("SELECT sequence, payload FROM {table} WHERE stream_id = 'stream:over' ORDER BY sequence"),
                QueryBudget::new(1_000, 8 << 20),
            )
            .expect_err("over-budget response must abort");
        let (rss_after, peak_after) = process_memory_bytes().unwrap_or((0, 0));
        let (rule, limit, observed) = match error {
            PgError::ResultBudgetExceeded { rule, limit, observed } => (rule, limit, observed),
            other => panic!("expected result budget error, got {other:?}"),
        };
        assert!(matches!(rule, "rows" | "bytes"));
        assert!(observed > limit, "observed={observed} limit={limit}");
        eprintln!(
            "PG_T15_OVER_BUDGET rule={rule} limit={limit} observed={observed} rss_before={rss_before} rss_after={rss_after} rss_delta={} peak_before={peak_before} peak_after={peak_after}",
            rss_after.saturating_sub(rss_before)
        );
        // The abort happens near the configured budget, not after the full 20k-row result.
        assert!(
            rss_after.saturating_sub(rss_before) < (128u64 << 20),
            "budget abort RSS bound"
        );
        assert!(matches!(connection.ping(), Err(PgError::Driver(_))), "overrun retires the connection");
        let mut verify = live_connection().expect("reconnect after overrun retire");
        verify
            .simple_query(&format!("DROP SCHEMA {} CASCADE", quote_ident(&schema)))
            .expect("drop isolated schema");
    }

    #[test]
    fn task15_live_byte_budget_and_client_deadline_retire() {
        let _serial = pg_capacity_serial();
        let Some(mut oversized) = live_connection() else { return };
        let error = oversized.simple_query_bounded(
            "SELECT repeat('z', 4096) FROM generate_series(1, 100)",
            QueryBudget::new(100, 2048),
        ).expect_err("a single oversized row must trigger the byte limit");
        assert!(matches!(error, PgError::ResultBudgetExceeded {
            rule: "bytes", limit: 2048, observed: 4136,
        }), "{error:?}");
        assert!(matches!(oversized.ping(), Err(PgError::Driver(_))));

        let mut slow = live_connection().expect("reconnect after byte cap");
        slow.set_query_timeout(Duration::from_secs(8)).unwrap();
        // Force the client watchdog to fire first so this verifies driver cancellation
        // independently of PostgreSQL's server-side statement timeout.
        slow.response_timeout_ms = 100;
        let start = Instant::now();
        let error = slow.simple_query_bounded("SELECT pg_sleep(5)", QueryBudget::SMALL)
            .expect_err("client response deadline must retire a stalled connection");
        let elapsed = start.elapsed();
        assert!(matches!(error, PgError::DeadlineExceeded { phase: "response", timeout_ms: 100 }), "{error:?}");
        assert!(elapsed < Duration::from_secs(2), "deadline took {elapsed:?}");
        assert!(matches!(slow.ping(), Err(PgError::Driver(_))));
        live_connection().expect("fresh connection").ping().unwrap();
        eprintln!("PG_T15_BYTES limit=2048 observed=4136 retired=true; PG_T15_CLIENT_DEADLINE configured_ms=100 observed_ms={} retired=true",
            elapsed.as_millis());
    }

    #[test]
    fn live_multi_epoch_composite_pk_explain_and_no_extra_index() {
        let _serial = pg_capacity_serial();
        let Some(mut connection) = live_connection() else { return };
        let schema = unique_schema("explain");
        let table = create_capacity_fixture(&mut connection, &schema);
        connection
            .execute(&format!(
                "INSERT INTO {table} SELECT 'stream:epoch', e, g, repeat('p', 80) \
                 FROM generate_series(1, 3) AS e, generate_series(1, 500) AS g;"
            ))
            .expect("insert multi-epoch fixture");
        // Real 07/exception-page shape: one epoch boundary, ordered by the composite key.
        let page = connection
            .simple_query_bounded(
                &format!(
                    "SELECT sequence, payload FROM {table} \
                     WHERE stream_id = 'stream:epoch' AND epoch = 2 AND sequence >= 1 AND sequence <= 500 ORDER BY sequence"
                ),
                QueryBudget::RECOVERY_PAGE,
            )
            .expect("recovery-page budget");
        assert_eq!(page.len(), 500);
        let page_bytes: usize = page
            .iter()
            .map(|row| row.iter().map(|value| value.as_deref().map_or(0, str::len) + 8).sum::<usize>() + 32)
            .sum();
        let epochs = connection
            .simple_query(&format!(
                "SELECT epoch, count(*), sum(length(payload)) FROM {table} GROUP BY epoch ORDER BY epoch"
            ))
            .expect("multi-epoch aggregate");
        assert_eq!(epochs.len(), 3);
        for (index, row) in epochs.iter().enumerate() {
            assert_eq!(row[0].as_deref(), Some((index + 1).to_string().as_str()));
            assert_eq!(row[1].as_deref(), Some("500"));
        }
        let plan_rows = connection
            .simple_query(&format!(
                "EXPLAIN (COSTS OFF) SELECT sequence FROM {table} \
                 WHERE stream_id = 'stream:epoch' AND epoch = 2 AND sequence >= 1 AND sequence <= 500 ORDER BY sequence"
            ))
            .expect("explain page query");
        let plan = plan_rows
            .iter()
            .map(|row| row.iter().flatten().cloned().collect::<Vec<_>>().join(" "))
            .collect::<Vec<_>>()
            .join(" | ");
        eprintln!("PG_T15_EXPLAIN plan={plan}");
        assert!(plan.contains("Index"), "composite PK must serve the page query: {plan}");
        assert!(!plan.contains("Seq Scan"), "page lookup must not scan the stream: {plan}");
        // No index without evidence: exactly the existing composite primary key is present.
        let indexes = connection
            .simple_query(&format!(
                "SELECT indexname FROM pg_indexes WHERE schemaname = {} AND tablename = 'journal_events'",
                quote_literal(&schema)
            ))
            .expect("index inventory");
        eprintln!("PG_T15_INDEXES indexes={indexes:?}");
        assert_eq!(indexes.len(), 1, "existing composite PK retained, no evidence-backed new index");
        assert!(
            indexes[0][0].as_deref().is_some_and(|name| name.contains("pkey")),
            "the retained index must be the composite primary key: {indexes:?}"
        );
        eprintln!(
            "PG_T15_PAGE rows={} bytes={} epochs=3",
            page.len(),
            page_bytes
        );
        connection
            .simple_query(&format!("DROP SCHEMA {} CASCADE", quote_ident(&schema)))
            .expect("drop isolated schema");
    }
}
