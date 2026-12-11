#![cfg(feature = "polymarket-native")]
use myrmeon_core::json::Json;
use myrmeon_runtime::polymarket::{
    market_outcomes,
    positions::{prepare, PositionOperation::*},
    MarketVersion,
};

#[test]
fn position_operations_have_distinct_targets_units_and_abi() {
    let vectors = Json::parse(include_str!("fixtures/polymarket-positions.json")).unwrap();
    for row in vectors.as_array().unwrap() {
        let claims = market_outcomes(row.get("market").unwrap()).unwrap();
        let claim = &claims[1];
        let op = match row.str_field("op").unwrap() {
            "split" => SplitPair(1234567),
            "merge" => MergePair(1234567),
            "redeem" if claim.version == MarketVersion::PositionManager => RedeemExact(1234567),
            "redeem" => RedeemFullCondition,
            other => panic!("invalid fixture {other}"),
        };
        let call = prepare(claim, op).unwrap();
        assert_eq!(
            call.to.to_checksum(None).to_lowercase(),
            row.str_field("target").unwrap().to_lowercase()
        );
        assert_eq!(
            format!("0x{}", myrmeon_core::sha256::hex(&call.data)),
            row.str_field("calldata").unwrap()
        );
        let wrong = if claim.version == MarketVersion::Ctf {
            RedeemExact(1)
        } else {
            RedeemFullCondition
        };
        assert!(prepare(claim, wrong).is_err());
    }
}
