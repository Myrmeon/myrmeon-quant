//! Redacted operational observations with an independent, append-only sink.
//! These records describe what the process observed and carry no account authority.
use crate::jsonutil;
use myrmeon_core::error::EconError;
use myrmeon_core::json::Json;
use std::fs::{self, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::thread::{self, JoinHandle};

static SERIAL: AtomicU64 = AtomicU64::new(0);
pub const SCHEMA: &str = "myrmeon-fault-observation/1";

#[derive(Clone)]
pub(crate) struct Context {
    path: PathBuf,
    mode: Json,
    scope: Json,
    run: Json,
}

fn identity(value: Option<&str>) -> Json {
    value
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 160
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_:.".contains(&b))
        })
        .map(Json::str)
        .unwrap_or(Json::Null)
}

impl Context {
    pub(crate) fn beside(
        path: &Path,
        mode: Option<&str>,
        scope: Option<&str>,
        run: Option<&str>,
    ) -> Self {
        Self {
            path: path.with_extension("faults.jsonl"),
            mode: identity(mode),
            scope: identity(scope),
            run: identity(run),
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn observe(
        &self,
        source: &'static str,
        kind: &'static str,
        phase: &'static str,
        reason: &str,
    ) -> Json {
        let observed = jsonutil::now_ns();
        let pid = std::process::id();
        let n = SERIAL.fetch_add(1, Ordering::Relaxed);
        Json::object()
            .set("schema", Json::str(SCHEMA))
            .set("event_id", Json::str(format!("{pid}-{observed}-{n}")))
            .set("observed_at_ns", Json::int(observed))
            .set("occurred_at_ns", Json::Null)
            .set("source", Json::str(source))
            .set("kind", Json::str(kind))
            .set("phase", Json::str(phase))
            .set("reason", Json::str(reason))
            .set("pid", Json::int(i64::from(pid)))
            .set("mode", self.mode.clone())
            .set("scope", self.scope.clone())
            .set("logical_run", self.run.clone())
            .set("last_progress", Json::Null)
            .set("order_disposition", Json::Null)
            .set("evidence", Json::Null)
    }

    pub(crate) fn persist(&self, event: &Json) {
        if append(self.path(), event).is_err() {
            notice_sink_failure();
        }
    }
}

pub(crate) fn notice_sink_failure() {
    eprintln!("MYRMEON_FAULT_LOG_WRITE_FAILED");
}

pub(crate) struct Observer {
    tx: Option<SyncSender<Json>>,
    worker: Option<JoinHandle<()>>,
    dropped: AtomicU64,
}

impl Observer {
    pub(crate) fn spawn(context: Context) -> Self {
        let (tx, rx) = mpsc::sync_channel(64);
        let worker = thread::spawn(move || {
            while let Ok(event) = rx.recv() {
                context.persist(&event);
            }
        });
        Self {
            tx: Some(tx),
            worker: Some(worker),
            dropped: AtomicU64::new(0),
        }
    }

    pub(crate) fn queue(&self, event: Json) {
        if self
            .tx
            .as_ref()
            .is_none_or(|tx| tx.try_send(event).is_err())
        {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        if self.dropped.load(Ordering::Relaxed) > 0 {
            notice_sink_failure();
        }
    }
}

pub(crate) fn append(path: &Path, event: &Json) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)?;
    file.lock()?;
    file.seek(SeekFrom::End(0))?;
    // Even a torn preceding line remains separate after the process restarts.
    let mut line = Vec::with_capacity(768);
    line.push(b'\n');
    line.extend(event.canonical_bytes());
    line.push(b'\n');
    file.write_all(&line)?;
    file.sync_data()
}

pub(crate) fn reason(error: &EconError) -> &'static str {
    match error {
        EconError::InvalidInput(text) if text.starts_with("CPU_") => "CPU_AFFINITY_STARTUP_FAILED",
        EconError::InvalidInput(text)
            if text.starts_with("reader connect:") || text.starts_with("connect service:") =>
        {
            "SERVICE_CONNECTION_FAILED"
        }
        EconError::InvalidInput(text)
            if text.starts_with("pg connect:")
                || text.starts_with("Journal stream PG connect:") =>
        {
            "PG_CONNECTION_FAILED"
        }
        EconError::InvalidInput(text) if text.starts_with("pg append transaction:") => {
            "PG_COMMIT_FAILED"
        }
        EconError::InvalidInput(text)
            if text.starts_with("worker handshake:") || text.starts_with("reader handshake:") =>
        {
            "SERVICE_AUTHENTICATION_FAILED"
        }
        EconError::InvalidInput(text) if text.starts_with("worker not installed:") => {
            "WORKER_INSTALL_REFUSED"
        }
        EconError::InvalidInput(text) if text.starts_with("bind ") => "LISTENER_BIND_FAILED",
        EconError::InvalidInput(text)
            if matches!(
                text.as_str(),
                "CREDENTIAL_ACCOUNT_UNAVAILABLE"
                    | "CREDENTIAL_ACCOUNT_MISMATCH"
                    | "CREDENTIAL_PRODUCT_MISMATCH"
                    | "CREDENTIAL_RECONCILIATION_MATERIAL_UNAVAILABLE"
                    | "NATIVE_VENUE_ACCOUNT_SCOPE_MISMATCH"
                    | "CREDENTIAL_REVISION_REVOKED"
                    | "CREDENTIAL_ACCOUNT_DIFFERENT_RECOVERY_OWNER"
                    | "UNSAFE_CREDENTIAL_DIRECTORY"
            ) =>
        {
            "CREDENTIAL_LOAD_OR_BINDING_REFUSED"
        }
        EconError::InvalidInput(text) if text == "PRIVATE_VENUE_REQUEST_NOT_AUTHORIZED" => {
            "PRIVATE_VENUE_REQUEST_NOT_AUTHORIZED"
        }
        EconError::Unsupported("PRIVATE_VENUE_REQUEST_NOT_AUTHORIZED") => {
            "PRIVATE_VENUE_REQUEST_NOT_AUTHORIZED"
        }
        EconError::InvalidJson(_) => "INVALID_JSON_OR_CONFIGURATION",
        EconError::Conflict { .. } | EconError::DuplicateConflict { .. } => "STATE_CONFLICT",
        EconError::ModeViolation { .. } => "MODE_SCOPE_MISMATCH",
        EconError::Unsupported(_) => "UNSUPPORTED_OPERATION",
        _ => "RUNTIME_FAILURE_UNCLASSIFIED",
    }
}

/// The program calls this only as it exits with an error. Component config
/// is the trusted source for the companion filename, never an error payload.
pub fn terminal(source: &'static str, config: &Path, error: &EconError) {
    let document = jsonutil::load(config).ok();
    let get = |name: &str| {
        document
            .as_ref()
            .and_then(|d| d.get(name))
            .and_then(Json::as_str)
    };
    let anchor = match source {
        "TRADING_SERVICE" => get("status_file"),
        "READER" | "JOURNAL" => get("ready_file"),
        "WORKER" => get("log_path"),
        _ => None,
    }
    .map(Path::new)
    .unwrap_or(config);
    let scope = document
        .as_ref()
        .and_then(|d| d.get("domain"))
        .and_then(|d| {
            Some(format!(
                "{}-{}",
                d.str_field("venue").ok()?,
                d.str_field("instrument").ok()?
            ))
        })
        .or_else(|| Some(format!("{}-{}", get("venue")?, get("instrument")?)));
    let context = Context::beside(
        anchor,
        get("mode"),
        scope.as_deref().or_else(|| get("scope")),
        get("logical_run"),
    );
    let event = context.observe(source, "PROCESS_FAILURE", "FAILED", reason(error));
    context.persist(&event);
}
