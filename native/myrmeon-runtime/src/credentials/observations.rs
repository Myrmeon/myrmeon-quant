//! Private, per-account snapshots of the last exchange read.
//!
//! These files hold only what a venue actually returned. They are not the economic
//! journal, do not drive sends and never replace a credential binding.
use crate::credentials::storage;
use myrmeon_core::json::Json;
use std::collections::BTreeMap;
use std::path::Path;
use zeroize::Zeroizing;

const SCHEMA: &str = "myrmeon-account-observations/1";
const FILE: &str = "observations.sec";

pub(super) fn now_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_nanos() as i64)
        .unwrap_or(0)
}

fn error(message: &str) -> myrmeon_core::error::EconError {
    myrmeon_core::error::EconError::InvalidInput(message.into())
}

fn read_document(path: &Path) -> myrmeon_core::error::Result<Json> {
    match storage::read(&path.join(FILE)) {
        Ok(bytes) => {
            let doc = Json::parse(std::str::from_utf8(&bytes).map_err(|_| error("INVALID_ACCOUNT_OBSERVATIONS"))?)?;
            if doc.str_field("schema") != Ok(SCHEMA) {
                return Err(error("INVALID_ACCOUNT_OBSERVATIONS"));
            }
            Ok(doc)
        }
        Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => Ok(Json::object()
            .set("schema", Json::str(SCHEMA))
            .set("accounts", Json::object())),
        Err(_) => Err(error("ACCOUNT_OBSERVATIONS_UNREADABLE")),
    }
}

fn write_document(path: &Path, doc: &Json) -> myrmeon_core::error::Result<()> {
    storage::private_directory(path, true).map_err(|_| error("UNSAFE_CREDENTIAL_DIRECTORY"))?;
    storage::replace(&path.join(FILE), Zeroizing::new(doc.canonical_bytes()))
        .map_err(|_| error("ACCOUNT_OBSERVATION_COMMIT_UNCONFIRMED"))
}

fn accounts(doc: &Json) -> BTreeMap<String, Json> {
    doc.get("accounts").and_then(Json::as_object).cloned().unwrap_or_default()
}

fn segments(record: &Json) -> BTreeMap<String, Json> {
    record.get("segments").and_then(Json::as_object).cloned().unwrap_or_default()
}

/// One segment is one venue answer: balances, positions, margin or collateral.
/// A failed attempt keeps the previous value and records the failure beside it.
pub fn record(
    path: &Path,
    account: &str,
    identity: &Json,
    revision: i64,
    comparison: &str,
    readings: Option<&Json>,
    failure: Option<&str>,
) -> myrmeon_core::error::Result<Json> {
    let doc = read_document(path)?;
    let mut rows = accounts(&doc);
    let previous = rows.get(account).cloned().unwrap_or_else(Json::object);
    let mut parts: BTreeMap<String, Json> = segments(&previous);
    let attempted = now_ns();
    let mut segment_errors: Vec<String> = Vec::new();
    if let Some(readings) = readings {
        let sections = readings.as_object().cloned().unwrap_or_default();
        for (name, value) in sections {
            // The venue reports each section independently: an UNAVAILABLE section
            // must not be stored as an observed value (and must not erase the last
            // successful one).
            let venue_status = value.get("status").and_then(Json::as_str);
            if venue_status == Some("OBSERVED") || venue_status.is_none() {
                parts.insert(name, Json::object()
                    .set("status", Json::str("OBSERVED"))
                    .set("value", value)
                    .set("observed_at_ns", Json::int(attempted))
                    .set("attempted_at_ns", Json::int(attempted)));
            } else {
                let reason = value.get("reason").and_then(Json::as_str).unwrap_or("UNAVAILABLE");
                // SPOT reports "positions" as an explanation, not a failure.
                if name != "positions" {
                    segment_errors.push(format!("{name}: {reason}"));
                }
                let previous = parts.get(&name).cloned().unwrap_or_else(Json::object);
                let mut next = Json::object()
                    .set("attempted_at_ns", Json::int(attempted))
                    .set("error", Json::str(reason))
                    .set("status", Json::str(if previous.get("value").is_some() { "STALE" } else { "FAILED" }));
                if let Some(value) = previous.get("value") {
                    next = next.set("value", value.clone());
                }
                if let Some(at) = previous.get("observed_at_ns") {
                    next = next.set("observed_at_ns", at.clone());
                }
                parts.insert(name, next);
            }
        }
        if parts.is_empty() {
            parts.insert("snapshot".into(), Json::object()
                .set("status", Json::str("OBSERVED"))
                .set("value", readings.clone())
                .set("observed_at_ns", Json::int(attempted))
                .set("attempted_at_ns", Json::int(attempted)));
        }
    }
    if let Some(reason) = failure {
        let mut updated: BTreeMap<String, Json> = BTreeMap::new();
        for (name, part) in parts {
            let kept = part.get("value").cloned();
            let mut next = Json::object()
                .set("attempted_at_ns", Json::int(attempted))
                .set("error", Json::str(reason))
                .set("status", Json::str(if kept.is_some() { "STALE" } else { "FAILED" }));
            if let Some(value) = kept {
                next = next.set("value", value);
                if let Some(at) = part.get("observed_at_ns") {
                    next = next.set("observed_at_ns", at.clone());
                }
            }
            updated.insert(name, next);
        }
        parts = updated;
    }
    let mut record = Json::object()
        .set("identity", identity.clone())
        .set("credential_revision", Json::int(revision))
        .set("identity_comparison", Json::str(comparison))
        .set("last_attempt_at_ns", Json::int(attempted))
        .set("segments", Json::Object(parts));
    if let Some(reason) = failure {
        record = record.set("last_error", Json::str(reason));
    } else if let Some(first) = segment_errors.first() {
        record = record.set("last_error", Json::str(first.clone()));
    }
    rows.insert(account.into(), record);
    let next = Json::object().set("schema", Json::str(SCHEMA))
        .set("accounts", Json::Object(rows));
    write_document(path, &next)?;
    Ok(next)
}

/// Read-only projection shared by the workbench, MCP and CLI.
pub fn view(path: &Path, account: Option<&str>) -> myrmeon_core::error::Result<Json> {
    let doc = read_document(path)?;
    match account {
        Some(id) => Ok(Json::object()
            .set("schema", Json::str(SCHEMA))
            .set("account", accounts(&doc).get(id).cloned().unwrap_or(Json::Null))),
        None => Ok(doc),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("obs-{}-{}", std::process::id(), now_ns()));
        // The production credential store correctly refuses an existing directory
        // readable by other Unix users. Construct a private fixture explicitly,
        // rather than relying on the test runner's umask being 0077.
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&path).unwrap();
        path
    }

    fn identity() -> Json { Json::object().set("data", Json::str("acct-1")) }

    #[test]
    fn success_then_failure_keeps_last_success_value() {
        let dir = temp();
        let readings = Json::object()
            .set("balance", Json::object().set("free", Json::str("100")))
            .set("positions", Json::array(vec![]));
        record(&dir, "primary", &identity(), 3, "MATCH", Some(&readings), None).unwrap();
        let failed = record(&dir, "primary", &identity(), 3, "MATCH", None, Some("NETWORK_TIMEOUT")).unwrap();
        let account = accounts(&failed).get("primary").cloned().unwrap();
        let balance = segments(&account).get("balance").cloned().unwrap();
        assert_eq!(balance.str_field("status").unwrap(), "STALE");
        assert_eq!(balance.str_field("error").unwrap(), "NETWORK_TIMEOUT");
        assert_eq!(balance.get("value").unwrap().str_field("free").unwrap(), "100");
        assert!(balance.get("observed_at_ns").is_some());
        assert_eq!(account.str_field("last_error").unwrap(), "NETWORK_TIMEOUT");
    }

    #[test]
    fn failure_without_a_previous_value_is_reported_not_invented() {
        let dir = temp();
        let failed = record(&dir, "primary", &identity(), 1, "UNOBSERVED", None, Some("UNAVAILABLE")).unwrap();
        let account = accounts(&failed).get("primary").cloned().unwrap();
        assert_eq!(account.str_field("last_error").unwrap(), "UNAVAILABLE");
        assert!(segments(&account).is_empty());
    }

    #[test]
    fn partial_success_updates_only_the_segments_present() {
        let dir = temp();
        record(&dir, "primary", &identity(), 2, "MATCH",
               Some(&Json::object().set("balance", Json::str("1")).set("positions", Json::array(vec![]))), None).unwrap();
        record(&dir, "primary", &identity(), 2, "MATCH",
               Some(&Json::object().set("balance", Json::str("2"))), None).unwrap();
        let doc = view(&dir, Some("primary")).unwrap();
        let account = doc.get("account").cloned().unwrap();
        let parts = segments(&account);
        assert_eq!(parts.get("balance").unwrap().get("value").unwrap().as_str(), Some("2"));
        assert!(parts.get("positions").is_some(), "untouched segment keeps its previous observation");
    }

    #[test]
    fn identity_mismatch_is_recorded_without_touching_other_accounts() {
        let dir = temp();
        record(&dir, "a", &identity(), 1, "MATCH", Some(&Json::object().set("balance", Json::str("1"))), None).unwrap();
        record(&dir, "b", &Json::object().set("data", Json::str("other")), 1, "MISMATCH",
               Some(&Json::object().set("balance", Json::str("9"))), None).unwrap();
        let doc = view(&dir, None).unwrap();
        let rows = accounts(&doc);
        let a = rows.get("a").cloned().unwrap();
        let b = rows.get("b").cloned().unwrap();
        assert_eq!(a.str_field("identity_comparison").unwrap(), "MATCH");
        assert_eq!(b.str_field("identity_comparison").unwrap(), "MISMATCH");
        assert_eq!(segments(&a).get("balance").unwrap().get("value").unwrap().as_str(), Some("1"));
    }
}
