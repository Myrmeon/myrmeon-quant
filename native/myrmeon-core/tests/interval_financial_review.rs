#![cfg(feature = "interval")]
use myrmeon_core::strategy::interval::quote::{quote, Buy};
use serde_json::json;

fn request() -> Buy {
    serde_json::from_value(json!({
        "intent_id":"price-priority","decision_ns":1,"arrival_ns":3,"book_ns":2,
        "max_age_ns":1,"tick":"0.01","impact":"0","cash":"1",
        "fee_model":"prediction-taker/1","fee_bps":0,"limit":"0.50","minimum":"1",
        "tif":"FOK","total_pusd":"1","asks":[["0.33","4"]]
    }))
    .unwrap()
}

#[test]
fn deeper_ask_cannot_change_fok_with_unexhausted_best() {
    let mut b = request();
    let one = quote(&b).unwrap();
    b.asks.push(("0.5".into(), "4".into()));
    let two = quote(&b).unwrap();
    assert_eq!(one["fills"], two["fills"], "{one} vs {two}");
}

#[test]
fn no_positive_fill_with_zero_principal() {
    let mut b = request();
    b.total_pusd = None;
    b.shares = Some("1".into());
    b.tif = "FAK".into();
    b.asks[0].1 = "0.00000001".into();
    let v = quote(&b).unwrap();
    assert_eq!(v["qty"], "0");
    assert_eq!(v["cash_after"], "1");
}

#[test]
fn portfolio_cannot_spend_rounding_dust_on_worse_ask() {
    use myrmeon_core::strategy::interval::portfolio::replay;
    let mut p: serde_json::Value =
        serde_json::from_str(include_str!("../../../examples/interval/portfolio.json")).unwrap();
    let s = &mut p["strategies"][0];
    s["hedge"] = json!(null);
    s["pair_cap"] = json!(null);
    let plan = &mut s["entry"]["plan"];
    plan["actions"][0]["shares"] = json!(null);
    plan["actions"][0]["total_pusd"] = json!("1");
    plan["nodes"][1]["value"] = json!("0.5");
    p["tape"][1]["event"]["value"] = json!("0.33");
    p["tape"][1]["asks"] = json!([["0.33", "4"], ["0.50", "4"]]);
    let output = replay(&serde_json::from_value(p).unwrap()).unwrap();
    assert!(
        output["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["event"] == "FOK_UNFILLED"),
        "{output}"
    );
    assert_eq!(output["free"], "10");
    assert_eq!(output["reserved"], "0");
}

#[test]
fn fully_consumed_best_still_permits_next_level() {
    let mut b = request();
    b.asks = vec![("0.33".into(), "1".into()), ("0.50".into(), "4".into())];
    let v = quote(&b).unwrap();
    assert_eq!(v["state"], "FILLED");
    assert_eq!(v["qty"], "2.34");
    assert_eq!(v["spent"], "1");
}
