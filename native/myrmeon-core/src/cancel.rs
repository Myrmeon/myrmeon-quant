//! A single authorized cancellation of an already-installed order.
use crate::core::EconomicCoreConfig;
use crate::error::{EconError, Result};
use crate::event::{ApprovedOrderRef, DecisionProposal, TransportKind};
use crate::ids::{AccountId, Digest, LogicalOrderId, SendAttemptId};
use crate::json::Json;
use crate::ledger::cash_to_qty;
use crate::oms::OrderEntry;
use crate::perp::PerpOrderOptions;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelIntent {
    target: ApprovedOrderRef,
    account: AccountId,
    native_order_id: Option<String>,
    attempt: SendAttemptId,
}

impl CancelIntent {
    pub fn target(&self) -> &ApprovedOrderRef {
        &self.target
    }
    pub fn account(&self) -> &AccountId {
        &self.account
    }
    pub fn native_order_id(&self) -> Option<&str> {
        self.native_order_id.as_deref()
    }
    pub fn attempt(&self) -> SendAttemptId {
        self.attempt
    }

    pub(crate) fn prepare(
        config: &EconomicCoreConfig,
        proposal: &DecisionProposal,
        order: &OrderEntry,
        deadline: i64,
        revision: u64,
    ) -> Result<Self> {
        Self::prepare_bound(config, order, deadline, revision, &proposal.decision_key.as_string(),
            proposal.payload_digest(), proposal.auth_generation)
    }

    pub(crate) fn prepare_bound(
        config: &EconomicCoreConfig, order: &OrderEntry, deadline: i64, revision: u64,
        key: &str, digest: Digest, generation: u64,
    ) -> Result<Self> {
        let attempt = attempt_id(key, order.id, generation);
        let target = ApprovedOrderRef {
            buy_budget: order.buy_budget,
            native_order: order.native_order.clone(),
            perp_estimate: order.perp_estimate.clone(),
            close_authority_ref: order.close_authority_ref.clone(),
            mode: config.descriptor.mode,
            domain: config.descriptor.risk_domain.clone(),
            logical_order_id: order.id,
            client_order_id: order.client_order_id.clone(),
            logical_payload_digest: digest,
            economic_revision: revision,
            deadline_mono_ns: if order.native_order.is_some() {
                deadline
            } else {
                order.deadline_mono_ns.min(deadline)
            },
            auth_generation: generation,
            risk_contract_version: config.risk_contract_version.clone(),
            strategy_instance: order.strategy.clone(),
            venue: order.venue.clone(),
            instrument: order.instrument.clone(),
            product: order.product,
            side: order.side,
            price: order.price,
            qty: order.qty_as_qty()?,
            reserved_cash: order.reserved_cash,
            reserved_qty: cash_to_qty(order.reserved_qty)?,
            reserved_fee: order.reserved_fee,
            perp_options: PerpOrderOptions {
                reduce_only: order.reduce_only,
                close_only: order.close_only,
            },
        };
        Ok(Self {
            target,
            account: config.descriptor.account.clone(),
            native_order_id: order.venue_order_id.clone(),
            attempt,
        })
    }

    pub(crate) fn record(&self) -> Json {
        Json::object()
            .set("target", Json::str(self.target.logical_order_id.hex()))
            .set("attempt", Json::str(self.attempt.hex()))
            .set("account", Json::str(self.account.as_str()))
            .set(
                "strategy",
                Json::str(self.target.strategy_instance.as_str()),
            )
            .set("venue", Json::str(self.target.venue.as_str()))
            .set("instrument", Json::str(self.target.instrument.as_str()))
            .set("product", Json::str(self.target.product.as_str()))
            .set("deadline_mono_ns", Json::int(self.target.deadline_mono_ns))
            .set(
                "auth_generation",
                Json::int(self.target.auth_generation as i64),
            )
    }
}

fn attempt_id(decision: &str, target: LogicalOrderId, generation: u64) -> SendAttemptId {
    SendAttemptId(Digest::of_json(
        &Json::object()
            .set("schema", Json::str("myrmeon-cancel-attempt/1"))
            .set("decision", Json::str(decision))
            .set("target", Json::str(target.hex()))
            .set("auth_generation", Json::int(generation as i64)),
    ))
}

pub(crate) fn record_attempt(order: &mut OrderEntry, attempt: SendAttemptId) -> Result<()> {
    if order.cancel_attempt.is_some()
        && order.cancel_transport != Some(TransportKind::CancelProvenNotSent)
    {
        return Err(EconError::Conflict {
            what: "cancellation already pending",
        });
    }
    order.cancel_attempt = Some(attempt);
    order.cancel_transport = None;
    Ok(())
}

pub(crate) fn replay_attempt(
    order: &mut OrderEntry,
    row: &Json,
    decision: &str,
    account: &AccountId,
) -> Result<()> {
    let attempt = SendAttemptId(Digest::parse_hex(row.str_field("attempt")?)?);
    if row.str_field("account")? != account.as_str()
        || row.str_field("strategy")? != order.strategy.as_str()
        || row.str_field("venue")? != order.venue.as_str()
        || row.str_field("instrument")? != order.instrument.as_str()
        || row.str_field("product")? != order.product.as_str()
        || row.int_field("auth_generation")? != order.auth_generation as i64
        || (order.native_order.is_none() && row.int_field("deadline_mono_ns")? > order.deadline_mono_ns)
        || order.state.is_terminal()
        || attempt != attempt_id(decision, order.id, order.auth_generation)
    {
        return Err(EconError::Conflict {
            what: "cancel authority does not match installed order",
        });
    }
    record_attempt(order, attempt)
}
