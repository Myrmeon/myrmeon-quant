//! Requirement 1: several strategies share one DomainLedger; per-strategy per-asset
//! free/reserved/lots; one strategy cannot spend another's inventory; conservation.

mod common;

use myrmeon_core::event::{Action, Disposition, VenueReportKind};
use myrmeon_core::fixed::{Cash, Price, Qty};
use myrmeon_core::ids::{ActionIndex, AssetId, InstrumentId, LogicalOrderId, Product, Side};
use common::*;

fn cash(text: &str) -> Cash {
    Cash::parse(text).unwrap()
}

fn setup_two_strategies(fixture: &mut Fixture) {
    let s1 = strategy("s1");
    let s2 = strategy("s2");
    fixture
        .core
        .allocate(&s1, &asset("USDT"), cash("6000"))
        .unwrap();
    fixture
        .core
        .allocate(&s2, &asset("USDT"), cash("4000"))
        .unwrap();
    fixture
        .core
        .allocate_inventory(&s1, &asset("BTC"), cash("1"), cash("100"))
        .unwrap();
    fixture
        .core
        .allocate_inventory(&s2, &asset("BTC"), cash("1"), cash("110"))
        .unwrap();
}

fn expected_totals() -> std::collections::BTreeMap<AssetId, Cash> {
    let mut expected = std::collections::BTreeMap::new();
    expected.insert(asset("USDT"), cash("9919.68"));
    expected.insert(asset("BTC"), cash("3"));
    expected
}

#[test]
fn spot_multi_strategy_allocations_are_isolated_and_conserve() {
    let mut fixture = spot_core();
    setup_two_strategies(&mut fixture);
    let s1 = strategy("s1");
    let s2 = strategy("s2");
    let usdt = asset("USDT");
    let btc = asset("BTC");
    // Initial allocations leave nothing in the domain buckets.
    assert_eq!(fixture.core.ledger().unallocated(&usdt), Cash::ZERO);
    assert_eq!(fixture.core.ledger().unallocated(&btc), Cash::ZERO);
    assert_eq!(
        fixture.core.ledger().allocated_free(&usdt).unwrap(),
        cash("10000")
    );
    let mut initial = std::collections::BTreeMap::new();
    initial.insert(usdt.clone(), cash("10000"));
    initial.insert(btc.clone(), cash("2"));
    fixture.core.check_integrity(&initial).unwrap();

    // s2 may never spend s1's inventory: overselling is rejected before mutation.
    let oversell = make_proposal(&fixture, &s2, 0, Side::Sell, "100", "1.5", Product::Spot, "BTCUSDT");
    let receipt = fixture
        .core
        .admit(&oversell, &fixture.logical.clone(), &fixture.mono.clone(), None)
        .unwrap();
    assert!(matches!(
        receipt.disposition,
        Disposition::Rejected { ref code } if code == "INSUFFICIENT_INVENTORY"
    ));
    assert_eq!(
        fixture
            .core
            .ledger()
            .strategy(&s1)
            .unwrap()
            .assets
            .balance(&btc)
            .free,
        cash("1")
    );
    assert_eq!(
        fixture
            .core
            .ledger()
            .strategy(&s2)
            .unwrap()
            .assets
            .balance(&btc)
            .free,
        cash("1")
    );

    // s1 buys two BTC, then sells one into the market.
    let buy = make_proposal(&fixture, &s1, 1, Side::Buy, "100", "2", Product::Spot, "BTCUSDT");
    let receipt = fixture
        .core
        .admit(&buy, &fixture.logical.clone(), &fixture.mono.clone(), None)
        .unwrap();
    assert_eq!(receipt.disposition, Disposition::Accepted);
    let buy_ref = receipt.order_refs[0].clone();
    run_report(
        &mut fixture,
        &buy_ref,
        VenueReportKind::Filled,
        "2",
        "100",
        "0.2",
        "t-buy",
        "BTCUSDT",
        "gw-s1",
        1,
    );
    let sell = make_proposal(&fixture, &s1, 2, Side::Sell, "120", "1", Product::Spot, "BTCUSDT");
    let receipt = fixture
        .core
        .admit(&sell, &fixture.logical.clone(), &fixture.mono.clone(), None)
        .unwrap();
    assert_eq!(receipt.disposition, Disposition::Accepted);
    let sell_ref = receipt.order_refs[0].clone();
    run_report(
        &mut fixture,
        &sell_ref,
        VenueReportKind::Filled,
        "1",
        "120",
        "0.12",
        "t-sell",
        "BTCUSDT",
        "gw-s1",
        2,
    );

    let book_s1 = fixture.core.ledger().strategy(&s1).unwrap().clone();
    let book_s2 = fixture.core.ledger().strategy(&s2).unwrap().clone();
    assert_eq!(book_s1.assets.balance(&btc).free, cash("2"));
    assert_eq!(book_s1.assets.balance(&btc).reserved, Cash::ZERO);
    assert_eq!(book_s1.assets.balance(&usdt).reserved, Cash::ZERO);
    assert_eq!(book_s1.realized_pnl, cash("19.88"));
    assert_eq!(book_s1.fees_paid, cash("0.32"));
    // s2's sub-account is untouched by s1's trades.
    assert_eq!(book_s2.assets.balance(&btc).free, cash("1"));
    assert_eq!(book_s2.assets.balance(&usdt).free, cash("4000"));
    assert_eq!(book_s2.realized_pnl, Cash::ZERO);
    assert_eq!(book_s2.fees_paid, Cash::ZERO);
    // Conservations: BTC 2 + 2 - 1 = 3, USDT loses fees and the net asset swap.
    fixture.core.check_integrity(&expected_totals()).unwrap();
    fixture
        .core
        .ledger()
        .check_lots(&s1, &btc)
        .unwrap();
    fixture
        .core
        .ledger()
        .check_lots(&s2, &btc)
        .unwrap();
    fixture.core.ledger().check_lots_all().unwrap();
    assert_eq!(
        fixture.core.ledger().total(&usdt).unwrap(),
        cash("9919.68")
    );
    assert_eq!(fixture.core.ledger().total(&btc).unwrap(), cash("3"));
}

#[test]
fn conservation_mismatch_is_rejected_on_the_shared_ledger() {
    let mut fixture = spot_core();
    setup_two_strategies(&mut fixture);
    let mut wrong = expected_totals();
    wrong.insert(asset("USDT"), cash("9999"));
    assert!(fixture.core.check_integrity(&wrong).is_err());
    // No external I/O is needed to prove structural per-strategy invariants.
    fixture.core.ledger().check_invariants().unwrap();
}

#[test]
fn one_proposal_with_two_actions_gets_distinct_client_ordinals() {
    let mut fixture = spot_core();
    setup_two_strategies(&mut fixture);
    let s1 = strategy("s1");
    let mut proposal = make_proposal(&fixture, &s1, 5, Side::Buy, "100", "1", Product::Spot, "BTCUSDT");
    proposal.actions.push(Action::PlaceIoc {
        venue: myrmeon_core::ids::VenueId::new("sim").unwrap(),
        instrument: InstrumentId::new("BTCUSDT").unwrap(),
        product: Product::Spot,
        side: Side::Buy,
        price: Price::parse("100").unwrap(),
        qty: Qty::parse("1").unwrap(),
    });
    let receipt = fixture
        .core
        .admit(&proposal, &fixture.logical.clone(), &fixture.mono.clone(), None)
        .unwrap();
    assert_eq!(receipt.disposition, Disposition::Accepted);
    assert_eq!(receipt.order_refs.len(), 2);
    let first = &receipt.order_refs[0];
    let second = &receipt.order_refs[1];
    assert_ne!(first.logical_order_id, second.logical_order_id);
    assert_ne!(first.client_order_id, second.client_order_id);
    assert_eq!(receipt.accepted_cursor, 3);
    assert_eq!(fixture.core.seq(), receipt.accepted_cursor);
    assert_eq!(fixture.core.next_client_ordinal(), 3);
    // Each action has its own derived order identity at its own action index.
    let expected_first = LogicalOrderId::derive(
        &proposal.decision_key,
        ActionIndex(0),
        &myrmeon_core::ids::VenueId::new("sim").unwrap(),
        &InstrumentId::new("BTCUSDT").unwrap(),
        Side::Buy,
    );
    let expected_second = LogicalOrderId::derive(
        &proposal.decision_key,
        ActionIndex(1),
        &myrmeon_core::ids::VenueId::new("sim").unwrap(),
        &InstrumentId::new("BTCUSDT").unwrap(),
        Side::Buy,
    );
    assert_eq!(first.logical_order_id, expected_first);
    assert_eq!(second.logical_order_id, expected_second);
    // Both reservations are held in the one shared quote sub-account.
    assert_eq!(
        fixture
            .core
            .ledger()
            .strategy(&s1)
            .unwrap()
            .assets
            .balance(&asset("USDT"))
            .reserved,
        cash("200.2")
    );
}
