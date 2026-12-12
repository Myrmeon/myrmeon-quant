use super::*;
use crate::fixed::scale_ratio;
use std::collections::{BTreeMap, BTreeSet};

const REDEMPTION: &str = "PREDICTION_REDEMPTION_SETTLED";
const PENDING: &str = "PREDICTION_REDEMPTION_RESERVED";

impl EconomicCore {
    pub fn pending_prediction_redemption(&self, id: Digest) -> bool {
        self.pending_redemptions.contains_key(&id)
    }

    /// Local, not yet handed to a sender. A replayed/ambiguous hold has no such proof.
    pub fn only_pending_redemption(&self, id: Digest) -> bool {
        self.pending_redemptions.len() == 1 && self.pending_prediction_redemption(id)
    }

    pub fn has_pending_prediction_redemptions(&self) -> bool {
        !self.pending_redemptions.is_empty()
    }

    pub(super) fn pending_redemption_reservations(&self) -> Result<BTreeMap<(StrategyId, AssetId), Cash>> {
        let mut reserved = BTreeMap::<(StrategyId, AssetId), Cash>::new();
        for plan in self.pending_redemptions.values() {
            for leg in array(plan, "legs")? {
                let instrument = InstrumentId::new(leg.str_field("instrument")?)?;
                let base = self.instrument_base(&instrument).ok_or(EconError::NotFound { what: "redemption instrument" })?;
                for (strategy, shares) in owners(leg)? {
                    let amount = reserved.entry((strategy, base.clone())).or_default();
                    *amount = amount.checked_add(shares)?;
                }
            }
        }
        Ok(reserved)
    }

    pub fn completed_prediction_redemption(&self, id: Digest) -> bool {
        self.applied_redemptions.contains_key(&Self::settled_plan_id(id))
    }

    fn settled_plan_id(id: Digest) -> Digest {
        Digest::of_json(&Json::array(vec![Json::str("POLYGON_REDEMPTION_PLAN"), Json::str(id.hex())]))
    }

    /// Reserve exactly the disposition authorized by the lane. Gateway must wait for
    /// durable ownership of this intent and reuse its identity after any interruption.
    pub fn reserve_prediction_redemption(
        &mut self, plan: &Json, logical: &LogicalTime, mono: &MonoTime,
    ) -> Result<Digest> {
        if logical.timeline_id != self.timeline || self.is_stopped() {
            return Err(EconError::Conflict { what: "redemption lane is stopped or has the wrong timeline" });
        }
        let id = Digest::of_json(plan);
        if self.completed_prediction_redemption(id) {
            return Err(EconError::DuplicateConflict { key: id.hex() });
        }
        if self.pending_redemptions.contains_key(&id) {
            return Ok(id);
        }
        self.stage_redemption_holds(plan)?;
        self.pending_redemptions.insert(id, plan.clone());
        self.financial_revision += 1;
        self.next_sequence();
        let event = self.issue_event(
            DomainEventType::RecoveryObserved, Json::object().set("disposition", Json::str(PENDING))
                .set("plan", plan.clone()), None, None, None, None, logical, mono,
        );
        self.emit(event);
        Ok(id)
    }

    fn stage_redemption_holds(&mut self, plan: &Json) -> Result<()> {
        if self.config.descriptor.product != Product::PredictionClaim {
            return Err(EconError::Unsupported("redemption outside a prediction domain"));
        }
        let legs = array(plan, "legs")?;
        if legs.is_empty() {
            return Err(EconError::InvalidInput("empty redemption reservation".into()));
        }
        let mut staged = BTreeMap::new();
        let mut used = BTreeSet::new();
        for leg in legs {
            let instrument = InstrumentId::new(leg.str_field("instrument")?)?;
            let base = self.instrument_base(&instrument).ok_or(EconError::NotFound { what: "redemption instrument" })?;
            if !used.insert(base.clone()) || self.orders.values().any(|entry|
                entry.instrument == instrument && self.order_obligation_open(entry))
            {
                return Err(EconError::Conflict { what: "redemption overlaps a live obligation" });
            }
            let owners = owners(leg)?;
            if owners.is_empty() {
                return Err(EconError::InvalidInput("empty redemption ownership".into()));
            }
            for (strategy, shares) in owners {
                let book = stage(&mut staged, self, &strategy)?;
                if book.lot_qty(base)? < shares {
                    return Err(EconError::Conflict { what: "redemption exceeds owned lots" });
                }
                book.assets.reserve(base, shares)?;
            }
        }
        for (strategy, book) in staged {
            *self.ledger.strategy_mut(&strategy).expect("staged strategy exists") = book;
        }
        Ok(())
    }

    /// Install a finalized redemption supplied by the trusted account adapter.
    /// The fact and its attribution plan are journaled atomically across all affected strategies.
    /// The observation that a payout exists does not enter this path.
    pub fn apply_finalized_prediction_redemption(
        &mut self, fact: &Json, logical: &LogicalTime, mono: &MonoTime,
    ) -> Result<bool> {
        if logical.timeline_id != self.timeline {
            return Err(EconError::Conflict { what: "redemption timeline mismatch" });
        }
        let id = self.redemption_id(fact)?;
        let digest = Digest::of_json(fact);
        if let Some(installed) = self.applied_redemptions.get(&id) {
            if *installed == digest {
                return Ok(false);
            }
            return Err(EconError::DuplicateConflict { key: id.hex() });
        }
        let attribution = self.install_redemption(fact, None)?;
        self.applied_redemptions.insert(id, digest);
        self.financial_revision += 1;
        self.next_sequence();
        let event = self.issue_event(
            DomainEventType::RecoveryObserved,
            Json::object().set("disposition", Json::str(REDEMPTION))
                .set("fact", fact.clone()).set("attribution", attribution),
            None, None, None, None, logical, mono,
        );
        self.emit(event);
        Ok(true)
    }

    fn redemption_id(&self, fact: &Json) -> Result<Digest> {
        if let Some(id) = fact.get("simulated_settlement_id").and_then(Json::as_str) {
            if self.config.descriptor.mode != Mode::Backtest {
                return Err(EconError::Unsupported("simulated prediction settlement outside Backtest"));
            }
            let id = Digest::parse_hex(id)?;
            return Ok(Digest::of_json(&Json::array(vec![
                Json::str("BACKTEST_PREDICTION_SETTLEMENT"), Json::str(id.hex()),
            ])));
        }
        let tx = Digest::parse_hex(fact.str_field("transaction_id")?)?;
        let wallet = fact.str_field("wallet")?;
        if wallet.len() != 42 || !wallet.starts_with("0x")
            || !wallet[2..].bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
            || wallet[2..].bytes().all(|byte| byte == b'0')
            || tx == Digest::ZERO
        {
            return Err(EconError::InvalidInput("invalid finalized redemption identity".into()));
        }
        // One financial observation covers the entire transaction for this wallet.
        Ok(Digest::of_json(&Json::array(vec![Json::str("POLYGON"), Json::str(wallet), Json::str(tx.hex())])))
    }

    pub(super) fn replay_redemption(&mut self, event: &DomainEvent) -> Result<bool> {
        let payload = &event.payload;
        match payload.get("disposition").and_then(Json::as_str) {
            Some(PENDING) => {
                let plan = payload.get("plan").ok_or_else(|| EconError::InvalidJson("missing redemption plan".into()))?;
                let id = Digest::of_json(plan);
                if self.pending_redemptions.contains_key(&id) {
                    return Err(EconError::DuplicateConflict { key: id.hex() });
                }
                self.stage_redemption_holds(plan)?;
                self.pending_redemptions.insert(id, plan.clone());
                self.financial_revision += 1;
                return Ok(true);
            }
            Some(REDEMPTION) => {}
            _ => return Ok(false),
        }
        let fact = payload.get("fact").ok_or_else(|| EconError::InvalidJson("missing redemption fact".into()))?;
        let expected = payload.get("attribution").ok_or_else(|| EconError::InvalidJson("missing redemption attribution".into()))?;
        let id = self.redemption_id(fact)?;
        if self.applied_redemptions.contains_key(&id) {
            return Err(EconError::DuplicateConflict { key: id.hex() });
        }
        self.install_redemption(fact, Some(expected))?;
        self.applied_redemptions.insert(id, Digest::of_json(fact));
        self.financial_revision += 1;
        Ok(true)
    }

    fn install_redemption(&mut self, fact: &Json, expected: Option<&Json>) -> Result<Json> {
        if self.config.descriptor.product != Product::PredictionClaim {
            return Err(EconError::Unsupported("redemption outside a prediction domain"));
        }
        let mut staged = BTreeMap::new();
        let mut used = BTreeSet::new();
        let mut attributions = Vec::new();
        let legs = array(fact, "legs")?;
        let reservation = fact.get("reservation").map(|_| fact.str_field("reservation").and_then(Digest::parse_hex)).transpose()?;
        let pending = reservation.map(|id| {
            let plan = self.pending_redemptions.get(&id).ok_or(EconError::NotFound { what: "redemption reservation" })?;
            if plan.str_field("wallet")? != fact.str_field("wallet")? {
                return Err(EconError::Conflict { what: "redemption wallet disagrees with reservation" });
            }
            array(plan, "legs")
        }).transpose()?;
        if legs.is_empty() {
            return Err(EconError::InvalidInput("empty redemption".into()));
        }
        if pending.is_some_and(|planned| planned.len() != legs.len()) {
            return Err(EconError::Conflict { what: "redemption position scope disagrees with reservation" });
        }
        for leg in legs {
            let instrument = InstrumentId::new(leg.str_field("instrument")?)?;
            let base = self.instrument_base(&instrument).ok_or(EconError::NotFound { what: "redemption instrument" })?;
            let collateral = AssetId::new(leg.str_field("collateral_asset")?)?;
            let fee_asset = AssetId::new(leg.str_field("fee_asset")?)?;
            if !used.insert(base.clone()) || base == &collateral || base == &fee_asset {
                return Err(EconError::InvalidInput("ambiguous redemption asset".into()));
            }
            let shares = Cash::parse(leg.str_field("burned_shares")?)?;
            let received = Cash::parse(leg.str_field("received")?)?;
            let fee = Cash::parse(leg.str_field("fee")?)?;
            if !shares.is_positive() || received.is_negative() || fee.is_negative() {
                return Err(EconError::InvalidInput("invalid redemption amounts".into()));
            }
            let owners = owners(leg)?;
            if let Some(planned) = pending {
                let matching = planned.iter().find(|row| row.str_field("instrument").ok() == Some(instrument.as_str()))
                    .ok_or(EconError::NotFound { what: "reserved redemption instrument" })?;
                if owners != self::owners(matching)? {
                    return Err(EconError::Conflict { what: "finalized burn disagrees with reserved ownership" });
                }
            }
            let owned = owners.values().try_fold(Cash::ZERO, |sum, qty| sum.checked_add(*qty))?;
            if owned != shares {
                return Err(EconError::Conflict { what: "redemption burn does not match resolved ownership" });
            }
            let mut assigned = Cash::ZERO;
            let mut previous_paid = Cash::ZERO;
            let mut previous_fee = Cash::ZERO;
            for (strategy, amount) in owners {
                assigned = assigned.checked_add(amount)?;
                // Cumulative integer ratios assign rounding residue deterministically and conserve
                // the actual transfer, including payments below one unit per share.
                let paid = scale_ratio(received, assigned.raw(), shares.raw(), false)?;
                let charged = scale_ratio(fee, assigned.raw(), shares.raw(), false)?;
                let book = stage(&mut staged, self, &strategy)?;
                if reservation.is_some() {
                    book.assets.release(base, amount)?;
                }
                let result = book.settle_redemption(
                    base, &self.config.quote, &collateral, amount, paid.checked_sub(previous_paid)?,
                    &fee_asset, charged.checked_sub(previous_fee)?,
                )?;
                attributions.push(result.set("strategy", Json::str(strategy.as_str()))
                    .set("instrument", Json::str(instrument.as_str())));
                previous_paid = paid;
                previous_fee = charged;
            }
        }
        let attributions = Json::array(attributions);
        if expected.is_some_and(|value| value != &attributions) {
            return Err(EconError::Conflict { what: "redemption replay disagrees with recorded financial attribution" });
        }
        for (strategy, book) in staged {
            *self.ledger.strategy_mut(&strategy).expect("staged strategy exists") = book;
        }
        // A derived view cannot undo or interrupt an authoritative payout.
        if self.rebuild_position_inventory().is_err(){if let Some(i)=self.position_inventory.as_mut(){i.invalid=true;}}
        if let Some(id) = reservation {
            self.pending_redemptions.remove(&id);
            self.applied_redemptions.insert(Self::settled_plan_id(id), Digest::of_json(fact));
        }
        Ok(attributions)
    }
}

fn owners(leg: &Json) -> Result<BTreeMap<StrategyId, Cash>> {
    let mut owners = BTreeMap::new();
    for row in array(leg, "owners")? {
        let strategy = StrategyId::new(row.str_field("strategy")?)?;
        let shares = Cash::parse(row.str_field("shares")?)?;
        if !shares.is_positive() || owners.insert(strategy, shares).is_some() {
            return Err(EconError::InvalidInput("invalid redemption ownership".into()));
        }
    }
    Ok(owners)
}

fn stage<'a>(
    staged: &'a mut BTreeMap<StrategyId, crate::ledger::StrategyBook>,
    core: &EconomicCore, strategy: &StrategyId,
) -> Result<&'a mut crate::ledger::StrategyBook> {
    use std::collections::btree_map::Entry;
    Ok(match staged.entry(strategy.clone()) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => entry.insert(core.ledger.strategy(strategy)
            .ok_or(EconError::NotFound { what: "redemption strategy" })?.clone()),
    })
}

fn array<'a>(json: &'a Json, key: &str) -> Result<&'a [Json]> {
    json.get(key).and_then(Json::as_array)
        .map(|list| list.as_slice())
        .ok_or_else(|| EconError::InvalidJson(format!("missing redemption array {key}")))
}
