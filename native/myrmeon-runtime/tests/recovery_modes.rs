//! Strategy private-state recovery-mode tests (task-12, directive sections 17-18/A03-A04).
//!
//! These prove the recovery driver distinguishes `EQUIVALENT_RESTORE` /
//! `APPROVED_REINITIALIZATION` / `UNRECOVERABLE` for strategy private state, verifies the
//! `CoreAcceptedDecisionCursor` correspondence, keeps warmup/init semantics, and reports the
//! four recovery proofs independently (economic state, sending authority, strategy state,
//! market-source continuity). No database and no processes are needed.

use myrmeon_core::ids::Digest;
use myrmeon_core::json::Json;
use myrmeon_core::strategy::WorkerState;
use myrmeon_runtime::recovery::{
    assemble_recovery_proofs, classify_strategy_state, CoreAcceptedDecisionCursor,
    CursorDisposition, ManifestIdentity, MarketSourceEvidence, PersistedStrategyState,
    ReconciliationOutcome, RecoveryOutcome, ReplayOutcome, SendingAuthorityEvidence,
    StrategyPrivateState, StrategyStateInput, StrategyStateMode, WarmupDisposition,
};

const STRATEGY: &str = "s1";
const SCHEMA: &str = "myrmeon-state/1";
const CORE_CURSOR: u64 = 7;

fn manifest_digest() -> Digest {
    Digest::of(b"installed-manifest-s1")
}

fn state_json(warmup: u64, cursor: u64) -> Json {
    Json::object()
        .set("schema", Json::str(SCHEMA))
        .set("ema_fast", Json::str("100.5"))
        .set("ema_slow", Json::str("99.25"))
        .set("samples", Json::int(warmup as i64))
        .set("last_apply_sequence", Json::int(cursor as i64))
        .set("last_source_generation", Json::int(1))
        .set("accepted_cursor", Json::int(cursor as i64))
}

fn envelope_state(
    strategy: &str,
    manifest: Option<Digest>,
    schema: &str,
    warmup: u64,
    cursor: u64,
) -> StrategyPrivateState {
    let raw = state_json(warmup, cursor).canonical_bytes();
    StrategyPrivateState {
        strategy_instance: strategy.to_string(),
        manifest_digest: manifest,
        state_schema: schema.to_string(),
        state_digest: Digest::of(&raw),
        warmup_samples: warmup,
        accepted_cursor: cursor,
        raw_state: raw,
    }
}

fn input<'a>(
    persisted: PersistedStrategyState,
    core_cursor: u64,
    approval: Option<&'a str>,
) -> StrategyStateInput {
    StrategyStateInput {
        strategy_instance: STRATEGY.to_string(),
        installed_manifest_digest: manifest_digest(),
        expected_state_schema: SCHEMA.to_string(),
        persisted,
        core_accepted_decision_cursor: CoreAcceptedDecisionCursor(core_cursor),
        approved_reinitialization: approval.map(str::to_string),
    }
}

fn equivalent_decision() -> myrmeon_runtime::recovery::StrategyStateDecision {
    let state = envelope_state(STRATEGY, Some(manifest_digest()), SCHEMA, 120, CORE_CURSOR);
    classify_strategy_state(&input(
        PersistedStrategyState::Present(state),
        CORE_CURSOR,
        None,
    ))
}

fn economic_outcome(complete: bool) -> RecoveryOutcome {
    RecoveryOutcome {
        restore_complete: complete,
        reason: if complete {
            "DURABLE_REPLAY_AND_VENUE_RECONCILIATION_COMPLETE".into()
        } else {
            "VENUE_RECONCILIATION_INCOMPLETE".into()
        },
        durable_prefix: 6,
        durable_digest: Digest::ZERO,
        replay: ReplayOutcome::default(),
        reconciliation: ReconciliationOutcome::default(),
        diagnostics: Json::object(),
    }
}

fn good_sending() -> SendingAuthorityEvidence {
    SendingAuthorityEvidence {
        previous_generation_revoked: true,
        durable_stop_checked: true,
        control_intact: true,
        unresolved_unknown_orders: 0,
    }
}

fn good_market() -> MarketSourceEvidence {
    MarketSourceEvidence {
        reader_session_proved: true,
        source_generation_continuous: true,
        gap: false,
    }
}

/// A byte-verified private state at the exact Core accepted decision cursor is the only
/// EQUIVALENT_RESTORE: warmup progress is preserved unchanged, the cursor corresponds, and
/// the envelope round-trips without reinterpreting the state.
#[test]
fn equivalent_restore_requires_manifest_and_cursor_correspondence() {
    let state = envelope_state(STRATEGY, Some(manifest_digest()), SCHEMA, 120, CORE_CURSOR);
    // Envelope round-trip is exact (digest chain verified).
    let parsed = StrategyPrivateState::from_envelope_json(&state.to_envelope_json())
        .expect("envelope parses");
    assert_eq!(parsed, state);
    let decision = classify_strategy_state(&input(
        PersistedStrategyState::Present(state.clone()),
        CORE_CURSOR,
        None,
    ));
    assert_eq!(decision.mode, StrategyStateMode::EquivalentRestore);
    assert!(decision.is_equivalent());
    assert_eq!(decision.manifest_identity, ManifestIdentity::Proven);
    assert_eq!(
        decision.warmup,
        WarmupDisposition::Preserved { samples: 120 },
        "recovery must not change restored warmup/init semantics"
    );
    assert_eq!(
        decision.cursor,
        CursorDisposition::Corresponded {
            cursor: CORE_CURSOR
        }
    );
    assert_eq!(decision.restored_state.as_ref(), Some(&state));
    assert_eq!(decision.approval_ref, None);
    assert!(decision.required_approval_ref.is_none());
    let json = decision.to_json();
    assert_eq!(json.str_field("mode").unwrap(), "EQUIVALENT_RESTORE");
    assert_eq!(json.str_field("warmup").unwrap(), "PRESERVED");
    assert_eq!(json.str_field("cursor").unwrap(), "CORRESPONDED");

    // A tampered envelope fails closed at parse time (state digest chain).
    let mut tampered = state.to_envelope_json();
    let encoded = tampered.str_field("state_bytes").unwrap().to_string();
    let flipped = if encoded.starts_with('0') { "1" } else { "0" };
    let new_encoded = format!("{flipped}{}", &encoded[1..]);
    tampered = tampered.set("state_bytes", Json::str(new_encoded));
    assert!(StrategyPrivateState::from_envelope_json(&tampered).is_err());
}

/// Missing or unreadable private state is UNRECOVERABLE without an explicit approval: there
/// is no silent cursor=0 fallback and no "recovered" claim.
#[test]
fn missing_private_state_is_unrecoverable_not_silent_cursor_zero() {
    for persisted in [
        PersistedStrategyState::Missing,
        PersistedStrategyState::Unreadable {
            reason: "state file is not UTF-8".into(),
        },
    ] {
        let decision = classify_strategy_state(&input(persisted, CORE_CURSOR, None));
        assert_eq!(decision.mode, StrategyStateMode::Unrecoverable);
        assert!(decision.is_unrecoverable());
        assert!(
            decision.reason.starts_with("MISSING_STRATEGY_PRIVATE_STATE")
                || decision.reason.starts_with("STRATEGY_PRIVATE_STATE_UNREADABLE"),
            "{}",
            decision.reason
        );
        assert_eq!(decision.warmup, WarmupDisposition::Blocked { previous_samples: 0 });
        assert_eq!(decision.cursor, CursorDisposition::Missing);
        assert!(decision.restored_state.is_none());
        assert!(decision.approval_ref.is_none());
        assert_eq!(
            decision.required_approval_ref.as_deref(),
            Some("strategy-private-state-reinitialization")
        );
    }
}

/// An explicit approval turns a missing/unreadable state into APPROVED_REINITIALIZATION:
/// warmup reset and cursor reset are recorded, never silent.
#[test]
fn approved_reinitialization_is_explicit_and_targets_core_cursor() {
    let decision = classify_strategy_state(&input(
        PersistedStrategyState::Missing,
        CORE_CURSOR,
        Some("approval-4431"),
    ));
    assert_eq!(decision.mode, StrategyStateMode::ApprovedReinitialization);
    assert!(decision.is_approved_reinitialization());
    assert!(decision.reason.ends_with("_APPROVED_REINITIALIZATION"));
    assert_eq!(
        decision.warmup,
        WarmupDisposition::ResetForApprovedReinitialization { previous_samples: 0 }
    );
    assert_eq!(
        decision.cursor,
        CursorDisposition::ResetForApprovedReinitialization {
            persisted: None,
            core: CORE_CURSOR,
        },
        "the approved reset targets the Core accepted cursor, not a silent 0"
    );
    assert_eq!(decision.approval_ref.as_deref(), Some("approval-4431"));
    assert!(decision.restored_state.is_none());
    assert!(!decision.is_equivalent());
}

/// The CoreAcceptedDecisionCursor correspondence is strict: a persisted cursor that does not
/// equal the Core accepted cursor is UNRECOVERABLE unless approved, and the approved reset
/// records both values.
#[test]
fn cursor_mismatch_is_unrecoverable_unless_approved() {
    let state = envelope_state(STRATEGY, Some(manifest_digest()), SCHEMA, 120, 5);
    let decision = classify_strategy_state(&input(
        PersistedStrategyState::Present(state.clone()),
        CORE_CURSOR,
        None,
    ));
    assert_eq!(decision.mode, StrategyStateMode::Unrecoverable);
    assert_eq!(
        decision.reason,
        "CORE_ACCEPTED_DECISION_CURSOR_MISMATCH",
        "a worker and Core cursor mismatch must fail closed"
    );
    assert_eq!(
        decision.cursor,
        CursorDisposition::Mismatch {
            persisted: 5,
            core: CORE_CURSOR
        }
    );
    assert_eq!(
        decision.warmup,
        WarmupDisposition::Blocked { previous_samples: 120 },
        "warmup progress is recorded, never silently reset or claimed preserved"
    );

    let approved = classify_strategy_state(&input(
        PersistedStrategyState::Present(state),
        CORE_CURSOR,
        Some("approval-9"),
    ));
    assert_eq!(approved.mode, StrategyStateMode::ApprovedReinitialization);
    assert_eq!(
        approved.reason,
        "CORE_ACCEPTED_DECISION_CURSOR_MISMATCH_APPROVED_REINITIALIZATION"
    );
    assert_eq!(
        approved.cursor,
        CursorDisposition::ResetForApprovedReinitialization {
            persisted: Some(5),
            core: CORE_CURSOR,
        }
    );
    assert_eq!(
        approved.warmup,
        WarmupDisposition::ResetForApprovedReinitialization { previous_samples: 120 }
    );
}

/// Manifest identity, state schema and strategy identity must be proven; a legacy raw worker
/// snapshot (no manifest envelope) is not enough for an EQUIVALENT_RESTORE.
#[test]
fn manifest_identity_must_be_proven_for_equivalent_restore() {
    // Legacy raw WorkerState snapshot: parseable, cursor matches, but no manifest identity.
    let mut worker = WorkerState::new(SCHEMA);
    worker.samples = 50;
    worker.accepted_cursor = CORE_CURSOR;
    worker.last_apply_sequence = CORE_CURSOR;
    let raw = worker.to_bytes();
    let legacy = StrategyPrivateState::from_worker_snapshot(&raw, STRATEGY).expect("raw snapshot");
    assert_eq!(legacy.manifest_digest, None);
    assert_eq!(legacy.warmup_samples, 50);
    assert_eq!(legacy.accepted_cursor, CORE_CURSOR);
    let decision = classify_strategy_state(&input(
        PersistedStrategyState::Present(legacy.clone()),
        CORE_CURSOR,
        None,
    ));
    assert_eq!(decision.mode, StrategyStateMode::Unrecoverable);
    assert_eq!(decision.reason, "STRATEGY_MANIFEST_IDENTITY_UNPROVEN");
    assert_eq!(decision.manifest_identity, ManifestIdentity::Unproven);
    let approved = classify_strategy_state(&input(
        PersistedStrategyState::Present(legacy),
        CORE_CURSOR,
        Some("approval-1"),
    ));
    assert_eq!(approved.mode, StrategyStateMode::ApprovedReinitialization);

    // A state from a different installed manifest is UNRECOVERABLE unless approved.
    let other = envelope_state(STRATEGY, Some(Digest::of(b"other-manifest")), SCHEMA, 120, CORE_CURSOR);
    let decision = classify_strategy_state(&input(
        PersistedStrategyState::Present(other.clone()),
        CORE_CURSOR,
        None,
    ));
    assert_eq!(decision.mode, StrategyStateMode::Unrecoverable);
    assert_eq!(decision.reason, "STRATEGY_MANIFEST_MISMATCH");
    assert!(matches!(
        decision.manifest_identity,
        ManifestIdentity::Mismatch { .. }
    ));
    let approved = classify_strategy_state(&input(
        PersistedStrategyState::Present(other),
        CORE_CURSOR,
        Some("approval-2"),
    ));
    assert_eq!(approved.mode, StrategyStateMode::ApprovedReinitialization);

    // State schema mismatch is a separate identity failure.
    let old_schema = envelope_state(STRATEGY, Some(manifest_digest()), "myrmeon-state/0", 10, CORE_CURSOR);
    let decision = classify_strategy_state(&input(
        PersistedStrategyState::Present(old_schema),
        CORE_CURSOR,
        None,
    ));
    assert_eq!(decision.mode, StrategyStateMode::Unrecoverable);
    assert_eq!(decision.reason, "STRATEGY_STATE_SCHEMA_MISMATCH");

    // A private state belonging to another strategy instance is not interpretable.
    let foreign = envelope_state("s2", Some(manifest_digest()), SCHEMA, 10, CORE_CURSOR);
    let decision = classify_strategy_state(&input(
        PersistedStrategyState::Present(foreign),
        CORE_CURSOR,
        None,
    ));
    assert_eq!(decision.mode, StrategyStateMode::Unrecoverable);
    assert_eq!(decision.reason, "STRATEGY_INSTANCE_MISMATCH");
}

/// Economic state, sending authority, strategy state and market-source continuity are
/// independent proofs: no proof may be inferred from another.
#[test]
fn separate_proofs_do_not_imply_each_other() {
    let strategy_ok = equivalent_decision();
    let sending = good_sending();
    let market = good_market();

    // All four verified.
    let proofs = assemble_recovery_proofs(&economic_outcome(true), &strategy_ok, &sending, &market);
    assert!(proofs.economic_ready());
    assert!(proofs.strategy_ready());
    assert!(proofs.strategy_equivalent);
    assert!(proofs.trading_allowed());
    assert!(proofs.auto_activation_allowed());
    assert!(proofs.blockers().is_empty(), "{:?}", proofs.blockers());

    // A market-source gap blocks only automatic activation; the other proofs stay separate.
    let gap = MarketSourceEvidence {
        gap: true,
        ..good_market()
    };
    let proofs = assemble_recovery_proofs(&economic_outcome(true), &strategy_ok, &sending, &gap);
    assert!(proofs.economic_ready());
    assert!(proofs.trading_allowed());
    assert!(!proofs.auto_activation_allowed());
    assert!(proofs
        .blockers()
        .iter()
        .any(|blocker| blocker.starts_with("market_source_continuity:")));

    // Sending authority is its own proof: a not-yet-checked durable STOP blocks trading only.
    let no_stop = SendingAuthorityEvidence {
        durable_stop_checked: false,
        ..good_sending()
    };
    let proofs = assemble_recovery_proofs(&economic_outcome(true), &strategy_ok, &no_stop, &market);
    assert!(proofs.economic_ready(), "economic restore is not weakened");
    assert!(!proofs.trading_allowed());
    assert!(proofs
        .blockers()
        .iter()
        .any(|blocker| blocker.starts_with("sending_authority:")));
    assert!(proofs
        .blockers()
        .iter()
        .all(|blocker| !blocker.starts_with("economic_state:")));

    // UNRECOVERABLE strategy state blocks trading even with perfect economics/sending/market.
    let unrecoverable = classify_strategy_state(&input(
        PersistedStrategyState::Missing,
        CORE_CURSOR,
        None,
    ));
    let proofs =
        assemble_recovery_proofs(&economic_outcome(true), &unrecoverable, &sending, &market);
    assert!(proofs.economic_ready());
    assert!(!proofs.strategy_ready());
    assert!(!proofs.trading_allowed());
    assert!(proofs
        .blockers()
        .iter()
        .any(|blocker| blocker.starts_with("strategy_state:")));

    // An APPROVED_REINITIALIZATION allows trading but is never reported as equivalent.
    let approved = classify_strategy_state(&input(
        PersistedStrategyState::Missing,
        CORE_CURSOR,
        Some("approval-7"),
    ));
    let proofs = assemble_recovery_proofs(&economic_outcome(true), &approved, &sending, &market);
    assert!(proofs.strategy_ready());
    assert!(!proofs.strategy_equivalent);
    assert!(proofs.trading_allowed());
    let json = proofs.to_json();
    assert_eq!(
        json.get("strategy_state")
            .and_then(|value| value.str_field("status").ok())
            .unwrap_or(""),
        "VERIFIED"
    );

    // Blocked economics alone blocks trading even when everything else is verified.
    let proofs =
        assemble_recovery_proofs(&economic_outcome(false), &strategy_ok, &sending, &market);
    assert!(!proofs.economic_ready());
    assert!(!proofs.trading_allowed());
    assert!(proofs
        .blockers()
        .iter()
        .any(|blocker| blocker.starts_with("economic_state:")));
}

/// Warmup semantics are never silently changed by recovery: preserved for an equivalent
/// restore, explicitly blocked for unrecoverable, explicitly reset only for an approval.
#[test]
fn warmup_semantics_are_recorded_not_silently_changed() {
    let state = envelope_state(STRATEGY, Some(manifest_digest()), SCHEMA, 321, CORE_CURSOR);
    let preserved = classify_strategy_state(&input(
        PersistedStrategyState::Present(state),
        CORE_CURSOR,
        None,
    ));
    assert_eq!(
        preserved.warmup,
        WarmupDisposition::Preserved { samples: 321 }
    );
    assert_eq!(preserved.warmup.samples(), 321);

    let blocked = classify_strategy_state(&input(
        PersistedStrategyState::Unreadable {
            reason: "truncated".into(),
        },
        CORE_CURSOR,
        None,
    ));
    assert_eq!(
        blocked.warmup,
        WarmupDisposition::Blocked { previous_samples: 0 }
    );
    assert_eq!(blocked.warmup.as_str(), "BLOCKED");

    let reset = classify_strategy_state(&input(
        PersistedStrategyState::Unreadable {
            reason: "truncated".into(),
        },
        CORE_CURSOR,
        Some("approval-1"),
    ));
    assert_eq!(
        reset.warmup,
        WarmupDisposition::ResetForApprovedReinitialization { previous_samples: 0 }
    );
    assert_eq!(reset.warmup.as_str(), "RESET_FOR_APPROVED_REINITIALIZATION");
}
