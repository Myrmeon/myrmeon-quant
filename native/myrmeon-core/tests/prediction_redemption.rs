mod common;
use common::{asset, config, spot_core, strategy};
use myrmeon_core::{
    core::EconomicCore, fixed::{Cash, Price}, ids::Product, json::Json,
};

fn cash(value: &str) -> Cash {
    Cash::parse(value).unwrap()
}

#[test]
fn finalized_redemption_splits_shared_wallet_and_survives_both_recovery_paths() {
    for (received, asset_code, pnl) in [
        ("1.25", "pUSD", [cash("-0.315"), cash("-0.21")]),
        ("0", "pUSD", [cash("-1.065"), cash("-0.71")]),
        ("1.25", "USDCe", [Cash::ZERO, Cash::ZERO]),
    ] {
        let mut f = spot_core();
        let mut settings = config(Product::PredictionClaim, "PM.YES");
        settings.base = asset("PM.YES");
        settings.quote = asset("pUSD");
        settings.descriptor.settlement_assets = vec![settings.base.clone(), settings.quote.clone()];
        f.core = EconomicCore::new(settings, f.timeline).unwrap();
        f.core.install_balance(&asset("pUSD"), cash("20")).unwrap();
        for (id, qty, cost) in [("alice", "3", "1.05"), ("bob", "2", "0.70")] {
            let id = strategy(id);
            let quote = asset("pUSD");
            f.core.allocate(&id, &quote, cash("10")).unwrap();
            let ledger = f.core.ledger_mut();
            ledger.strategy_mut(&id).unwrap().assets.reserve(&quote, cash(cost)).unwrap();
            ledger.settle_buy(
                &id, &asset("PM.YES"), &quote, cash(qty), Price::parse("0.35").unwrap(),
                Cash::ZERO, cash(cost), 100, None,
            ).unwrap();
        }
        let opening = f.core.to_state_json();
        f.core.drain_events();
        let owners = Json::array(vec![
            Json::object().set("strategy", Json::str("bob")).set("shares", Json::str("2")),
            Json::object().set("strategy", Json::str("alice")).set("shares", Json::str("3")),
        ]);
        let plan = Json::object()
            .set("wallet", Json::str("0x000000000000000000000000000000000000000a"))
            .set("legs", Json::array(vec![Json::object()
                .set("instrument", Json::str("PM.YES")).set("owners", owners.clone())]));
        let hold = f.core.reserve_prediction_redemption(&plan, &f.logical, &f.mono).unwrap();
        assert!(f.core.only_pending_redemption(hold));
        assert!(!f.core.only_pending_redemption(myrmeon_core::ids::Digest::ZERO));
        assert_eq!(f.core.reserve_prediction_redemption(&plan, &f.logical, &f.mono).unwrap(), hold);
        assert_eq!(f.core.ledger().allocated_free(&asset("PM.YES")).unwrap(), Cash::ZERO);
        assert_eq!(f.core.ledger().allocated_reserved(&asset("PM.YES")).unwrap(), cash("5"));
        let fact = Json::object()
            .set("transaction_id", Json::str("a".repeat(64)))
            .set("wallet", Json::str("0x000000000000000000000000000000000000000a"))
            .set("reservation", Json::str(hold.hex()))
            .set("legs", Json::array(vec![Json::object()
                .set("instrument", Json::str("PM.YES"))
                .set("burned_shares", Json::str("5"))
                .set("collateral_asset", Json::str(asset_code))
                .set("received", Json::str(received))
                .set("fee_asset", Json::str("pUSD"))
                .set("fee", Json::str("0.025"))
                .set("owners", owners)]));
        assert!(f.core.apply_finalized_prediction_redemption(&fact, &f.logical, &f.mono).unwrap());
        assert!(!f.core.only_pending_redemption(hold));
        let journal = f.core.drain_events();
        assert_eq!(journal.len(), 2);
        let mut replayed = EconomicCore::from_state_json(&opening).unwrap();
        replayed.replay_events(&journal).unwrap();
        let snapshotted = EconomicCore::from_state_json(&f.core.to_state_json()).unwrap();
        for mut core in [f.core, replayed, snapshotted] {
            assert!(!core.apply_finalized_prediction_redemption(&fact, &f.logical, &f.mono).unwrap());
            assert_eq!(core.ledger().total(&asset("PM.YES")).unwrap(), Cash::ZERO);
            let expected = if asset_code == "pUSD" { cash("18.225") } else { Cash::ZERO };
            assert_eq!(core.ledger().total(&asset(asset_code)).unwrap(), expected.checked_add(cash(received)).unwrap());
            for (index, id) in ["alice", "bob"].into_iter().enumerate() {
                let book = core.ledger().strategy(&strategy(id)).unwrap();
                assert_eq!(book.realized_pnl, pnl[index]);
                assert!(book.lots.is_empty());
            }
        }
    }
}
