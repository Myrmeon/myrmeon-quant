mod common;
use myrmeon_core::core::EconomicCore;
use myrmeon_core::event::{Action, BuyBudget, Level, TransportKind, VenueReportKind as K};
use myrmeon_core::fixed::{Bps, Cash, Price, Qty};
use myrmeon_core::ids::{InstrumentId, Product, Side};
use myrmeon_core::simulation::{FeeSchedule, SimulatedBook};
use common::*;

fn cash(s: &str) -> Cash {
    Cash::parse(s).unwrap()
}

fn fixture() -> Fixture {
    let mut f = spot_core();
    let mut cfg = config(Product::PredictionClaim, "pm.yes");
    cfg.base = asset("pm.yes");
    cfg.quote = asset("pUSD");
    cfg.descriptor.settlement_assets = vec![cfg.base.clone(), cfg.quote.clone()];
    cfg.fee_bps = Bps(1000);
    f.core = EconomicCore::new(cfg, f.timeline.clone()).unwrap();
    f.core
        .install_spot_instrument(InstrumentId::new("pm.no").unwrap(), asset("pm.no"))
        .unwrap();
    f.core.install_balance(&asset("pUSD"), cash("20")).unwrap();
    f.core
        .allocate(&f.strategy, &asset("pUSD"), cash("20"))
        .unwrap();
    f
}

#[test]
fn improved_price_fills_retain_exact_spend_and_fee_across_replay() {
    let mut f = fixture();
    let opening = f.core.to_state_json();
    f.core.drain_events();
    let mut p = make_proposal(
        &f,
        &f.strategy,
        0,
        Side::Buy,
        "0.70",
        "1",
        Product::PredictionClaim,
        "pm.yes",
    );
    p.actions = vec![Action::BuyFakBudget {
        venue: myrmeon_core::ids::VenueId::new("sim").unwrap(),
        instrument: InstrumentId::new("pm.yes").unwrap(),
        product: Product::PredictionClaim,
        price: Price::parse("0.70").unwrap(),
        total: cash("5.5"),
    }];
    let admission = f
        .core
        .admit_decision(&p, &f.logical, &f.mono, None)
        .unwrap();
    let r = admission
        .submission_refs()
        .first()
        .expect("funded buy")
        .clone();
    assert_eq!(
        r.buy_budget.unwrap(),
        BuyBudget {
            total: cash("5.5"),
            max_principal: cash("5")
        }
    );
    assert!(r.qty.is_zero());
    let b = f
        .core
        .strategy_position(&f.strategy, &r.instrument)
        .unwrap();
    assert!(b.1.is_none());
    let mut t = transport_start(&f, &r, "writer", 1);
    f.core
        .install_transport_fact(&t, &f.logical, &f.mono)
        .unwrap();
    t.writer_sequence = 2;
    t.kind = TransportKind::HandedOff;
    f.core
        .install_transport_fact(&t, &f.logical, &f.mono)
        .unwrap();
    let mut a = fill_report(
        &f,
        &r,
        K::PartiallyFilled,
        "10",
        "0.33333333",
        "0.11",
        "a",
        "pm.yes",
    );
    a.fee_asset = asset("pUSD");
    a.gross_quote = Some(cash("3.333333"));
    f.core.apply_report(&a, &f.logical, &f.mono).unwrap();
    let mut duplicate = a.clone();
    duplicate.provenance = "second-source".into();
    f.core
        .apply_report(&duplicate, &f.logical, &f.mono)
        .unwrap();
    let mut b = fill_report(&f, &r, K::Filled, "5", "0.3333334", "0.22", "b", "pm.yes");
    b.fee_asset = asset("pUSD");
    b.gross_quote = Some(cash("1.666667"));
    f.core.apply_report(&b, &f.logical, &f.mono).unwrap();
    let check = |core: &EconomicCore| {
        let order = core.order(&r.logical_order_id).unwrap();
        assert_eq!(order.filled_qty, cash("15"));
        assert_eq!(order.spent_principal, cash("5"));
        assert_eq!(order.fees, cash("0.33"));
        assert_eq!(order.reserved_cash, Cash::ZERO);
        assert_eq!(order.released, cash("0.17"));
        assert_eq!(order.fills.len(), 2);
        let book = core.ledger().strategy(&f.strategy).unwrap();
        assert_eq!(book.assets.balance(&asset("pUSD")).free, cash("14.67"));
        assert_eq!(book.assets.balance(&asset("pm.yes")).free, cash("15"));
        assert_eq!(
            book.lots.iter().map(|l| l.cost.raw()).sum::<i128>(),
            cash("5").raw()
        );
    };
    check(&f.core);
    let mut restored = EconomicCore::from_state_json(&opening).unwrap();
    let events = f.core.drain_events();
    restored.replay_events(&events).unwrap();
    check(&restored);
    assert_eq!(restored.semantic_digest(), f.core.semantic_digest());
    assert_eq!(
        EconomicCore::from_state_json(&f.core.to_state_json())
            .unwrap()
            .semantic_digest(),
        restored.semantic_digest()
    );
}

#[test]
fn same_visible_book_spends_budget_at_each_level_and_keeps_share_orders_bounded() {
    let mut market = SimulatedBook::default();
    let seq = [("0.25", "8"), ("0.50", "12")].map(|(p, q)| Level {
        price: Price::parse(p).unwrap(),
        qty: Qty::parse(q).unwrap(),
    });
    market.observe(&[], &seq).unwrap();
    let limit = Price::parse("0.50").unwrap();
    let fee = FeeSchedule::default();
    let result = market
        .execute_funded(
            Side::Buy,
            limit,
            Qty::ZERO,
            Some(BuyBudget::fund(cash("5"), Bps(0)).unwrap()),
            &fee,
        )
        .unwrap();
    assert_eq!(result.filled_qty().unwrap(), Qty::parse("14").unwrap());
    assert_eq!(
        result.fills.iter().map(|f| f.principal.raw()).sum::<i128>(),
        cash("5").raw()
    );
    let shares = market
        .execute_ioc(Side::Buy, limit, Qty::parse("2").unwrap(), &fee)
        .unwrap();
    assert_eq!(shares.filled_qty().unwrap(), Qty::parse("2").unwrap());
}

#[test]
fn later_exact_consideration_completes_a_pending_fill_once() {
    let mut f = fixture();
    let opening = f.core.to_state_json();
    let mut p = make_proposal(
        &f,
        &f.strategy,
        0,
        Side::Buy,
        "0.50",
        "2",
        Product::PredictionClaim,
        "pm.yes",
    );
    p.actions = vec![Action::BuyFakBudget {
        venue: myrmeon_core::ids::VenueId::new("sim").unwrap(),
        instrument: InstrumentId::new("pm.yes").unwrap(),
        product: Product::PredictionClaim,
        price: Price::parse("0.50").unwrap(),
        total: cash("5.5"),
    }];
    let r = f
        .core
        .admit_decision(&p, &f.logical, &f.mono, None)
        .unwrap()
        .submission_refs()[0]
        .clone();
    let t = transport_start(&f, &r, "writer", 1);
    f.core
        .install_transport_fact(&t, &f.logical, &f.mono)
        .unwrap();
    let mut fill = fill_report(&f, &r, K::Filled, "20", "0.25", "0.2", "one", "pm.yes");
    fill.fee_asset = asset("pUSD");
    assert!(f.core.apply_report(&fill, &f.logical, &f.mono).is_err());
    assert!(f.core.has_unresolved_settlement());
    assert_eq!(f.core.order(&r.logical_order_id).unwrap().fills.len(), 0);
    let mut exact = fill.clone();
    exact.gross_quote = Some(cash("5"));
    exact.provenance = "confirmed-native-receipt".into();
    f.core.apply_report(&exact, &f.logical, &f.mono).unwrap();
    f.core.apply_report(&fill, &f.logical, &f.mono).unwrap();
    assert!(!f.core.has_unresolved_settlement());
    let order = f.core.order(&r.logical_order_id).unwrap();
    assert_eq!(order.fills.len(), 1);
    assert_eq!(order.spent_principal, cash("5"));
    assert_eq!(order.reserved_cash, Cash::ZERO);
    let ev = f.core.drain_events();
    assert!(ev.iter().any(|e| e
        .payload
        .get("disposition")
        .and_then(myrmeon_core::json::Json::as_str)
        == Some("FILL_PENDING_QUOTE")));
    let mut recovered = EconomicCore::from_state_json(&opening).unwrap();
    recovered.replay_events(&ev).unwrap();
    assert_eq!(f.core.semantic_digest(), recovered.semantic_digest());
}

#[test]
fn live_controlled_share_cap_is_not_converted_to_a_quote_budget() {
    let mut f = fixture();
    let mut cfg = config(Product::PredictionClaim, "pm.yes");
    cfg.descriptor.mode = myrmeon_core::ids::Mode::LiveControlled;
    cfg.base = asset("pm.yes");
    cfg.quote = asset("pUSD");
    cfg.descriptor.settlement_assets = vec![cfg.base.clone(), cfg.quote.clone()];
    f.core = EconomicCore::new(cfg, f.timeline.clone()).unwrap();
    f.core.install_balance(&asset("pUSD"), cash("20")).unwrap();
    f.core
        .allocate(&f.strategy, &asset("pUSD"), cash("20"))
        .unwrap();
    let mut p = make_proposal(
        &f,
        &f.strategy,
        0,
        Side::Buy,
        "0.5",
        "2",
        Product::PredictionClaim,
        "pm.yes",
    );
    p.trigger_key.mode = myrmeon_core::ids::Mode::LiveControlled;
    p.decision_key.trigger_digest = p.trigger_key.digest();
    let receipt = f
        .core
        .admit_decision(&p, &f.logical, &f.mono, None)
        .unwrap();
    assert_eq!(
        receipt.disposition().to_json().str_field("code").unwrap(),
        "PREDICTION_ORDER_TERMS"
    );
    assert!(receipt.submission_refs().is_empty());
    assert_eq!(
        f.core
            .ledger()
            .strategy(&f.strategy)
            .unwrap()
            .assets
            .balance(&asset("pUSD"))
            .free,
        cash("20")
    );
}

#[test]
fn live_spot_defers_full_until_native_quote_and_replays_exact_balance() {
    use myrmeon_core::ids::Mode;
    let mut f = spot_core();
    let mut cfg = config(Product::Spot, "BTCUSDT");
    cfg.descriptor.mode = Mode::Live;
    f.core = EconomicCore::new(cfg, f.timeline.clone()).unwrap();
    f.core.install_balance(&asset("USDT"), cash("120")).unwrap();
    f.core.allocate(&f.strategy, &asset("USDT"), cash("120")).unwrap();
    let opening = f.core.to_state_json();
    let mut p = make_proposal(&f, &f.strategy, 0, Side::Buy, "100", "1", Product::Spot, "BTCUSDT");
    p.trigger_key.mode = Mode::Live;
    p.decision_key.trigger_digest = p.trigger_key.digest();
    let order = f.core.admit_decision(&p, &f.logical, &f.mono, None).unwrap().submission_refs()[0].clone();
    let started = transport_start(&f, &order, "writer", 1);
    f.core.install_transport_fact(&started, &f.logical, &f.mono).unwrap();
    let mut full = fill_report(&f, &order, K::Filled, "1", "99", "0.01", "5", "BTCUSDT");
    full.provenance = "binance:spot-full:order-transact-time".into();
    use myrmeon_core::core::ReportOutcome;
    for _ in 0..2 {
        let result = f.core.apply_report(&full, &f.logical, &f.mono);
        assert!(result.is_err());
        assert_eq!(f.core.report_outcome(&full, result).unwrap(), ReportOutcome::AwaitingSpotQuote);
    }
    let mut invalid = full.clone();
    invalid.account = myrmeon_core::ids::AccountId::new("wrong-account").unwrap();
    let result = f.core.apply_report(&invalid, &f.logical, &f.mono);
    assert!(f.core.report_outcome(&invalid, result).is_err());
    assert_eq!(f.core.order(&order.logical_order_id).unwrap().fills.len(), 0);
    assert!(f.core.has_unresolved_settlement());
    let next = |slot| {
        let mut p = make_proposal(&f, &f.strategy, slot, Side::Buy, "100", "0.1", Product::Spot, "BTCUSDT");
        p.trigger_key.mode = Mode::Live;
        p.decision_key.trigger_digest = p.trigger_key.digest();
        p
    };
    let (during, after) = (next(1), next(2));
    let blocked = f.core.admit_decision(&during, &f.logical, &f.mono, None).unwrap();
    assert_eq!(blocked.disposition().to_json().str_field("code").unwrap(), "FILL_RECONCILIATION_REQUIRED");
    assert!(blocked.submission_refs().is_empty());
    let mut trade = full.clone();
    trade.gross_quote = Some(cash("98.99999999"));
    trade.provenance = "binance:myTrades:trade-time".into();
    trade.time.ticks_ns -= 1;
    f.core.apply_report(&trade, &f.logical, &f.mono).unwrap();
    f.core.apply_report(&trade, &f.logical, &f.mono).unwrap();
    f.core.apply_report(&full, &f.logical, &f.mono).unwrap();
    let record = f.core.order(&order.logical_order_id).unwrap();
    assert_eq!(record.fills.len(), 1);
    assert_eq!(record.fills[0].trade_occurrence_ns, Some(trade.time.ticks_ns));
    assert!(!f.core.has_unresolved_settlement());
    assert_eq!(record.fees, cash("0.01"));
    assert_eq!(f.core.ledger().strategy(&f.strategy).unwrap().assets.balance(&asset("USDT")).free, cash("20.99000001"));
    let admitted = f.core.admit_decision(&after, &f.logical, &f.mono, None).unwrap();
    assert_eq!(admitted.submission_refs().len(), 1, "{:?}", admitted.disposition());
    let mut restored = EconomicCore::from_state_json(&opening).unwrap();
    restored.replay_events(&f.core.drain_events()).unwrap();
    assert_eq!(restored.semantic_digest(), f.core.semantic_digest());
}
