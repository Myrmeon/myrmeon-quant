//! R04 evidence: recovery approval is verified against the trusted approval store
//! (scope/tag, mode, risk domain, stream, expiry, one-shot use) and durably consumed
//! before the lane may reopen. "Non-empty approval_ref" is explicitly not sufficient.
//!
//! Service-integration tests for task-7; artifacts live under `CARGO_TARGET_DIR`.

use myrmeon_core::ids::{Mode, ScopeId};
use myrmeon_core::json::Json;
use myrmeon_runtime::service::{
    verify_and_consume_approval, ApprovalFailure, APPROVAL_STORE_SCHEMA,
};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const DOMAIN: &str = "service-approval-risk-test";
const SCOPE: &str = "sim-BTCUSDT";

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

fn approval_entry(approval_ref: &str) -> Json {
    Json::object()
        .set("approval_ref", Json::str(approval_ref))
        .set("scope", Json::str(SCOPE))
        .set("mode", Json::str("PAPER"))
        .set("risk_domain", Json::str(DOMAIN))
        .set("stream_id", Json::str(format!("domain:{DOMAIN}")))
        .set("expires_at_ns", Json::int(4_000_000_000_000_000_000))
        .set("max_uses", Json::int(1))
        .set("used", Json::int(0))
        .set("issued_by", Json::str("evidence-fixture"))
        .set("note", Json::str("trusted local approval store"))
}

fn write_store(path: &Path, approvals: Vec<Json>) {
    let store = Json::object()
        .set("schema", Json::str(APPROVAL_STORE_SCHEMA))
        .set("approvals", Json::array(approvals));
    myrmeon_runtime::jsonutil::save_durable(path, &store).expect("write approval store");
}

fn verify(store_path: &Path, approval_ref: &str, mode: Mode) -> Result<Json, ApprovalFailure> {
    verify_and_consume_approval(
        store_path,
        approval_ref,
        &ScopeId::new(SCOPE).unwrap(),
        mode,
        DOMAIN,
        &format!("domain:{DOMAIN}"),
        "recover-command-1",
        1_700_000_000_000_000_000,
    )
}

#[test]
fn valid_approval_is_consumed_durably_and_cannot_be_replayed() {
    let dir = temp_dir("approval-valid");
    let store = dir.join("approvals.json");
    write_store(&store, vec![approval_entry("op-approval-1")]);
    let consumed = verify(&store, "op-approval-1", Mode::Paper).expect("trusted approval accepted");
    assert_eq!(
        consumed.str_field("approval_ref").unwrap(),
        "op-approval-1"
    );
    assert_eq!(consumed.str_field("scope").unwrap(), SCOPE);
    assert_eq!(consumed.str_field("stream_id").unwrap(), format!("domain:{DOMAIN}"));
    assert_eq!(consumed.int_field("used").unwrap(), 1);
    // The durable store now records the consumption (read back from disk, not memory).
    let stored = myrmeon_runtime::jsonutil::load(&store).expect("store readable");
    let approvals = stored.get("approvals").and_then(Json::as_array).unwrap();
    assert_eq!(approvals[0].int_field("used").unwrap(), 1);
    assert_eq!(
        approvals[0].str_field("consumed_by_command").unwrap(),
        "recover-command-1"
    );
    // A replayed approval cannot reopen the lane a second time.
    assert_eq!(
        verify(&store, "op-approval-1", Mode::Paper),
        Err(ApprovalFailure::AlreadyUsed)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unknown_approval_is_refused() {
    let dir = temp_dir("approval-unknown");
    let store = dir.join("approvals.json");
    write_store(&store, vec![approval_entry("op-approval-1")]);
    assert_eq!(
        verify(&store, "op-forged", Mode::Paper),
        Err(ApprovalFailure::Unknown)
    );
    assert_eq!(
        verify(&store, "  ", Mode::Paper),
        Err(ApprovalFailure::Unknown)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn expired_approval_is_refused() {
    let dir = temp_dir("approval-expired");
    let store = dir.join("approvals.json");
    let mut entry = approval_entry("op-expired");
    entry = entry.set("expires_at_ns", Json::int(1_000));
    write_store(&store, vec![entry]);
    assert_eq!(
        verify(&store, "op-expired", Mode::Paper),
        Err(ApprovalFailure::Expired)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn scope_mode_and_domain_bindings_are_enforced() {
    let dir = temp_dir("approval-bindings");
    let store = dir.join("approvals.json");
    let mut wrong_scope = approval_entry("op-wrong-scope");
    wrong_scope = wrong_scope.set("scope", Json::str("binance-spot-ETHUSDT"));
    let mut wrong_mode = approval_entry("op-wrong-mode");
    wrong_mode = wrong_mode.set("mode", Json::str("LIVE_CONTROLLED"));
    let mut wrong_domain = approval_entry("op-wrong-domain");
    wrong_domain = wrong_domain.set("risk_domain", Json::str("another-risk-domain"));
    let mut wrong_stream = approval_entry("op-wrong-stream");
    wrong_stream = wrong_stream.set("stream_id", Json::str("domain:another-risk-domain"));
    write_store(
        &store,
        vec![wrong_scope, wrong_mode, wrong_domain, wrong_stream],
    );
    assert_eq!(
        verify(&store, "op-wrong-scope", Mode::Paper),
        Err(ApprovalFailure::ScopeMismatch)
    );
    assert_eq!(
        verify(&store, "op-wrong-mode", Mode::Paper),
        Err(ApprovalFailure::ModeMismatch)
    );
    assert_eq!(
        verify(&store, "op-wrong-domain", Mode::Paper),
        Err(ApprovalFailure::DomainMismatch)
    );
    assert_eq!(
        verify(&store, "op-wrong-stream", Mode::Paper),
        Err(ApprovalFailure::DomainMismatch)
    );
    // The service mode is part of the binding even if the store entry says PAPER.
    assert_eq!(
        verify(&store, "op-wrong-scope", Mode::LiveControlled),
        Err(ApprovalFailure::ScopeMismatch)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn missing_or_malformed_approval_store_is_refused() {
    let dir = temp_dir("approval-store-invalid");
    let missing = dir.join("missing.json");
    assert_eq!(
        verify(&missing, "op-approval-1", Mode::Paper),
        Err(ApprovalFailure::StoreMissing)
    );
    let bad_schema = dir.join("bad-schema.json");
    myrmeon_runtime::jsonutil::save_durable(
        &bad_schema,
        &Json::object()
            .set("schema", Json::str("not-an-approval-store/1"))
            .set("approvals", Json::array(vec![])),
    )
    .unwrap();
    assert_eq!(
        verify(&bad_schema, "op-approval-1", Mode::Paper),
        Err(ApprovalFailure::StoreInvalid)
    );
    let no_scope = dir.join("no-scope.json");
    write_store(
        &no_scope,
        vec![Json::object()
            .set("approval_ref", Json::str("op-no-scope"))
            .set("used", Json::int(0))],
    );
    assert_eq!(
        verify(&no_scope, "op-no-scope", Mode::Paper),
        Err(ApprovalFailure::StoreInvalid)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn consumption_failure_is_named_and_never_reported_accepted() {
    let dir = temp_dir("approval-consume-failure");
    let store = dir.join("approvals.json");
    write_store(&store, vec![approval_entry("op-approval-1")]);
    // Windows refuses replacing a read-only target. Unix rename instead requires
    // write permission on the parent directory, irrespective of target file mode.
    // Pre-create the lock so the Unix fixture fails at durable replacement, after
    // successfully reading/validating the approval, rather than at lock creation.
    #[cfg(unix)]
    let protected_path = {
        std::fs::write(store.with_added_extension("lock"), b"").expect("existing approval lock");
        dir.clone()
    };
    #[cfg(not(unix))]
    let protected_path = store.clone();
    let original_permissions = std::fs::metadata(&protected_path).expect("metadata").permissions();
    let mut denied_permissions = original_permissions.clone();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        denied_permissions.set_mode(0o500);
    }
    #[cfg(not(unix))]
    denied_permissions.set_readonly(true);
    std::fs::set_permissions(&protected_path, denied_permissions).expect("deny durable replacement");
    let result = verify(&store, "op-approval-1", Mode::Paper);
    std::fs::set_permissions(&protected_path, original_permissions).expect("restore fixture permissions");
    assert_eq!(
        result,
        Err(ApprovalFailure::ConsumeFailed),
        "a failed durable consumption must be a named failure, never an accepted recovery"
    );
    // The store was not silently modified: used stays 0.
    let stored = myrmeon_runtime::jsonutil::load(&store).expect("store readable");
    let approvals = stored.get("approvals").and_then(Json::as_array).unwrap();
    assert_eq!(approvals[0].int_field("used").unwrap(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}
