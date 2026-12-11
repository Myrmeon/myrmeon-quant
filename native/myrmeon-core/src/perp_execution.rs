//! Approved execution valuation and account-wide closing authority for USD-M.
use crate::error::{EconError, Result};
use crate::event::MarketCut;
use crate::fixed::{Cash, Price, Qty};
use crate::ids::{Digest, InstrumentId, Side, StrategyId};
use crate::json::Json;
use crate::perp::PositionSide;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PerpExecutionPolicy {
    pub strategy: StrategyId,
    pub instrument: InstrumentId,
    pub authority_ref: String,
    pub estimate_opening: bool,
    pub close_sides: Vec<PositionSide>,
}

impl PerpExecutionPolicy {
    pub fn from_json(value: &Json) -> Result<Self> {
        value.config_fields(
            "USD-M execution policy",
            &[
                "strategy",
                "instrument",
                "authority_ref",
                "opening_risk",
                "close_position_sides",
            ],
        )?;
        let authority_ref = value.str_field("authority_ref")?.to_owned();
        if authority_ref.trim().is_empty() || authority_ref.len() > 128 {
            return Err(EconError::InvalidInput(
                "USD-M execution policy needs an operator authority reference".into(),
            ));
        }
        let estimate_opening = match value.config_str("opening_risk")? {
            None | Some("HARD_LIMIT") => false,
            Some("VISIBLE_BOOK_ESTIMATE") => true,
            _ => {
                return Err(EconError::InvalidInput(
                    "unsupported USD-M opening risk policy".into(),
                ))
            }
        };
        let mut close_sides = value
            .config_array("close_position_sides")?
            .into_iter()
            .flatten()
            .map(|side| {
                let side = PositionSide::parse(side.as_str().unwrap_or_default())?;
                if side == PositionSide::Both {
                    return Err(EconError::InvalidInput(
                        "close-position authority needs LONG or SHORT".into(),
                    ));
                }
                Ok(side)
            })
            .collect::<Result<Vec<_>>>()?;
        close_sides.sort_unstable();
        if close_sides.windows(2).any(|w| w[0] == w[1])
            || !estimate_opening && close_sides.is_empty()
        {
            return Err(EconError::InvalidInput(
                "empty or repeated USD-M execution authorization".into(),
            ));
        }
        Ok(Self {
            strategy: StrategyId::new(value.str_field("strategy")?)?,
            instrument: InstrumentId::new(value.str_field("instrument")?)?,
            authority_ref,
            estimate_opening,
            close_sides,
        })
    }

    pub fn to_json(&self) -> Json {
        Json::object()
            .set("strategy", Json::str(self.strategy.as_str()))
            .set("instrument", Json::str(self.instrument.as_str()))
            .set("authority_ref", Json::str(&self.authority_ref))
            .set(
                "opening_risk",
                Json::str(if self.estimate_opening {
                    "VISIBLE_BOOK_ESTIMATE"
                } else {
                    "HARD_LIMIT"
                }),
            )
            .set(
                "close_position_sides",
                Json::array(
                    self.close_sides
                        .iter()
                        .map(|side| Json::str(side.as_str()))
                        .collect(),
                ),
            )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PerpEstimate {
    pub price: Price,
    pub cut_digest: Digest,
    pub authority_ref: String,
}

impl PerpEstimate {
    pub fn read(row: &Json) -> Result<Option<Self>> {
        row.config_object("perp_estimate")?
            .map(|estimate| {
                let price = Price::parse(estimate.str_field("price")?)?;
                let authority_ref = estimate.str_field("authority_ref")?.to_owned();
                if !price.is_positive() || authority_ref.trim().is_empty() {
                    return Err(EconError::InvalidJson("invalid USD-M risk estimate".into()));
                }
                Ok(Self {
                    price,
                    cut_digest: Digest::parse_hex(estimate.str_field("cut_digest")?)?,
                    authority_ref,
                })
            })
            .transpose()
    }

    pub fn write(&self, row: Json) -> Json {
        row.set(
            "perp_estimate",
            Json::object()
                .set("price", Json::str(self.price.to_canonical()))
                .set("cut_digest", Json::str(self.cut_digest.hex()))
                .set("authority_ref", Json::str(&self.authority_ref)),
        )
    }
}

/// Visible-book weighted price, rounded upward to the fixed-point tick.
/// It is an admission estimate. Later venue executions can occur at other prices.
pub fn estimate_price(
    book: &MarketCut,
    side: Side,
    qty: Qty,
    price_match: Option<&str>,
) -> Result<Price> {
    if qty.is_zero() || book.bids.is_empty() || book.asks.is_empty() {
        return Err(EconError::InvalidInput(
            "complete visible execution book and positive quantity required".into(),
        ));
    }
    book.validate()?;
    let (same_side, opposite) = match side {
        Side::Buy => (&book.bids, &book.asks),
        Side::Sell => (&book.asks, &book.bids),
    };
    let insufficient =
        || EconError::InvalidInput("visible execution depth is insufficient for this order".into());
    if let Some(mode) = price_match {
        let (mode, level) = match mode.split_once('_') {
            Some((name, "5")) => (name, 5),
            Some((name, "10")) => (name, 10),
            Some((name, "20")) => (name, 20),
            Some(_) => return Err(EconError::InvalidInput("unknown priceMatch level".into())),
            None => (mode, 1),
        };
        let side = match mode {
            "QUEUE" => same_side,
            "OPPONENT" => opposite,
            _ => {
                return Err(EconError::InvalidInput(
                    "unknown priceMatch book side".into(),
                ))
            }
        };
        return side
            .get(level - 1)
            .map(|level| level.price)
            .ok_or_else(insufficient);
    }
    let mut remaining = Cash::from(qty);
    let mut value = Cash::ZERO;
    for level in opposite {
        let consumed = remaining.min(Cash::from(level.qty));
        value = value.checked_add(
            level
                .price
                .mul_qty_ceil(crate::ledger::cash_to_qty(consumed)?)?,
        )?;
        remaining = remaining.checked_sub(consumed)?;
        if remaining.is_zero() {
            let numerator = value
                .raw()
                .checked_mul(crate::fixed::SCALE)
                .ok_or(EconError::Overflow("execution depth estimate"))?;
            let denominator = i128::from(qty.raw());
            let price = numerator / denominator + i128::from(numerator % denominator != 0);
            return i64::try_from(price)
                .map(Price::from_raw)
                .map_err(|_| EconError::Overflow("execution depth estimate price"));
        }
    }
    Err(insufficient())
}
