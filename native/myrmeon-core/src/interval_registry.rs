//! Journal-backed activation of already verified binary outcome mappings.
//! No worker input can supply an instrument, a price limit or an authority.
use super::*;
use std::collections::{BTreeSet, VecDeque};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IntervalPair {
    pub condition: String,
    pub instruments: [InstrumentId; 2],
    pub assets: [String; 2],
    pub start_ns: i64,
    pub end_ns: i64,
}

#[derive(Clone, Debug)]
pub(super) struct Registry {
    strategy: StrategyId,
    plan: Digest,
    queue: VecDeque<IntervalPair>,
    rolling: Option<Rolling>,
    pending: Option<(u64, u64, Digest)>,
}
#[derive(Clone, Debug)]
struct Rolling {
    period: i64,
    expires: i64,
    opening: IntervalPair,
    active: Vec<(IntervalPair, String)>,
    proof: Option<String>,
}
impl Rolling {
    fn accepts(&self, p: &IntervalPair) -> bool {
        let start = self.opening.start_ns;
        p.start_ns
            >= self
                .active
                .last()
                .map_or(self.opening.end_ns, |x| x.0.end_ns)
            && p.end_ns <= self.expires
            && p.end_ns.checked_sub(p.start_ns) == Some(self.period)
            && (p.start_ns - start) % self.period == 0
            && !p.condition.is_empty()
            && p.instruments[0] != p.instruments[1]
            && p.assets[0] != p.assets[1]
            && std::iter::once(&self.opening)
                .chain(self.active.iter().map(|x| &x.0))
                .all(|x| {
                    x.condition != p.condition && !x.assets.iter().any(|a| p.assets.contains(a))
                })
    }
}
impl Registry {
    fn with_proof(&self, msg: Json) -> Json {
        if let Some(proof) = self.rolling.as_ref().and_then(|s| s.proof.as_ref()) {
            msg.set("market_proof", Json::str(proof))
        } else {
            msg
        }
    }

    fn payload(&self, account: &str, pair: &IntervalPair) -> Json {
        Json::object()
            .set("schema", Json::str("interval-pair-registration/1"))
            .set("account", Json::str(account))
            .set("schedule", Json::str(self.plan.hex()))
            .set("condition", Json::str(&pair.condition))
            .set("start_ns", Json::int(pair.start_ns))
            .set("end_ns", Json::int(pair.end_ns))
            .set(
                "claims",
                Json::array(
                    (0..2)
                        .map(|i| {
                            Json::object()
                                .set("instrument", Json::str(pair.instruments[i].as_str()))
                                .set("asset_id", Json::str(&pair.assets[i]))
                        })
                        .collect(),
                ),
            )
    }
}
impl EconomicCore {
    /// Prime the trusted mapping from the Service's exact sealed plan, before
    /// any replay. The opening pair already supplies multi-instrument keys.
    pub fn prepare_interval_pairs(
        &mut self,
        strategy: StrategyId,
        plan: Digest,
        pairs: Vec<IntervalPair>,
    ) -> Result<()> {
        let d = &self.config.descriptor;
        if self.seq != 0
            || d.mode != Mode::LiveControlled
            || d.product != Product::PredictionClaim
            || d.venue.as_str() != "polymarket"
            || self.config.quote.as_str() != "pUSD"
            || self.additional_spot_bases.is_empty()
            || self.interval_registry.is_some()
            || pairs.is_empty()
            || pairs.len() > 15
        {
            return Err(EconError::Unsupported("controlled interval pair schedule"));
        }
        let mut previous = 0;
        let mut ids = BTreeSet::new();
        let mut assets = BTreeSet::new();
        let mut conditions = BTreeSet::new();
        for pair in &pairs {
            if pair.start_ns < previous
                || pair.start_ns <= 0
                || pair.end_ns <= pair.start_ns
                || pair.condition.is_empty()
                || !conditions.insert(&pair.condition)
            {
                return Err(EconError::Unsupported("interval condition or window"));
            }
            previous = pair.end_ns;
            for (id, asset) in pair.instruments.iter().zip(&pair.assets) {
                AssetId::new(id.as_str())?;
                if !ids.insert(id)
                    || !assets.insert(asset)
                    || asset.is_empty()
                    || self.instrument_base(id).is_some()
                    || id.as_str() == "pUSD"
                    || !d
                        .settlement_assets
                        .iter()
                        .any(|a| a.as_str() == id.as_str())
                {
                    return Err(EconError::Unsupported("interval outcome identity"));
                }
            }
        }
        self.interval_registry = Some(Box::new(Registry {
            strategy,
            plan,
            queue: pairs.into(),
            rolling: None,
            pending: None,
        }));
        Ok(())
    }

    pub fn prepare_rolling_pairs(
        &mut self,
        strategy: StrategyId,
        plan: Digest,
        opening: IntervalPair,
        expires: i64,
    ) -> Result<()> {
        let d = &self.config.descriptor;
        let period = opening
            .end_ns
            .checked_sub(opening.start_ns)
            .ok_or(EconError::Overflow("period"))?;
        if self.seq != 0
            || self.interval_registry.is_some()
            || !matches!(d.mode, Mode::LiveControlled | Mode::Live)
            || d.product != Product::PredictionClaim
            || d.venue.as_str() != "polymarket"
            || self.config.quote.as_str() != "pUSD"
            || opening.start_ns <= 0
            || period <= 0
            || expires < opening.end_ns
            || (expires - opening.start_ns) % period != 0
            || (expires - opening.start_ns) / period > 288
            || opening
                .instruments
                .iter()
                .any(|id| self.instrument_base(id).is_none())
        {
            return Err(EconError::Unsupported("controlled rolling schedule"));
        }
        self.interval_registry = Some(Box::new(Registry {
            strategy,
            plan,
            queue: VecDeque::new(),
            pending: None,
            rolling: Some(Rolling {
                period,
                expires,
                opening,
                active: vec![],
                proof: None,
            }),
        }));
        Ok(())
    }
    pub(crate) fn registered_for(&self, strategy: &StrategyId, pair: &IntervalPair) -> bool {
        self.interval_registry
            .as_ref()
            .is_some_and(|r| &r.strategy == strategy)
            && self.rolling_proofs().iter().any(|(p, _)| p == pair)
    }
    pub fn rolling_proofs(&self) -> &[(IntervalPair, String)] {
        self.interval_registry
            .as_ref()
            .and_then(|r| r.rolling.as_ref())
            .map_or(&[], |s| s.active.as_slice())
    }
    pub fn queue_discovered_pair(&mut self, pair: IntervalPair, proof: String) -> Result<()> {
        for (id, token) in pair.instruments.iter().zip(&pair.assets) {
            AssetId::new(id.as_str())?;
            if self.instrument_base(id).is_some() || id.as_str() == "pUSD" || token.is_empty() {
                return Err(EconError::Unsupported("duplicate or empty claim"));
            }
        }
        let r = self
            .interval_registry
            .as_mut()
            .ok_or(EconError::Unsupported("no registry"))?;
        let s = r
            .rolling
            .as_mut()
            .ok_or(EconError::Unsupported("static registry"))?;
        if proof.is_empty() || proof.len() > 262144 || !r.queue.is_empty() || !s.accepts(&pair) {
            return Err(EconError::Unsupported("unapproved rolling window"));
        }
        s.proof = Some(proof);
        r.queue.push_back(pair);
        Ok(())
    }

    pub fn next_interval_registration(&self) -> Option<i64> {
        let registry = self.interval_registry.as_ref()?;
        if registry.pending.is_some() {
            return None;
        }
        let next = registry.queue.front()?;
        Some(next.start_ns.saturating_sub(next.end_ns - next.start_ns))
    }

    /// Queue one low-frequency registration. Until the matching durable release,
    /// instrument_base remains absent and no execution cut can be admitted.
    pub fn stage_interval_pair(&mut self, logical: &LogicalTime, mono: &MonoTime) -> Result<()> {
        let due = self
            .next_interval_registration()
            .ok_or(EconError::Unsupported("no pending pair"))?;
        if logical.timeline_id != self.timeline || logical.ticks_ns < due || self.is_stopped() {
            return Err(EconError::Unsupported("pair not due or stopped"));
        }
        let r = self.interval_registry.as_ref().unwrap();
        let payload = r.with_proof(r.payload(self.config.descriptor.account.as_str(), &r.queue[0]));
        self.seq = self
            .seq
            .checked_add(1)
            .ok_or(EconError::Overflow("interval registration sequence"))?;
        let event = self.issue_event(
            DomainEventType::IntervalPairRegistered,
            payload,
            None,
            None,
            None,
            Some(r.strategy.clone()),
            logical,
            mono,
        );
        self.interval_registry.as_mut().unwrap().pending =
            Some((event.stream_epoch, event.sequence, event.event_id));
        self.emit(event);
        Ok(())
    }

    pub fn acknowledge_interval_pair(&mut self, event: &DomainEvent) -> Result<()> {
        let key = (event.stream_epoch, event.sequence, event.event_id);
        if self.interval_registry.as_ref().and_then(|r| r.pending) != Some(key) {
            return Err(EconError::Conflict {
                what: "interval pair Journal ACK mismatch",
            });
        }
        self.apply_interval_pair(event)
    }

    pub(super) fn apply_interval_pair(&mut self, event: &DomainEvent) -> Result<()> {
        let error = EconError::Conflict {
            what: "unapproved interval pair registration",
        };
        if self
            .interval_registry
            .as_ref()
            .is_some_and(|r| r.rolling.is_some() && r.queue.is_empty())
        {
            let p = &event.payload;
            let [a, b] = p
                .get("claims")
                .and_then(Json::as_array)
                .ok_or_else(|| error.clone())?
                .as_slice()
            else {
                return Err(error);
            };
            let next = IntervalPair {
                condition: p.str_field("condition")?.into(),
                start_ns: p.int_field("start_ns")?,
                end_ns: p.int_field("end_ns")?,
                instruments: [
                    InstrumentId::new(a.str_field("instrument")?)?,
                    InstrumentId::new(b.str_field("instrument")?)?,
                ],
                assets: [
                    a.str_field("asset_id")?.into(),
                    b.str_field("asset_id")?.into(),
                ],
            };
            self.queue_discovered_pair(next, p.str_field("market_proof")?.into())?;
        }
        let Some(r) = self.interval_registry.as_ref() else {
            return Err(error);
        };
        let Some(next) = r.queue.front() else {
            return Err(error);
        };
        if event.event_type != DomainEventType::IntervalPairRegistered
            || event.strategy_instance.as_ref() != Some(&r.strategy)
            || event.logical_run != self.config.logical_run
            || event.domain_id != self.config.descriptor.risk_domain
            || event.logical_time.timeline_id != self.timeline
            || event.logical_time.ticks_ns
                < next.start_ns.saturating_sub(next.end_ns - next.start_ns)
            || event.payload
                != r.with_proof(r.payload(self.config.descriptor.account.as_str(), next))
            || next
                .instruments
                .iter()
                .any(|id| self.instrument_base(id).is_some())
        {
            return Err(error);
        }
        let [a, b] = &next.instruments;
        let bases = [
            (a.clone(), AssetId::new(a.as_str())?),
            (b.clone(), AssetId::new(b.as_str())?),
        ];
        self.additional_spot_bases.extend(bases);
        let r = self.interval_registry.as_mut().unwrap();
        let pair = r.queue.pop_front().unwrap();
        if let Some(s) = &mut r.rolling {
            for id in &pair.instruments {
                let base = AssetId::new(id.as_str())?;
                if !self.config.descriptor.settlement_assets.contains(&base) {
                    self.config.descriptor.settlement_assets.push(base);
                }
            }
            s.active.push((pair, s.proof.take().unwrap()));
        }
        r.pending = None;
        Ok(())
    }
}
