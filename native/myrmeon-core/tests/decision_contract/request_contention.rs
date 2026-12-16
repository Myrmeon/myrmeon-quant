//! The legacy Core keys these tests by decision occurrence, not a UI request ID.
//! Both producers read the same pre-admission state. Only the account writer
//! below owns the mutable Core, as required by the admission contract.
use super::*;
use myrmeon_core::core::DecisionAdmission;
use std::sync::{mpsc, Barrier};

fn race(f: &mut Fixture, requests: [DecisionProposal; 2]) -> Vec<DecisionAdmission> {
    let barrier = Barrier::new(2);
    let (tx, rx) = mpsc::channel();
    std::thread::scope(|scope| {
        for request in requests {
            let (tx, barrier) = (tx.clone(), &barrier);
            scope.spawn(move || {
                barrier.wait();
                tx.send(request).unwrap();
            });
        }
        drop(tx);
        rx.into_iter()
            .map(|p| {
                f.core
                    .admit_decision(&p, &f.logical, &f.mono, None)
                    .unwrap()
            })
            .collect()
    })
}

fn balances(f: &Fixture, symbol: &str, free: &str, reserved: &str) {
    let b = f
        .core
        .ledger()
        .strategy(&f.strategy)
        .unwrap()
        .assets
        .balance(&asset(symbol));
    assert_eq!((b.free, b.reserved), (cash(free), cash(reserved)));
}

#[test]
fn t05_same_key_same_terms_or_conflicting_quantity() {
    for quantity in ["1.00000000", "2"] {
        let mut f = fixture_with(default_limits(), "500", "1");
        let a = single(&f, "trade:first", 0, Side::Buy, "100", "1");
        let b = single(&f, "trade:first", 0, Side::Buy, "100.0", quantity);
        let key = a.decision_key.as_string();
        let result = race(&mut f, [a, b]);
        let first = &result[0];
        let second = &result[1];
        assert_eq!(first.submission_refs().len(), 1);
        let id = first.submission_refs()[0].logical_order_id;
        assert_eq!(f.core.orders().count(), 1);
        assert!(!second.installed && !second.should_submit);
        assert!(second.submission_refs().is_empty());
        let original = f.core.decision(&key).unwrap();
        assert_eq!(original.receipt.disposition, Disposition::Accepted);
        assert_eq!(original.receipt.order_refs[0].logical_order_id, id);
        if quantity == "2" {
            assert_eq!(
                second.receipt.disposition,
                Disposition::Conflict {
                    code: "SAME_KEY_DIFFERENT_PAYLOAD".into(),
                }
            );
            assert!(second.order_refs().is_empty());
            assert!(f.core.strategy_identity_conflicted(&f.strategy));
        } else {
            assert_eq!(second.receipt.disposition, Disposition::Duplicate);
            assert_eq!(second.order_refs()[0].logical_order_id, id);
        }
        let winner = f.core.order(&id).unwrap();
        if winner.reserved_cash == cash("200.2") {
            assert_eq!(quantity, "2");
            balances(&f, "USDT", "299.8", "200.2");
        } else {
            balances(&f, "USDT", "399.9", "100.1");
        }
    }
}

#[test]
fn t06_distinct_keys_identical_terms_compete_for_cash_including_fees() {
    for (allocation, expected, free, reserved) in [
        ("200.19999999", 1, "100.09999999", "100.1"),
        ("200.2", 2, "0", "200.2"),
        ("200.20000001", 2, "0.00000001", "200.2"),
    ] {
        let mut f = fixture_with(default_limits(), allocation, "1");
        let requests = ["trade:a", "trade:b"].map(|key| single(&f, key, 0, Side::Buy, "100", "1"));
        let result = race(&mut f, requests);
        assert_eq!(f.core.orders().count(), expected);
        assert_eq!(result[0].submission_refs().len(), 1);
        if expected == 2 {
            assert_eq!(result[1].submission_refs().len(), 1);
            let a = &result[0].submission_refs()[0];
            let b = &result[1].submission_refs()[0];
            assert_ne!(a.logical_order_id, b.logical_order_id);
            assert_ne!(a.client_order_id, b.client_order_id);
        } else {
            assert_eq!(
                result[1].receipt.disposition,
                Disposition::Rejected {
                    code: "INSUFFICIENT_FUNDS".into(),
                }
            );
            assert!(result[1].submission_refs().is_empty());
        }
        balances(&f, "USDT", free, reserved);
    }
}

#[test]
fn t06_distinct_keys_cannot_sell_the_same_inventory_twice() {
    let mut f = fixture_with(default_limits(), "1000", "1");
    let requests = ["trade:a", "trade:b"].map(|key| single(&f, key, 0, Side::Sell, "100", "1"));
    let result = race(&mut f, requests);
    assert_eq!(result[0].submission_refs().len(), 1);
    assert_eq!(
        result[1].receipt.disposition,
        Disposition::Rejected {
            code: "INSUFFICIENT_INVENTORY".into(),
        }
    );
    assert!(result[1].submission_refs().is_empty());
    assert_eq!(f.core.orders().count(), 1);
    balances(&f, "BTC", "0", "1");
}

#[test]
fn t05_rejected_key_stays_rejected_after_balance_increases() {
    let mut f = fixture_with(default_limits(), "100", "1");
    let old = single(&f, "trade:old", 0, Side::Buy, "100", "1");
    let fresh = single(&f, "trade:new", 0, Side::Buy, "100", "1");
    let rejected = Disposition::Rejected {
        code: "INSUFFICIENT_FUNDS".into(),
    };
    let first = f
        .core
        .admit_decision(&old, &f.logical, &f.mono, None)
        .unwrap();
    assert_eq!(first.receipt.disposition, rejected);
    f.core
        .allocate(&f.strategy, &asset("USDT"), cash("1"))
        .unwrap();
    let retry = f
        .core
        .admit_decision(&old, &f.logical, &f.mono, None)
        .unwrap();
    assert!(retry.duplicate && !retry.installed && !retry.should_submit);
    assert!(retry.order_refs().is_empty());
    let stored = f.core.decision(&old.decision_key.as_string()).unwrap();
    assert_eq!(stored.receipt.disposition, rejected);
    balances(&f, "USDT", "101", "0");
    let next = f
        .core
        .admit_decision(&fresh, &f.logical, &f.mono, None)
        .unwrap();
    assert_eq!(next.submission_refs().len(), 1);
    balances(&f, "USDT", "0.9", "100.1");
}
