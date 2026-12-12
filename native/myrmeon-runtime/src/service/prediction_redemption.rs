//! Controlled redemption follows the same single-writer inventory and Journal as orders.
//! Chain reads and transaction submission run outside the Service event loop.
use super::*;
use crate::polymarket::{
    market_outcomes, redemption_tx::{Approval, BroadcastError, Delivery, GasPolicy, Recovery, Sender},
    transport::Transport, MarketVersion, OutcomeAsset,
};
use alloy_primitives::{Address, B256};
use std::sync::mpsc::{Receiver, TryRecvError};

struct Plan {
    transport: Arc<Transport>,
    sender: Option<Sender>,
    observed_transaction: Option<B256>,
    outcomes: Vec<OutcomeAsset>,
    asset: OutcomeAsset,
    amount_1e6: u128,
    gas: GasPolicy,
    wallet: Address,
    ownership: Json,
}

impl Plan {
    fn approval(&self) -> Approval<'_> {
        Approval {
            intent: self.id(), wallet: self.wallet, outcomes: &self.outcomes, asset: &self.asset,
            amount_1e6: self.amount_1e6, gas: self.gas,
        }
    }

    fn id(&self) -> Digest { Digest::of_json(&self.ownership) }
}

enum Observation {
    Resolution(Json),
    Delivery(Delivery),
    ProvenUnsent(u64,u64),
    Receipt(Json),
    Waiting,
}

pub(super) struct ManagedRedemption {
    plan: Arc<Plan>,
    owners: Vec<StrategyId>,
    work: Option<Receiver<Result<Observation>>>,
    ready_to_send: Option<(u64, u64)>,
    local_receipt: Option<Json>,
    next_poll: Instant,
    awaiting_durability: Option<u64>,
    finished: bool,
}

fn invalid_redemption(message: &str) -> EconError {
    EconError::InvalidInput(format!("Polymarket redemption: {message}"))
}

impl ManagedRedemption {
    pub(super) fn prepare(
        config: &ServiceConfig, section: &Json, transport: Arc<Transport>,
    ) -> Result<Option<Self>> {
        let (value, external) = match (section.get("controlled_redemption"), section.get("redemption_reconcile")) {
            (Some(value), None) => (value, false),
            (None, Some(value)) => (value, true),
            (None, None) => return Ok(None),
            _ => return Err(invalid_redemption("choose either controlled submission or observed transaction reconciliation")),
        };
        if !external && config.mode != Mode::LiveControlled {
            return Err(invalid_redemption("redemption is currently enabled only for a controlled lane"));
        }
        let instrument = InstrumentId::new(value.str_field("instrument")?)?;
        let asset = transport.redemption_outcome(&instrument)?.clone();
        let outcomes = market_outcomes(value.get("market").ok_or_else(|| invalid_redemption("missing market"))?)?;
        if !external && asset.version != MarketVersion::PositionManager || outcomes.len() != 2
            || !outcomes.contains(&asset)
        {
            return Err(invalid_redemption("controlled redemption requires a registered PositionManager outcome"));
        }
        let encoded: &[Json] = match value.get("legs") {
            Some(rows) if external => rows.as_array().ok_or_else(|| invalid_redemption("invalid redemption legs"))?,
            Some(_) => return Err(invalid_redemption("controlled exact-quantity redemption requires one outcome")),
            None => std::slice::from_ref(value),
        };
        let mut instruments = BTreeSet::new();
        let mut owners = BTreeSet::new();
        let mut total = Cash::ZERO;
        let mut legs = Vec::new();
        for leg in encoded {
            let leg_instrument = InstrumentId::new(leg.str_field("instrument")?)?;
            if !instruments.insert(leg_instrument.clone()) || !outcomes.contains(transport.redemption_outcome(&leg_instrument)?) {
                return Err(invalid_redemption("invalid or repeated redemption outcome"));
            }
            let mut shares = BTreeMap::new();
            for entry in leg.get("owners").and_then(Json::as_array)
                .ok_or_else(|| invalid_redemption("missing authorized owners"))? {
                let owner = StrategyId::new(entry.str_field("strategy")?)?;
                let count = Cash::parse(entry.str_field("shares")?)?;
                if !count.is_positive() || count.raw() % 100 != 0 || shares.insert(owner.clone(), count).is_some() {
                    return Err(invalid_redemption("invalid amount or duplicate authorized owner"));
                }
                total = total.checked_add(count)?;
                owners.insert(owner);
            }
            legs.push(Json::object().set("instrument", Json::str(leg_instrument.as_str()))
                .set("owners", Json::array(shares.iter().map(|(owner, count)| Json::object()
                    .set("strategy", Json::str(owner.as_str()))
                    .set("shares", Json::str(count.to_canonical()))).collect())));
        }
        if !total.is_positive() {
            return Err(invalid_redemption("empty authorized redemption"));
        }
        let gas = if external {
            GasPolicy {gas_limit: 0, max_fee_per_gas_wei: 0, priority_fee_per_gas_wei: 0, max_total_fee_wei: 0}
        } else {
            GasPolicy {
            gas_limit: u64::try_from(value.int_field("gas_limit")?).map_err(|_| invalid_redemption("gas limit"))?,
            max_fee_per_gas_wei: decimal_u128(value, "max_fee_per_gas_wei")?,
            priority_fee_per_gas_wei: decimal_u128(value, "priority_fee_per_gas_wei")?,
            max_total_fee_wei: decimal_u128(value, "max_total_fee_wei")?,
            }
        };
        let wallet = transport.redemption_wallet();
        let ownership = Json::object().set("wallet", Json::str(format!("{wallet:#x}")))
            .set("asset_id", Json::str(&asset.asset_id)).set("config", Json::str(Digest::of_json(value).hex()))
            .set("legs", Json::array(legs));
        let (sender, observed_transaction) = if external {
            let transaction = value.str_field("tx")?.parse().map_err(|_| invalid_redemption("invalid observed transaction hash"))?;
            (None, Some(transaction))
        } else {
            let identity_root = PathBuf::from(value.str_field("identity_root")?);
            if !identity_root.is_absolute() {
                return Err(invalid_redemption("absolute wallet identity root required"));
            }
            (Some(transport.controlled_redemption_sender(value, &identity_root)?), None)
        };
        Ok(Some(Self {
            plan: Arc::new(Plan {transport, sender, observed_transaction, outcomes, asset, amount_1e6: (total.raw() / 100) as u128,
                gas, wallet, ownership}),
            owners: owners.into_iter().collect(),
            work: None, ready_to_send: None, local_receipt: None, next_poll: Instant::now(),
            awaiting_durability: None, finished: false,
        }))
    }

    pub(super) fn tick(&mut self, runtime: &mut Runtime) {
        // An authenticated chain receipt can settle an already replayed inventory
        // hold even when general account reconciliation still bars new sends.
        let restored_hold = runtime.restore.durable_digest.is_some()
            && runtime.core().pending_prediction_redemption(self.plan.id());
        if self.finished || (!runtime.economic_restore_complete && !restored_hold)
            || Instant::now() < self.next_poll
        {
            return;
        }
        self.next_poll = Instant::now() + Duration::from_secs(1);
        if let Err(error) = self.advance(runtime) {
            write_fault(runtime, runtime.faults.observe("GATEWAY", "POLYMARKET_REDEMPTION",
                "BLOCKED", faults::reason(&error)));
        }
    }

    fn advance(&mut self, runtime: &mut Runtime) -> Result<()> {
        if let Some(end) = self.awaiting_durability {
            self.finished = runtime.journal.durable_prefix() >= end;
            return Ok(());
        }
        if runtime.core().completed_prediction_redemption(self.plan.id()) {
            self.finished = true;
            return Ok(());
        }
        if let Some(inbox) = &self.work {
            let observation = match inbox.try_recv() {
                Err(TryRecvError::Empty) => return Ok(()),
                Err(TryRecvError::Disconnected) => Err(invalid_redemption("observer exited")),
                Ok(observation) => observation,
            };
            self.work = None;
            match observation? {
                Observation::Resolution(observed) => {
                    if observed.str_field("status")? == "PAYOUT_DETERMINED" && !runtime.stopped && !runtime.protection.uncertain(runtime) {
                        let mono = runtime.authority.now();
                        let logical = runtime.visible_time(&mono, None);
                        let generation = runtime.core().auth_generation();
                        let reserve = runtime.core_mut().reserve_prediction_redemption(&self.plan.ownership, &logical, &mono)?;
                        debug_assert_eq!(reserve, self.plan.id());
                        self.ready_to_send = Some((runtime.core().seq(), generation));
                        // This process alone can prove the hold has never reached the sender.
                        runtime.protection.unbroadcast = Some(reserve);
                        flush_core_events(runtime);
                    }
                }
                Observation::Receipt(observed) => {
                    if observed.str_field("status")? == "FINALIZED_REDEMPTION" {
                        self.local_receipt = Some(observed);
                    }
                }
                Observation::ProvenUnsent(end, generation) => {
                    // Never refresh the original authority. A stale generation
                    // cannot acquire the replacement contract's send right.
                    self.ready_to_send = Some((end, generation));
                    runtime.protection.unbroadcast = Some(self.plan.id());
                    return Ok(());
                }
                Observation::Delivery(delivery) => {
                    let state = match delivery {
                        Delivery::Acknowledged(_) => "POLYGON_HASH_ACKNOWLEDGED",
                        Delivery::Ambiguous(_) => "POLYGON_SEND_UNCERTAIN",
                        Delivery::PreviouslyPrepared(_) => "POLYGON_HASH_ALREADY_PREPARED",
                    };
                    write_fault(runtime, runtime.faults.observe("GATEWAY", "POLYMARKET_REDEMPTION", "OBSERVED", state));
                }
                Observation::Waiting => {}
            }
        }
        if let Some(receipt) = &self.local_receipt {
            let fact = self.fact(receipt)?;
            let mono = runtime.authority.now();
            let logical = runtime.visible_time(&mono, None);
            runtime.core_mut().apply_finalized_prediction_redemption(&fact, &logical, &mono)?;
            self.awaiting_durability = Some(runtime.core().seq());
            flush_core_events(runtime);
            return Ok(());
        }
        let plan = self.plan.clone();
        if let Some(observed) = plan.observed_transaction {
            self.launch(move || plan.transport.redemption_receipt(&plan.outcomes, &plan.asset, observed).map(Observation::Receipt))?;
        } else if let Some((end, generation)) = self.ready_to_send {
            if runtime.protection.uncertain(runtime) || runtime.journal.durable_prefix() < end {
                return Ok(());
            }
            let deadline = runtime.authority.now().ticks_ns.saturating_add(10_000_000_000);
            let mut first = runtime.gateway.redemption_write_fence(&self.owners, generation, deadline)
                .map_err(|_| invalid_redemption("sending authority is closed"))?;
            self.launch(move || match plan.sender.as_ref().expect("controlled sender")
                .broadcast(&plan.approval(), &mut first) {
                Ok(result) => Ok(Observation::Delivery(result)),
                Err(BroadcastError::ProvenUnsent) => Ok(Observation::ProvenUnsent(end,generation)),
                Err(BroadcastError::Unverified(error)) => Err(error),
            })?;
            self.ready_to_send = None;
            runtime.protection.unbroadcast = None;
        } else if runtime.core().pending_prediction_redemption(plan.id()) {
            self.launch(move || match plan.sender.as_ref().expect("controlled sender").recover(&plan.approval())? {
                Recovery::Receipt {identity, ..} => plan.transport.redemption_receipt(&plan.outcomes, &plan.asset, identity.hash)
                    .map(Observation::Receipt),
                Recovery::NoPreparedIdentity | Recovery::Unobserved(_) => Ok(Observation::Waiting),
            })?;
        } else if !runtime.stopped && !runtime.gateway.is_stopped() && !runtime.protection.uncertain(runtime)
            && self.owners.iter().all(|owner| runtime.gateway.strategy_authorized(owner.as_str()))
        {
            self.launch(move || plan.transport.redemption_resolution(&plan.outcomes).map(Observation::Resolution))?;
        }
        Ok(())
    }

    fn launch(&mut self, f: impl FnOnce() -> Result<Observation> + Send + 'static) -> Result<()> {
        let (out, input) = mpsc::sync_channel(1);
        std::thread::Builder::new().name("polymarket-redemption".into())
            .spawn(move || { let _ = out.send(f()); })
            .map_err(|_| invalid_redemption("cannot launch chain observer"))?;
        self.work = Some(input);
        Ok(())
    }

    fn fact(&self, receipt: &Json) -> Result<Json> {
        let fee_wei = if receipt.str_field("fee_payer")? == format!("{:#x}", self.plan.wallet) {
            decimal_u128(receipt, "fee_wei")?
        } else { 0 };
        let (rows, collateral) = if let Some(rows) = receipt.get("outcomes").and_then(Json::as_array) {
            let token = receipt.str_field("collateral_contract")?;
            let asset = if token.eq_ignore_ascii_case(crate::polymarket::route::COLLATERAL) { "pUSD" }
                else if token.eq_ignore_ascii_case("0x2791Bca1f2de4661ED88A30C99A7a9449Aa84174") { "USDCe" }
                else { return Err(invalid_redemption("unrecognized collateral asset")); };
            (rows.as_slice(), asset)
        } else { (std::slice::from_ref(receipt), "pUSD") };
        if fee_wei % 10_000_000_000 != 0 {
            return Err(invalid_redemption("receipt fee is below the ledger currency granularity"));
        }
        let decimal_cash = |amount: u128, factor: i128| {
            i128::try_from(amount).ok().and_then(|raw| raw.checked_mul(factor))
                .map(|raw| Json::str(Cash::from_raw(raw).to_canonical())).ok_or_else(|| invalid_redemption("cash range"))
        };
        let planned = self.plan.ownership.get("legs").and_then(Json::as_array).expect("authorized legs");
        let mut total = 0u128;
        let mut previous_fee = Cash::ZERO;
        let mut legs = Vec::new();
        for row in rows {
            let burned = decimal_u128(row, "burned_1e6")?;
            if burned == 0 { continue; }
            let instrument = row.str_field("instrument")?;
            let leg = planned.iter().find(|leg| leg.str_field("instrument").ok() == Some(instrument))
                .ok_or_else(|| invalid_redemption("finalized burn outside the supplied ownership scope"))?;
            total = total.checked_add(burned).ok_or_else(|| invalid_redemption("burn sum overflow"))?;
            if total > self.plan.amount_1e6 {
                return Err(invalid_redemption("finalized burn exceeds supplied ownership"));
            }
            let fee_cash = Cash::from_raw(i128::try_from(fee_wei / 10_000_000_000)
                .map_err(|_| invalid_redemption("fee amount outside ledger range"))?);
            let charged = myrmeon_core::fixed::scale_ratio(fee_cash, total as i128, self.plan.amount_1e6 as i128, false)?;
            legs.push(leg.clone().set("burned_shares", decimal_cash(burned, 100)?)
                .set("received", decimal_cash(decimal_u128(row, "received_1e6")?, 100)?)
                .set("collateral_asset", Json::str(collateral))
                .set("fee_asset", Json::str("POL"))
                .set("fee", Json::str(charged.checked_sub(previous_fee)?.to_canonical())));
            previous_fee = charged;
        }
        if total != self.plan.amount_1e6 || legs.len() != planned.len() {
            return Err(invalid_redemption("receipt does not cover the supplied ownership"));
        }
        let fact = Json::object().set("transaction_id", Json::str(receipt.str_field("tx")?.trim_start_matches("0x")))
            .set("wallet", Json::str(format!("{:#x}", self.plan.wallet)))
            .set("evidence", receipt.clone())
            .set("legs", Json::array(legs));
        Ok(if self.plan.observed_transaction.is_some() {fact} else {fact.set("reservation", Json::str(self.plan.id().hex()))})
    }
}

fn decimal_u128(value: &Json, key: &str) -> Result<u128> {
    value.str_field(key)?.parse().map_err(|_| invalid_redemption("invalid integer amount"))
}
