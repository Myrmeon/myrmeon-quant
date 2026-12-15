//! Bounded one-account interval schedule. Only the Service binds a slot to
//! an admitted order. Workers never supply fills, account balances or fees.
use super::*;
use myrmeon_core::{
    core::EconomicCore, ids::LogicalOrderId, ledger::DomainLedger, oms::OrderEntry,
};
use std::collections::BTreeSet;

struct Slot {
    id: String,
    pin: Pin,
    priority: i64,
    condition: String,
    side: usize,
    step: Qty,
    after: Option<String>,
    cap: Option<Price>,
    max_unhedged: Cash,
    order: Option<LogicalOrderId>,
    confirmed_at_ns: Option<i64>,
}
pub(super) struct Group {
    exclusive: bool,
    recovery_cut: Option<i64>,
    rolling: Option<Json>,
    slots: Vec<Slot>,
    max_loss: Cash,
}

fn keys(j: &Json, allowed: &[&str]) -> Result<()> {
    if j.as_object()
        .is_none_or(|o| o.keys().any(|k| !allowed.contains(&k.as_str())))
    {
        return Err(invalid("unknown schedule field"));
    }
    Ok(())
}
fn cost(order: &OrderEntry) -> Result<Cash> {
    order.fills.iter().try_fold(Cash::ZERO, |sum, f| {
        sum.checked_add(
            f.gross_quote
                .ok_or_else(|| invalid("missing fill consideration"))?,
        )?
        .checked_add(f.fee)
    })
}

impl Pin {
    pub(super) fn schedule(spec: &Json, logical_run: &str) -> Result<Self> {
        keys(
            spec,
            &["schema", "strategy", "slots", "max_loss", "rolling"],
        )?;
        let rows = spec
            .config_array("slots")?
            .ok_or_else(|| invalid("schedule slots"))?;
        let max_loss = Cash::parse(spec.str_field("max_loss")?)?;
        if !max_loss.is_positive() || !(1..=32).contains(&rows.len()) {
            return Err(invalid("invalid schedule risk or capacity"));
        }
        let root = field(&rows[0], "spec")?;
        let exclusive = matches!(
            spec.str_field("schema")?,
            "interval-controlled/3" | "interval-live/3"
        );
        if exclusive && rows.len() % 2 != 0 {
            return Err(invalid("expected complete outcome pairs"));
        }
        let slot_schema = match spec.str_field("schema")? {
            "interval-controlled/2" | "interval-controlled/3" => "interval-controlled/1",
            "interval-live/2" | "interval-live/3" => "interval-live/1",
            _ => "interval-paper/2",
        };
        if root.str_field("schema")? != slot_schema {
            return Err(invalid("schedule requires v2 slots"));
        }
        let mut pin = Pin::compile(root, logical_run)?;
        let mut slots: Vec<Slot> = Vec::new();
        let native = pin.native.is_some();
        let mut program = myrmeon_core::strategy::Program::default();
        let mut last_end = 0;
        let mut markets = BTreeSet::new();
        let mut ids = BTreeSet::new();
        let mut union = BTreeMap::new();
        let mut conditions = BTreeMap::new();
        let mut caps = BTreeSet::from(["READ_MARKET".to_string()]);
        for row in rows {
            keys(
                row,
                &[
                    "id",
                    "priority",
                    "market",
                    "spec",
                    "max_unhedged",
                    "after",
                    "pair_cap",
                ],
            )?;
            let inner = field(row, "spec")?;
            let id = row.str_field("id")?.to_string();
            let priority = row.int_field("priority")?;
            let max_unhedged = Cash::parse(row.str_field("max_unhedged")?)?;
            if id.is_empty()
                || id.len() > 128
                || !ids.insert(id.clone())
                || priority < 0
                || !max_unhedged.is_positive()
                || inner.str_field("schema")? != slot_schema
                || inner.str_field("strategy")? != spec.str_field("strategy")?
                || inner.int_field("order_deadline_ns")? != root.int_field("order_deadline_ns")?
                || inner.int_field("fee_bps")? != root.int_field("fee_bps")?
            {
                return Err(invalid("schedule scope, identity or terms mismatch"));
            }
            let mut child = Pin::compile(inner, logical_run)?;
            let claims = bound_outcomes(field(row, "market")?)?;
            let claim = claims
                .iter()
                .find(|c| c.instrument == child.target.instrument)
                .ok_or_else(|| invalid("outcome is not in the pinned market"))?;
            if claims.len() != 2 || child.target.venue.as_str() != "polymarket" {
                return Err(invalid("expected binary prediction market"));
            }
            if native {
                let clock = &child.plan.clock;
                if exclusive
                    && (child.budget.is_none() || !child.plan.freshness_variants.is_empty())
                {
                    return Err(invalid(
                        "paired native slots require budgets without shadow variants",
                    ));
                }
                let paired = exclusive && slots.len() % 2 == 1;
                if paired {
                    let prior = slots.last().unwrap();
                    let other = &prior.pin.plan.clock;
                    if prior.condition != claim.condition
                        || prior.side == claim.outcome_index
                        || clock.start_ns != other.start_ns
                        || clock.end_ns != other.end_ns
                        || clock.phase_ns != other.phase_ns
                        || clock.late_budget_ns != other.late_budget_ns
                        || prior.pin.budget.map(|x| x.total) != child.budget.map(|x| x.total)
                        || clock.period_ns != other.period_ns
                        || prior.pin.plan.session != child.plan.session
                        || prior.max_unhedged != max_unhedged
                    {
                        return Err(invalid("mismatched outcome pair"));
                    }
                }
                if field(inner, "market")? != field(row, "market")?
                    || row.get("after").is_some()
                    || (!paired
                        && (clock.start_ns < last_end || !markets.insert(claim.condition.clone())))
                {
                    return Err(invalid("native schedule requires distinct, ordered nonoverlapping approved markets"));
                }
                last_end = clock.end_ns;
                let mut rules =
                    myrmeon_core::strategy::Program::from_json(field(&child.install, "program")?)?
                        .rules;
                if rules.len() != 1 {
                    return Err(invalid("native interval rule"));
                }
                rules[0].id = format!("interval-slot-{}", slots.len());
                program.rules.extend(rules);
            }
            let identity = claims
                .iter()
                .map(|c| c.instrument.clone())
                .collect::<Vec<_>>();
            if conditions
                .insert(claim.condition.clone(), identity.clone())
                .is_some_and(|prior| prior != identity)
            {
                return Err(invalid("conflicting outcome mapping"));
            }
            let after = row.config_str("after")?.map(str::to_owned);
            let cap = row.config_str("pair_cap")?.map(Price::parse).transpose()?;
            if after.is_some() != cap.is_some()
                || cap.is_some_and(|v| !v.is_positive() || child.budget.is_some())
            {
                return Err(invalid(
                    "second leg requires share ceiling and positive pair cap",
                ));
            }
            for b in &child.bindings {
                if union
                    .insert(b.alias.clone(), b.clone())
                    .is_some_and(|old| old != *b)
                {
                    return Err(invalid("inconsistent shared Reader binding"));
                }
            }
            caps.insert(
                if child.budget.is_some() {
                    "PREDICTION_BUDGET_BUY"
                } else {
                    "PREDICTION_IOC"
                }
                .into(),
            );
            child.digest = Digest::of_json(row);
            slots.push(Slot {
                id,
                pin: child,
                priority,
                condition: claim.condition.clone(),
                side: claim.outcome_index,
                step: Qty::parse(inner.str_field("step")?)?,
                after,
                cap,
                max_unhedged,
                order: None,
                confirmed_at_ns: None,
            });
        }
        let mut assigned = BTreeSet::new();
        for s in &slots {
            if let Some(first) = &s.after {
                if !assigned.insert(first)
                    || !slots.iter().any(|a| {
                        &a.id == first
                            && a.after.is_none()
                            && a.condition == s.condition
                            && a.side != s.side
                            && a.pin.plan.session == s.pin.plan.session
                    })
                {
                    return Err(invalid("missing, repeated or unrelated first leg"));
                }
            }
        }
        if !exclusive {
            slots.sort_by(|a, b| (a.priority, &a.id).cmp(&(b.priority, &b.id)));
        }
        pin.digest = Digest::of_json(spec);
        pin.plan_id = pin.digest.hex();
        pin.bindings = union.into_values().collect();
        let mut manifest = StrategyManifest::component_plan_manifest(
            pin.strategy.as_str(),
            &pin.plan_id,
            CalculationPlan::empty(),
            pin.bindings.clone(),
            vec![],
            pin.target.product,
            caps.into_iter().collect(),
            &builtins::registry()?,
        )?;
        manifest.mode_compat = vec![pin.mode().as_str().into()];
        if native {
            manifest
                .authorized_capabilities
                .push(myrmeon_core::native_order::NativeOrder::CAPABILITY.into());
            manifest.native_program_digest = Some(program.digest());
            pin.install = pin.install.set("program", program.to_json());
        }
        manifest.parameters_digest = pin.digest;
        manifest.order_deadline_ns = Some(root.int_field("order_deadline_ns")?);
        manifest.verify()?;
        pin.install = pin
            .install
            .set("manifest", manifest.to_json())
            .set("interval_digest", Json::str(pin.digest.hex()));
        let rolling = spec.get("rolling").cloned();
        if let Some(ref meta) = rolling {
            keys(meta, &["first_ns", "period_ns", "expires_at_ns", "scope"])?;
            Digest::parse_hex(meta.str_field("scope")?)?;
            let start = meta.int_field("first_ns")?;
            let d = meta.int_field("period_ns")?;
            let end = meta.int_field("expires_at_ns")?;
            let clock = &slots[0].pin.plan.clock;
            if !exclusive
                || slots.len() != 2
                || start <= 0
                || d <= 0
                || clock.start_ns < start
                || clock.end_ns > end
                || clock.end_ns - clock.start_ns != d
                || (clock.start_ns - start) % d != 0
                || (end - start) / d > 288
                || (end - start) % d != 0
            {
                return Err(invalid("invalid rolling pair clock"));
            }
        }
        pin.group = Some(Box::new(Group {
            rolling,
            slots,
            max_loss,
            exclusive,
            recovery_cut: None,
        }));
        Ok(pin)
    }
    pub(crate) fn install_controlled_series(
        &self,
        core: &mut EconomicCore,
        c: &crate::service::ServiceConfig,
    ) -> Result<()> {
        use myrmeon_core::core::IntervalPair;
        let g = self
            .group
            .as_ref()
            .filter(|g| g.exclusive)
            .ok_or_else(|| invalid("expected paired schedule"))?;
        self.check_group(c)?;
        let mut seen = BTreeSet::new();
        let mut ids = BTreeSet::new();
        let mut pairs = Vec::new();
        for pair in g.slots.chunks_exact(2) {
            let a = &pair[0];
            let b = &pair[1];
            let clock = &a.pin.plan.clock;
            let assets = [
                a.pin
                    .native_asset
                    .clone()
                    .ok_or_else(|| invalid("missing native asset"))?,
                b.pin
                    .native_asset
                    .clone()
                    .ok_or_else(|| invalid("missing native asset"))?,
            ];
            let instruments = [
                a.pin.target.instrument.clone(),
                b.pin.target.instrument.clone(),
            ];
            if assets.iter().any(|id| !seen.insert(id.clone()))
                || instruments.iter().any(|id| !ids.insert(id.clone()))
            {
                return Err(invalid("duplicate series instrument or asset"));
            }
            pairs.push(IntervalPair {
                condition: a.condition.clone(),
                instruments,
                assets,
                start_ns: clock.start_ns,
                end_ns: clock.end_ns,
            });
        }
        if pairs[0].instruments[0].as_str() != c.instrument
            || ids.len() != c.spot_instruments.len() + 1
        {
            return Err(invalid("series opening pair or membership mismatch"));
        }
        let initial = pairs.remove(0);
        let alt = initial.instruments[1].clone();
        core.install_spot_instrument(alt.clone(), myrmeon_core::ids::AssetId::new(alt.as_str())?)?;
        if let Some(meta) = &g.rolling {
            let src = c
                .rolling_source
                .as_ref()
                .ok_or_else(|| invalid("missing rolling scope"))?;
            if meta.str_field("scope")? != Digest::of_json(src).hex()
                || initial.start_ns != meta.int_field("first_ns")?
            {
                return Err(invalid("wrong rolling authority"));
            }
            core.prepare_rolling_pairs(
                self.strategy.clone(),
                self.digest,
                initial,
                meta.int_field("expires_at_ns")?,
            )?;
        } else if !pairs.is_empty() {
            core.prepare_interval_pairs(self.strategy.clone(), self.digest, pairs)?;
        }
        Ok(())
    }
    pub(crate) fn rolling_pair(&self) -> Result<myrmeon_core::core::IntervalPair> {
        let g = self
            .group
            .as_ref()
            .filter(|g| g.rolling.is_some() && g.slots.len() == 2)
            .ok_or_else(|| invalid("missing rolling pair"))?;
        let a = &g.slots[0];
        let b = &g.slots[1];
        Ok(myrmeon_core::core::IntervalPair {
            condition: a.condition.clone(),
            start_ns: a.pin.plan.clock.start_ns,
            end_ns: a.pin.plan.clock.end_ns,
            instruments: [
                a.pin.target.instrument.clone(),
                b.pin.target.instrument.clone(),
            ],
            assets: [
                a.pin.native_asset.clone().ok_or_else(|| invalid("asset"))?,
                b.pin.native_asset.clone().ok_or_else(|| invalid("asset"))?,
            ],
        })
    }
    pub(crate) fn append_window(&mut self, pin: Pin) -> Result<()> {
        self.group
            .as_mut()
            .ok_or_else(|| invalid("missing rolling schedule"))?
            .append(pin)
    }
    pub(super) fn check_group(&self, c: &crate::service::ServiceConfig) -> Result<()> {
        if let Some(g) = &self.group {
            for s in &g.slots {
                let symbol = s.pin.target.instrument.as_str();
                if let Some(asset) = &s.pin.native_asset {
                    let claims = c
                        .polymarket
                        .as_ref()
                        .ok_or_else(|| invalid("missing venue"))?
                        .config_array("claims")?
                        .ok_or_else(|| invalid("missing venue claims"))?;
                    if !claims.iter().any(|r| {
                        r.str_field("asset_id") == Ok(asset.as_str())
                            && r.str_field("tick_size").and_then(Price::parse) == Ok(s.pin.tick)
                            && r.int_field("fee_upper_bps") == Ok(c.fee_bps.raw())
                    }) {
                        return Err(invalid("missing exact approved native slot terms"));
                    }
                }
                if c.instrument != symbol
                    && !c.spot_instruments.get(symbol).is_some_and(|(base, ids)| {
                        base == symbol && ids.contains(self.strategy.as_str())
                    })
                {
                    return Err(invalid("schedule outcome outside account authorization"));
                }
            }
        }
        Ok(())
    }
    // Reattach only decisions already classified by full Journal recovery.
    // No exposure is accepted by inference from a Worker file.
    pub(crate) fn restore_pair_orders(&mut self, core: &EconomicCore, now: i64) -> Result<i64> {
        let g = self
            .group
            .as_mut()
            .filter(|g| g.exclusive)
            .ok_or_else(|| invalid("expected pair"))?;
        let mut orders = BTreeSet::new();
        let mut conditions = BTreeSet::new();
        for record in core.worker_decision_history(&self.strategy, &self.plan_id) {
            let p = record
                .original_proposal
                .as_ref()
                .ok_or_else(|| invalid("unclassified decision"))?;
            let slot = g
                .slots
                .iter_mut()
                .find(|s| s.pin.digest == p.trigger_key.schedule_digest)
                .ok_or_else(|| invalid("unmapped decision"))?;
            if p.trigger_key.mode != slot.pin.mode()
                || p.logical_run != self.run
                || !conditions.insert(slot.condition.clone())
            {
                return Err(invalid("duplicate interval decision"));
            }
            slot.pin.used = true;
            match record.receipt.order_refs.as_slice() {
                [] => {}
                [r] => {
                    let order = core
                        .order(&r.logical_order_id)
                        .ok_or_else(|| invalid("missing interval order"))?;
                    if core.order_obligation_open(order)
                        || !order.reserved_cash.is_zero()
                        || order.strategy != self.strategy
                        || order.instrument != slot.pin.target.instrument
                        || !orders.insert(order.id)
                        || cost(order)? > slot.max_unhedged
                    {
                        return Err(invalid("unresolved interval exposure"));
                    }
                    slot.order = Some(order.id);
                    slot.confirmed_at_ns = Some(now);
                }
                _ => return Err(invalid("multiple interval orders")),
            }
        }
        if core.archived_order_count() != 0 || core.orders().any(|(id, _)| !orders.contains(id)) {
            return Err(invalid("unclassified interval holdings"));
        }
        g.recovery_cut = Some(g.recovery_cut.map_or(now, |old| old.max(now)));
        // Entire windows already started at the new Writer cut are ineligible,
        // even if the former process crashed before the first durable receipt.
        for slot in &mut g.slots {
            if slot.pin.plan.clock.start_ns <= now {
                slot.pin.used = true;
            }
        }
        g.slots
            .iter()
            .find(|s| !s.pin.used && !conditions.contains(&s.condition))
            .map(|s| s.pin.plan.clock.start_ns)
            .or_else(|| {
                let meta = g.rolling.as_ref()?;
                let first = meta.int_field("first_ns").ok()?;
                let d = meta.int_field("period_ns").ok()?;
                let t =
                    first.checked_add(((now - first).div_euclid(d) + 1).max(0).checked_mul(d)?)?;
                (t < meta.int_field("expires_at_ns").ok()?).then_some(t)
            })
            .ok_or_else(|| invalid("no future window"))
    }
    // Called on a loss of book evidence, including overflow where the lost
    // instrument is unknown. A gap on either leg fences the shared attempt.
    pub(crate) fn fence_series_books(
        &mut self,
        instrument: Option<&myrmeon_core::ids::InstrumentId>,
        lose_continuity: bool,
        gateway: &crate::gateway::GatewayWriter,
    ) {
        let Some(group) = self.group.as_mut().filter(|g| g.exclusive) else {
            return;
        };
        for pair in group.slots.chunks_exact_mut(2) {
            let mut affected = false;
            for slot in pair.iter_mut() {
                if instrument.is_none_or(|id| id == &slot.pin.target.instrument) {
                    if lose_continuity {
                        slot.pin.book_ready = false;
                    }
                    affected = true;
                }
            }
            if affected {
                for slot in pair.iter().filter(|s| s.confirmed_at_ns.is_none()) {
                    if let Some(id) = slot.order {
                        gateway.invalidate_series_order(id);
                    }
                }
            }
        }
    }

    pub(crate) fn pair_instruments(
        &self,
        id: &myrmeon_core::ids::InstrumentId,
    ) -> Option<[&myrmeon_core::ids::InstrumentId; 2]> {
        self.group
            .as_ref()
            .filter(|g| g.exclusive)?
            .slots
            .chunks_exact(2)
            .find(|pair| pair.iter().any(|s| &s.pin.target.instrument == id))
            .map(|pair| {
                [
                    &pair[0].pin.target.instrument,
                    &pair[1].pin.target.instrument,
                ]
            })
    }
    pub(crate) fn next_worker_window(&self, now: i64) -> Option<i64> {
        let group = self.group.as_ref().filter(|g| g.exclusive)?;
        let meta = group.rolling.as_ref()?;
        let first = meta.int_field("first_ns").ok()?;
        let step = meta.int_field("period_ns").ok()?;
        let cut = group.recovery_cut.map_or(now, |prior| prior.max(now));
        let n = cut
            .checked_sub(first)?
            .checked_div_euclid(step)?
            .checked_add(1)?
            .max(0);
        let next = first.checked_add(n.checked_mul(step)?)?;
        (next > cut && next < meta.int_field("expires_at_ns").ok()?).then_some(next)
    }
    pub(crate) fn advance_recovery_cut(&mut self, now: i64) {
        if let Some(g) = self
            .group
            .as_mut()
            .filter(|g| g.exclusive && g.rolling.is_some())
        {
            g.recovery_cut = Some(g.recovery_cut.map_or(now, |cut| cut.max(now)));
        }
    }

    pub(crate) fn fresh_rolling_pair(
        &self,
        now: i64,
        fresh: impl Fn(&myrmeon_core::ids::InstrumentId, i64) -> Option<u64>,
    ) -> bool {
        self.group
            .as_ref()
            .filter(|g| g.exclusive && g.rolling.is_some())
            .is_some_and(|g| {
                g.slots.chunks_exact(2).any(|pair| {
                    let generation = |s: &Slot| {
                        let p = &s.pin;
                        if p.plan.clock.start_ns <= now || p.used || !p.book_ready {
                            return None;
                        }
                        fresh(
                            &p.target.instrument,
                            p.plan.sources[&p.plan.actions[0].target].max_age_ns,
                        )
                    };
                    generation(&pair[0])
                        .zip(generation(&pair[1]))
                        .is_some_and(|(a, b)| a == b)
                })
            })
    }
    pub(crate) fn pair_book_ready(&self, id: &myrmeon_core::ids::InstrumentId) -> Option<bool> {
        self.group
            .as_ref()
            .filter(|g| g.exclusive)?
            .slots
            .iter()
            .find(|s| &s.pin.target.instrument == id)
            .map(|s| s.pin.book_ready)
    }
    pub(crate) fn controlled_balance(&self, core: &EconomicCore) -> Option<Json> {
        let g = self.group.as_ref().filter(|g| g.exclusive)?;
        let book = core.ledger().strategy(&self.strategy)?;
        let quote = book.assets.balance(&core.config().quote);
        let mut positions = Json::object();
        for slot in &g.slots {
            if let Some(base) = core.instrument_base(&slot.pin.target.instrument) {
                let balance = book.assets.balance(base);
                positions = positions.set(&slot.id, Json::str(balance.free.to_string()));
            }
        }
        Some(
            Json::object()
                .set("free", Json::str(quote.free.to_string()))
                .set("reserved", Json::str(quote.reserved.to_string()))
                .set(
                    "settlement_due",
                    Json::str(quote.settlement_due.to_string()),
                )
                .set("inventory", positions),
        )
    }
    pub fn prior_exposure(&self, core: &EconomicCore) -> bool {
        if self.group.is_none() && self.native.is_none() {
            return false;
        }
        core.orders()
            .any(|(_, order)| order.strategy == self.strategy && core.order_obligation_open(order))
            || core.ledger().strategy(&self.strategy).is_none_or(|book| {
                book.assets.assets().any(|(asset, balance)| {
                    !balance.settlement_due.is_zero()
                        || !balance.reserved.is_zero()
                        || (asset.as_str() != "pUSD" && !balance.free.is_zero())
                })
            })
    }
    pub fn current_target(&self, p: &DecisionProposal) -> Option<&myrmeon_core::ids::InstrumentId> {
        match &self.group {
            None => Some(&self.target.instrument),
            Some(g) => g
                .slots
                .iter()
                .find(|s| s.pin.digest == p.trigger_key.schedule_digest)
                .map(|s| &s.pin.target.instrument),
        }
    }
    pub fn authorize_interval(
        &mut self,
        p: &DecisionProposal,
        msg: &Json,
        now: i64,
        core: &EconomicCore,
        books: &BTreeMap<myrmeon_core::ids::InstrumentId, MarketCut>,
    ) -> std::result::Result<(i64, i64), &'static str> {
        let bad = "INTERVAL_INVALID_EXPIRED_OR_USED";
        let Some(g) = &mut self.group else {
            return self.timing(p, msg, now).ok_or(bad);
        };
        let idx = g
            .slots
            .iter()
            .position(|s| s.pin.digest == p.trigger_key.schedule_digest)
            .ok_or(bad)?;
        let s = &g.slots[idx];
        if g.exclusive
            && g.slots
                .iter()
                .any(|x| x.condition == s.condition && (x.pin.used || x.order.is_some()))
        {
            return Err("INTERVAL_WINDOW_ALREADY_USED");
        }
        let mut pair_remaining = i64::MAX;
        if g.exclusive {
            if core.capital_domain_uncertain() {
                return Err("INTERVAL_ACCOUNT_UNCERTAIN");
            }
            if g.recovery_cut
                .is_some_and(|cut| s.pin.plan.clock.start_ns <= cut)
            {
                return Err("INTERVAL_RECOVERED_WINDOW");
            }
            let mut generation = None;
            for slot in &g.slots[(idx / 2 * 2)..][..2] {
                let pin = &slot.pin;
                let instrument = &pin.target.instrument;
                let book = books.get(instrument).ok_or("INTERVAL_PAIR_NOT_READY")?;
                let cut = &book.cut_ref;
                if g.rolling.is_some()
                    && generation
                        .replace(cut.source_generation)
                        .is_some_and(|old| old != cut.source_generation)
                {
                    return Err("INTERVAL_PAIR_NOT_READY");
                }
                if !pin.book_ready
                    || core.instrument_base(instrument).is_none()
                    || book.asks.is_empty()
                    || matches!((book.bids.first(),book.asks.first()), (Some(b),Some(a)) if b.price >= a.price)
                    || cut.available_at_ns > now
                    || cut.received_at_ns > now
                {
                    return Err("INTERVAL_PAIR_NOT_READY");
                }
                let age = pin.plan.sources[&pin.plan.actions[0].target].max_age_ns;
                let exchange = cut
                    .occurred_at_ns
                    .filter(|at| *at <= now)
                    .ok_or("INTERVAL_PAIR_NOT_READY")?;
                let expiry = cut.original_deadline_ns.min(
                    exchange
                        .min(cut.received_at_ns)
                        .checked_add(age)
                        .ok_or(bad)?,
                );
                pair_remaining = pair_remaining.min(
                    expiry
                        .checked_sub(now)
                        .filter(|ns| *ns > 0)
                        .ok_or("INTERVAL_PAIR_STALE")?,
                );
            }
        }
        let grid = msg.int_field("interval_ns").map_err(|_| bad)?;
        let mut cash = Cash::ZERO;
        let mut positions = BTreeMap::<&str, [Cash; 2]>::new();
        let mut first = None;
        for slot in &g.slots {
            let Some(id) = slot.order else { continue };
            let o = core.order(&id).ok_or("INTERVAL_OBLIGATION_UNKNOWN")?;
            let paid = cost(o).map_err(|_| "INTERVAL_COST_UNVERIFIED")?;
            cash = cash
                .checked_add(paid)
                .and_then(|v| v.checked_add(o.reserved_cash))
                .map_err(|_| bad)?;
            let q = &mut positions.entry(&slot.condition).or_default()[slot.side];
            *q = q.checked_add(o.filled_qty).map_err(|_| bad)?;
            if s.after.as_ref() == Some(&slot.id)
                && slot.confirmed_at_ns.is_some_and(|at| at < grid)
                && !core.order_obligation_open(o)
                && o.filled_qty.is_positive()
            {
                first = Some((o.filled_qty, paid));
            }
        }
        let (price, reserve) = match p.actions.as_slice() {
            [Action::PlaceIoc { price, qty, .. }] => {
                if let Some(cap) = s.cap {
                    let (amount, spent) = first.ok_or("FIRST_LEG_NOT_SETTLED")?;
                    if amount != Cash::from(*qty)
                        || *qty > s.pin.qty
                        || *qty < s.pin.min_qty
                        || qty.raw() % s.step.raw() != 0
                    {
                        return Err("LEG_SIZE");
                    }
                    let hold = DomainLedger::buy_reservation(*price, *qty, core.config().fee_bps)
                        .map_err(|_| bad)?;
                    if spent.checked_add(hold).map_err(|_| bad)?
                        > cap.mul_qty_floor(*qty).map_err(|_| bad)?
                    {
                        return Err("PAIR_COST");
                    }
                }
                (
                    *price,
                    DomainLedger::buy_reservation(*price, *qty, core.config().fee_bps)
                        .map_err(|_| bad)?,
                )
            }
            [Action::PlaceNative {
                price,
                total_pusd: Some(total),
                ..
            }] if s.pin.native.is_some() && s.after.is_none() => (*price, *total),
            [Action::BuyFakBudget { price, total, .. }] if s.after.is_none() => (*price, *total),
            _ => return Err(bad),
        };
        if !price.is_positive() {
            return Err(bad);
        }
        if s.after.is_none() && reserve > s.max_unhedged {
            return Err("UNHEDGED_LIMIT");
        }
        // Never use unfilled shares or provisional proceeds as capital.
        let paired = positions
            .values()
            .try_fold(Cash::ZERO, |a, q| a.checked_add(q[0].min(q[1])))
            .map_err(|_| bad)?;
        if cash
            .checked_sub(paired)
            .and_then(|v| v.checked_add(reserve))
            .map_err(|_| bad)?
            > g.max_loss
        {
            return Err("PORTFOLIO_LOSS");
        }
        let slot = &mut g.slots[idx];
        let qty = slot.pin.qty;
        if let Some((actual, _)) = first {
            slot.pin.qty = actual.to_qty().map_err(|_| bad)?;
        }
        let result = slot.pin.timing(p, msg, now);
        slot.pin.qty = qty;
        if g.exclusive && result.is_some() {
            // The Service owns the first valid attempt, even on a subsequent risk denial.
            slot.pin.used = true;
        }
        result.map(|(t, ns)| (t, ns.min(pair_remaining))).ok_or(bad)
    }
    pub fn admitted(
        &mut self,
        p: &DecisionProposal,
        refs: &[myrmeon_core::event::ApprovedOrderRef],
    ) {
        self.used = true;
        if let Some(g) = &mut self.group {
            if let Some(s) = g
                .slots
                .iter_mut()
                .find(|s| s.pin.digest == p.trigger_key.schedule_digest)
            {
                s.pin.used = true;
                if let [order] = refs {
                    s.order = Some(order.logical_order_id);
                }
            }
        }
    }
    pub fn terms_for(&self, id: LogicalOrderId) -> Option<Terms> {
        if self.native.is_some() {
            return None;
        }
        match &self.group {
            Some(g) => g
                .slots
                .iter()
                .find(|s| s.order == Some(id))
                .and_then(|s| s.pin.terms),
            None if self.native.is_some() => None,
            None => self.terms,
        }
    }
    pub fn confirmed(
        &mut self,
        core: &EconomicCore,
        utc_ns: i64,
        mut send: impl FnMut(Json) -> bool,
    ) {
        if let Some(g) = &mut self.group {
            for s in &mut g.slots {
                if s.confirmed_at_ns.is_some() {
                    continue;
                }
                let Some(order) = s.order.and_then(|id| core.order(&id)) else {
                    continue;
                };
                if core.order_obligation_open(order) {
                    continue;
                }
                let Ok(paid) = cost(order) else { continue };
                if send(
                    protocol::message("INTERVAL_SETTLED")
                        .set("slot_id", Json::str(&s.id))
                        .set("state", Json::str(order.state.as_str()))
                        .set("filled_qty", Json::str(order.filled_qty.to_string()))
                        .set("cost", Json::str(paid.to_string()))
                        .set("confirmed_at_ns", Json::int(utc_ns))
                        .set("revision", Json::int(core.financial_revision() as i64)),
                ) {
                    s.confirmed_at_ns = Some(utc_ns);
                }
            }
        }
    }
}

impl Group {
    fn append(&mut self, mut pin: Pin) -> Result<()> {
        let next = pin.group.take().ok_or_else(|| invalid("missing window"))?;
        if self.rolling.is_none()
            || self.rolling != next.rolling
            || self.max_loss != next.max_loss
            || self.slots.len() >= 576
            || pin.strategy != self.slots[0].pin.strategy
            || next.slots[0].pin.plan.clock.start_ns
                < self.slots.last().unwrap().pin.plan.clock.end_ns
            || next.slots.iter().any(|s| {
                self.slots.iter().any(|old| {
                    old.id == s.id
                        || old.condition == s.condition
                        || old.pin.target.instrument == s.pin.target.instrument
                        || old.pin.native_asset == s.pin.native_asset
                })
            })
        {
            return Err(invalid("rolling pair identity or scope mismatch"));
        }
        let mut slots = next.slots;
        if let Some(cut) = self.recovery_cut {
            for s in &mut slots {
                if s.pin.plan.clock.start_ns <= cut {
                    s.pin.used = true;
                }
            }
        }
        self.slots.extend(slots);
        Ok(())
    }
    pub(super) fn observe(&mut self, events: &[NormalizedMarketEvent], cut: bool) {
        for s in &mut self.slots {
            s.pin.observe(events, cut);
        }
    }

    pub(super) fn run(
        mut self: Box<Self>,
        version: &str,
        path: &Path,
        mut socket: TcpStream,
        rx: mpsc::Receiver<Json>,
        resume_from: Option<i64>,
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        use std::io::Write;
        if let Some(start) = resume_from {
            if !self.exclusive
                || self.rolling.is_none()
                    && !self
                        .slots
                        .iter()
                        .any(|s| s.pin.plan.clock.start_ns == start)
            {
                return Err("unverified recovery window".into());
            }
        }
        let mut engines = self
            .slots
            .iter()
            .map(|s| Engine::compile(s.pin.plan.clone()))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut books: Vec<Option<(MarketCut, Json)>> = vec![None; engines.len()];
        let mut prior = BTreeMap::new();
        let mut producers = BTreeMap::new();
        let mut book_generations = BTreeMap::new();
        let mut book_sequences = BTreeMap::<_, u64>::new();
        let mut settled = BTreeMap::<String, (i64, Qty)>::new();
        let mut outstanding = BTreeMap::new();
        let mut unresolved = BTreeMap::new();
        let mut fence = None;
        let mut rev = 0;
        let origin = Instant::now();
        let wall = jsonutil::now_ns();
        let mut pending = None;
        let mut retired = 0usize;
        loop {
            let now = wall
                .checked_add(i64::try_from(origin.elapsed().as_nanos())?)
                .ok_or("clock overflow")?;
            if unresolved.values().any(|d| Instant::now() >= *d) {
                eprintln!(
                    "{}",
                    serde_json::json!({"type":"RECONCILIATION_PENDING","slots": unresolved.keys().collect::<Vec<_>>()})
                );
                return Err("terminal order evidence missing, reconcile".into());
            }
            if self.rolling.is_some() {
                while retired + 2 < engines.len()
                    && self.slots[retired].pin.plan.clock.end_ns <= now
                    && (engines[retired].next_ns().is_none()
                        || resume_from
                            .is_some_and(|at| self.slots[retired].pin.plan.clock.start_ns < at))
                {
                    for n in retired..retired + 2 {
                        // Discard bulky histories once the next pair has inherited its references.
                        engines[n].release_expired_history(now)?;
                        books[n] = None;
                    }
                    retired += 2;
                }
            }
            let mut batch = vec![];
            if self.exclusive {
                for (i, pair) in engines.chunks_exact_mut(2).enumerate().skip(retired / 2) {
                    if resume_from.is_some_and(|at| self.slots[2 * i].pin.plan.clock.start_ns < at)
                    {
                        continue;
                    }
                    while let Some(t) = pair[0].next_ns().filter(|t| *t <= now) {
                        for (side, mut tick) in Engine::advance_exclusive_pair(
                            pair,
                            Some(now),
                            books[2 * i]
                                .as_ref()
                                .zip(books[2 * i + 1].as_ref())
                                .is_some_and(|((a, _), (b, _))| {
                                    self.rolling.is_none()
                                        || a.cut_ref.source_generation
                                            == b.cut_ref.source_generation
                                }),
                        )?
                        .into_iter()
                        .enumerate()
                        {
                            let n = 2 * i + side;
                            tick["slot_id"] = serde_json::json!(self.slots[n].id);
                            println!("{tick}");
                            if tick["actions"][0]["intent_id"].is_string() {
                                batch.push((t, n, tick["actions"][0].clone(), None));
                            }
                        }
                    }
                }
            } else {
                for (n, engine) in engines.iter_mut().enumerate() {
                    let slot = &self.slots[n];
                    let dependency = slot
                        .after
                        .as_ref()
                        .and_then(|key| settled.get(key))
                        .copied();
                    while let Some(t) = engine.next_ns().filter(|t| *t <= now) {
                        let ready = slot.after.is_none()
                            || dependency.is_some_and(|(at, q)| at < t && q.is_positive());
                        engine.advance_with_gate(t, Some(now), false, ready, |mut tick| {
                            tick["slot_id"] = serde_json::json!(slot.id);
                            if !ready {
                                tick["actions"][0]["reason"] =
                                    serde_json::json!("FIRST_LEG_PENDING");
                            }
                            println!("{tick}");
                            if tick["actions"][0]["intent_id"].is_string() {
                                batch.push((t, n, tick["actions"][0].clone(), dependency));
                            }
                        })?;
                    }
                }
            }
            batch.sort_by_key(|(t, n, _, _)| (*t, *n));
            for (t, n, a, dependency) in batch {
                let slot = &mut self.slots[n];
                let (cut, ticket) = books[n].as_ref().ok_or("missing schedule book")?;
                if let Some((_, q)) = dependency {
                    if q > slot.pin.qty || q < slot.pin.min_qty || q.raw() % slot.step.raw() != 0 {
                        println!(
                            "{}",
                            serde_json::json!({"type":"INTERVAL_REFUSED","slot_id":slot.id,"reason":"LEG_SIZE"})
                        );
                        continue;
                    }
                    slot.pin.qty = q;
                }
                // The order has a unique slot trigger while its installed
                // strategy version is the sealed digest of the whole schedule.
                let raw = slot
                    .pin
                    .proposal(t, &Json::parse(&a.to_string())?, cut, ticket, rev)?;
                let mut proposal = protocol::proposal_from(&raw)?;
                proposal.decision_key.strategy_version = version.into();
                let key = proposal.decision_key.as_string();
                let msg = protocol::proposal_message(&proposal)
                    .set("interval_ns", Json::int(t))
                    .set("order_validity", ticket.clone());
                if fence.is_none() {
                    fence = Some(
                        std::fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(path)?,
                    );
                }
                let log = fence.as_mut().unwrap();
                writeln!(log, "{}", field(&msg, "proposal")?.canonical_string())?;
                log.sync_all()?;
                write_frame(&mut socket, &msg)?;
                outstanding.insert(
                    key.clone(),
                    (slot.id.clone(), Instant::now() + Duration::from_secs(10)),
                );
                println!(
                    "{}",
                    serde_json::json!({"type":match slot.pin.mode(){Mode::LiveControlled=>"CONTROLLED_SUBMITTED",Mode::Live=>"LIVE_SUBMITTED",_=>"PAPER_SUBMITTED"},"slot_id":slot.id,"decision_key":key,"t":t,
                    "intent_id":a["intent_id"],"time_in_force":if slot.pin.terms.unwrap().full{"FOK"}else{"FAK"},
                    "shares":slot.pin.budget.is_none().then(||slot.pin.qty.to_string()),"total_pusd":a["total_pusd"],"limit":a["limit"]})
                );
            }
            if let Some(msg) = pending.take() {
                match protocol::kind(&msg)? {
                    "INTERVAL_PAIR_EXTENSION" => {
                        let more =
                            Pin::compile(field(&msg, "spec")?, self.slots[0].pin.run.as_str())?;
                        self.append(more)?;
                        for s in &self.slots[engines.len()..] {
                            let mut engine = Engine::compile(s.pin.plan.clone())?;
                            engine.warm_from_prior_window(&engines[engines.len() - 2])?;
                            engines.push(engine);
                            books.push(None);
                        }
                    }
                    protocol::DECISION_RECEIPT => {
                        let receipt = protocol::receipt_from(&msg)?;
                        let (id, _) = outstanding
                            .remove(&receipt.decision_key)
                            .ok_or("unexpected receipt")?;
                        if !receipt.order_refs.is_empty() && !settled.contains_key(&id) {
                            unresolved.insert(id, Instant::now() + Duration::from_secs(10));
                        }
                        rev = rev.max(receipt.economic_revision);
                        println!("{}", msg.canonical_string());
                    }
                    "INTERVAL_SETTLED" => {
                        let id = msg.str_field("slot_id")?.to_owned();
                        let qty = Qty::parse(msg.str_field("filled_qty")?)?;
                        unresolved.remove(&id);
                        let confirmed = msg.int_field("confirmed_at_ns")?;
                        if settled.insert(id, (now.max(confirmed), qty)).is_some() {
                            return Err("duplicate terminal notification".into());
                        }
                        rev = rev.max(u64::try_from(msg.int_field("revision")?)?);
                        println!("{}", msg.canonical_string());
                    }
                    "ERROR" => return Err(msg.canonical_string().into()),
                    kind @ (protocol::MARKET_CUT | protocol::MARKET_EVENT) => {
                        let cut = if kind == protocol::MARKET_CUT {
                            Some(MarketCut::from_json(field(&msg, "cut")?)?)
                        } else {
                            None
                        };
                        rev = rev.max(u64::try_from(
                            field(&msg, "account")?.int_field("economic_revision")?,
                        )?);
                        let mut projected = vec![vec![]; engines.len()];
                        for row in field(&msg, "events")?.as_array().ok_or("invalid events")? {
                            let e = NormalizedMarketEvent::from_json(row)?;
                            e.validate()?;
                            if e.available_at_ns > now
                                || e.received_at_ns > e.available_at_ns
                                || e.kind != e.binding.channel
                                || e.digest().hex() != row.str_field("digest")?
                            {
                                return Err("schedule input integrity".into());
                            }
                            let alias = e.binding.alias.clone();
                            let src = (
                                e.source_generation,
                                e.provenance.clone(),
                                e.rules_version.clone(),
                                e.logical_time.timeline_id.clone(),
                            );
                            let rolling_book = self.rolling.is_some()
                                && e.binding.venue.as_str() == "polymarket"
                                && book_key(&e.binding).is_some();
                            if rolling_book {
                                let generation = book_generations
                                    .entry(e.binding.instrument.clone())
                                    .or_insert(0u64);
                                if *generation > e.source_generation {
                                    continue;
                                }
                                if *generation < e.source_generation {
                                    if cut.is_none()
                                        || e.continuity.status != QualityStatus::Complete
                                        || !matches!(
                                            &e.payload,
                                            MarketPayload::Book {
                                                is_snapshot: true,
                                                ..
                                            }
                                        )
                                    {
                                        // A new subscription cannot start from a delta.
                                        continue;
                                    }
                                    *generation = e.source_generation;
                                }
                            }
                            let previous = producers
                                .entry(alias.clone())
                                .or_insert_with(|| src.clone());
                            if rolling_book && previous.0 < src.0 {
                                previous.0 = src.0;
                                prior.remove(&alias);
                            }
                            if previous != &src {
                                return Err("schedule producer changed".into());
                            }
                            if let Some((seq, digest)) =
                                prior.insert(alias, (e.source_sequence, e.digest()))
                            {
                                if seq == e.source_sequence && digest == e.digest() {
                                    continue;
                                }
                                if seq >= e.source_sequence {
                                    return Err("ambiguous source sequence".into());
                                }
                            }
                            let mut routed = false;
                            for (n, slot) in self.slots.iter().enumerate() {
                                let pin = &slot.pin;
                                let Some(b) =
                                    pin.bindings.iter().find(|b| b.alias == e.binding.alias)
                                else {
                                    continue;
                                };
                                if binding_key(b) != binding_key(&e.binding)
                                    || b.authorized_scope != e.binding.authorized_scope
                                    || b.schema_version != e.schema_version
                                {
                                    return Err("invalid schedule binding".into());
                                }
                                routed = true;
                                if n < retired
                                    || resume_from.is_some_and(|at| pin.plan.clock.start_ns < at)
                                {
                                    continue;
                                }
                                let name = pin
                                    .plan
                                    .sources
                                    .iter()
                                    .find(|(_, s)| {
                                        s.binding == binding_key(b)
                                            || Some(&s.binding) == book_key(b).as_ref()
                                    })
                                    .ok_or("unbound source")?
                                    .0;
                                if engines[n].next_ns().is_none()
                                    && (self.rolling.is_none()
                                        || n + 2 < engines.len()
                                        || name == &pin.plan.actions[0].target)
                                {
                                    continue;
                                }
                                if name == &pin.plan.actions[0].target {
                                    books[n] = if let Some(c) = &cut {
                                        if c.venue != pin.target.venue
                                            || c.instrument != pin.target.instrument
                                        {
                                            return Err("wrong outcome cut".into());
                                        }
                                        if self.exclusive
                                            && msg
                                                .get("interval_pair_book_ready")
                                                .and_then(Json::as_bool)
                                                != Some(true)
                                        {
                                            None
                                        } else {
                                            Some((
                                                c.clone(),
                                                field(&msg, "order_validity")?.clone(),
                                            ))
                                        }
                                    } else {
                                        None
                                    };
                                }
                                let mut v = project(
                                    &pin.plan,
                                    name,
                                    &e,
                                    cut.as_ref().and_then(|c| c.asks.first()).map(|l| l.price),
                                )?;
                                if rolling_book {
                                    // Wire sequences restart on resubscription. Keep the Engine's
                                    // accepted sequence monotone across both book aliases.
                                    let seq = book_sequences
                                        .entry(e.binding.instrument.clone())
                                        .or_default();
                                    *seq = seq.checked_add(1).ok_or("book sequence overflow")?;
                                    v.seq = *seq;
                                    v.id = format!("{}:{}", e.source_generation, v.id);
                                }
                                v.available_at_ns = Some(now);
                                projected[n].push(v);
                            }
                            if !routed {
                                return Err("unknown schedule input".into());
                            }
                        }
                        for (engine, mut rows) in engines.iter_mut().zip(projected).skip(retired) {
                            rows.sort_by(|a, b| {
                                (&a.source, a.seq, &a.id).cmp(&(&b.source, b.seq, &b.id))
                            });
                            for e in rows {
                                engine.ingest(e)?;
                            }
                        }
                    }
                    _ => {}
                }
            }
            if outstanding.values().any(|(_, d)| Instant::now() >= *d) {
                return Err("receipt missing, reconcile".into());
            }
            let next = engines
                .iter()
                .zip(&self.slots)
                .filter(|(_, s)| resume_from.is_none_or(|at| s.pin.plan.clock.start_ns >= at))
                .filter_map(|(e, _)| e.next_ns())
                .min();
            if next.is_none() && outstanding.is_empty() {
                if unresolved.is_empty()
                    && self
                        .rolling
                        .as_ref()
                        .is_none_or(|r| r.int_field("expires_at_ns").is_ok_and(|end| now >= end))
                {
                    break;
                }
            }
            let wait = Duration::from_nanos(next.map_or(250_000_000, |t| {
                t.saturating_sub(now).clamp(0, 250_000_000) as u64
            }));
            match rx.recv_timeout(wait) {
                Ok(msg) => pending = Some(msg),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(_) => return Err("schedule disconnected".into()),
            }
        }
        Ok(())
    }
}
