#![cfg(feature = "interval")]
use myrmeon_core::strategy::interval::portfolio::{replay, Request};
use serde_json::{json, Value};

fn pair() -> Value {
    serde_json::from_str(include_str!("../../../examples/interval/portfolio.json")).unwrap()
}
fn check(doc: &Value) -> Result<Value, Box<dyn std::error::Error>> {
    let req: Request = serde_json::from_value(doc.clone())?;
    replay(&req)
}
fn single() -> Value {
    let mut p = pair();
    let s = &mut p["strategies"][0];
    s["hedge"] = Value::Null;
    s["pair_cap"] = Value::Null;
    p
}
fn events<'a>(result: &'a Value, kind: &str) -> Vec<&'a Value> {
    result["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|v| v["event"] == kind)
        .collect()
}

#[test]
fn t11_priority_and_independent_funds() {
    let mut p = single();
    let mut other = p["strategies"][0].clone();
    other["id"] = json!("other");
    other["priority"] = json!(0);
    p["strategies"].as_array_mut().unwrap().push(other);
    p["capital"] = json!("5");
    let x = check(&p).unwrap();
    assert_eq!(events(&x, "FILLED")[0]["owner"], "other");
    assert_eq!(events(&x, "DECISION")[1]["status"], "SHARED_CASH");
    assert_eq!(x["free"], "0.2");
    p["strategies"].as_array_mut().unwrap().reverse();
    assert_eq!(check(&p).unwrap()["events"], x["events"]);
    p["capital"] = json!("10");
    p["max_loss"] = json!("9");
    assert_eq!(
        events(&check(&p).unwrap(), "DECISION")[1]["status"],
        "PORTFOLIO_LOSS"
    );
    p["max_loss"] = json!("10");
    let x = check(&p).unwrap();
    assert_eq!(events(&x, "FOK_UNFILLED").len(), 1);
    assert_eq!(x["free"], "5.2");
    p["tape"][1]["asks"][0][1] = json!("20");
    let x = check(&p).unwrap();
    assert_eq!(events(&x, "FILLED").len(), 2);
    assert_eq!(x["free"], "0.4");
    assert_eq!(x["worst_loss"], "9.6");
}

#[test]
fn t12_confirmed_pair_late_cash_and_duplicate_identity() {
    let mut p = pair();
    let x = check(&p).unwrap();
    assert_eq!(x["scenario_pnl"], json!(["0.4", "0.4"]));
    assert_eq!(x["free"], "0.4");
    assert_eq!(x["status"], "AWAITING_RESULT");
    assert_eq!(x["worst_loss"], "0");
    for winner in ["no", "yes"] {
        p["through_ns"] = json!(900000000);
        p["settlement"] = json!([
            {"id":"r","at_ns":600000000,"winner":winner,"kind":"RESULT"},
            {"id":"a","at_ns":700000000,"winner":winner,"kind":"REDEEMABLE"}]);
        let delayed = check(&p).unwrap();
        assert_eq!(delayed["free"], "0.4");
        assert_eq!(delayed["status"], "REDEEMABLE");
        let fact = json!({"id":"c","at_ns":800000000,"winner":winner,"kind":"CREDIT"});
        p["settlement"]
            .as_array_mut()
            .unwrap()
            .extend([fact.clone(), fact]);
        let paid = check(&p).unwrap();
        assert_eq!(paid["free"], "10.4");
        assert_eq!(paid["credited"], "10");
        assert_eq!(events(&paid, "CREDITED").len(), 1);
        assert_eq!(paid["net_cash_flow"], "0.4");
        assert_eq!(paid, check(&p).unwrap());
        p["settlement"][3]["at_ns"] = json!(800000001);
        assert!(check(&p).is_err());
    }
}

#[test]
fn t12_never_credit_a_missing_or_partial_leg() {
    let mut p = pair();
    p["tape"][0]["asks"][0][1] = json!("6");
    let x = check(&p).unwrap();
    assert_eq!(x["scenario_pnl"], json!(["5.2", "-4.8"]));
    assert_eq!(x["owners"]["pair"]["stopped"], true);
    assert_eq!(x["owners"]["pair"]["unpaired"], "10");
    p["strategies"][0]["hedge"]["tif"] = json!("FAK");
    let partial = check(&p).unwrap();
    assert_eq!(partial["worst_loss"], "1.68");
    assert_eq!(partial["owners"]["pair"]["unpaired"], "4");
    p["strategies"][0]["entry"]["tif"] = json!("FAK");
    p["tape"][1]["asks"][0][1] = json!("6");
    let matched = check(&p).unwrap();
    assert_eq!(matched["scenario_pnl"], json!(["0.24", "0.24"]));
    assert_eq!(matched["owners"]["pair"]["unpaired"], "0");
    p["strategies"][0]["pair_cap"] = json!("0.95");
    assert_eq!(
        events(&check(&p).unwrap(), "DECISION")[1]["status"],
        "PAIR_COST"
    );
}

#[test]
fn t12_inflight_target_and_unknown_keep_reservations() {
    let mut p = single();
    let entry = &mut p["strategies"][0]["entry"];
    entry["sizing"] = json!("TARGET");
    entry["plan"]["actions"][0]["attempts"] = json!(4);
    entry["delay_ns"] = json!(150000000);
    p["through_ns"] = json!(200000000);
    let prefix = check(&p).unwrap();
    assert_eq!(prefix["reserved"], "4.8");
    assert_eq!(prefix["loss_bound_with_reservations"], "4.8");
    assert_eq!(
        prefix["owners"]["pair"]["inventory"]["yes"]["pending_shares"],
        "10"
    );
    assert_eq!(events(&prefix, "DECISION")[1]["status"], "AT_TARGET");
    p["through_ns"] = json!(500000000);
    let x = check(&p).unwrap();
    assert_eq!(events(&x, "FILLED").len(), 1);
    assert_eq!(events(&x, "RESERVED").len(), 1);
    assert_eq!(
        &x["events"].as_array().unwrap()[..3],
        prefix["events"].as_array().unwrap()
    );
    p["strategies"][0]["entry"]["plan"]["sources"]["yes"]["max_age_ns"] = json!(210000000);
    let x = check(&p).unwrap();
    assert_eq!(x["reserved"], "4.8");
    assert_eq!(x["free"], "5.2");
    assert_eq!(x["owners"]["pair"]["unknown"], true);
    assert_eq!(events(&x, "UNKNOWN").len(), 1);
}

#[test]
fn t12_fees_risk_and_expiration() {
    let mut p = pair();
    p["fee_bps"] = json!(500);
    p["strategies"][0]["max_unhedged"] = json!("5.04");
    p["strategies"][0]["pair_cap"] = json!("1.008");
    let x = check(&p).unwrap();
    assert_eq!(x["owners"]["pair"]["fee"], "0.2496");
    assert_eq!(x["scenario_pnl"], json!(["0.1504", "0.1504"]));
    p["strategies"][0]["max_unhedged"] = json!("5");
    assert_eq!(
        events(&check(&p).unwrap(), "DECISION")[0]["status"],
        "UNHEDGED_LIMIT"
    );
    p["fee_bps"] = json!(0);
    p["strategies"][0]["hedge"]["deadline_ns"] = json!(10000000);
    let x = check(&p).unwrap();
    assert_eq!(events(&x, "DECISION")[1]["status"], "EXPIRED");
    assert_eq!(x["worst_loss"], "4.8");
}

#[test]
fn t12_budget_and_tape_identity() {
    let mut p = single();
    let rule = &mut p["strategies"][0]["entry"]["plan"]["actions"][0];
    rule["shares"] = Value::Null;
    rule["total_pusd"] = json!("4.8");
    let duplicate = p["tape"][1].clone();
    p["tape"].as_array_mut().unwrap().push(duplicate);
    let x = check(&p).unwrap();
    assert_eq!(events(&x, "FILLED")[0]["shares"], "10");
    p["tape"][2]["asks"][0][1] = json!("11");
    assert!(check(&p).is_err());
}
