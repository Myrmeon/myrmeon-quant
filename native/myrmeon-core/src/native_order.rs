//! Venue-native order terms carried unchanged from proposal to reconciliation.
use crate::error::{EconError, Result};
use crate::fixed::{Cash, Price, Qty};
use crate::ids::{Product, Side, VenueId};
use crate::json::Json;

// Declare the wire field names and types together so a new term cannot silently
// disappear between a proposal, its durable installation and adapter frames.
macro_rules! native_order {
    ($( $field:ident : $type:ty => $decode:expr, $encode:expr; )*) => {
        #[derive(Debug, Clone, Default, PartialEq, Eq)]
        pub struct NativeOrder {
            pub order_type: String,
            $(pub $field: Option<$type>,)*
        }

        impl NativeOrder {
            pub fn from_json(value: &Json) -> Result<Self> {
                value.config_fields("native_order", &["order_type", $(stringify!($field)),*])?;
                Ok(Self {
                    order_type: value.str_field("order_type")?.to_owned(),
                    $($field: ($decode)(value, stringify!($field))?,)*
                })
            }

            pub fn to_json(&self) -> Json {
                let row = Json::object().set("order_type", Json::str(&self.order_type));
                $(let row = match &self.$field {
                    Some(value) => row.set(stringify!($field), ($encode)(value)),
                    None => row,
                };)*
                row
            }
        }
    };
}

fn read_string(value: &Json, key: &str) -> Result<Option<String>> {
    Ok(value.config_str(key)?.map(str::to_owned))
}

fn read_price(value: &Json, key: &str) -> Result<Option<Price>> {
    value.config_str(key)?.map(Price::parse).transpose()
}

fn read_cash(value: &Json, key: &str) -> Result<Option<Cash>> {
    value.config_str(key)?.map(Cash::parse).transpose()
}

fn read_qty(value: &Json, key: &str) -> Result<Option<Qty>> {
    value.config_str(key)?.map(Qty::parse).transpose()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcoLeg {
    pub order_type: String,
    pub price: Option<Price>,
    pub time_in_force: Option<String>,
    pub trigger_price: Option<Price>,
    pub trailing_delta: Option<i64>,
    pub iceberg_qty: Option<Qty>,
}

impl OcoLeg {
    pub fn from_json(value: &Json) -> Result<Self> {
        value.config_fields(
            "OCO leg",
            &[
                "order_type",
                "price",
                "time_in_force",
                "trigger_price",
                "trailing_delta",
                "iceberg_qty",
            ],
        )?;
        Ok(Self {
            order_type: value.str_field("order_type")?.into(),
            price: read_price(value, "price")?,
            time_in_force: read_string(value, "time_in_force")?,
            trigger_price: read_price(value, "trigger_price")?,
            trailing_delta: value.config_int("trailing_delta")?,
            iceberg_qty: read_qty(value, "iceberg_qty")?,
        })
    }

    pub fn to_json(&self) -> Json {
        let row = Json::object().set("order_type", Json::str(&self.order_type));
        [
            ("price", self.price.map(|v| Json::str(v.to_canonical()))),
            ("time_in_force", self.time_in_force.as_ref().map(Json::str)),
            (
                "trigger_price",
                self.trigger_price.map(|v| Json::str(v.to_canonical())),
            ),
            ("trailing_delta", self.trailing_delta.map(Json::int)),
            (
                "iceberg_qty",
                self.iceberg_qty.map(|v| Json::str(v.to_canonical())),
            ),
        ]
        .into_iter()
        .filter_map(|(key, value)| value.map(|v| (key, v)))
        .fold(row, |row, (key, value)| row.set(key, value))
    }

    fn read(value: &Json, key: &str) -> Result<Option<Box<Self>>> {
        value
            .config_object(key)?
            .map(Self::from_json)
            .transpose()
            .map(|leg| leg.map(Box::new))
    }

    fn is_upper_family(&self) -> bool {
        matches!(
            self.order_type.as_str(),
            "LIMIT_MAKER" | "TAKE_PROFIT" | "TAKE_PROFIT_LIMIT"
        )
    }

    fn validate(&self, venue: &VenueId, side: Side) -> Result<()> {
        let terms = NativeOrder {
            order_type: self.order_type.clone(),
            time_in_force: self.time_in_force.clone(),
            trigger_price: self.trigger_price,
            trailing_delta: self.trailing_delta,
            iceberg_qty: self.iceberg_qty,
            ..NativeOrder::default()
        };
        if terms.has_limit_price(Product::Spot) != self.price.is_some()
            || self.price.is_some_and(|price| !price.is_positive())
        {
            return Err(EconError::InvalidInput(
                "OCO leg price must match its order type".into(),
            ));
        }
        terms.validate(venue, Product::Spot, side, false, false)
    }
}

native_order! {
    time_in_force: String => read_string, |v: &String| Json::str(v);
    trigger_price: Price => read_price, |v: &Price| Json::str(v.to_canonical());
    trailing_delta: i64 => Json::config_int, |v: &i64| Json::int(*v);
    activation_price: Price => read_price, |v: &Price| Json::str(v.to_canonical());
    callback_rate: Cash => read_cash, |v: &Cash| Json::str(v.to_canonical());
    working_type: String => read_string, |v: &String| Json::str(v);
    price_protect: bool => Json::config_bool, |v: &bool| Json::Bool(*v);
    iceberg_qty: Qty => read_qty, |v: &Qty| Json::str(v.to_canonical());
    self_trade_prevention_mode: String => read_string, |v: &String| Json::str(v);
    position_side: String => read_string, |v: &String| Json::str(v);
    good_till_date: i64 => Json::config_int, |v: &i64| Json::int(*v);
    price_match: String => read_string, |v: &String| Json::str(v);
    close_position: bool => Json::config_bool, |v: &bool| Json::Bool(*v);
    quote_order_qty: Cash => read_cash, |v: &Cash| Json::str(v.to_canonical());
    quote_notional_limit: Cash => read_cash, |v: &Cash| Json::str(v.to_canonical());
    post_only: bool => Json::config_bool, |v: &bool| Json::Bool(*v);
    expiration: i64 => Json::config_int, |v: &i64| Json::int(*v);
    peg_price_type: String => read_string, |v: &String| Json::str(v);
    peg_offset_type: String => read_string, |v: &String| Json::str(v);
    peg_offset_value: i64 => Json::config_int, |v: &i64| Json::int(*v);
    strategy_id: i64 => Json::config_int, |v: &i64| Json::int(*v);
    strategy_type: i64 => Json::config_int, |v: &i64| Json::int(*v);
    sor: bool => Json::config_bool, |v: &bool| Json::Bool(*v);
    above: Box<OcoLeg> => OcoLeg::read, |v: &Box<OcoLeg>| v.to_json();
    below: Box<OcoLeg> => OcoLeg::read, |v: &Box<OcoLeg>| v.to_json();
    working: Box<OcoLeg> => OcoLeg::read, |v: &Box<OcoLeg>| v.to_json();
    pending: Box<OcoLeg> => OcoLeg::read, |v: &Box<OcoLeg>| v.to_json();
    working_qty: Qty => read_qty, |v: &Qty| Json::str(v.to_canonical());
    pending_qty: Qty => read_qty, |v: &Qty| Json::str(v.to_canonical());
}

impl NativeOrder {
    pub const FIELD: &str = "native_order";
    pub const CAPABILITY: &str = "VENUE_NATIVE_ORDER";
    /// A research-only projection. Never qualifies for a venue execution grant.
    pub const PREDICTION_REPLAY: &str = "PREDICTION_IMMEDIATE_REPLAY";

    pub fn perp_position_side(&self) -> Result<crate::perp::PositionSide> {
        self.position_side.as_deref().map(crate::perp::PositionSide::parse).transpose()
            .map(|value| value.unwrap_or_default())
    }

    pub fn read(value: &Json) -> Result<Option<Self>> {
        value
            .config_object(Self::FIELD)?
            .map(Self::from_json)
            .transpose()
    }

    pub fn write(&self, row: Json) -> Json {
        row.set(Self::FIELD, self.to_json())
    }

    /// A limit price has a venue-enforced execution constraint. For other
    /// orders the proposal price is a risk valuation only.
    pub fn has_limit_price(&self, product: Product) -> bool {
        self.peg_price_type.is_none() && self.price_match.is_none() && self.is_limit_type(product)
    }

    pub fn is_limit_type(&self, product: Product) -> bool {
        match product {
            Product::PredictionClaim => true,
            Product::Spot => matches!(
                self.order_type.as_str(),
                "LIMIT" | "LIMIT_MAKER" | "STOP_LOSS_LIMIT" | "TAKE_PROFIT_LIMIT"
            ),
            Product::Perpetual => {
                matches!(self.order_type.as_str(), "LIMIT" | "STOP" | "TAKE_PROFIT")
            }
        }
    }

    pub fn leg_bound(&self) -> Option<Price> {
        [&self.above, &self.below]
            .into_iter()
            .flatten()
            .filter_map(|leg| leg.price)
            .max()
    }

    pub fn list_leg_prices(&self) -> impl Iterator<Item = Price> + '_ {
        [&self.working, &self.pending, &self.above, &self.below]
            .into_iter()
            .flatten()
            .filter_map(|leg| leg.price)
    }

    pub fn exchange_order_count(&self) -> usize {
        match self.order_type.as_str() {
            "OCO" | "OTO" => 2,
            "OTOCO" => 3,
            _ => 1,
        }
    }

    /// A sequential same-side list can fill the working leg and one pending leg.
    /// The mutually exclusive pending pair contributes its greatest price.
    pub fn list_principal(&self, valuation: Price, size: Qty) -> Result<Option<Cash>> {
        match self.order_type.as_str() {
            "OCO" => Ok(Some(
                self.leg_bound()
                    .unwrap_or(valuation)
                    .max(valuation)
                    .mul_qty_ceil(size)?,
            )),
            "OTO" | "OTOCO" => {
                let (Some(working), Some(working_qty), Some(pending_qty)) =
                    (&self.working, self.working_qty, self.pending_qty)
                else {
                    return Err(EconError::InvalidInput(
                        "missing sequential order list terms".into(),
                    ));
                };
                if working_qty.checked_add(pending_qty)? != size {
                    return Err(EconError::InvalidInput(
                        "strategy quantity must equal working and pending quantities".into(),
                    ));
                }
                let working_principal = working
                    .price
                    .unwrap_or(valuation)
                    .mul_qty_ceil(working_qty)?;
                let pending_price = self
                    .pending
                    .as_ref()
                    .and_then(|leg| leg.price)
                    .or_else(|| self.leg_bound())
                    .unwrap_or(valuation);
                Ok(Some(
                    working_principal.checked_add(pending_price.mul_qty_ceil(pending_qty)?)?,
                ))
            }
            _ => Ok(None),
        }
    }

    fn validate_oco(&self, venue: &VenueId, side: Side, with_budget: bool) -> Result<()> {
        let (Some(above), Some(below)) = (&self.above, &self.below) else {
            return Err(EconError::InvalidInput(
                "OCO needs an above leg and a below leg".into(),
            ));
        };
        let stop_leg = if above.is_upper_family() {
            below
        } else {
            above
        };
        if with_budget
            || above.is_upper_family() == below.is_upper_family()
            || !matches!(
                stop_leg.order_type.as_str(),
                "STOP_LOSS" | "STOP_LOSS_LIMIT"
            )
        {
            return Err(EconError::InvalidInput(
                "OCO needs one limit-maker or take-profit leg and one stop-loss leg".into(),
            ));
        }
        above.validate(venue, side)?;
        below.validate(venue, side)
    }

    pub fn iceberg_quantities(&self) -> impl Iterator<Item = Qty> + '_ {
        self.iceberg_qty
            .into_iter()
            .chain(self.above.iter().filter_map(|leg| leg.iceberg_qty))
            .chain(self.below.iter().filter_map(|leg| leg.iceberg_qty))
            .chain(self.working.iter().filter_map(|leg| leg.iceberg_qty))
            .chain(self.pending.iter().filter_map(|leg| leg.iceberg_qty))
    }

    pub fn validate(
        &self,
        venue: &VenueId,
        product: Product,
        side: Side,
        with_budget: bool,
        reduce_only: bool,
    ) -> Result<()> {
        let order_type = self.order_type.as_str();
        let tif = self.time_in_force.as_deref();
        let invalid = |message: &str| EconError::InvalidInput(message.into());
        if self.trigger_price.is_some_and(|p| !p.is_positive())
            || self.activation_price.is_some_and(|p| !p.is_positive())
        {
            return Err(invalid(
                "native trigger and activation prices must be positive",
            ));
        }
        let fields = self.to_json();
        match (venue.as_str(), product) {
            ("binance" | "binance-spot", Product::Spot) => {
                if order_type == "OCO" {
                    fields.config_fields(
                        "Binance Spot OCO terms",
                        &["order_type", "above", "below", "self_trade_prevention_mode"],
                    )?;
                    return self.validate_oco(venue, side, with_budget);
                }
                if matches!(order_type, "OTO" | "OTOCO") {
                    let fields_common = [
                        "order_type",
                        "working",
                        "working_qty",
                        "pending_qty",
                        "self_trade_prevention_mode",
                    ];
                    let pending_fields: &[&str] = if order_type == "OTO" {
                        &["pending"]
                    } else {
                        &["above", "below"]
                    };
                    let fields_allowed: Vec<_> = fields_common
                        .into_iter()
                        .chain(pending_fields.iter().copied())
                        .collect();
                    fields.config_fields("Binance Spot sequential list terms", &fields_allowed)?;
                    let (Some(working), Some(working_qty), Some(pending_qty)) =
                        (&self.working, self.working_qty, self.pending_qty)
                    else {
                        return Err(invalid("sequential list needs working and pending sizes"));
                    };
                    if with_budget
                        || working_qty.is_zero()
                        || pending_qty.is_zero()
                        || !matches!(working.order_type.as_str(), "LIMIT" | "LIMIT_MAKER")
                        || working.iceberg_qty.is_some_and(|qty| qty >= working_qty)
                        || [&self.pending, &self.above, &self.below]
                            .into_iter()
                            .flatten()
                            .any(|leg| leg.iceberg_qty.is_some_and(|qty| qty >= pending_qty))
                    {
                        return Err(invalid("invalid sequential list working or pending terms"));
                    }
                    working.validate(venue, side)?;
                    return if order_type == "OTO" {
                        self.pending
                            .as_ref()
                            .ok_or_else(|| invalid("OTO needs a pending leg"))?
                            .validate(venue, side)
                    } else {
                        self.validate_oco(venue, side, false)
                    };
                }
                fields.config_fields(
                    "Binance Spot terms",
                    &[
                        "order_type",
                        "time_in_force",
                        "trigger_price",
                        "trailing_delta",
                        "iceberg_qty",
                        "self_trade_prevention_mode",
                        "strategy_id",
                        "strategy_type",
                        "sor",
                        "quote_notional_limit",
                        "quote_order_qty",
                        "peg_price_type",
                        "peg_offset_type",
                        "peg_offset_value",
                    ],
                )?;
                let conditional = matches!(
                    order_type,
                    "STOP_LOSS" | "STOP_LOSS_LIMIT" | "TAKE_PROFIT" | "TAKE_PROFIT_LIMIT"
                );
                let limit = self.is_limit_type(product);
                if !conditional && !limit && order_type != "MARKET" {
                    return Err(EconError::Unsupported("Binance Spot single-order type"));
                }
                if conditional != (self.trigger_price.is_some() || self.trailing_delta.is_some())
                    || self.trailing_delta.is_some_and(|n| n <= 0)
                    || (limit && order_type != "LIMIT_MAKER") != tif.is_some()
                    || tif.is_some_and(|s| !matches!(s, "GTC" | "IOC" | "FOK"))
                    || self.iceberg_qty.is_some_and(|q| {
                        q.is_zero() || !limit || (tif != Some("GTC") && order_type != "LIMIT_MAKER")
                    })
                    || self.sor.is_some()
                        && (order_type != "LIMIT"
                            || self.iceberg_qty.is_some()
                            || self.quote_notional_limit.is_some()
                            || self.peg_price_type.is_some()
                            || !matches!(tif, Some("GTC" | "IOC")))
                    || self.strategy_id.is_some_and(|n| n < 0)
                    || self.strategy_type.is_some_and(|n| n < 1_000_000)
                {
                    return Err(invalid("invalid Binance Spot native order terms"));
                }
                if self.peg_price_type.as_deref().is_some_and(|mode| {
                    !limit
                        || !matches!(mode, "PRIMARY_PEG" | "MARKET_PEG")
                        || order_type == "LIMIT_MAKER" && mode != "PRIMARY_PEG"
                        || order_type == "LIMIT" && mode == "PRIMARY_PEG" && tif != Some("GTC")
                }) || self.peg_offset_type.is_some() != self.peg_offset_value.is_some()
                    || self
                        .peg_offset_type
                        .as_deref()
                        .is_some_and(|kind| self.peg_price_type.is_none() || kind != "PRICE_LEVEL")
                    || self
                        .peg_offset_value
                        .is_some_and(|value| !(0..=100).contains(&value))
                {
                    return Err(invalid("invalid Binance Spot peg mode or offset"));
                }
                if self.quote_notional_limit.is_some_and(|cap| {
                    !cap.is_positive() || order_type == "LIMIT_MAKER" || side != Side::Buy
                }) {
                    return Err(invalid(
                        "quote_notional_limit requires a positive cap on an eligible Spot order",
                    ));
                }
                if self.quote_order_qty.is_some_and(|qty| {
                    !qty.is_positive()
                        || order_type != "MARKET"
                        || side != Side::Buy
                        || self.quote_notional_limit.is_some()
                }) {
                    return Err(invalid("quote_order_qty requires a Spot MARKET buy with a positive quote principal"));
                }
                if with_budget
                    || side == Side::Buy
                        && !self.has_limit_price(product)
                        && self.quote_notional_limit.is_none()
                        && self.quote_order_qty.is_none()
                {
                    return Err(EconError::Unsupported("unbounded Binance Spot buy debit"));
                }
            }
            ("binance" | "binance-usdm", Product::Perpetual) => {
                fields.config_fields(
                    "Binance USD-M terms",
                    &[
                        "order_type",
                        "time_in_force",
                        "trigger_price",
                        "activation_price",
                        "callback_rate",
                        "working_type",
                        "price_protect",
                        "self_trade_prevention_mode",
                        "position_side",
                        "good_till_date",
                        "price_match",
                        "close_position",
                    ],
                )?;
                let conditional = matches!(
                    order_type,
                    "STOP" | "STOP_MARKET" | "TAKE_PROFIT" | "TAKE_PROFIT_MARKET"
                );
                let trailing = order_type == "TRAILING_STOP_MARKET";
                let limit = self.is_limit_type(product);
                if !conditional && !trailing && !limit && order_type != "MARKET" {
                    return Err(EconError::Unsupported("Binance USD-M single-order type"));
                }
                if conditional != self.trigger_price.is_some()
                    || trailing != self.callback_rate.is_some()
                    || !trailing && self.activation_price.is_some()
                    || !conditional && self.price_protect.is_some()
                    || !conditional && !trailing && self.working_type.is_some()
                    || self
                        .working_type
                        .as_deref()
                        .is_some_and(|s| !matches!(s, "MARK_PRICE" | "CONTRACT_PRICE"))
                    || limit != tif.is_some()
                    || tif.is_some_and(|s| {
                        !matches!(s, "GTC" | "IOC" | "FOK" | "GTX" | "GTD")
                            && !(s == "RPI" && order_type == "LIMIT")
                    })
                    || (tif == Some("GTD")) != self.good_till_date.is_some()
                    || self.good_till_date.is_some_and(|n| n <= 0)
                    || with_budget
                    || self.price_match.as_deref().is_some_and(|mode| {
                        !limit
                            || !matches!(
                                mode,
                                "OPPONENT"
                                    | "OPPONENT_5"
                                    | "OPPONENT_10"
                                    | "OPPONENT_20"
                                    | "QUEUE"
                                    | "QUEUE_5"
                                    | "QUEUE_10"
                                    | "QUEUE_20"
                            )
                    })
                {
                    return Err(invalid("invalid Binance USD-M native order terms"));
                }
                let position_side = self.perp_position_side()?;
                if position_side != crate::perp::PositionSide::Both && reduce_only && !position_side.reduces(side) {
                    return Err(invalid("hedge position side must match the reduction direction"));
                }
                let closes = self.close_position == Some(true);
                if self.close_position.is_some() && (!closes || !matches!(order_type, "STOP_MARKET" | "TAKE_PROFIT_MARKET")
                    || position_side != crate::perp::PositionSide::Both && !position_side.reduces(side)) {
                    return Err(invalid("close_position requires a reducing USD-M market stop or take-profit order"));
                }
                if !self.has_limit_price(product) && !reduce_only && !position_side.reduces(side)
                    && !closes && order_type != "MARKET" && self.price_match.is_none() {
                    return Err(EconError::Unsupported(
                        "unpriced perpetual opening exposure",
                    ));
                }
            }
            ("polymarket", Product::PredictionClaim) => {
                fields.config_fields(
                    "Polymarket terms",
                    &["order_type", "expiration", "post_only"],
                )?;
                let resting = matches!(order_type, "GTC" | "GTD");
                if !resting && !matches!(order_type, "FAK" | "FOK") {
                    return Err(EconError::Unsupported("Polymarket CLOB order type"));
                }
                if (order_type == "GTD") != self.expiration.is_some()
                    || self.expiration.is_some_and(|v| v <= 0)
                    || !resting && self.post_only.is_some()
                    || with_budget != (side == Side::Buy && !resting)
                {
                    return Err(invalid(
                        "invalid Polymarket native order terms or size units",
                    ));
                }
            }
            _ => {
                return Err(EconError::Unsupported(
                    "native orders for this venue and product",
                ))
            }
        }
        Ok(())
    }
}
