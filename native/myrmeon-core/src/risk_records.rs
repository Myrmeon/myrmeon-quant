//! Low frequency risk decisions form their own Journal stream within the
//! economic prefix. They cannot be silently ignored by an older replay engine.
use super::*;
use std::collections::BTreeMap;

const CANCEL_SCOPE: &str = "operator-cancel/";

#[derive(Default, Clone, Debug)]
pub(super) struct Records {
    pub(super) pnl_cut: u64,
    values: BTreeMap<String, Json>,
    receipts: BTreeMap<String, Json>,
}
impl Records {
    pub(super) fn snapshot(&self) -> Json {
        Json::object()
            .set("schema", Json::str("myrmeon-risk-state/1"))
            .set("pnl_cut", Json::int(self.pnl_cut as i64))
            .set("values", Json::Object(self.values.clone()))
            .set("receipts", Json::Object(self.receipts.clone()))
    }
    pub(super) fn restore(v: &Json, seq: u64) -> Result<Self> {
        if v.str_field("schema")? != "myrmeon-risk-state/1" {
            return Err(EconError::Unsupported("risk snapshot version"));
        }
        let read = |field: &str| {
            v.get(field)
                .and_then(Json::as_object)
                .cloned()
                .ok_or(EconError::InvalidJson("risk snapshot map".into()))
        };
        let pnl_cut = v.uint_field::<u64>("pnl_cut")?;
        if pnl_cut > seq {
            return Err(EconError::InvalidJson(
                "risk valuation ahead of checkpoint".into(),
            ));
        }
        let state = Self {
            pnl_cut,
            values: read("values")?,
            receipts: read("receipts")?,
        };
        for row in state.values.values().chain(state.receipts.values()) {
            let sequence = row.uint_field::<u64>("sequence")?;
            if sequence == 0 || sequence > seq {
                return Err(EconError::InvalidJson("invalid risk cursor".into()));
            }
        }
        Ok(state)
    }
    fn install(&mut self, row: &Json, seq: u64) -> Result<()> {
        let scope = row.str_field("scope")?;
        let prev = self.values.get(scope).unwrap_or(&Json::Null);
        let after = row
            .get("after")
            .filter(|v| v.as_object().is_some())
            .ok_or(EconError::InvalidJson("risk after".into()))?;
        if scope.is_empty()
            || row.str_field("schema")? != "myrmeon-risk-change/1"
            || row.str_field("before")? != Digest::of_json(prev).hex()
            || row.uint_field::<u64>("sequence")? != seq
            || row.str_field("actor")?.is_empty()
            || row.str_field("reason")?.is_empty()
        {
            return Err(EconError::Conflict {
                what: "risk scope, version or actor",
            });
        }
        if let Some(id) = row.config_str("command_id")? {
            if id.is_empty() || self.receipts.contains_key(id) {
                return Err(EconError::Conflict {
                    what: "duplicate risk command",
                });
            }
            self.receipts.insert(
                id.into(),
                Json::object()
                    .set("sequence", Json::int(seq as i64))
                    .set("request", Json::str(row.str_field("request")?))
                    .set("scope", Json::str(scope))
                    .set("after", after.clone()),
            );
        }
        self.values.insert(
            scope.into(),
            Json::object()
                .set("sequence", Json::int(seq as i64))
                .set("value", after.clone()),
        );
        Ok(())
    }
}

impl EconomicCore {
    pub fn active_orders(&self) -> impl Iterator<Item = &OrderEntry> {
        self.orders.obligations()
    }
    pub fn pending_installations(&self) -> usize {
        self.pending_installs.len()
    }
    pub fn pending_fill_count(&self) -> usize {
        self.pending_fills.len()
    }
    /// Only the in-memory correction batch produced after durable replay.
    pub fn correction_owners(&self) -> impl Iterator<Item = Option<&StrategyId>> {
        self.outbox
            .iter()
            .filter(|e| e.event_type == DomainEventType::FillApplied)
            .map(|e| {
                e.order_ref
                    .as_ref()
                    .and_then(|id| self.order(id))
                    .map(|o| &o.strategy)
            })
    }
    pub fn pnl_cut(&self) -> u64 {
        self.risk_records.as_ref().map_or(0, |r| r.pnl_cut)
    }
    pub fn evidence_sequence(&self) -> u64 {
        self.evidence_sequence
    }
    pub fn risk_states(&self) -> impl Iterator<Item = (&str, &Json)> {
        self.risk_records
            .iter()
            .flat_map(|r| r.values.iter().map(|(s, v)| (s.as_str(), v)))
    }
    pub fn risk_record(&self, scope: &str) -> Option<&Json> {
        self.risk_records.as_ref()?.values.get(scope)
    }
    pub fn risk_receipt(&self, id: &str) -> Option<&Json> {
        self.risk_records.as_ref()?.receipts.get(id)
    }
    pub fn change_risk(
        &mut self,
        scope: &str,
        expected: u64,
        actor: &str,
        reason: &str,
        command: Option<(&str, Digest)>,
        after: Json,
        logical: &LogicalTime,
        mono: &MonoTime,
    ) -> Result<u64> {
        if scope.starts_with(CANCEL_SCOPE) {
            return Err(EconError::Unsupported("use operator_cancel for cancellation"));
        }
        self.record_risk(scope, expected, actor, reason, command, after, logical, mono)
    }

    /// The operator cannot create placements or consume a Worker's decision cursor.
    /// One risk event binds the command receipt and OMS attempt for recovery.
    pub fn operator_cancel(
        &mut self, owner: &StrategyId, target: LogicalOrderId, generation: u64,
        fingerprint: Digest, command_id: &str, request: Digest, deadline: i64,
        logical: &LogicalTime, mono: &MonoTime,
    ) -> Result<(u64, Option<crate::cancel::CancelIntent>)> {
        let scope = format!("{CANCEL_SCOPE}{}", target.hex());
        if let Some(prior) = self.risk_receipt(command_id) {
            if prior.str_field("scope")? != scope || prior.str_field("request")? != request.hex() {
                return Err(EconError::Conflict { what: "operator command identity" });
            }
            return Ok((prior.uint_field("sequence")?, None));
        }
        let deny = || EconError::Unsupported("CANCEL_TARGET_UNAVAILABLE");
        let order = self.order(&target).ok_or_else(deny)?;
        if !matches!(self.config.descriptor.mode, Mode::Live | Mode::LiveControlled)
            || self.is_stopped() || generation != self.auth_generation()
            || order.auth_generation != generation || &order.strategy != owner
            || !order.is_open() || order.native_order.is_none()
            || order.venue_order_id.as_deref().is_none_or(str::is_empty)
            || order.cancel_attempt.is_some() && order.cancel_transport != Some(crate::event::TransportKind::CancelProvenNotSent)
            || deadline <= mono.ticks_ns || Digest::of_json(&order.to_state_json()) != fingerprint
        {
            return Err(deny());
        }
        let cancel = crate::cancel::CancelIntent::prepare_bound(&self.config, order, deadline,
            self.financial_revision.checked_add(1).ok_or(EconError::Overflow("cancel revision"))?,
            command_id, request, generation)?;
        let expected = self.risk_record(&scope).map(|v| v.uint_field("sequence")).transpose()?.unwrap_or(0);
        let seq = self.record_risk(&scope, expected, "local-operator", "cancel selected order",
            Some((command_id, request)), cancel.record(), logical, mono)?;
        let mut entry = self.orders.get_mut(&target).expect("validated operator target");
        crate::cancel::record_attempt(&mut entry, cancel.attempt())?;
        Ok((seq, Some(cancel)))
    }

    fn record_risk(
        &mut self, scope: &str, expected: u64, actor: &str, reason: &str,
        command: Option<(&str, Digest)>, after: Json, logical: &LogicalTime, mono: &MonoTime,
    ) -> Result<u64> {
        if self.timeline != logical.timeline_id {
            return Err(EconError::Conflict {
                what: "risk timeline",
            });
        }
        if let Some((id, digest)) = command {
            if let Some(receipt) = self.risk_receipt(id) {
                if receipt.str_field("request")? != digest.hex()
                    || receipt.str_field("scope")? != scope
                {
                    return Err(EconError::Conflict {
                        what: "risk command identity",
                    });
                }
                return receipt.uint_field("sequence");
            }
        }
        let prior = self.risk_record(scope);
        if prior
            .map(|v| v.uint_field::<u64>("sequence"))
            .transpose()?
            .unwrap_or(0)
            != expected
        {
            return Err(EconError::Conflict {
                what: "stale risk revision",
            });
        }
        let seq = self
            .seq
            .checked_add(1)
            .ok_or(EconError::Overflow("risk sequence"))?;
        let mut payload = Json::object()
            .set("schema", Json::str("myrmeon-risk-change/1"))
            .set("sequence", Json::int(seq as i64))
            .set("scope", Json::str(scope))
            .set("actor", Json::str(actor))
            .set("reason", Json::str(reason))
            .set(
                "before",
                Json::str(Digest::of_json(prior.unwrap_or(&Json::Null)).hex()),
            )
            .set("after", after);
        if let Some((id, digest)) = command {
            payload = payload
                .set("command_id", Json::str(id))
                .set("request", Json::str(digest.hex()));
        }
        self.risk_records
            .get_or_insert_with(Default::default)
            .install(&payload, seq)?;
        self.next_sequence();
        let event = self.issue_event(
            DomainEventType::RiskProtectionChanged,
            payload,
            None,
            None,
            None,
            None,
            logical,
            mono,
        );
        self.emit(event);
        Ok(seq)
    }
    pub(super) fn replay_risk(&mut self, event: &DomainEvent) -> Result<()> {
        if let Some(id) = event.payload.str_field("scope")?.strip_prefix(CANCEL_SCOPE) {
            let target = LogicalOrderId(Digest::parse_hex(id)?);
            let record = event.payload.get("after").ok_or(EconError::Unsupported("missing cancel binding"))?;
            if record.str_field("target")? != id || event.payload.str_field("actor")? != "local-operator" {
                return Err(EconError::Conflict { what: "operator cancel binding" });
            }
            let mut entry = self.orders.get_mut(&target).ok_or(EconError::Conflict { what: "missing operator target" })?;
            crate::cancel::replay_attempt(&mut entry, record, event.payload.str_field("command_id")?,
                &self.config.descriptor.account)?;
        }
        self.risk_records
            .get_or_insert_with(Default::default)
            .install(&event.payload, event.sequence)
    }
}
