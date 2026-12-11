//! R04 evidence: the STOP durable revoke is a real durable confirmation, and a failed
//! persistence step is a named failure that leaves the in-memory gate closed.
//!
//! These are service-integration tests for `service.rs`/`jsonutil.rs` (task-7). They never
//! touch the shared `run/` state and write only under `CARGO_TARGET_DIR`.

use myrmeon_core::json::Json;
use myrmeon_runtime::jsonutil;
use myrmeon_runtime::service::{revoke_stop_durably, StopRevokeOutcome};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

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

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let dir = target_dir()
        .join("service-integration-tests")
        .join(format!("{}-{}-{}", std::process::id(), name, nanos));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn stop_record(scope: &str, command_id: &str) -> Json {
    Json::object()
        .set("schema", Json::str("myrmeon-stop-revoke/1"))
        .set("type", Json::str("STOP"))
        .set("scope", Json::str(scope))
        .set("reason", Json::str("operator stop"))
        .set("command_id", Json::str(command_id))
        .set("auth_generation", Json::int(1))
}

#[test]
fn durable_stop_revoke_is_durable_and_read_back_verified() {
    let dir = temp_dir("stop-durable");
    let stop_file = dir.join("state").join("stop.json");
    let record = stop_record("sim-BTCUSDT", "stop-1");
    match revoke_stop_durably(&stop_file, &record) {
        StopRevokeOutcome::Durable { durable_ns } => assert!(durable_ns >= 0),
        StopRevokeOutcome::MemoryOnly { failure } => {
            panic!("durable revoke must succeed on a writable path: {failure}")
        }
    }
    // The durable record is exactly the canonical record the service acknowledged.
    let text = std::fs::read_to_string(&stop_file).expect("stop record on disk");
    assert_eq!(text, record.canonical_string());
    let parsed = Json::parse(&text).expect("stop record parses");
    assert_eq!(parsed, record);
    // No temp file may survive a successful durable write.
    let leftovers: Vec<String> = std::fs::read_dir(stop_file.parent().unwrap())
        .expect("state dir")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .filter(|name| name.contains(".tmp-"))
        .collect();
    assert!(leftovers.is_empty(), "temporary durable files left: {leftovers:?}");
    // The durable removal is verified too, and is idempotent for a missing file.
    jsonutil::remove_durable(&stop_file).expect("durable remove");
    assert!(!stop_file.exists());
    jsonutil::remove_durable(&stop_file).expect("missing file removal is idempotent");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn durable_stop_revoke_names_failure_when_the_path_cannot_be_written() {
    let dir = temp_dir("stop-failure-directory");
    // A directory sits exactly where the durable STOP record must be created: the atomic
    // rename step cannot succeed, so the service must not claim a durable ACK.
    let stop_file = dir.join("stop.json");
    std::fs::create_dir_all(&stop_file).expect("blocking directory");
    let record = stop_record("sim-BTCUSDT", "stop-2");
    match revoke_stop_durably(&stop_file, &record) {
        StopRevokeOutcome::Durable { .. } => panic!("durable revoke must not succeed on a directory"),
        StopRevokeOutcome::MemoryOnly { failure } => {
            assert!(
                failure.starts_with("DURABLE_REVOKE_FAILED: "),
                "named durable failure expected, got {failure:?}"
            );
            assert!(
                failure.contains("durable write") || failure.contains("cannot"),
                "failure must name the persistence failure: {failure:?}"
            );
        }
    }
    // Nothing durable was published: the path is still the blocking directory and there is
    // no readable STOP record anywhere on it.
    assert!(stop_file.is_dir());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn durable_stop_revoke_names_failure_when_the_parent_is_not_a_directory() {
    let dir = temp_dir("stop-failure-parent");
    let parent_file = dir.join("blocked");
    std::fs::write(&parent_file, b"not a directory").expect("blocking file");
    let stop_file = parent_file.join("stop.json");
    let record = stop_record("sim-BTCUSDT", "stop-3");
    match revoke_stop_durably(&stop_file, &record) {
        StopRevokeOutcome::Durable { .. } => panic!("durable revoke must not succeed"),
        StopRevokeOutcome::MemoryOnly { failure } => {
            assert!(failure.starts_with("DURABLE_REVOKE_FAILED: "), "got {failure:?}");
        }
    }
    assert!(parent_file.is_file());
    let _ = std::fs::remove_dir_all(&dir);
}
