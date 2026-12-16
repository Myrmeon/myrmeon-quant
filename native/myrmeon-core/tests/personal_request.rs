mod common;
use common::{asset, config};
use myrmeon_core::core::EconomicCore;
use myrmeon_core::event::{DomainEvent, DomainEventType};
use myrmeon_core::ids::{AccountId, Product, VenueId};
use myrmeon_core::time::{LogicalTime, MonoTime, TimelineId};
use myrmeon_core::{Digest, EconError, Json};

// Frozen synthetic team230/1 example, independent of the external workspace.
fn request() -> Json {
    Json::parse(
        r#"{
  "schema": "myrmeon-order-request/1",
  "request_id": "fixture-gtc-001",
  "account_scope": "fixture-wallet",
  "book": "personal",
  "origin": "PERSONAL",
  "authorization_generation": 1,
  "policy_version": 1,
  "deadline_ns": "60000000000",
  "wait_policy": "UNTIL_DEADLINE",
  "order": {
    "venue": "polymarket",
    "product": "PREDICTION_CLAIM",
    "instrument": "fixture-yes",
    "side": "BUY",
    "order_type": "GTC",
    "quantity_kind": "SHARES",
    "quantity": "10",
    "price": "0.5",
    "fee_upper_bps": 1000
  }
}"#,
    )
    .unwrap()
}
fn confirmation(r: &Json) -> Json {
    Json::object()
        .set("request_id", r.get("request_id").unwrap().clone())
        .set("terms_sha256", Json::str(Digest::of_json(r).hex()))
}

fn fixture() -> (EconomicCore, LogicalTime, MonoTime) {
    let mut cfg = config(Product::PredictionClaim, "fixture-yes");
    cfg.descriptor.mode = myrmeon_core::Mode::LiveControlled;
    cfg.base = asset("fixture-yes");
    cfg.quote = asset("pUSD");
    cfg.descriptor.settlement_assets = vec![cfg.base.clone(), cfg.quote.clone()];
    cfg.descriptor.account = AccountId::new("fixture-wallet").unwrap();
    cfg.descriptor.venue = VenueId::new("polymarket").unwrap();
    let t = TimelineId::new("paper").unwrap();
    (
        EconomicCore::new(cfg, t.clone()).unwrap(),
        LogicalTime::new(t, 1),
        MonoTime::new("boot", 1),
    )
}

#[test]
fn t05_bound_terms_deduplicate_without_a_strategy_or_reservation() {
    let (mut core, t, m) = fixture();
    let r = request();
    let c = confirmation(&r);
    assert_eq!(
        c.str_field("terms_sha256").unwrap(),
        "e8c0606ce3cbab132a9f48b2b1453178718db7bd2f9a1710e12a9039e73fef13"
    );
    let status = core.submit_personal_request(&r, &c, &t, &m).unwrap();
    assert_eq!(status.str_field("request").unwrap(), "WAITING");
    assert_eq!(status.get("strategy_decision"), Some(&Json::Null));
    assert_eq!(
        status,
        core.submit_personal_request(&r, &c, &t, &m).unwrap()
    );
    let changed = r.clone().set("policy_version", Json::int(2));
    assert!(core.submit_personal_request(&changed, &c, &t, &m).is_err());
    assert!(matches!(
        core.submit_personal_request(&changed, &confirmation(&changed), &t, &m),
        Err(EconError::DuplicateConflict { .. })
    ));
    assert_eq!(core.pending_event_count(), 1);
    let second = r.set("request_id", Json::str("second"));
    core.submit_personal_request(&second, &confirmation(&second), &t, &m)
        .unwrap();
    assert_eq!(core.pending_event_count(), 2);
    assert_eq!(core.orders().count(), 0);
    assert_eq!(core.financial_revision(), 0);
    assert_eq!(core.decision_origin_count(), 0);
}

#[test]
fn t04_withdrawal_is_terminal_across_event_replay_and_checkpoints() {
    let (mut core, t, m) = fixture();
    let mut replay = EconomicCore::from_state_json(&core.to_state_json()).unwrap();
    let r = request();
    let c = confirmation(&r);
    let id = r.str_field("request_id").unwrap();
    core.submit_personal_request(&r, &c, &t, &m).unwrap();
    assert!(core.compact_recovery_image().is_err());
    let pending = core.drain_events();
    let mut restored =
        EconomicCore::from_recovery_image(core.compact_recovery_image().unwrap()).unwrap();
    assert_eq!(restored.personal_request(id), core.personal_request(id));
    let terminal = restored.withdraw_personal_request(id, &t, &m).unwrap();
    assert_eq!(terminal.str_field("request").unwrap(), "WITHDRAWN");
    assert_eq!(terminal.str_field("write").unwrap(), "PROVEN_NOT_SENT");
    assert_eq!(
        terminal,
        restored.withdraw_personal_request(id, &t, &m).unwrap()
    );
    let tail = restored.drain_events();
    assert_eq!((pending.len(), tail.len()), (1, 1));
    for e in pending.into_iter().chain(tail) {
        assert_eq!(e.event_type, DomainEventType::PersonalRequestChanged);
        assert!(e.strategy_instance.is_none() && e.order_ref.is_none());
        let decoded =
            DomainEvent::from_json(&Json::parse(&e.to_json().canonical_string()).unwrap()).unwrap();
        replay.replay_event(&decoded).unwrap();
        replay.replay_event(&decoded).unwrap();
    }
    assert_eq!(replay.semantic_digest(), restored.semantic_digest());
    let mut recovered =
        EconomicCore::from_recovery_image(restored.recovery_image().unwrap()).unwrap();
    assert_eq!(
        terminal,
        recovered.submit_personal_request(&r, &c, &t, &m).unwrap()
    );
    assert_eq!(recovered.pending_event_count(), 0);
}

#[test]
fn t04_expiry_wins_at_deadline_even_when_withdrawal_arrives_first() {
    for action in ["submit", "expire", "withdraw"] {
        let (mut core, mut t, m) = fixture();
        let r = request();
        let c = confirmation(&r);
        let id = r.str_field("request_id").unwrap();
        if action != "submit" {
            core.submit_personal_request(&r, &c, &t, &m).unwrap();
            t.ticks_ns = 59_999_999_999;
            assert_eq!(
                core.expire_personal_request(id, &t, &m)
                    .unwrap()
                    .str_field("request")
                    .unwrap(),
                "WAITING"
            );
            assert_eq!(core.pending_event_count(), 1);
        }
        t.ticks_ns = 60_000_000_000;
        let result = match action {
            "submit" => core.submit_personal_request(&r, &c, &t, &m),
            "withdraw" => core.withdraw_personal_request(id, &t, &m),
            _ => core.expire_personal_request(id, &t, &m),
        }
        .unwrap();
        assert_eq!(result.str_field("request").unwrap(), "EXPIRED");
        assert_eq!(core.withdraw_personal_request(id, &t, &m).unwrap(), result);
        assert_eq!(core.orders().count(), 0);
    }
}

#[test]
fn mismatched_scope_or_authorization_never_produces_a_request() {
    let (mut core, t, m) = fixture();
    for r in [
        request().set("account_scope", Json::str("other")),
        request().set("authorization_generation", Json::int(2)),
        request().set("origin", Json::str("STRATEGY")),
        request().set("extra", Json::Null),
    ] {
        assert!(core
            .submit_personal_request(&r, &confirmation(&r), &t, &m)
            .is_err());
    }
    assert_eq!(core.pending_event_count(), 0);
}
#[test]
fn personal_admission_is_once_and_partial_cancel_replays_after_unknown() {
    use myrmeon_core::event::{TransportKind, VenueReportKind};
    use myrmeon_core::{Cash, Price};
    let cash = |s: &str| Cash::parse(s).unwrap();
    let (mut core, t, m) = fixture();
    let owner = common::strategy("desk-tickets");
    let quote = asset("pUSD");
    core.install_balance(&quote, cash("8")).unwrap();
    core.allocate(&owner, &quote, cash("8")).unwrap();
    let mut replay = EconomicCore::from_state_json(&core.to_state_json()).unwrap();
    let r = request();
    let id = r.str_field("request_id").unwrap();
    let admit = |c: &mut EconomicCore, id: &str| {
        c.admit_personal_request(
            id,
            &owner,
            1,
            Price::parse("0.5").unwrap(),
            &Default::default(),
            &t,
            &m,
        )
        .unwrap()
    };
    core.submit_personal_request(&r, &confirmation(&r), &t, &m)
        .unwrap();
    let approved =
        admit(&mut core, id).unwrap_or_else(|| panic!("{:?}", core.personal_request(id)));
    assert_eq!(Some(core.seq()), core.personal_order_sequence(id));
    assert!(admit(&mut core, id).is_none());
    let next = r.clone().set("request_id", Json::str("next"));
    core.submit_personal_request(&next, &confirmation(&next), &t, &m)
        .unwrap();
    assert!(admit(&mut core, "next").is_none());
    assert_eq!(
        core.personal_request("next")
            .unwrap()
            .str_field("reason")
            .unwrap(),
        "INSUFFICIENT_FUNDS"
    );
    assert_eq!(core.orders().count(), 1);
    assert_eq!(core.decision_origin_count(), 0);
    let events = core.drain_events();
    assert!(events.iter().all(|e| e.strategy_instance.is_none()));
    replay.replay_events(&events).unwrap();
    assert_eq!(core.semantic_digest(), replay.semantic_digest());
    let mut f = common::Fixture {
        core,
        logical: t.clone(),
        mono: m.clone(),
        timeline: t.timeline_id.clone(),
        strategy: owner.clone(),
    };
    let mut start = common::transport_start(&f, &approved, "writer", 1);
    f.core.install_transport_fact(&start, &t, &m).unwrap();
    start.kind = TransportKind::PossiblySent;
    start.writer_sequence = 2;
    f.core.install_transport_fact(&start, &t, &m).unwrap();
    replay.replay_events(&f.core.drain_events()).unwrap();
    assert_eq!(
        replay
            .personal_request(id)
            .unwrap()
            .str_field("write")
            .unwrap(),
        "POSSIBLY_SENT"
    );
    f.core = EconomicCore::from_recovery_image(replay.compact_recovery_image().unwrap()).unwrap();
    assert!(admit(&mut f.core, id).is_none());
    let mut report = common::fill_report(
        &f,
        &approved,
        VenueReportKind::PartiallyFilled,
        "4",
        "0.5",
        "0.001",
        "one",
        "fixture-yes",
    );
    report.account = AccountId::new("fixture-wallet").unwrap();
    report.venue = approved.venue.clone();
    report.fee_asset = quote.clone();
    report.gross_quote = Some(cash("2"));
    f.core.apply_report(&report, &t, &m).unwrap();
    f.core.apply_report(&report, &t, &m).unwrap();
    assert_eq!(
        f.core
            .personal_request(id)
            .unwrap()
            .str_field("order")
            .unwrap(),
        "PARTIALLY_FILLED"
    );
    report.kind = VenueReportKind::Canceled;
    report.native_trade_id = None;
    report.gross_quote = None;
    report.fee = Cash::ZERO;
    f.core.apply_report(&report, &t, &m).unwrap();
    replay.replay_events(&f.core.drain_events()).unwrap();
    assert_eq!(f.core.semantic_digest(), replay.semantic_digest());
    let book = replay.ledger().strategy(&owner).unwrap();
    assert_eq!(book.assets.balance(&quote).reserved, Cash::ZERO);
    assert_eq!(book.assets.balance(&quote).free, cash("5.999"));
    assert_eq!(book.assets.balance(&asset("fixture-yes")).free, cash("4"));
    assert!(admit(&mut replay, "next").is_none());
}
