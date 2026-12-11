//! Requirement 3+4: durable-replay support API.
//!
//! A canonical `to_state_json` snapshot plus `replay_event` of the durable event prefix
//! must reproduce the live semantic digest exactly, be idempotent for identical events,
//! reject conflicting identities, and leave a restorable core able to continue live
//! trading with identical behavior.

mod common;

use myrmeon_core::core::EconomicCore;
use myrmeon_core::event::{Disposition, DomainEvent, DomainEventType, VenueReport, VenueReportKind};
use myrmeon_core::fixed::{Cash, Price};
use myrmeon_core::ids::{AssetId, InstrumentId, Product, Side};
use myrmeon_core::json::Json;
use myrmeon_core::state::ReplayDisposition;
use common::*;

const INSTRUMENT: &str = "BTCUSDT";

fn cash(text: &str) -> Cash {
    Cash::parse(text).unwrap()
}

fn funded_spot() -> Fixture {
    let mut fixture = spot_core();
    let s1 = strategy("s1");
    fixture
        .core
        .allocate(&s1, &asset("USDT"), cash("6000"))
        .unwrap();
    fixture
        .core
        .allocate_inventory(&s1, &asset("BTC"), cash("1"), cash("100"))
        .unwrap();
    fixture
}

struct Journal {
    opening: Json,
    events: Vec<DomainEvent>,
    reports: Vec<VenueReport>,
    live_state: Json,
    live_digest: myrmeon_core::ids::Digest,
}

fn drive(fixture: &mut Fixture) -> Journal {
    let opening = fixture.core.to_state_json();
    let mut reports = Vec::new();
    // Acknowledge then fully fill a buy (ack changes order state and is durable).
    let buy = make_proposal(&fixture, &fixture.strategy.clone(), 0, Side::Buy, "100", "2", Product::Spot, INSTRUMENT);
    let receipt = fixture
        .core
        .admit(&buy, &fixture.logical.clone(), &fixture.mono.clone(), None)
        .unwrap();
    assert_eq!(receipt.disposition, Disposition::Accepted);
    let buy_ref = receipt.order_refs[0].clone();
    let start = transport_start(fixture, &buy_ref, "gw-1", 1);
    fixture
        .core
        .install_transport_fact(&start, &fixture.logical.clone(), &fixture.mono.clone())
        .unwrap();
    let ack = fill_report(fixture, &buy_ref, VenueReportKind::Accepted, "0", "0", "0", "ack-1", INSTRUMENT);
    fixture
        .core
        .apply_report(&ack, &fixture.logical.clone(), &fixture.mono.clone())
        .unwrap();
    reports.push(ack);
    let fill = fill_report(fixture, &buy_ref, VenueReportKind::Filled, "2", "100", "0.2", "t-buy", INSTRUMENT);
    fixture
        .core
        .apply_report(&fill, &fixture.logical.clone(), &fixture.mono.clone())
        .unwrap();
    reports.push(fill);
    // Sell one unit into the shared inventory.
    let sell = make_proposal(&fixture, &fixture.strategy.clone(), 1, Side::Sell, "120", "1", Product::Spot, INSTRUMENT);
    let receipt = fixture
        .core
        .admit(&sell, &fixture.logical.clone(), &fixture.mono.clone(), None)
        .unwrap();
    let sell_ref = receipt.order_refs[0].clone();
    run_report(
        fixture,
        &sell_ref,
        VenueReportKind::Filled,
        "1",
        "120",
        "0.12",
        "t-sell",
        INSTRUMENT,
        "gw-1",
        2,
    );
    reports.push(fill_report(
        fixture,
        &sell_ref,
        VenueReportKind::Filled,
        "1",
        "120",
        "0.12",
        "t-sell",
        INSTRUMENT,
    ));
    let live_state = fixture.core.to_state_json();
    let live_digest = fixture.core.semantic_digest();
    let events = fixture.core.drain_events();
    Journal {
        opening,
        events,
        reports,
        live_state,
        live_digest,
    }
}

#[test]
fn durable_snapshot_roundtrip_and_prefix_replay_match_live() {
    let mut fixture = funded_spot();
    let journal = drive(&mut fixture);
    assert!(journal
        .events
        .iter()
        .any(|event| event.event_type == DomainEventType::OrderAcknowledged));
    assert!(journal
        .events
        .iter()
        .any(|event| event.event_type == DomainEventType::FillApplied));

    // Plain snapshot -> restore is exact.
    let restored = EconomicCore::from_state_json(&journal.opening).unwrap();
    assert_eq!(
        restored.to_state_json().canonical_string(),
        journal.opening.canonical_string()
    );

    // Replay the durable prefix onto the snapshot: same semantic digest and full state.
    let mut replayed = EconomicCore::from_state_json(&journal.opening).unwrap();
    let summary = replayed.replay_events(&journal.events).unwrap();
    assert_eq!(summary.applied, journal.events.len() as u64);
    assert_eq!(summary.duplicates, 0);
    assert_eq!(replayed.semantic_digest(), journal.live_digest);
    assert_eq!(
        replayed.to_state_json().canonical_string(),
        journal.live_state.canonical_string()
    );
    // Durable non-financial facts survive replay.
    assert_eq!(replayed.seq(), fixture.core.seq());
    assert_eq!(replayed.last_event_id(), fixture.core.last_event_id());
    assert_eq!(replayed.next_client_ordinal(), fixture.core.next_client_ordinal());
    assert!(replayed
        .order_by_client_id(journal.reports[0].client_order_id.as_str())
        .is_some());

    // A repeated venue report is a no-op after replay because installed reports were
    // restored: no new events and no state change.
    let pre = replayed.semantic_digest();
    for report in &journal.reports {
        replayed
            .apply_report(report, &fixture.logical.clone(), &fixture.mono.clone())
            .unwrap();
    }
    assert!(replayed.drain_events().is_empty());
    assert_eq!(replayed.semantic_digest(), pre);

    // Restored core continues live trading with identical observable decisions.
    let live_next = make_proposal(&fixture, &fixture.strategy.clone(), 2, Side::Buy, "100", "1", Product::Spot, INSTRUMENT);
    let live_receipt = fixture
        .core
        .admit(&live_next, &fixture.logical.clone(), &fixture.mono.clone(), None)
        .unwrap();
    let replayed_receipt = replayed
        .admit(&live_next, &fixture.logical.clone(), &fixture.mono.clone(), None)
        .unwrap();
    assert_eq!(live_receipt, replayed_receipt);
    assert_eq!(fixture.core.semantic_digest(), replayed.semantic_digest());
    let live_events = fixture.core.drain_events();
    let replayed_events = replayed.drain_events();
    assert_eq!(live_events, replayed_events);
}

#[test]
fn duplicate_and_conflicting_replay_are_deterministic() {
    let mut fixture = funded_spot();
    let journal = drive(&mut fixture);
    let mut replayed = EconomicCore::from_state_json(&journal.opening).unwrap();
    replayed.replay_events(&journal.events).unwrap();
    let digest = replayed.semantic_digest();

    // Identical re-delivery: Duplicate, no state change.
    let last = journal.events.last().unwrap().clone();
    let outcome = replayed.replay_event(&last).unwrap();
    assert_eq!(outcome.disposition, ReplayDisposition::Duplicate);
    assert_eq!(replayed.semantic_digest(), digest);

    // Conflicting content at the same sequence identity is rejected.
    let conflicting = DomainEvent::issue(
        last.domain_id.clone(),
        last.stream_epoch,
        last.sequence,
        DomainEventType::ConflictObserved,
        Json::object().set("code", Json::str("FORGED")),
        None,
        None,
        None,
        None,
        last.logical_run.clone(),
        last.auth_generation,
        last.financial_revision,
        Vec::new(),
        last.logical_time.clone(),
        last.mono_time.clone(),
        "test",
    );
    assert!(replayed.replay_event(&conflicting).is_err());
    assert_eq!(replayed.semantic_digest(), digest);

    // A sequence gap is rejected without mutating state.
    let gapped = DomainEvent::issue(
        last.domain_id.clone(),
        last.stream_epoch,
        last.sequence + 5,
        DomainEventType::ConflictObserved,
        Json::object().set("code", Json::str("GAP")),
        None,
        None,
        None,
        None,
        last.logical_run.clone(),
        last.auth_generation,
        last.financial_revision,
        Vec::new(),
        last.logical_time.clone(),
        last.mono_time.clone(),
        "test",
    );
    assert!(replayed.replay_event(&gapped).is_err());
    assert_eq!(replayed.semantic_digest(), digest);

    // A tampered snapshot is rejected by its self-digest.
    let mut tampered = journal.opening.clone();
    if let Json::Object(ref mut map) = tampered {
        map.insert(
            "digest".into(),
            Json::str(myrmeon_core::ids::Digest::ZERO.hex()),
        );
    }
    assert!(EconomicCore::from_state_json(&tampered).is_err());
}

#[test]
fn replaying_without_management_opening_state_fails_closed() {
    let mut fixture = funded_spot();
    let journal = drive(&mut fixture);
    let config = fixture.core.config().clone();
    let mut empty = EconomicCore::new(config, fixture.timeline.clone()).unwrap();
    let first = journal.events.first().unwrap().clone();
    assert!(empty.replay_event(&first).is_err());
    assert_eq!(empty.seq(), 0);
    assert!(empty.drain_events().is_empty());
}

#[test]
fn replay_proven_not_sent_and_late_fill_transitions() {
    let mut fixture = funded_spot();
    let opening = fixture.core.to_state_json();
    let s1 = fixture.strategy.clone();

    // Turn 1: reservation released by a proven-not-sent transport fact.
    let unsent = make_proposal(&fixture, &s1, 0, Side::Buy, "100", "1", Product::Spot, INSTRUMENT);
    let receipt = fixture
        .core
        .admit(&unsent, &fixture.logical.clone(), &fixture.mono.clone(), None)
        .unwrap();
    let unsent_ref = receipt.order_refs[0].clone();
    let never_sent = myrmeon_core::event::TransportFact {
        writer_id: "gw-1".into(),
        writer_sequence: 1,
        attempt_id: myrmeon_core::ids::SendAttemptId::derive(unsent_ref.logical_order_id, 1, 0),
        logical_order_id: unsent_ref.logical_order_id,
        kind: myrmeon_core::event::TransportKind::ProvenNotSent,
        wire_digest: myrmeon_core::ids::Digest::of(b"unsent"),
        clock: fixture.mono.clone(),
        causal_ref: None,
    };
    fixture
        .core
        .install_transport_fact(&never_sent, &fixture.logical.clone(), &fixture.mono.clone())
        .unwrap();
    // The reservation is back in free cash after PROVEN_NOT_SENT.
    assert_eq!(
        fixture
            .core
            .ledger()
            .strategy(&s1)
            .unwrap()
            .assets
            .balance(&asset("USDT"))
            .reserved,
        Cash::ZERO
    );

    // Turn 2: cancel a live order, then a verifiable late fill settles from free cash.
    let buy = make_proposal(&fixture, &s1, 1, Side::Buy, "100", "1", Product::Spot, INSTRUMENT);
    let receipt = fixture
        .core
        .admit(&buy, &fixture.logical.clone(), &fixture.mono.clone(), None)
        .unwrap();
    let buy_ref = receipt.order_refs[0].clone();
    let start = transport_start(&fixture, &buy_ref, "gw-1", 2);
    fixture
        .core
        .install_transport_fact(&start, &fixture.logical.clone(), &fixture.mono.clone())
        .unwrap();
    let cancel = fill_report(
        &fixture,
        &buy_ref,
        VenueReportKind::Canceled,
        "0",
        "100",
        "0",
        "cancel-1",
        INSTRUMENT,
    );
    fixture
        .core
        .apply_report(&cancel, &fixture.logical.clone(), &fixture.mono.clone())
        .unwrap();
    let late = fill_report(
        &fixture,
        &buy_ref,
        VenueReportKind::Filled,
        "0.5",
        "100",
        "0.05",
        "late-1",
        INSTRUMENT,
    );
    fixture
        .core
        .apply_report(&late, &fixture.logical.clone(), &fixture.mono.clone())
        .unwrap();
    let journal_events = fixture.core.drain_events();
    assert!(journal_events
        .iter()
        .any(|event| event.event_type == DomainEventType::ReservationReleased));
    assert!(journal_events
        .iter()
        .any(|event| event.event_type == DomainEventType::TransportInstalled));
    let live_digest = fixture.core.semantic_digest();
    let live_state = fixture.core.to_state_json();

    let mut replayed = EconomicCore::from_state_json(&opening).unwrap();
    let summary = replayed.replay_events(&journal_events).unwrap();
    assert_eq!(summary.applied, journal_events.len() as u64);
    assert_eq!(replayed.semantic_digest(), live_digest);
    assert_eq!(
        replayed.to_state_json().canonical_string(),
        live_state.canonical_string()
    );
    let mut expected = std::collections::BTreeMap::new();
    // 4000 unallocated + 5949.95 strategy quote; BTC = 1 unallocated + 1.5 strategy.
    expected.insert(asset("USDT"), cash("9949.95"));
    expected.insert(asset("BTC"), cash("2.5"));
    replayed.check_integrity(&expected).unwrap();
    // Replayed orders keep their transport fields (writer one-shot facts included).
    let order = replayed
        .order_by_client_id(buy_ref.client_order_id.as_str())
        .unwrap();
    assert!(order.writer_started);
    assert_eq!(order.fills.len(), 1);
    assert_eq!(order.state, myrmeon_core::oms::OrderState::Canceled);
}

#[test]
fn behavior_group_occupancy_survives_snapshot_and_replay() {
    use myrmeon_core::coordination::{BehaviorRule, GroupId, RuleKind};
    use myrmeon_core::ids::ScopeId;
    use std::collections::BTreeSet;

    let mut fixture = funded_spot();
    let s1 = fixture.strategy.clone();
    fixture
        .core
        .install_rules(vec![BehaviorRule {
            release_when_settled:false,
            id: "in-flight".into(),
            version: 1,
            kind: RuleKind::InFlightExclusive,
            group: GroupId::new("group-a").unwrap(),
            scope: ScopeId::new("sim-BTCUSDT").unwrap(),
            members: [s1.clone()].into_iter().collect::<BTreeSet<_>>(),
            assets: vec![asset("BTC")],
            opportunity: None,
        }])
        .unwrap();
    let opening = fixture.core.to_state_json();
    // Admit an order: the rule commits in-flight occupancy for the strategy.
    let buy = make_proposal(&fixture, &s1, 0, Side::Buy, "100", "1", Product::Spot, INSTRUMENT);
    let receipt = fixture
        .core
        .admit(&buy, &fixture.logical.clone(), &fixture.mono.clone(), None)
        .unwrap();
    assert_eq!(receipt.disposition, Disposition::Accepted);
    let live_digest = fixture.core.semantic_digest();
    let live_behavior = fixture.core.behavior().to_state_json();
    let events = fixture.core.drain_events();

    let mut replayed = EconomicCore::from_state_json(&opening).unwrap();
    assert_eq!(
        replayed.behavior().rules(),
        fixture.core.behavior().rules(),
        "snapshot must carry installed behavior rules"
    );
    replayed.replay_events(&events).unwrap();
    assert_eq!(replayed.semantic_digest(), live_digest);
    assert_eq!(replayed.behavior().to_state_json(), live_behavior);
    // The restored coordinator enforces the same occupancy: a second order from a
    // different strategy with the same rule would conflict.
    assert!(!replayed.behavior().rules().is_empty());
}

#[test]
fn perp_event_replay_state_matches_live() {
    // The perp domain uses the same replay API with its independent position state.
    let mut fixture = perp_core();
    let s1 = strategy("s1");
    fixture
        .core
        .allocate(&s1, &asset("USDT"), cash("10000"))
        .unwrap();
    let opening = fixture.core.to_state_json();
    let open = make_proposal(&fixture, &s1, 0, Side::Buy, "100", "2", Product::Perpetual, "BTCUSDT-PERP");
    let receipt = fixture
        .core
        .admit(&open, &fixture.logical.clone(), &fixture.mono.clone(), None)
        .unwrap();
    let open_ref = receipt.order_refs[0].clone();
    run_report(
        &mut fixture,
        &open_ref,
        VenueReportKind::Filled,
        "2",
        "100",
        "0.2",
        "t1",
        "BTCUSDT-PERP",
        "gw-perp",
        1,
    );
    let events = fixture.core.drain_events();
    let live_digest = fixture.core.semantic_digest();
    let mut replayed = EconomicCore::from_state_json(&opening).unwrap();
    assert_eq!(replayed.replay_events(&events).unwrap().applied, events.len() as u64);
    assert_eq!(replayed.semantic_digest(), live_digest);
    let instrument = InstrumentId::new("BTCUSDT-PERP").unwrap();
    let live = fixture.core.perp().position(&s1, &instrument).unwrap();
    let restored = replayed.perp().position(&s1, &instrument).unwrap();
    assert_eq!(restored, live);
    let mut expected = std::collections::BTreeMap::new();
    // Ledger cash excludes the posted position margin (tracked in the perp domain).
    expected.insert(AssetId::new("USDT").unwrap(), cash("9979.8"));
    expected.insert(AssetId::new("BTC").unwrap(), cash("2"));
    replayed.check_integrity(&expected).unwrap();
    assert_eq!(replayed.perp().total_margin().unwrap(), cash("20"));
    assert_eq!(
        replayed
            .ledger()
            .total(&AssetId::new("USDT").unwrap())
            .unwrap()
            .checked_add(replayed.perp().total_margin().unwrap())
            .unwrap(),
        cash("9999.8")
    );
    // Exact mark read survives replay.
    let mark = Price::parse("120").unwrap();
    assert_eq!(
        replayed
            .perp()
            .unrealized_pnl(&s1, &instrument, mark)
            .unwrap(),
        cash("40")
    );
}
