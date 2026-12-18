//! Polymarket protocol routing. Strategy plans name a result asset; the Adapter
//! chooses the CTF or PositionManager identity for the selected Gamma market.
#[cfg(feature = "polymarket-native")]
pub(crate) mod clob;
#[cfg(feature = "polymarket-native")]
pub(crate) mod ctf_redemption;
pub(crate) mod amounts;
pub(crate) mod feed;
mod nex;
#[cfg(feature = "polymarket-native")]
pub mod positions;
#[cfg(feature = "polymarket-native")]
pub mod receipt;
#[cfg(feature = "polymarket-native")]
pub(crate) mod private_stream;
#[cfg(feature = "polymarket-native")]
pub(crate) mod redemption_tx;
pub mod route;
#[cfg(feature = "polymarket-native")]
pub mod signing;
#[cfg(feature="polymarket-native")]
pub(crate) mod transport;
#[cfg(feature = "polymarket-native")]
pub(crate) mod wake;
#[cfg(feature = "polymarket-native")]
pub(crate) mod wallet;
use myrmeon_core::error::{EconError, Result};
use myrmeon_core::ids::{Digest, InstrumentId};
use myrmeon_core::json::Json;

fn invalid(reason: &str) -> EconError {
    EconError::InvalidInput(format!("Polymarket: {reason}"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarketVersion {
    Ctf,
    PositionManager,
}

impl MarketVersion {
    pub fn position_ledger(self) -> &'static str {
        match self {
            Self::Ctf => "0x4D97DCd97eC945f40cF65F87097ACe5EA0476045",
            Self::PositionManager => "0x006F54F7f9A22e0000CC2AB60031000000ae9fEF",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ctf => "v1",
            Self::PositionManager => "v2",
        }
    }

    fn from_market(row: &Json) -> Result<Self> {
        match row.str_field("version")? {
            "v1" => Ok(Self::Ctf),
            "v2" => Ok(Self::PositionManager),
            _ => Err(invalid("unsupported market.version")),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutcomeAsset {
    pub market_id: String,
    pub condition: String,
    pub asset_id: String,
    pub instrument: InstrumentId,
    pub outcome: String,
    pub outcome_index: usize,
    pub outcome_count: usize,
    pub version: MarketVersion,
    pub negative_risk: Option<bool>,
}

#[cfg(any(feature = "interval", feature = "polymarket-native"))]
pub(crate) fn v2_condition(asset: &OutcomeAsset) -> Result<alloy_primitives::FixedBytes<31>> {
    use alloy_primitives::{B256, U256};
    let condition: B256 = asset
        .condition
        .parse()
        .map_err(|_| invalid("invalid Gamma condition"))?;
    let position = U256::from_str_radix(&asset.asset_id, 10)
        .map_err(|_| invalid("invalid position"))?
        .to_be_bytes::<32>();
    if condition[31] != 0
        || position[..31] != condition[..31]
        || usize::from(position[31]) != asset.outcome_index
    {
        return Err(invalid(
            "V2 position, on-chain outcome and condition disagree",
        ));
    }
    Ok(alloy_primitives::FixedBytes::from_slice(&condition[..31]))
}

fn ids_as_text(rows: &Json) -> Result<Vec<String>> {
    rows.as_array()
        .ok_or_else(|| invalid("expected an ordered array"))?
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .ok_or_else(|| invalid("expected a string item"))
        })
        .collect()
}

fn valid_asset_id(value: &str) -> bool {
    const MAX: &str =
        "115792089237316195423570985008687907853269984665640564039457584007913129639935";
    !value.is_empty()
        && value != "0"
        && !value.starts_with('0')
        && value.bytes().all(|c| c.is_ascii_digit())
        && (value.len() < MAX.len() || (value.len() == MAX.len() && value <= MAX))
}

pub fn market_outcomes(row: &Json) -> Result<Vec<OutcomeAsset>> {
    use std::collections::BTreeSet;
    let version = MarketVersion::from_market(row)?;
    let negative_risk = row.get("negRisk").and_then(Json::as_bool);
    let mid = row.str_field("id")?;
    if mid.is_empty() || !mid.bytes().all(|c| c.is_ascii_digit()) {
        return Err(invalid("invalid Gamma market ID"));
    }
    let condition = row.str_field("conditionId")?.to_ascii_lowercase();
    if condition.len() != 66
        || !condition.starts_with("0x")
        || !condition.as_bytes()[2..].iter().all(u8::is_ascii_hexdigit)
    {
        return Err(invalid("invalid condition ID"));
    }
    let encoded = match version {
        MarketVersion::Ctf => Json::parse(row.str_field("clobTokenIds")?)?,
        MarketVersion::PositionManager => row
            .get("positionIds")
            .cloned()
            .ok_or_else(|| invalid("missing positionIds"))?,
    };
    let ids = ids_as_text(&encoded)?;
    let names = match row.get("outcomes") {
        Some(Json::Str(text)) => ids_as_text(&Json::parse(text)?)?,
        Some(array) => ids_as_text(array)?,
        None => return Err(invalid("missing outcomes")),
    };
    if ids.is_empty()
        || names.len() != ids.len()
        || ids.iter().any(|id| !valid_asset_id(id))
        || names.iter().any(|n| n.trim().is_empty())
        || ids.iter().collect::<BTreeSet<_>>().len() != ids.len()
        || names.iter().collect::<BTreeSet<_>>().len() != names.len()
    {
        return Err(invalid("ambiguous or incomplete outcome mapping"));
    }
    let outcome_count = names.len();
    names
        .into_iter()
        .zip(ids)
        .enumerate()
        .map(|(i, (name, id))| {
            let key = Json::array(vec![
                Json::str("polymarket:polygon:137"),
                Json::str(version.position_ledger()),
                Json::str(&condition),
                Json::str(&id),
            ]);
            let instrument = InstrumentId::new(format!("pm.{}", Digest::of_json(&key).hex()))?;
            Ok(OutcomeAsset {
                market_id: mid.to_owned(),
                condition: condition.clone(),
                asset_id: id,
                instrument,
                outcome: name,
                outcome_index: i,
                outcome_count,
                version,
                negative_risk,
            })
        })
        .collect()
}

impl OutcomeAsset {
    pub fn to_json(&self) -> Result<Json> {
        let route = self.route().map_or_else(
            |e| {
                Json::object()
                    .set("status", Json::str("UNAVAILABLE"))
                    .set("reason", Json::str(e.to_string()))
            },
            |r| r.to_json(),
        );
        let (_, bindings) = myrmeon_core::wire_capabilities::prediction_market_feed(
            &self.instrument,
            "data:public:polymarket",
            1,
        )?;
        let aliases = Json::array(
            bindings
                .into_iter()
                .map(|binding| binding.to_json())
                .collect(),
        );
        Ok(Json::object()
            .set("source_bindings", aliases)
            .set("protocol_route", route)
            .set("index", Json::int(self.outcome_index as i64))
            .set("name", Json::str(&self.outcome))
            .set("asset_id", Json::str(&self.asset_id))
            .set("instrument", Json::str(self.instrument.as_str())))
    }
}

pub fn describe_markets(rows: &Json) -> Result<Json> {
    let rows = rows
        .as_array()
        .ok_or_else(|| invalid("expected a Gamma market page"))?;
    Ok(Json::array(
        rows.iter()
            .map(|row| {
                let mut summary = Json::object();
                for key in [
                    "id",
                    "version",
                    "conditionId",
                    "question",
                    "slug",
                    "active",
                    "closed",
                    "acceptingOrders",
                    "negRisk",
                    "resolutionSource",
                    "resolutionStatus",
                    "umaResolutionStatus",
                    "endDate",
                    "feesEnabled",
                ] {
                    if let Some(v) = row.get(key) {
                        summary = summary.set(key, v.clone());
                    }
                }
                if let Ok(version) = MarketVersion::from_market(row) {
                    let field = match version {
                        MarketVersion::Ctf => "umaResolutionStatus",
                        MarketVersion::PositionManager => "resolutionStatus",
                    };
                    summary = summary.set(
                        "resolution",
                        Json::object()
                            .set("field", Json::str(field))
                            .set("value", row.get(field).cloned().unwrap_or(Json::Null)),
                    );
                }
                match market_outcomes(row).and_then(|claims| {
                    claims
                        .iter()
                        .map(OutcomeAsset::to_json)
                        .collect::<Result<Vec<_>>>()
                }) {
                    Ok(outcomes) => summary
                        .set("mapping", Json::str("RESOLVED"))
                        .set("outcomes", Json::array(outcomes)),
                    Err(e) => summary
                        .set("mapping", Json::str("UNAVAILABLE"))
                        .set("reason", Json::str(e.to_string())),
                }
            })
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn market(v: &str) -> Json {
        Json::object()
            .set("id", Json::str("101"))
            .set("conditionId", Json::str(format!("0x{}", "ab".repeat(32))))
            .set("outcomes", Json::str(r#"["Yes","No"]"#))
            .set("version", Json::str(v))
            .set("clobTokenIds", Json::str(r#"["17","18"]"#))
            .set(
                "positionIds",
                Json::array(vec![Json::str("71"), Json::str("72")]),
            )
    }
    #[test]
    fn version_selects_the_resolution_source_even_if_both_are_present() {
        let rows = ["v1", "v2"].map(|v| {
            market(v)
                .set("umaResolutionStatus", Json::str("ctf-only"))
                .set("resolutionStatus", Json::str("position-only"))
        });
        let out = describe_markets(&Json::array(rows.to_vec())).unwrap();
        let r = out.as_array().unwrap();
        assert_eq!(
            r[0].get("resolution").unwrap().str_field("value").unwrap(),
            "ctf-only"
        );
        assert_eq!(
            r[1].get("resolution").unwrap().str_field("value").unwrap(),
            "position-only"
        );
    }
    #[test]
    fn exchanges_and_custody_are_bound_to_the_resolved_market() {
        let rows = |v: &str, neg: bool| {
            market_outcomes(&market(v).set("negRisk", Json::Bool(neg))).unwrap()
        };
        let a = rows("v1", false)[0].route().unwrap();
        let b = rows("v1", true)[0].route().unwrap();
        let v = rows("v2", false)[0].route().unwrap();
        assert_eq!(
            (a.signing_version, b.signing_version, v.signing_version),
            ("2", "2", "3")
        );
        assert_ne!(a.exchange, b.exchange);
        assert_ne!(a.position_operations, b.position_operations);
        assert_ne!(b.ledger, v.ledger);
        assert_eq!(v, rows("v2", true)[0].route().unwrap());
        assert!(market_outcomes(&market("v1")).unwrap()[0].route().is_err());
    }
    #[test]
    fn coexisting_markets_choose_version_even_when_both_vectors_exist() {
        assert_eq!(market_outcomes(&market("v1")).unwrap()[0].asset_id, "17");
        assert_eq!(market_outcomes(&market("v2")).unwrap()[0].asset_id, "71");
        assert!(market_outcomes(&market("v2").set("positionIds", Json::array(vec![]))).is_err());
        assert!(market_outcomes(&market("v1").set("clobTokenIds", Json::str("[]"))).is_err());
        assert!(market_outcomes(&market("v3")).is_err());
        assert!(market_outcomes(&market("v1").set("version", Json::Null)).is_err());
        assert!(
            market_outcomes(&market("v2").set("positionIds", Json::str(r#"["71","72"]"#))).is_err()
        );
    }
}
