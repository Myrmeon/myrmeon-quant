//! Optional shared behavior state machines (COORDINATION.md).
//!
//! Default configuration installs no rules: `applicable()` is false, the Core never
//! calls `prepare/validate/commit`, and no group state exists. Rules are compiled from
//! the approved Parent contract; workers cannot select or bypass a group.

use crate::error::{EconError, Result};
use crate::ids::{AssetId, LogicalOrderId, ScopeId, Side, StrategyId};
use crate::json::Json;
use std::collections::{BTreeMap, BTreeSet};

pub const BEHAVIOR_STATE_SCHEMA: &str = "myrmeon-behavior-state/1";

/// Category of a named admission rejection.
///
/// Engineering contention (a lock/queue/timeout that the implementation happened to
/// hit) is never a business conflict. Directive D05 removes mandatory cross-domain
/// group locks; the remaining serial owner measures its own wait/expiry and reports it
/// as infrastructure metrics, while business rejections carry only economic codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectionClass {
    /// A legitimate economic/behavioral decision outcome.
    Business,
    /// Infrastructure contention or capacity, never shown as a business disposition.
    Engineering,
}

/// Codes that would misrepresent implementation contention as a business rejection.
pub const ENGINEERING_REJECTION_CODES: &[&str] = &[
    "LOCK_BUSY",
    "LOCK_TIMEOUT",
    "BUSY",
    "CONTENTION",
    "QUEUE_FULL",
    "COORDINATION_TIMEOUT",
    "OWNER_BUSY",
    "RETRY_LATER",
];

/// Classify a named rejection code. Unlisted codes are business codes.
pub fn classify_rejection_code(code: &str) -> RejectionClass {
    if ENGINEERING_REJECTION_CODES
        .iter()
        .any(|engineering| engineering.eq_ignore_ascii_case(code))
    {
        RejectionClass::Engineering
    } else {
        RejectionClass::Business
    }
}

/// True when the code may be returned as a normal business disposition.
pub fn is_business_rejection_code(code: &str) -> bool {
    classify_rejection_code(code) == RejectionClass::Business
}

fn rule_kind_str(kind: RuleKind) -> &'static str {
    match kind {
        RuleKind::InFlightExclusive => "IN_FLIGHT_EXCLUSIVE",
        RuleKind::PositionExclusive => "POSITION_EXCLUSIVE",
        RuleKind::OpportunityExclusive => "OPPORTUNITY_EXCLUSIVE",
    }
}

fn rule_kind_parse(text: &str) -> Result<RuleKind> {
    Ok(match text {
        "IN_FLIGHT_EXCLUSIVE" => RuleKind::InFlightExclusive,
        "POSITION_EXCLUSIVE" => RuleKind::PositionExclusive,
        "OPPORTUNITY_EXCLUSIVE" => RuleKind::OpportunityExclusive,
        other => return Err(EconError::InvalidInput(format!("unknown rule kind {other}"))),
    })
}

fn side_str(side: Side) -> &'static str {
    side.as_str()
}

fn side_parse(text: &str) -> Result<Side> {
    Side::parse(text)
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GroupId(String);

impl GroupId {
    pub fn new(value: impl Into<String>) -> Result<GroupId> {
        let value = value.into();
        if value.is_empty() || value.len() > 128 {
            return Err(EconError::InvalidInput("invalid group id".into()));
        }
        Ok(GroupId(value))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleKind {
    /// Only one in-flight behavior per group.
    InFlightExclusive,
    /// A strategy occupying the listed asset/side excludes incompatible members.
    PositionExclusive,
    /// Parent-defined stable opportunity id, held until released.
    OpportunityExclusive,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BehaviorRule {
    pub id: String,
    pub version: u64,
    pub kind: RuleKind,
    /// Occupancy compatibility key; strategies sharing a scope but not a group never interact.
    pub group: GroupId,
    pub scope: ScopeId,
    pub members: BTreeSet<StrategyId>,
    /// Assets whose position occupies the group (POSITION_EXCLUSIVE).
    pub assets: Vec<AssetId>,
    /// Opportunity id for OPPORTUNITY_EXCLUSIVE (stable, Parent-provided).
    pub opportunity: Option<String>,
    pub release_when_settled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GroupOccupancy {
    pub in_flight: BTreeMap<LogicalOrderId, StrategyId>,
    pub positions: BTreeSet<(AssetId, Side, StrategyId, Option<crate::ids::RiskDomainId>)>,
    pub opportunities: BTreeMap<String, StrategyId>,
    pub settling_opportunities: BTreeMap<(String, LogicalOrderId), StrategyId>,
}

impl BehaviorRule {
    pub(crate) fn release_from_json(row:&Json)->Result<bool> {
        match row.get("release_condition") {
            None=>Ok(false),
            Some(v) if v.as_str()==Some("PARENT_EXPLICIT")=>Ok(false),
            Some(v) if v.as_str()==Some("ALL_ORDERS_SETTLED") && row.str_field("kind")?=="OPPORTUNITY_EXCLUSIVE"=>Ok(true),
            _=>Err(EconError::Unsupported("behavior opportunity release condition")),
        }
    }

    pub(crate) fn json_start(&self)->Json {
        if self.release_when_settled {Json::object().set("release_condition",Json::str("ALL_ORDERS_SETTLED"))}
        else {Json::object()}
    }
}

impl GroupOccupancy {
    /// Reflect an external financial fact even if another strategy has since acquired the group.
    pub(crate) fn observe_order(&mut self, rule: &BehaviorRule, intent: &BehaviorIntent, held: bool) {
        let Some(order) = intent.order else { return };
        match rule.kind {
            RuleKind::InFlightExclusive => {
                if held { self.in_flight.insert(order, intent.strategy.clone()); }
                else { self.in_flight.remove(&order); }
            }
            RuleKind::OpportunityExclusive if rule.release_when_settled => {
                if let Some(key) = intent.opportunity.as_ref().filter(|key| rule.opportunity.as_ref() == Some(*key)) {
                    self.observe_opportunity(key, order, &intent.strategy, held);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn opportunity_conflict(&self, key:&str, strategy:&StrategyId)->bool {
        self.opportunities.get(key).is_some_and(|owner|owner!=strategy) ||
            self.settling_opportunities.iter().any(|((id,_),owner)|id==key && owner!=strategy)
    }

    pub(crate) fn observe_opportunity(&mut self,key:&str,order:LogicalOrderId,strategy:&StrategyId,held:bool) {
        let k=(key.to_owned(),order);
        if held {self.settling_opportunities.insert(k,strategy.clone());} else {self.settling_opportunities.remove(&k);}
    }

    pub(crate) fn opportunity_json(&self)->Vec<Json> {
        let mut rows:Vec<_>=self.opportunities.iter().map(|(key,owner)|
            Json::object().set("opportunity",Json::str(key)).set("strategy",Json::str(owner.as_str()))).collect();
        rows.extend(self.settling_opportunities.iter().map(|((key,id),owner)|
            Json::object().set("opportunity",Json::str(key)).set("strategy",Json::str(owner.as_str())).set("order",Json::str(id.hex()))));
        rows
    }

    pub(crate) fn restore_opportunity(&mut self,item:&Json)->Result<()> {
        let key=item.str_field("opportunity")?.to_string();
        let strategy=StrategyId::new(item.str_field("strategy")?)?;
        if let Some(id)=item.get("order") {
            let order=LogicalOrderId(crate::ids::Digest::parse_hex(id.as_str().ok_or_else(||EconError::InvalidJson("opportunity order".into()))?)?);
            self.settling_opportunities.insert((key,order),strategy);
        } else {self.opportunities.insert(key,strategy);}
        Ok(())
    }
    pub(crate) fn other_position(&self, asset:&AssetId, side:Side, strategy:&StrategyId)->bool {
        self.positions.iter().any(|(a,s,owner,_)|a==asset && *s==side && owner!=strategy)
    }
    pub(crate) fn position(&mut self, asset:&AssetId, side:Side, strategy:&StrategyId, domain:Option<&crate::ids::RiskDomainId>, held:bool) {
        let key=(asset.clone(),side,strategy.clone(),domain.cloned());
        if held {self.positions.insert(key);} else {self.positions.remove(&key);}
    }
    pub(crate) fn positions_json(&self)->Json {
        Json::array(self.positions.iter().map(|(asset,side,strategy,domain)|{
            let row=Json::object().set("asset",Json::str(asset.as_str())).set("side",Json::str(side_str(*side))).set("strategy",Json::str(strategy.as_str()));
            if let Some(domain)=domain {row.set("risk_domain",Json::str(domain.as_str()))} else {row}
        }).collect())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BehaviorIntent {
    pub strategy: StrategyId,
    pub scope: ScopeId,
    pub order: Option<LogicalOrderId>,
    pub asset: AssetId,
    pub side: Side,
    pub opportunity: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupDelta {
    pub settling_order: Option<LogicalOrderId>,
    pub group: GroupId,
    pub kind: RuleKind,
    pub in_flight: bool,
    pub position: Option<(AssetId, Side)>,
    pub opportunity: Option<String>,
}

/// Prepare/validate/commit coordinator for one trusted Economic Core owner.
///
/// The Core is the single writer for its domain, so these three phases execute in one
/// turn without awaiting I/O. Cross-domain group locks live in the Trading Service; this
/// type is intentionally free of global locks.
#[derive(Debug, Clone, Default)]
pub struct BehaviorCoordinator {
    rules: Vec<BehaviorRule>,
    occupancy: BTreeMap<GroupId, GroupOccupancy>,
    prepare_calls: u64,
    validate_calls: u64,
    commit_calls: u64,
}

impl BehaviorCoordinator {
    pub fn new() -> BehaviorCoordinator {
        BehaviorCoordinator::default()
    }

    pub fn install_rules(&mut self, rules: Vec<BehaviorRule>) -> Result<()> {
        let mut seen = BTreeSet::new();
        for rule in &rules {
            if !seen.insert(rule.id.clone()) {
                return Err(EconError::DuplicateConflict {
                    key: format!("behavior rule {}", rule.id),
                });
            }
            if rule.members.is_empty() {
                return Err(EconError::InvalidInput(
                    "behavior rule without members".into(),
                ));
            }
            if rule.kind == RuleKind::OpportunityExclusive && rule.opportunity.is_none() {
                return Err(EconError::InvalidInput(
                    "opportunity rule without opportunity id".into(),
                ));
            }
        }
        // Management-path safety: replacing rules must never silently orphan live
        // occupancy (that would clear behavior/financial responsibility). An operator may
        // only drop/retarget a group after the occupying orders/positions are released;
        // otherwise the update is refused and the existing occupancy stays authoritative.
        let mut installed_groups: BTreeMap<&GroupId, Vec<RuleKind>> = BTreeMap::new();
        for rule in &rules {
            installed_groups
                .entry(&rule.group)
                .or_default()
                .push(rule.kind);
        }
        let keeps = |group: &GroupId, kind: RuleKind| {
            installed_groups
                .get(group)
                .map(|kinds| kinds.contains(&kind))
                .unwrap_or(false)
        };
        for (group, occupancy) in &self.occupancy {
            let live = !occupancy.in_flight.is_empty()
                || !occupancy.positions.is_empty()
                || !occupancy.opportunities.is_empty() || !occupancy.settling_opportunities.is_empty();
            if !live {
                continue;
            }
            // Every non-empty bucket must keep a compatible rule kind for its group.
            if (!occupancy.in_flight.is_empty() && !keeps(group, RuleKind::InFlightExclusive))
                || (!occupancy.positions.is_empty()
                    && !keeps(group, RuleKind::PositionExclusive))
                || ((!occupancy.opportunities.is_empty() || !occupancy.settling_opportunities.is_empty())
                    && !keeps(group, RuleKind::OpportunityExclusive))
            {
                return Err(EconError::Conflict {
                    what: "behavior rule update would orphan live occupancy",
                });
            }
        }
        self.rules = rules;
        Ok(())
    }

    pub fn rules(&self) -> &[BehaviorRule] {
        &self.rules
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// True when at least one installed rule applies to the intent.
    pub fn applicable(&self, intent: &BehaviorIntent) -> bool {
        self.rules.iter().any(|rule| {
            rule.members.contains(&intent.strategy)
                && rule.scope == intent.scope
                && match rule.kind {
                    RuleKind::InFlightExclusive => true,
                    RuleKind::PositionExclusive => rule.assets.contains(&intent.asset),
                    RuleKind::OpportunityExclusive => match (&rule.opportunity, &intent.opportunity) {
                        (Some(rule_opportunity), Some(intent_opportunity)) => {
                            rule_opportunity == intent_opportunity
                        }
                        _ => false,
                    },
                }
        })
    }

    /// Compute the group deltas for an intent without mutating live state.
    pub fn prepare(&mut self, intent: &BehaviorIntent) -> Result<Vec<GroupDelta>> {
        self.prepare_calls += 1;
        let mut deltas = Vec::new();
        for rule in &self.rules {
            if !rule.members.contains(&intent.strategy) || rule.scope != intent.scope {
                continue;
            }
            match rule.kind {
                RuleKind::InFlightExclusive => deltas.push(GroupDelta {
                    settling_order: None,
                    group: rule.group.clone(),
                    kind: rule.kind,
                    in_flight: intent.order.is_some(),
                    position: None,
                    opportunity: None,
                }),
                RuleKind::PositionExclusive => {
                    if rule.assets.contains(&intent.asset) {
                        deltas.push(GroupDelta {
                    settling_order: None,
                            group: rule.group.clone(),
                            kind: rule.kind,
                            in_flight: false,
                            position: Some((intent.asset.clone(), intent.side)),
                            opportunity: None,
                        });
                    }
                }
                RuleKind::OpportunityExclusive => {
                    if let (Some(rule_opportunity), Some(intent_opportunity)) =
                        (&rule.opportunity, &intent.opportunity)
                    {
                        if rule_opportunity == intent_opportunity {
                            deltas.push(GroupDelta {
                    settling_order: if rule.release_when_settled {intent.order} else {None},
                                group: rule.group.clone(),
                                kind: rule.kind,
                                in_flight: false,
                                position: None,
                                opportunity: Some(intent_opportunity.clone()),
                            });
                        }
                    }
                }
            }
        }
        // Stable group ordering: group id ascending.
        deltas.sort_by(|a, b| a.group.cmp(&b.group));
        Ok(deltas)
    }

    /// Re-check every group against current occupancy. Fails if any group conflicts.
    pub fn validate(&mut self, deltas: &[GroupDelta], intent: &BehaviorIntent) -> Result<()> {
        self.validate_calls += 1;
        for delta in deltas {
            let Some(occupancy) = self.occupancy.get(&delta.group) else { continue; };
            match delta.kind {
                RuleKind::InFlightExclusive => {
                    if let Some((_order, holder)) = occupancy.in_flight.iter().next() {
                        if holder != &intent.strategy {
                            return Err(EconError::Conflict {
                                what: "in-flight exclusive group occupied",
                            });
                        }
                    }
                }
                RuleKind::PositionExclusive => {
                    if let Some((asset, side)) = &delta.position {
                        if occupancy.other_position(asset,*side,&intent.strategy) {
                            return Err(EconError::Conflict{what:"position exclusive group occupied"});
                        }
                    }
                }
                RuleKind::OpportunityExclusive => {
                    if let Some(opportunity) = &delta.opportunity {
                        if occupancy.opportunity_conflict(opportunity,&intent.strategy) {
                            return Err(EconError::Conflict{what:"opportunity exclusive group occupied"});
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Apply all deltas. Must be infallible after `validate` for the same turn.
    pub fn commit(
        &mut self,
        deltas: &[GroupDelta],
        intent: &BehaviorIntent,
    ) -> Result<()> {
        self.commit_calls += 1;
        for delta in deltas {
            let occupancy = self.occupancy.entry(delta.group.clone()).or_default();
            if delta.in_flight {
                if let Some(order) = intent.order {
                    occupancy.in_flight.insert(order, intent.strategy.clone());
                }
            }
            if let Some(key) = &delta.position {
                occupancy.position(&key.0,key.1,&intent.strategy,None,true);
            }
            if let Some(opportunity) = &delta.opportunity {
                if let Some(order)=delta.settling_order {
                    occupancy.observe_opportunity(opportunity,order,&intent.strategy,true);
                } else {occupancy.opportunities.insert(opportunity.clone(),intent.strategy.clone());}
            }
        }
        Ok(())
    }

    /// Release a terminal order's in-flight occupancy (zero-fill terminals included).
    pub(crate) fn references_order(&self, order: LogicalOrderId) -> bool {
        // Defer retirement on busy groups instead of traversing their backlog on the owner.
        self.occupancy.len() > 32 || self.occupancy.values().any(|group| group.in_flight.contains_key(&order)
            || group.settling_opportunities.len() > 32
            || group.settling_opportunities.keys().any(|(_, id)| *id == order))
    }

    pub fn release_order(&mut self, order: LogicalOrderId) {
        for occupancy in self.occupancy.values_mut() {
            occupancy.in_flight.remove(&order);
        }
    }

    /// Position occupancy is released only when the position is genuinely flat.
    pub fn release_position(&mut self, strategy: &StrategyId, asset: &AssetId, side: Side) {
        for occupancy in self.occupancy.values_mut() {
            occupancy.position(asset,side,strategy,None,false);
        }
    }

    pub fn observe_position(&mut self, intent:&BehaviorIntent, held:bool) {
        for rule in &self.rules {
            if rule.kind==RuleKind::PositionExclusive && rule.scope==intent.scope && rule.members.contains(&intent.strategy) && rule.assets.contains(&intent.asset) {
                self.occupancy.entry(rule.group.clone()).or_default().position(&intent.asset,intent.side,&intent.strategy,None,held);
            }
        }
    }

    pub fn observe_order(&mut self, intent: &BehaviorIntent, held: bool) {
        if intent.order.is_none() { return; }
        for rule in &self.rules {
            if rule.scope == intent.scope && rule.members.contains(&intent.strategy) {
                self.occupancy.entry(rule.group.clone()).or_default().observe_order(rule, intent, held);
            }
        }
    }

    pub fn release_opportunity(&mut self, opportunity: &str, strategy: &StrategyId) {
        for occupancy in self.occupancy.values_mut() {
            if occupancy.opportunities.get(opportunity) == Some(strategy) {
                occupancy.opportunities.remove(opportunity);
            }
        }
    }

    pub fn prepare_calls(&self) -> u64 {
        self.prepare_calls
    }

    pub fn validate_calls(&self) -> u64 {
        self.validate_calls
    }

    pub fn commit_calls(&self) -> u64 {
        self.commit_calls
    }

    /// Run the full prepare/validate/commit protocol; returns the installed deltas.
    pub fn admit(&mut self, intent: &BehaviorIntent) -> Result<Vec<GroupDelta>> {
        if !self.applicable(intent) {
            return Ok(Vec::new());
        }
        let deltas = self.prepare(intent)?;
        self.validate(&deltas, intent)?;
        self.commit(&deltas, intent)?;
        Ok(deltas)
    }

    /// Deterministic snapshot of installed rules and live group occupancy.
    pub fn to_state_json(&self) -> Json {
        let rules = self
            .rules
            .iter()
            .map(|rule| {
                rule.json_start()
                    .set("id", Json::str(rule.id.clone()))
                    .set("version", Json::int(rule.version as i64))
                    .set("kind", Json::str(rule_kind_str(rule.kind)))
                    .set("group", Json::str(rule.group.as_str()))
                    .set("scope", Json::str(rule.scope.as_str()))
                    .set(
                        "members",
                        Json::array(
                            rule.members
                                .iter()
                                .map(|member| Json::str(member.as_str()))
                                .collect(),
                        ),
                    )
                    .set(
                        "assets",
                        Json::array(
                            rule.assets
                                .iter()
                                .map(|asset| Json::str(asset.as_str()))
                                .collect(),
                        ),
                    )
                    .set(
                        "opportunity",
                        match &rule.opportunity {
                            Some(value) => Json::str(value.clone()),
                            None => Json::Null,
                        },
                    )
            })
            .collect::<Vec<_>>();
        let occupancy = self
            .occupancy
            .iter()
            .map(|(group, entry)| {
                let in_flight = entry
                    .in_flight
                    .iter()
                    .map(|(order, strategy)| {
                        Json::object()
                            .set("order", Json::str(order.hex()))
                            .set("strategy", Json::str(strategy.as_str()))
                    })
                    .collect::<Vec<_>>();
                let positions=entry.positions_json();
                let opportunities=entry.opportunity_json();
                Json::object()
                    .set("group", Json::str(group.as_str()))
                    .set("in_flight", Json::array(in_flight))
                    .set("positions", positions)
                    .set("opportunities", Json::array(opportunities))
            })
            .collect::<Vec<_>>();
        Json::object()
            .set("schema", Json::str(BEHAVIOR_STATE_SCHEMA))
            .set("rules", Json::array(rules))
            .set("occupancy", Json::array(occupancy))
            .set("prepare_calls", Json::int(self.prepare_calls as i64))
            .set("validate_calls", Json::int(self.validate_calls as i64))
            .set("commit_calls", Json::int(self.commit_calls as i64))
    }

    pub fn from_state_json(value: &Json) -> Result<BehaviorCoordinator> {
        if value.str_field("schema")? != BEHAVIOR_STATE_SCHEMA {
            return Err(EconError::Unsupported("behavior state schema"));
        }
        let mut rules = Vec::new();
        for rule in value
            .get("rules")
            .and_then(Json::as_array)
            .ok_or_else(|| EconError::InvalidJson("missing behavior rules".into()))?
        {
            let members = rule
                .get("members")
                .and_then(Json::as_array)
                .ok_or_else(|| EconError::InvalidJson("missing rule members".into()))?
                .iter()
                .map(|member| {
                    StrategyId::new(
                        member
                            .as_str()
                            .ok_or_else(|| EconError::InvalidJson("member not a string".into()))?,
                    )
                })
                .collect::<Result<BTreeSet<_>>>()?;
            let assets = rule
                .get("assets")
                .and_then(Json::as_array)
                .ok_or_else(|| EconError::InvalidJson("missing rule assets".into()))?
                .iter()
                .map(|asset| {
                    AssetId::new(
                        asset
                            .as_str()
                            .ok_or_else(|| EconError::InvalidJson("asset not a string".into()))?,
                    )
                })
                .collect::<Result<Vec<_>>>()?;
            let opportunity = match rule.get("opportunity") {
                None | Some(Json::Null) => None,
                Some(v) => Some(
                    v.as_str()
                        .ok_or_else(|| EconError::InvalidJson("opportunity not a string".into()))?
                        .to_string(),
                ),
            };
            rules.push(BehaviorRule {
                release_when_settled:BehaviorRule::release_from_json(rule)?,
                id: rule.str_field("id")?.to_string(),
                version: rule.int_field("version")? as u64,
                kind: rule_kind_parse(rule.str_field("kind")?)?,
                group: GroupId::new(rule.str_field("group")?)?,
                scope: ScopeId::new(rule.str_field("scope")?)?,
                members,
                assets,
                opportunity,
            });
        }
        let mut coordinator = BehaviorCoordinator::new();
        coordinator.install_rules(rules)?;
        for entry in value
            .get("occupancy")
            .and_then(Json::as_array)
            .ok_or_else(|| EconError::InvalidJson("missing behavior occupancy".into()))?
        {
            let group = GroupId::new(entry.str_field("group")?)?;
            let mut occupancy = GroupOccupancy::default();
            for item in entry
                .get("in_flight")
                .and_then(Json::as_array)
                .ok_or_else(|| EconError::InvalidJson("missing in_flight".into()))?
            {
                let order = LogicalOrderId(crate::ids::Digest::parse_hex(
                    item.str_field("order")?,
                )?);
                let strategy = StrategyId::new(item.str_field("strategy")?)?;
                occupancy.in_flight.insert(order, strategy);
            }
            for item in entry
                .get("positions")
                .and_then(Json::as_array)
                .ok_or_else(|| EconError::InvalidJson("missing positions".into()))?
            {
                let asset = AssetId::new(item.str_field("asset")?)?;
                let side = side_parse(item.str_field("side")?)?;
                let strategy = StrategyId::new(item.str_field("strategy")?)?;
                let domain=item.get("risk_domain").map(|v|v.as_str().ok_or_else(||EconError::InvalidJson("claim domain".into())).and_then(crate::ids::RiskDomainId::new)).transpose()?;
                occupancy.position(&asset,side,&strategy,domain.as_ref(),true);
            }
            for item in entry
                .get("opportunities")
                .and_then(Json::as_array)
                .ok_or_else(|| EconError::InvalidJson("missing opportunities".into()))?
            {
                occupancy.restore_opportunity(item)?;
            }
            coordinator.occupancy.insert(group, occupancy);
        }
        coordinator.prepare_calls = value.int_field("prepare_calls")? as u64;
        coordinator.validate_calls = value.int_field("validate_calls")? as u64;
        coordinator.commit_calls = value.int_field("commit_calls")? as u64;
        Ok(coordinator)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strategy(name: &str) -> StrategyId {
        StrategyId::new(name).unwrap()
    }
    fn asset(name: &str) -> AssetId {
        AssetId::new(name).unwrap()
    }
    fn scope() -> ScopeId {
        ScopeId::new("sim-BTCUSDT").unwrap()
    }
    fn intent(strategy: &StrategyId, order_byte: u8) -> BehaviorIntent {
        BehaviorIntent {
            strategy: strategy.clone(),
            scope: scope(),
            order: Some(LogicalOrderId(crate::ids::Digest::from_bytes([
                order_byte;
                32
            ]))),
            asset: asset("BTC"),
            side: Side::Buy,
            opportunity: Some("opp-1".into()),
        }
    }
    fn rule(kind: RuleKind, group: &str) -> BehaviorRule {
        BehaviorRule {
            release_when_settled:false,
            id: format!("rule-{group}"),
            version: 1,
            kind,
            group: GroupId::new(group).unwrap(),
            scope: scope(),
            members: [strategy("a"), strategy("b")].into_iter().collect(),
            assets: vec![asset("BTC")],
            opportunity: Some("opp-1".into()),
        }
    }

    #[test]
    fn empty_configuration_never_calls_coordinator() {
        let mut coordinator = BehaviorCoordinator::new();
        let a = strategy("a");
        let deltas = coordinator.admit(&intent(&a, 1)).unwrap();
        assert!(deltas.is_empty());
        assert_eq!(coordinator.prepare_calls(), 0);
        assert_eq!(coordinator.validate_calls(), 0);
        assert_eq!(coordinator.commit_calls(), 0);
        assert!(coordinator.is_empty());
    }

    #[test]
    fn in_flight_exclusive_rejects_second_strategy() {
        let mut coordinator = BehaviorCoordinator::new();
        coordinator
            .install_rules(vec![rule(RuleKind::InFlightExclusive, "g1")])
            .unwrap();
        let a = strategy("a");
        let b = strategy("b");
        coordinator.admit(&intent(&a, 1)).unwrap();
        assert!(coordinator.admit(&intent(&b, 2)).is_err());
        // Same strategy may continue.
        coordinator.admit(&intent(&a, 3)).unwrap();
        // Release of the terminal order frees the group.
        coordinator.release_order(LogicalOrderId(crate::ids::Digest::from_bytes([
            1u8;
            32
        ])));
        coordinator.release_order(LogicalOrderId(crate::ids::Digest::from_bytes([
            3u8;
            32
        ])));
        coordinator.admit(&intent(&b, 4)).unwrap();
    }

    #[test]
    fn multi_group_failure_leaves_no_partial_occupancy() {
        let mut coordinator = BehaviorCoordinator::new();
        coordinator
            .install_rules(vec![
                rule(RuleKind::InFlightExclusive, "g1"),
                rule(RuleKind::OpportunityExclusive, "g2"),
            ])
            .unwrap();
        let a = strategy("a");
        let b = strategy("b");
        // b occupies both groups.
        coordinator.admit(&intent(&b, 1)).unwrap();
        // a fails validation on the first group and must not occupy the second.
        assert!(coordinator.admit(&intent(&a, 2)).is_err());
        // Release b's order; opportunity remains held (position/opportunity not auto-released).
        coordinator.release_order(LogicalOrderId(crate::ids::Digest::from_bytes([
            1u8;
            32
        ])));
        assert!(coordinator.admit(&intent(&a, 3)).is_err());
        coordinator.release_opportunity("opp-1", &b);
        coordinator.admit(&intent(&a, 4)).unwrap();
    }

    #[test]
    fn position_occupancy_survives_order_terminal() {
        let mut coordinator = BehaviorCoordinator::new();
        coordinator
            .install_rules(vec![rule(RuleKind::PositionExclusive, "pos")])
            .unwrap();
        let a = strategy("a");
        let b = strategy("b");
        coordinator.admit(&intent(&a, 1)).unwrap();
        coordinator.release_order(LogicalOrderId(crate::ids::Digest::from_bytes([
            1u8;
            32
        ])));
        assert!(coordinator.admit(&intent(&b, 2)).is_err());
        coordinator.release_position(&a, &asset("BTC"), Side::Buy);
        coordinator.admit(&intent(&b, 3)).unwrap();
    }

    #[test]
    fn engineering_contention_is_never_a_business_rejection() {
        for code in [
            "LOCK_BUSY",
            "LOCK_TIMEOUT",
            "BUSY",
            "QUEUE_FULL",
            "COORDINATION_TIMEOUT",
            "OWNER_BUSY",
        ] {
            assert_eq!(
                classify_rejection_code(code),
                RejectionClass::Engineering,
                "{code} must be classified as engineering contention"
            );
            assert!(!is_business_rejection_code(code));
        }
        for code in [
            "BEHAVIOR_CONFLICT",
            "INSUFFICIENT_FUNDS",
            "RISK_LIMIT",
            "STOP_EFFECTIVE",
            "SAME_KEY_DIFFERENT_PAYLOAD",
        ] {
            assert_eq!(classify_rejection_code(code), RejectionClass::Business);
            assert!(is_business_rejection_code(code));
        }
        // Case-normalised, never string-equality luck.
        assert_eq!(
            classify_rejection_code("lock_busy"),
            RejectionClass::Engineering
        );
    }

    #[test]
    fn rule_update_with_live_occupancy_is_refused() {
        let mut coordinator = BehaviorCoordinator::new();
        coordinator
            .install_rules(vec![rule(RuleKind::InFlightExclusive, "g1")])
            .unwrap();
        let a = strategy("a");
        coordinator.admit(&intent(&a, 1)).unwrap();
        // Removing the rule would orphan the live in-flight occupancy: refused.
        assert!(coordinator.install_rules(Vec::new()).is_err());
        assert_eq!(coordinator.rules().len(), 1);
        assert_eq!(coordinator.prepare_calls(), 1);
        // A same-group rule update (version bump) is allowed and keeps occupancy.
        let mut updated = rule(RuleKind::InFlightExclusive, "g1");
        updated.version = 2;
        coordinator.install_rules(vec![updated]).unwrap();
        assert_eq!(coordinator.rules()[0].version, 2);
        // Releasing the terminal order lets the operator remove the rule.
        coordinator.release_order(LogicalOrderId(crate::ids::Digest::from_bytes([1u8; 32])));
        coordinator.install_rules(Vec::new()).unwrap();
        assert!(coordinator.rules().is_empty());
    }

    #[test]
    fn behavior_state_json_roundtrips_rules_and_occupancy() {
        let mut coordinator = BehaviorCoordinator::new();
        coordinator
            .install_rules(vec![
                rule(RuleKind::InFlightExclusive, "g1"),
                rule(RuleKind::PositionExclusive, "g2"),
                rule(RuleKind::OpportunityExclusive, "g3"),
            ])
            .unwrap();
        let a = strategy("a");
        let b = strategy("b");
        coordinator.admit(&intent(&a, 1)).unwrap();
        assert_eq!(coordinator.prepare_calls(), 1);
        let encoded = coordinator.to_state_json();
        let decoded = BehaviorCoordinator::from_state_json(&encoded).unwrap();
        assert_eq!(decoded.rules(), coordinator.rules());
        assert_eq!(
            decoded.to_state_json().canonical_string(),
            encoded.canonical_string()
        );
        let mut restored = decoded;
        assert!(restored.applicable(&intent(&a, 2)));
        // The restored coordinator enforces the same live conflicts: b's group is held by a.
        assert!(restored.admit(&intent(&b, 3)).is_err());
        // Releasing a's in-flight order is not enough for the position/opportunity groups.
        restored.release_order(LogicalOrderId(crate::ids::Digest::from_bytes([1u8; 32])));
        assert!(restored.admit(&intent(&b, 4)).is_err());
    }
}
