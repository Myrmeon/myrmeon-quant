//! Low frequency risk decisions form their own Journal stream within the
//! economic prefix. They cannot be silently ignored by an older replay engine.
use super::*;
use std::collections::BTreeMap;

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
        self.risk_records
            .get_or_insert_with(Default::default)
            .install(&event.payload, event.sequence)
    }
}
