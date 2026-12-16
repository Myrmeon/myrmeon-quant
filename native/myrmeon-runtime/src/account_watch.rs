//! Independent bounded observations. Not a recovery witness and never a posting.
use myrmeon_core::{
    core::EconomicCore,
    error::{EconError, Result},
    event::{Action, ApprovedOrderRef},
    fixed::Cash,
    ids::{AssetId, Product, Side, StrategyId},
    json::Json,
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub(crate) struct Fence {
    pub valid_until: Option<i64>,
    pub proof_generation: Option<u64>,
    pub conflict: bool,
    pub loss: bool,
    pub mark_until: Option<i64>,
    pub strategy_expiry: BTreeMap<StrategyId, i64>,
    pub strategies: BTreeSet<StrategyId>,
    // Separate from loss marks. Revaluation and risk-policy changes cannot clear it.
    pub manual_reducing: Option<StrategyId>,
    pub reducing_books: BTreeSet<StrategyId>,
}
impl Fence {
    // Returns whether queued authority must be invalidated for this scope.
    pub(crate) fn set_mark(
        &mut self,
        owner: Option<&StrategyId>,
        hold: bool,
        until: Option<i64>,
        now: i64,
    ) -> bool {
        let (old, expiry) = if let Some(s) = owner {
            let was = self.strategies.contains(s);
            if was != hold {
                if hold {
                    self.strategies.insert(s.clone());
                } else {
                    self.strategies.remove(s);
                }
            }
            let old = if let Some(t) = until {
                if let Some(e) = self.strategy_expiry.get_mut(s) {
                    Some(std::mem::replace(e, t))
                } else {
                    self.strategy_expiry.insert(s.clone(), t)
                }
            } else {
                self.strategy_expiry.remove(s)
            };
            (was, old)
        } else {
            (
                std::mem::replace(&mut self.loss, hold),
                std::mem::replace(&mut self.mark_until, until),
            )
        };
        old != hold || expiry != until && expiry.is_some_and(|t| now >= t)
    }
    pub fn stale(&self, generation: u64, now: i64) -> bool {
        self.valid_until.is_some_and(|t| now >= t)
            || self.proof_generation.is_some_and(|g| g != generation)
    }
    fn deny(&self, strategy: &StrategyId, reduction: bool, now: i64, generation: u64) -> bool {
        self.restriction(strategy, reduction, now, generation).is_some()
    }
    pub(crate) fn restriction(&self, strategy: &StrategyId, reduction: bool, now: i64, generation: u64) -> Option<&'static str> {
        if self.conflict { return Some("ACCOUNT_CONFLICT"); }
        if reduction { return None; }
        if self.manual_reducing.as_ref() == Some(strategy) || self.reducing_books.contains(strategy) {
            return Some("REDUCE_ONLY");
        }
        if self.loss { return Some("ACCOUNT_LOSS_PROTECTION"); }
        if self.strategies.contains(strategy) { return Some("STRATEGY_LOSS_PROTECTION"); }
        if self.mark_until.is_some_and(|t| now >= t) { return Some("ACCOUNT_MARK_EXPIRED"); }
        if self.strategy_expiry.get(strategy).is_some_and(|t| now >= *t) { return Some("STRATEGY_MARK_EXPIRED"); }
        if self.proof_generation.is_some_and(|g| g != generation) { return Some("ACCOUNT_GENERATION_CHANGED"); }
        if self.valid_until == Some(0) { return Some("ACCOUNT_SYNC_REQUIRED"); }
        self.stale(generation, now).then_some("ACCOUNT_EVIDENCE_EXPIRED")
    }
    pub fn proposal(
        &self,
        core: &EconomicCore,
        owner: &StrategyId,
        actions: &[Action],
        now: i64,
        generation: u64,
    ) -> bool {
        if !self.deny(owner, false, now, generation) {
            return false;
        }
        actions.iter().any(|a| {
            if !a.is_placement() {
                return false;
            }
            if self.conflict {
                return true;
            }
            let (product, side, instrument, axis) = match a {
                Action::PlaceNative {
                    product,
                    side,
                    instrument,
                    native_order,
                    ..
                } => (
                    *product,
                    *side,
                    instrument,
                    native_order.perp_position_side().unwrap_or_default(),
                ),
                Action::PlaceIoc {
                    product,
                    side,
                    instrument,
                    ..
                } => (*product, *side, instrument, Default::default()),
                _ => return true,
            };
            if product != Product::Perpetual {
                return side != Side::Sell;
            }
            // Core will still reject any reversal or already-reserved size,
            // and stamps reduce_only on every provable reduction.
            !core
                .perp()
                .position_on(owner, instrument, axis)
                .is_some_and(|p| {
                    p.qty.is_positive() && side == Side::Sell
                        || p.qty.is_negative() && side == Side::Buy
                })
        })
    }
    pub fn order(&self, o: &ApprovedOrderRef, now: i64) -> bool {
        self.deny(
            &o.strategy_instance,
            if o.product == Product::Perpetual {
                o.perp_options.reduce_only
            } else {
                o.side == Side::Sell
            },
            now,
            o.auth_generation,
        )
    }
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub balances: BTreeMap<String, Cash>,
    // Expired, flat rolling instruments are outside this observation. Never report them as observed zeros.
    pub retired: BTreeSet<String>,
    pub locked: BTreeMap<String, Cash>,
    pub positions: BTreeMap<(String, String), Cash>,
    pub orders: BTreeSet<(String, String)>,
    pub margin: Option<Cash>,
    pub mark: Option<Cash>,
    pub position_marks: BTreeMap<String,Cash>,
    pub public_mark_ns: Option<i64>,
}
pub(crate) fn unavailable() -> EconError {
    EconError::InvalidInput("incomplete current account evidence".into())
}
impl Snapshot {
    pub fn balance(&mut self, asset: &str, total: Cash, locked: Cash) -> Result<()> {
        if asset.is_empty()
            || locked.is_negative()
            || self.balances.insert(asset.to_owned(), total).is_some()
        {
            return Err(unavailable());
        }
        self.locked.insert(asset.to_owned(), locked);
        Ok(())
    }
    pub fn order(&mut self, instrument: &str, id: &str) -> Result<()> {
        if id.is_empty()
            || instrument.is_empty()
            || !self.orders.insert((instrument.into(), id.into()))
        {
            return Err(unavailable());
        }
        Ok(())
    }
    // Compare only assets/markets included in this authorization. In-flight
    // exchange state is not enough to identify missing fills or free capital.
    pub fn compare(
        &self,
        core: &EconomicCore,
        unbroadcast: Option<myrmeon_core::ids::Digest>,
    ) -> Result<Option<String>> {
        let c = core.config();
        let product = c.descriptor.product;
        let mut ids = BTreeSet::new();
        if core.has_unresolved_settlement()
            || (core.has_pending_prediction_redemptions()
                && !unbroadcast.is_some_and(|id| core.only_pending_redemption(id)))
        {
            return Err(unavailable());
        }
        for order in core.active_orders() {
            if !order.is_open() || order.state == myrmeon_core::oms::OrderState::Unknown {
                return Err(unavailable());
            }
            let id = order.venue_order_id.as_ref().ok_or_else(unavailable)?;
            if order
                .native_order
                .as_ref()
                .is_some_and(|t| t.exchange_order_count() > 1)
            {
                return Err(unavailable());
            }
            ids.insert((order.instrument.as_str().to_owned(), id.clone()));
        }
        if ids != self.orders {
            return Ok(Some("OPEN_ORDER_IDENTITY".into()));
        }
        for (name, value) in &self.balances {
            let asset = AssetId::new(name)?;
            let mut expected = core.ledger().total(&asset)?;
            if product == Product::Perpetual && asset == c.quote {
                expected = expected.checked_add(core.perp().total_margin()?)?;
            }
            if expected != *value {
                return Ok(Some(format!(
                    "BALANCE:{name}:{}:{}",
                    expected.to_canonical(),
                    value.to_canonical()
                )));
            }
            if product == Product::Spot
                && self.locked[name] > core.ledger().allocated_reserved(&asset)?
            {
                return Ok(Some(format!("UNEXPLAINED_LOCK:{name}")));
            }
        }
        if !self.retired.is_empty() && (product != Product::PredictionClaim ||
            self.retired.iter().any(|id| self.balances.contains_key(id) ||
                AssetId::new(id).and_then(|asset| core.ledger().total(&asset)) != Ok(Cash::ZERO)) ||
            core.active_orders().any(|order|self.retired.contains(order.instrument.as_str()))) {
            return Err(unavailable());
        }
        if product == Product::PredictionClaim && c.descriptor.settlement_assets.iter()
            .any(|asset|!self.balances.contains_key(asset.as_str()) && !self.retired.contains(asset.as_str())) {
            return Err(unavailable());
        }
        if !self.balances.contains_key(c.quote.as_str())
            || product != Product::Perpetual && !self.balances.contains_key(c.base.as_str())
        {
            return Err(unavailable());
        }
        if product == Product::Perpetual {
            let mut positions = BTreeMap::new();
            for (_, pos) in core.perp().open_positions() {
                let entry = positions
                    .entry((
                        pos.instrument.as_str().to_owned(),
                        pos.position_side.as_str().to_owned(),
                    ))
                    .or_insert(Cash::ZERO);
                *entry = entry.checked_add(pos.qty)?;
            }
            if self.positions != positions {
                return Ok(Some("POSITION_AXIS".into()));
            }
            let margin = self.margin.ok_or_else(unavailable)?;
            if margin.is_negative()
                || margin
                    > core
                        .perp()
                        .total_margin()?
                        .checked_add(core.ledger().allocated_reserved(&c.quote)?)?
            {
                return Ok(Some("MARGIN_ABOVE_FUNDED".into()));
            }
        }
        Ok(None)
    }
    pub fn summary(&self) -> Json {
        Json::object()
            .set(
                "balance_assets",
                Json::array(self.balances.keys().map(Json::str).collect()),
            )
            .set("expired_flat_excluded", Json::int(self.retired.len() as i64))
            .set("position_axes", Json::int(self.positions.len() as i64))
            .set("open_orders", Json::int(self.orders.len() as i64))
            .set(
                "margin",
                self.margin
                    .map(|m| Json::str(m.to_canonical()))
                    .unwrap_or(Json::Null),
            )
    }
}
pub(crate) type Read = Box<dyn Fn(BTreeSet<String>) -> Result<Snapshot> + Send>;

#[cfg(feature="interval")]
pub(crate) fn expired_flat(core:&EconomicCore, now:i64)->BTreeSet<String>{
    let mut skip=BTreeSet::new();
    if core.rolling_proofs().is_empty() || core.has_unresolved_settlement() || core.has_pending_prediction_redemptions(){return skip;}
    for (pair,_) in core.rolling_proofs() {
        if pair.end_ns<=now {
            for id in &pair.instruments {
                if AssetId::new(id.as_str()).and_then(|a|core.ledger().total(&a))==Ok(Cash::ZERO) {
                    skip.insert(id.as_str().to_owned());
                }
            }
        }
    }
    for order in core.active_orders(){skip.remove(order.instrument.as_str());}
    skip
}
pub(crate) fn account_assets(c: &crate::service::ServiceConfig) -> BTreeSet<String> {
    let mut names: BTreeSet<_> = c.balances.iter().map(|(name, _)| name.clone()).collect();
    names.insert(c.quote.clone());
    if c.product != Product::Perpetual {
        names.insert(c.base.clone());
        names.extend(c.spot_instruments.values().map(|(name, _)| name.clone()));
    }
    names
}
