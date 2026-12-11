#![cfg(feature = "polymarket-native")]

use myrmeon_core::fixed::{Cash, Price, Qty};
use myrmeon_core::ids::Digest;
use myrmeon_core::json::Json;
use myrmeon_runtime::polymarket::{
    market_outcomes,
    signing::{l2_signature, signed_fak, FakTarget},
};
use k256::ecdsa::SigningKey;

#[test]
fn official_shape_matches_independent_eip712_and_hmac_for_each_venue_route() {
    let vectors = Json::parse(include_str!("fixtures/polymarket-eoa.json")).unwrap();
    let secret = Digest::of(b"Myrmeon public Polymarket EOA vector 2026");
    let signer = SigningKey::from_slice(secret.as_bytes()).unwrap();
    let price = Price::parse("0.50").unwrap();
    let tick = Price::parse("0.01").unwrap();
    for row in vectors.get("examples").unwrap().as_array().unwrap() {
        let meta = Json::object()
            .set("id", Json::str("109"))
            .set("version", row.get("version").unwrap().clone())
            .set("negRisk", row.get("negative_risk").unwrap().clone())
            .set("conditionId", Json::str(format!("0x{:064x}", 512)))
            .set("outcomes", Json::str(r#"["Yes","No"]"#))
            .set("clobTokenIds", Json::str(r#"["17","18"]"#))
            .set(
                "positionIds",
                Json::array(vec![Json::str("512"), Json::str("513")]),
            );
        let assets = market_outcomes(&meta).unwrap();
        let target = match row.str_field("side").unwrap() {
            "BUY" => FakTarget::BuyCollateral(Cash::parse("5").unwrap()),
            "SELL" => FakTarget::SellShares(Qty::parse("10").unwrap()),
            side => panic!("invalid fixture side {side}"),
        };
        let signed = signed_fak(
            &assets[0],
            target,
            price,
            tick,
            134217731,
            1700000000123,
            "00000000-0000-0000-0000-000000000000",
            &signer,
        )
        .unwrap();
        assert_eq!(signed.order_hash, row.str_field("order_hash").unwrap());
        assert_eq!(signed.body, row.str_field("body").unwrap());
        let l2 = l2_signature(
            b"public-fixture-only",
            1700000000,
            "POST",
            "/order",
            signed.body.as_bytes(),
        )
        .unwrap();
        assert_eq!(l2, row.str_field("l2").unwrap());
    }
}
