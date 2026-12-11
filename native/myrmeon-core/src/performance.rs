//! Read-only, strategy-owned realized P&L. The posting ledger and capital
//! authorization retain their original cash, inventory and reservation semantics.
use super::*;
use crate::ids::NativeFillKey;
use crate::ledger::StrategyBook;
use crate::perp::PerpPosition;
use std::collections::BTreeMap;

fn amount(value: Option<Cash>) -> Json {
    value
        .map(|n| Json::str(n.to_canonical()))
        .unwrap_or(Json::Null)
}

fn share(value: Cash, part: Cash, whole: Cash) -> Result<Cash> {
    if whole.is_positive() && !part.is_negative() {
        return Ok(Cash::from_raw(crate::perp::basis_share(
            value.raw(),
            part.raw(),
            whole.raw(),
        )?));
    }
    Err(EconError::InvalidInput(
        "invalid fill fee attribution quantity".into(),
    ))
}

struct Realized {
    gross: Cash,
    buy_fees: Option<Cash>,
    sell_fees: Option<Cash>,
    native: BTreeMap<AssetId, Cash>,
    native_complete: bool,
    issues: Vec<&'static str>,
}

impl Realized {
    fn new(gross: Cash) -> Self {
        Self {
            gross,
            buy_fees: Some(Cash::ZERO),
            sell_fees: Some(Cash::ZERO),
            native: BTreeMap::new(),
            native_complete: true,
            issues: Vec::new(),
        }
    }

    fn fee(
        &mut self,
        side: Side,
        asset: &AssetId,
        native: Cash,
        quote_value: Option<Cash>,
    ) -> Result<()> {
        if !native.is_zero() {
            let total = self.native.entry(asset.clone()).or_default();
            *total = total.checked_add(native)?;
        }
        let fees = match side {
            Side::Buy => &mut self.buy_fees,
            Side::Sell => &mut self.sell_fees,
        };
        *fees = fees
            .zip(quote_value)
            .map(|(a, b)| a.checked_add(b))
            .transpose()?;
        Ok(())
    }
}

fn asset_amounts<'a>(amounts: impl Iterator<Item = (&'a AssetId, Cash)>) -> Json {
    Json::array(
        amounts
            .map(|(asset, n)| {
                Json::object()
                    .set("asset", Json::str(asset.as_str()))
                    .set("amount", amount(Some(n)))
            })
            .collect(),
    )
}

impl EconomicCore {
    pub(super) fn capital_realized(&self, owner: &StrategyId) -> Result<Cash> {
        let report = self.realized_performance(owner)?;
        if report.str_field("realized_pnl_status")? != "VALUED" {
            return Err(EconError::Conflict { what: "realized profit lacks settled and valued evidence" });
        }
        // At flat, all native trade fees are realized. A non-quote redemption fee
        // has no trusted quote valuation in the fill history and must not be ignored.
        let book = self.ledger.strategy(owner).expect("performance verified the book");
        let fees = report.get("realized_fees_by_asset").and_then(Json::as_array)
            .ok_or(EconError::Conflict { what: "realized native fees are incomplete" })?;
        for (asset, amount) in &book.non_quote_fees {
            let attributed = fees.iter().find(|row| row.str_field("asset").ok() == Some(asset.as_str()))
                .map(|row| Cash::parse(row.str_field("amount")?)).transpose()?.unwrap_or_default();
            if *amount != attributed {
                return Err(EconError::Conflict { what: "non-quote settlement fee has no verified realized valuation" });
            }
        }
        Cash::parse(report.str_field("net_realized_pnl")?)
    }

    /// Historical snapshots contain each order's fills and the identity and
    /// remaining quantity of each FIFO lot. This join uses the installed native
    /// fill identity, so simultaneous fills or late reports cannot reorder costs.
    fn spot_realized(&self, owner: &StrategyId, book: &StrategyBook) -> Result<Realized> {
        let remaining: BTreeMap<_, _> = book
            .lots
            .iter()
            .filter_map(|lot| lot.fill_ref.map(|id| (id, lot.qty)))
            .collect();
        let mut result = Realized::new(book.realized_pnl);
        for order in self
            .orders
            .values()
            .filter(|order| &order.strategy == owner)
        {
            let base = self
                .instrument_base(&order.instrument)
                .ok_or(EconError::NotFound {
                    what: "fill asset binding",
                })?;
            for fill in order.fills.iter().filter(|fill| !fill.fee.is_zero()) {
                let base_fee = &fill.fee_asset == base;
                let (closed, delivered) = if order.side == Side::Buy {
                    let key = NativeFillKey {
                        venue: order.venue.clone(),
                        account: self.config.descriptor.account.clone(),
                        instrument: order.instrument.clone(),
                        native_trade_id: fill.native_trade_id.clone(),
                    }
                    .digest();
                    let delivered = if base_fee {
                        fill.qty.checked_sub(fill.fee)?
                    } else {
                        fill.qty
                    };
                    let open = remaining.get(&key).copied().unwrap_or_default();
                    (delivered.checked_sub(open)?, delivered)
                } else {
                    (fill.qty, fill.qty)
                };
                if closed.is_zero() {
                    continue;
                }
                let native = share(fill.fee, closed, delivered)?;
                let quote_value = if fill.fee_asset == self.config.quote {
                    if order.side == Side::Sell {
                        // FIFO settlements already deducted the selling fee.
                        result.gross = result.gross.checked_add(native)?;
                    }
                    Some(native)
                } else if base_fee {
                    // The fee reduces delivered inventory or consumes additional
                    // FIFO inventory. Gross includes its execution-date value once.
                    let principal = match fill.gross_quote {
                        Some(consideration) => consideration,
                        None if order.side == Side::Buy => {
                            fill.price.mul_qty_ceil(cash_to_qty(fill.qty)?)?
                        }
                        None => fill.price.mul_qty_floor(cash_to_qty(fill.qty)?)?,
                    };
                    let full = share(principal, fill.fee, fill.qty)?;
                    let value = share(full, closed, delivered)?;
                    result.gross = result.gross.checked_add(value)?;
                    Some(value)
                } else if native.is_zero() {
                    Some(Cash::ZERO)
                } else {
                    if !result.issues.contains(&"UNVALUED_REALIZED_FEE_ASSET") {
                        result.issues.push("UNVALUED_REALIZED_FEE_ASSET");
                    }
                    None
                };
                result.fee(order.side, &fill.fee_asset, native, quote_value)?;
            }
        }
        Ok(result)
    }

    /// Legacy snapshots retain side and quantity but no cross-order installation
    /// sequence. One-way openings can be proved from those records. A mixed open
    /// position needs its ordered journal to recover its remaining fee basis.
    pub(super) fn open_perp_fees(
        &self,
        owner: &StrategyId,
        position: &PerpPosition,
        detached: Option<&OrderEntry>,
    ) -> Option<Cash> {
        if let Some(fees) = position.remaining_entry_fees() {
            return Some(fees);
        }
        let mut count = 0;
        for order in self.orders.values().chain(detached).filter(|o| {
            &o.strategy == owner && o.instrument == position.instrument && !o.fills.is_empty()
                && o.perp_position_side().ok() == Some(position.position_side)
        }) {
            if (order.side == Side::Buy) != position.is_long() {
                return None;
            }
            count += order.fills.len() as u64;
        }
        (count == position.fill_count).then_some(position.fees_paid)
    }

    fn perp_realized(&self, owner: &StrategyId) -> Result<Realized> {
        let mut result = Realized::new(Cash::ZERO);
        for order in self.orders.values().filter(|o| &o.strategy == owner) {
            result.fee(order.side, &self.config.quote, order.fees, Some(order.fees))?;
        }
        if let Some((_, positions)) = self.perp.strategies().find(|(id, _)| *id == owner) {
            for position in positions.values() {
                result.gross = result.gross.checked_add(position.realized_pnl)?;
                if position.is_flat() {
                    continue;
                }
                let side = if position.is_long() {
                    Side::Buy
                } else {
                    Side::Sell
                };
                match self.open_perp_fees(owner, position, None) {
                    Some(open) => {
                        let deferred = open.checked_neg()?;
                        result.fee(side, &self.config.quote, deferred, Some(deferred))?;
                    }
                    None => {
                        result.native_complete = false;
                        result.issues.push("HISTORICAL_PERP_FEE_ALLOCATION_UNKNOWN");
                        match side {
                            Side::Buy => result.buy_fees = None,
                            Side::Sell => result.sell_fees = None,
                        }
                    }
                }
            }
        }
        Ok(result)
    }

    /// Gross trading result less fees belonging to closed units, plus signed
    /// funding cash actually posted. No market rate or unallocated account
    /// transfer is treated as strategy income.
    pub fn realized_performance(&self, owner: &StrategyId) -> Result<Json> {
        let book = self.ledger.strategy(owner).ok_or(EconError::NotFound {
            what: "strategy book",
        })?;
        let mut pnl = if self.is_perp() {
            self.perp_realized(owner)?
        } else {
            self.spot_realized(owner, book)?
        };
        let funding = self
            .account_observations
            .settled_funding(owner, self.ledger.strategies().nth(1).is_none())?;
        if funding.is_none() {
            pnl.issues.push("HISTORICAL_FUNDING_OWNER_UNKNOWN");
        }
        let mut pending_fees: BTreeMap<AssetId, Cash> = BTreeMap::new();
        let mut pending_count = 0;
        for (_, report, _) in self
            .pending_fills
            .values()
            .filter(|(id, _, _)| self.order(id).is_some_and(|order| &order.strategy == owner))
        {
            pending_count += 1;
            if !report.fee.is_zero() {
                let total = pending_fees.entry(report.fee_asset.clone()).or_default();
                *total = total.checked_add(report.fee)?;
            }
        }
        let missing_fills = self
            .orders
            .values()
            .any(|o| &o.strategy == owner && o.state.is_terminal() && !o.terminal_fills_complete());
        let complete = pending_count == 0 && !missing_fills;
        if pending_count > 0 {
            pnl.issues.push("FILL_PENDING_SETTLEMENT");
        }
        if missing_fills {
            pnl.issues.push("MISSING_TERMINAL_FILL_DETAILS");
        }
        if !complete {
            pnl.buy_fees = None;
            pnl.sell_fees = None;
            pnl.native_complete = false;
        }
        let fees = pnl
            .buy_fees
            .zip(pnl.sell_fees)
            .map(|(buy, sell)| buy.checked_add(sell))
            .transpose()?;
        let net = fees
            .zip(funding)
            .map(|(fees, funding)| pnl.gross.checked_sub(fees)?.checked_add(funding))
            .transpose()?;
        let mut row = Json::object();
        if pending_count > 0 {
            row = row.set("pending_fill_count", Json::int(pending_count)).set(
                "pending_fees_by_asset",
                asset_amounts(pending_fees.iter().map(|(asset, &n)| (asset, n))),
            );
        }
        Ok(row
            .set("strategy", Json::str(owner.as_str()))
            .set("quote_asset", Json::str(self.config.quote.as_str()))
            .set("pnl_schema", Json::str("myrmeon-realized-performance/1"))
            .set(
                "realized_pnl_basis",
                Json::str("NET_OF_ATTRIBUTED_FILL_FEES_PLUS_SETTLED_FUNDING"),
            )
            .set(
                "fee_allocation",
                Json::str(if self.is_perp() {
                    "WEIGHTED_AVERAGE_OPEN_POSITION"
                } else {
                    "FIFO_DELIVERED_QUANTITY"
                }),
            )
            .set("gross_realized_pnl", amount(complete.then_some(pnl.gross)))
            .set("realized_buy_fees", amount(pnl.buy_fees))
            .set("realized_sell_fees", amount(pnl.sell_fees))
            .set("realized_fees", amount(fees))
            .set(
                "realized_fees_by_asset",
                if pnl.native_complete {
                    asset_amounts(pnl.native.iter().map(|(asset, &n)| (asset, n)))
                } else {
                    Json::Null
                },
            )
            .set("funding_cashflow", amount(funding))
            .set("net_realized_pnl", amount(net))
            .set("realized_pnl", amount(net))
            .set(
                "realized_pnl_status",
                Json::str(if pnl.issues.is_empty() {
                    "VALUED"
                } else {
                    "PARTIAL"
                }),
            )
            .set(
                "unavailable_reasons",
                Json::array(pnl.issues.into_iter().map(Json::str).collect()),
            )
            // Compatibility field: all quote-denominated trade fees paid, including
            // open inventory. The native breakdown never adds unlike currencies.
            .set("fees_paid", amount(Some(book.fees_paid)))
            .set(
                "fees_paid_by_asset",
                asset_amounts(
                    std::iter::once((&self.config.quote, book.fees_paid))
                        .chain(book.non_quote_fees.iter().map(|(asset, &n)| (asset, n))),
                ),
            ))
    }
}
