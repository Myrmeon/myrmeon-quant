//! Bounded, deterministic binary-claim portfolio replay. All cash and inventory
//! movements go through DomainLedger. This module has no venue or account client.
use super::{fingerprint, Engine, Event, Plan};
use crate::{
    event::{BuyBudget, Level},
    fixed::SCALE,
    ids::{AssetId, Side, StrategyId},
    ledger::DomainLedger,
    simulation::{prediction_taker_fee, FeeSchedule, MatchStatus, SimulatedBook},
    Bps, Cash, Price, Qty,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap as Map, BTreeSet as Set};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    action: String,
    schema: String,
    account: String,
    venue: String,
    condition: String,
    outcomes: [String; 2],
    capital: String,
    payout: String,
    max_loss: String,
    fee_model: String,
    fee_bps: i64,
    tick: String,
    minimum: String,
    close_ns: i64,
    through_ns: i64,
    strategies: Vec<Strategy>,
    tape: Vec<Row>,
    #[serde(default)]
    settlement: Vec<Fact>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Strategy {
    id: String,
    priority: u32,
    max_unhedged: String,
    entry: Leg,
    hedge: Option<Leg>,
    pair_cap: Option<String>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Leg {
    plan: Plan,
    tif: String,
    sizing: Sizing,
    delay_ns: i64,
    deadline_ns: i64,
}
#[derive(Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum Sizing {
    Order,
    Target,
    MatchFirst,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Row {
    event: Event,
    asks: Option<Vec<(String, String)>>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Fact {
    id: String,
    at_ns: i64,
    winner: String,
    kind: String,
}
struct Lane<'a> {
    owner: StrategyId,
    strategy: &'a Strategy,
    leg: &'a Leg,
    engine: Engine,
    index: usize,
    hedge: bool,
    age: i64,
}
#[derive(Default)]
struct Book {
    depth: SimulatedBook,
    last: Option<(i64, i64)>,
}
struct Pending {
    lane: usize,
    id: String,
    limit: Price,
    qty: Qty,
    budget: Option<BuyBudget>,
    reserved: Cash,
}
struct Session<'a> {
    spec: &'a Request,
    lanes: Vec<Lane<'a>>,
    assets: [AssetId; 2],
    quote: AssetId,
    cash: Cash,
    payout: Price,
    limit: Cash,
    fee: FeeSchedule,
    tick: Price,
    minimum: Qty,
    ledger: DomainLedger,
    books: [Book; 2],
    arrivals: Map<i64, Vec<Pending>>,
    in_flight: Map<(StrategyId, usize), Qty>,
    stopped: Set<StrategyId>,
    unknown: Set<StrategyId>,
    log: Vec<Value>,
    count: usize,
}

impl<'a> Session<'a> {
    fn open(r: &'a Request) -> Result<Self> {
        let [a, b] = &r.outcomes;
        let cash = Cash::parse(&r.capital)?;
        let limit = Cash::parse(&r.max_loss)?;
        let tick = Price::parse(&r.tick)?;
        let minimum = Qty::parse(&r.minimum)?;
        let payout = Price::parse(&r.payout)?;
        let quote = AssetId::new("pUSD")?;
        let assets = [AssetId::new(a)?, AssetId::new(b)?];
        if r.schema != "interval-portfolio/1"
            || r.action != "interval_portfolio"
            || r.account.is_empty()
            || r.condition.is_empty()
            || r.venue.is_empty()
            || a == b
            || assets.contains(&quote)
            || r.close_ns <= 0
            || r.through_ns < 0
            || !cash.is_positive()
            || !limit.is_positive()
            || !minimum.is_positive()
            || !tick.is_positive()
            || payout.raw() as i128 != SCALE
            || r.fee_model != "prediction-taker/1"
            || !(0..=10000).contains(&r.fee_bps)
            || !(1..=32).contains(&r.strategies.len())
            || r.tape.len() > 65536
        {
            return Err("invalid binary portfolio, fee model, grid or capacity".into());
        }
        let mut ledger = DomainLedger::new();
        ledger.install_unallocated(&quote, cash)?;
        let mut owners = Set::new();
        let mut sources = Map::new();
        let mut lanes = vec![];
        for s in &r.strategies {
            let owner = StrategyId::new(&s.id)?;
            if !owners.insert(owner.clone())
                || !Cash::parse(&s.max_unhedged)?.is_positive()
                || s.hedge.is_some() != s.pair_cap.is_some()
                || s.pair_cap
                    .as_deref()
                    .map(Price::parse)
                    .transpose()?
                    .is_some_and(|p| !p.is_positive())
            {
                return Err("strategy identity, naked risk or hedge cap".into());
            }
            ledger.ensure_strategy(&owner);
            let mut entry = None;
            for (hedge, leg) in
                std::iter::once((false, &s.entry)).chain(s.hedge.iter().map(|l| (true, l)))
            {
                let p = &leg.plan;
                let engine = Engine::compile(p.clone())?;
                let [rule] = p.actions.as_slice() else {
                    return Err("one action per portfolio leg".into());
                };
                let i = r
                    .outcomes
                    .iter()
                    .position(|id| id == &rule.target)
                    .ok_or("target must identify an outcome")?;
                if !engine.strict()
                    || !engine.eligible_for_timer()
                    || !matches!(leg.tif.as_str(), "FOK" | "FAK")
                    || leg.deadline_ns <= 0
                    || leg.delay_ns < 0
                    || p.clock.end_ns > r.close_ns
                    || hedge != (leg.sizing == Sizing::MatchFirst)
                    || leg.sizing != Sizing::Order && rule.shares.is_none()
                    || s.hedge.is_some() && rule.attempts != 1
                    || entry == Some(i)
                    || hedge && p.session != s.entry.plan.session
                {
                    return Err("invalid portfolio leg, session, sizing, clock or TIF".into());
                }
                for (name, src) in &p.sources {
                    if sources
                        .insert(name, &src.binding)
                        .is_some_and(|v| v != &src.binding)
                        || r.outcomes.contains(name)
                            && (src.unit != "pUSD"
                                || src.binding
                                    != format!("{}/PREDICTION_CLAIM/{name}/BOOK", r.venue))
                    {
                        return Err("portfolio source alias/binding conflict".into());
                    }
                }
                entry = Some(i);
                lanes.push(Lane {
                    owner: owner.clone(),
                    strategy: s,
                    leg,
                    engine,
                    index: i,
                    hedge,
                    age: p.sources[&rule.target].max_age_ns,
                });
            }
        }
        lanes.sort_by_key(|l| (l.strategy.priority, &l.strategy.id, l.hedge));
        Ok(Self {
            spec: r,
            lanes,
            assets,
            quote,
            cash,
            payout,
            limit,
            fee: FeeSchedule {
                taker_bps: Bps::new(r.fee_bps)?,
            },
            tick,
            minimum,
            ledger,
            books: Default::default(),
            arrivals: Map::new(),
            in_flight: Map::new(),
            stopped: Set::new(),
            unknown: Set::new(),
            log: vec![],
            count: 0,
        })
    }

    fn observe(&mut self, row: &Row) -> Result<()> {
        let e = &row.event;
        let at = e.available_at_ns.ok_or("explicit availability required")?;
        let mut used = false;
        for lane in &mut self.lanes {
            if lane.leg.plan.sources.contains_key(&e.source) {
                lane.engine.ingest(e.clone())?;
                used = true;
            }
        }
        if let Some(i) = self.spec.outcomes.iter().position(|s| s == &e.source) {
            if e.received_at_ns > at
                || e.occurred_at_ns > at
                || e.occurred_at_ns < 0
                || e.received_at_ns < 0
            {
                return Err("invalid execution book clock".into());
            }
            let b = &mut self.books[i];
            if e.fault.is_some() {
                b.last = None;
                return Ok(());
            }
            let mut levels = vec![];
            for (px, qty) in row.asks.as_ref().ok_or("missing verified ask snapshot")? {
                let price = Price::parse(px)?;
                if price.raw() % self.tick.raw() != 0 || price >= self.payout {
                    return Err("invalid book grid".into());
                }
                levels.push(Level {
                    price,
                    qty: Qty::parse(qty)?,
                });
            }
            if levels.first().map(|l| l.price)
                != e.value.as_deref().map(Price::parse).transpose()?
                || levels.is_empty()
            {
                return Err("signal and execution book disagree".into());
            }
            b.depth.observe(&[], &levels)?;
            b.last = Some((at, e.occurred_at_ns));
        } else if row.asks.is_some() || !used {
            return Err("unbound tape row".into());
        }
        Ok(())
    }
    fn fresh(&self, l: &Lane, t: i64) -> bool {
        self.books[l.index]
            .last
            .is_some_and(|(at, occurred)| at < t && t - at <= l.age && t - occurred <= l.age)
    }
    fn inventory(&self, owner: &StrategyId, i: usize) -> Result<Cash> {
        Ok(self
            .ledger
            .strategy(owner)
            .ok_or("missing owner")?
            .lot_qty(&self.assets[i])?)
    }
    fn scenarios(&self) -> Result<([Cash; 2], Cash)> {
        let cost = self.cash.checked_sub(self.ledger.total(&self.quote)?)?;
        let mut pnl = [Cash::ZERO; 2];
        for (i, asset) in self.assets.iter().enumerate() {
            pnl[i] = self
                .payout
                .mul_qty_floor(self.ledger.total(asset)?.to_qty()?)?
                .checked_sub(cost)?;
        }
        let loss = Cash::ZERO.max(pnl[0].min(pnl[1]).checked_neg()?);
        Ok((pnl, loss))
    }

    fn admit(&mut self, n: usize, t: i64, a: &Value, id: String) -> Result<&'static str> {
        let l = &self.lanes[n];
        let key = (l.owner.clone(), l.index);
        if self.stopped.contains(&l.owner) {
            return Ok("STOPPED");
        }
        if self.unknown.contains(&l.owner) {
            return Ok("UNKNOWN");
        }
        if !self.fresh(l, t) {
            return Ok("BOOK_UNAVAILABLE");
        }
        let arrival = t.checked_add(l.leg.delay_ns).ok_or("arrival overflow")?;
        if arrival >= l.leg.plan.clock.end_ns || l.leg.delay_ns >= l.leg.deadline_ns {
            return Ok("EXPIRED");
        }
        let limit = Price::parse(a["limit"].as_str().ok_or("missing limit")?)?;
        if !limit.is_positive()
            || limit.raw() > self.payout.raw() - self.tick.raw()
            || limit.raw() % self.tick.raw() != 0
        {
            return Ok("GRID");
        }
        let owned = self.inventory(&l.owner, l.index)?;
        let pending = self.in_flight.get(&key).copied().unwrap_or(Qty::ZERO);
        let (qty, budget, reserved) = if let Some(size) = a["shares"].as_str() {
            let mut qty = Qty::parse(size)?;
            match l.leg.sizing {
                Sizing::Target => {
                    let current = owned.to_qty()?.checked_add(pending)?;
                    if qty <= current {
                        return Ok(if qty == current {
                            "AT_TARGET"
                        } else {
                            "REDUCTION_UNSUPPORTED"
                        });
                    }
                    qty = qty.checked_sub(current)?;
                }
                Sizing::MatchFirst => {
                    let first = self.inventory(&l.owner, 1 - l.index)?.to_qty()?;
                    if first.is_zero() || qty < first {
                        return Ok("LEG_SIZE");
                    }
                    qty = first;
                }
                Sizing::Order => {}
            }
            if qty < self.minimum {
                return Ok("MINIMUM");
            }
            (
                qty,
                None,
                DomainLedger::buy_reservation(limit, qty, self.fee.taker_bps)?,
            )
        } else {
            let total = Cash::parse(a["total_pusd"].as_str().ok_or("missing budget")?)?;
            let b =
                BuyBudget::fund(total, self.fee.taker_bps)?.on_prediction_grid(limit, self.tick)?;
            if b.max_principal < limit.mul_qty_ceil(self.minimum)? {
                return Ok("MINIMUM");
            }
            (Qty::ZERO, Some(b), total)
        };
        if reserved > self.ledger.available_unallocated(&self.quote)? {
            return Ok("SHARED_CASH");
        }
        let book = self.ledger.strategy(&l.owner).ok_or("missing allocation")?;
        let paid = book.lifetime_bought.checked_add(book.fees_paid)?;
        if l.hedge {
            let cap = Price::parse(l.strategy.pair_cap.as_deref().ok_or("pair cap")?)?
                .mul_qty_floor(qty)?;
            if paid.checked_add(reserved)? > cap {
                return Ok("PAIR_COST");
            }
        } else if paid
            .checked_add(book.assets.balance(&self.quote).reserved)?
            .checked_add(reserved)?
            > Cash::parse(&l.strategy.max_unhedged)?
        {
            return Ok("UNHEDGED_LIMIT");
        }
        // A pending order can cost its full reservation. Never count a future
        // hedge as a payoff. A refusal leaves both cash and depth unchanged.
        let (_, loss) = self.scenarios()?;
        if loss
            .checked_add(self.ledger.allocated_reserved(&self.quote)?)?
            .checked_add(reserved)?
            > self.limit
        {
            return Ok("PORTFOLIO_LOSS");
        }
        let next = pending.checked_add(qty)?;
        self.ledger.allocate(&l.owner, &self.quote, reserved)?;
        self.ledger
            .strategy_mut(&l.owner)?
            .assets
            .reserve(&self.quote, reserved)?;
        self.in_flight.insert(key, next);
        self.log.push(json!({"at_ns":t,"intent_id":id,"event":"RESERVED","owner":l.strategy.id,
            "asset":self.assets[l.index].as_str(),"arrival_ns":arrival,"amount":reserved.to_string(),
            "ordered_shares":budget.is_none().then(||qty.to_string()),
            "max_principal":budget.map(|b|b.max_principal.to_string())}));
        self.arrivals.entry(arrival).or_default().push(Pending {
            lane: n,
            id,
            limit,
            qty,
            budget,
            reserved,
        });
        Ok("ACCEPTED")
    }

    fn arrive(&mut self, t: i64) -> Result<()> {
        for p in self.arrivals.remove(&t).unwrap_or_default() {
            let l = &self.lanes[p.lane];
            if !self.fresh(l, t) || self.unknown.contains(&l.owner) {
                self.unknown.insert(l.owner.clone());
                self.log.push(
                    json!({"at_ns":t,"event":"UNKNOWN","intent_id":p.id,"owner":l.strategy.id,
                    "reserved":p.reserved.to_string()}),
                );
                continue;
            }
            let book = &mut self.books[l.index].depth;
            let best = book.best_remaining_price(Side::Buy);
            let mut q = match p.budget {
                Some(b) => {
                    book.quote_budget_inner(p.limit, b, &self.fee, Some(prediction_taker_fee))?
                }
                None => book.quote_funded(Side::Buy, p.limit, p.qty, None, &self.fee)?,
            };
            let full = q.status == MatchStatus::Filled;
            if l.leg.tif == "FOK" && !full {
                q.fills.clear()
            }
            let qty = q.filled_qty()?;
            let mut fee = Cash::ZERO;
            let mut gross = Cash::ZERO;
            let mut details = vec![];
            for f in &mut q.fills {
                f.fee = prediction_taker_fee(f.qty, f.price, self.fee.taker_bps)?;
                fee = fee.checked_add(f.fee)?;
                gross = gross.checked_add(f.principal)?;
                if f.principal.is_zero() || gross.checked_add(fee)? > p.reserved {
                    return Err("unrepresentable fill or fee above reservation".into());
                }
            }
            let base = &self.assets[l.index];
            for f in q.fills {
                book.consume_fill(Side::Buy, f.price, f.qty)?;
                let amount = Cash::from(f.qty);
                self.ledger.settle_buy_net(
                    &l.owner,
                    base,
                    &self.quote,
                    amount,
                    amount,
                    f.principal,
                    f.fee,
                    f.principal.checked_add(f.fee)?,
                    t,
                    None,
                )?;
                details.push(
                    json!({"price":f.price.to_string(),"shares":f.qty.to_string(),
                    "principal":f.principal.to_string(),"fee":f.fee.to_string()}),
                );
            }
            let release = p.reserved.checked_sub(gross.checked_add(fee)?)?;
            self.ledger
                .strategy_mut(&l.owner)?
                .assets
                .release(&self.quote, release)?;
            self.ledger.deallocate(&l.owner, &self.quote, release)?;
            let pending = self
                .in_flight
                .get_mut(&(l.owner.clone(), l.index))
                .ok_or("unbound arrival")?;
            *pending = pending.checked_sub(p.qty)?;
            if l.hedge && !full {
                self.stopped.insert(l.owner.clone());
            }
            let state = if full {
                "FILLED"
            } else if l.leg.tif == "FOK" {
                "FOK_UNFILLED"
            } else if qty.is_zero() {
                "NO_FILL"
            } else {
                "PARTIAL_CANCEL"
            };
            self.log.push(json!({"at_ns":t,"event":state,"intent_id":p.id,"owner":l.strategy.id,
                "asset":base.as_str(),"arrival_ask":best.map(|x|x.to_string()),"limit":p.limit.to_string(),
                "shares":qty.to_string(),"gross":gross.to_string(),"fee":fee.to_string(),
                "released":release.to_string(),"fills":details,"second_leg":l.hedge}));
        }
        Ok(())
    }

    fn through(&mut self, end: i64) -> Result<()> {
        loop {
            let next = self
                .lanes
                .iter()
                .filter_map(|l| l.engine.next_ns())
                .chain(self.arrivals.keys().next().copied())
                .min();
            let Some(t) = next.filter(|t| *t <= end) else {
                return Ok(());
            };
            self.arrive(t)?;
            let mut candidates = Vec::new();
            for n in 0..self.lanes.len() {
                let l = &self.lanes[n];
                if l.engine.next_ns() != Some(t) {
                    continue;
                }
                self.count += 1;
                if self.count > 8192 {
                    return Err("portfolio grid capacity exceeded".into());
                }
                let ready = !l.hedge || self.inventory(&l.owner, 1 - l.index)?.is_positive();
                let mut tick = None;
                self.lanes[n]
                    .engine
                    .advance_with_gate(t, None, true, ready, |v| tick = Some(v))?;
                if let Some(v) = tick {
                    if let Some(a) = v["actions"].get(0).filter(|a| a["intent_id"].is_string()) {
                        candidates.push((n, a.clone()));
                    }
                }
            }
            // Freeze all decisions before spending the shared balance. Stable
            // owner ordering also governs matching on equal arrival times.
            for (n, a) in candidates {
                let l = &self.lanes[n];
                let owner = l.owner.clone();
                let hedge = l.hedge;
                let id = fingerprint(&(
                    &self.spec.account,
                    &self.spec.venue,
                    &self.spec.condition,
                    &l.strategy.id,
                    hedge,
                    &l.leg,
                    &a["intent_id"],
                ));
                let status = self.admit(n, t, &a, id.clone())?;
                if hedge && status != "ACCEPTED" {
                    self.stopped.insert(owner.clone());
                }
                self.log.push(
                    json!({"at_ns":t,"event":"DECISION","owner":owner.as_str(),"intent_id":id,
                    "second_leg":hedge,"decision":a,"status":status}),
                );
            }
            self.arrive(t)?;
        }
    }

    fn finish(mut self) -> Result<Value> {
        let mut status = if self.spec.through_ns < self.spec.close_ns {
            "OPEN"
        } else {
            "AWAITING_RESULT"
        };
        let mut facts = Map::new();
        let mut winner = None;
        let mut credit = Cash::ZERO;
        let mut last = self.spec.close_ns;
        for f in &self.spec.settlement {
            if f.id.is_empty() || f.at_ns > self.spec.through_ns {
                return Err("invalid settlement id or future fact".into());
            }
            if let Some(old) = facts.insert(&f.id, fingerprint(f)) {
                if old != fingerprint(f) {
                    return Err("settlement identity conflict".into());
                }
                continue;
            }
            let i = self
                .spec
                .outcomes
                .iter()
                .position(|o| o == &f.winner)
                .ok_or("foreign settlement asset")?;
            if f.at_ns < last || winner.is_some_and(|j| j != i) {
                return Err("out-of-order or conflicting result".into());
            }
            last = f.at_ns;
            match (status, f.kind.as_str()) {
                ("AWAITING_RESULT", "RESULT") => {
                    winner = Some(i);
                    status = "RESOLVED";
                }
                ("RESOLVED", "REDEEMABLE") => status = "REDEEMABLE",
                ("REDEEMABLE", "CREDIT") => {
                    if !self.unknown.is_empty()
                        || !self.ledger.allocated_reserved(&self.quote)?.is_zero()
                    {
                        return Err("unresolved orders prevent settlement".into());
                    }
                    for l in self.lanes.iter().filter(|l| !l.hedge) {
                        for (j, asset) in self.assets.iter().enumerate() {
                            let s = self.ledger.strategy_mut(&l.owner)?;
                            let shares = s.lot_qty(asset)?;
                            if shares.is_zero() {
                                continue;
                            }
                            let received = if j == i {
                                self.payout.mul_qty_floor(shares.to_qty()?)?
                            } else {
                                Cash::ZERO
                            };
                            s.settle_redemption(
                                asset,
                                &self.quote,
                                &self.quote,
                                shares,
                                received,
                                &self.quote,
                                Cash::ZERO,
                            )?;
                            credit = credit.checked_add(received)?;
                        }
                    }
                    status = "CREDITED";
                }
                _ => return Err("settlement sequence or duplicate under different id".into()),
            }
            self.log
                .push(json!({"event":status,"fact":f,"credited":credit.to_string()}));
        }
        self.ledger.check_invariants()?;
        self.ledger.check_lots_all()?;
        let (pnl, worst) = self.scenarios()?;
        let mut owners = Map::new();
        for l in self.lanes.iter().filter(|l| !l.hedge) {
            let b = self.ledger.strategy(&l.owner).ok_or("missing allocation")?;
            let mut holdings = Map::new();
            let mut counts = [Cash::ZERO; 2];
            for (i, asset) in self.assets.iter().enumerate() {
                let bal = b.assets.balance(asset);
                counts[i] = bal.total()?;
                holdings.insert(asset.as_str(),json!({"free":bal.free.to_string(),"reserved":bal.reserved.to_string(),
                    "pending_shares":self.in_flight.get(&(l.owner.clone(),i)).copied().unwrap_or_default().to_string()}));
            }
            let exposed = counts[0].checked_sub(counts[1])?.abs()?;
            let missed = l
                .strategy
                .hedge
                .as_ref()
                .is_some_and(|h| self.spec.through_ns >= h.plan.clock.end_ns)
                && exposed.is_positive()
                && b.assets.balance(&self.quote).reserved.is_zero();
            owners.insert(&l.strategy.id,json!({"inventory":holdings,"unpaired":exposed.to_string(),
                "gross":b.lifetime_bought.to_string(),"fee":b.fees_paid.to_string(),
                "reserved":b.assets.balance(&self.quote).reserved.to_string(),
                "unknown":self.unknown.contains(&l.owner),"stopped":self.stopped.contains(&l.owner)||missed}));
        }
        let state = self.ledger.to_state_json();
        let digest = crate::ids::Digest::of_json(&state);
        if DomainLedger::from_state_json(&state)?.to_state_json() != state {
            return Err("portfolio ledger recovery mismatch".into());
        }
        let reserved = self.ledger.allocated_reserved(&self.quote)?;
        let cash = self.ledger.total(&self.quote)?;
        Ok(
            json!({"schema":"interval-portfolio-result/1","simulation_only":true,"input":fingerprint(self.spec),
            "account":self.spec.account,"venue":self.spec.venue,"condition":self.spec.condition,"outcomes":self.spec.outcomes,
            "cash":cash.to_string(),"free":cash.checked_sub(reserved)?.to_string(),"reserved":reserved.to_string(),
            "net_cash_flow":cash.checked_sub(self.cash)?.to_string(),
            "scenario_pnl":pnl.map(|p|p.to_string()),"worst_loss":worst.to_string(),
            "loss_bound_with_reservations":worst.checked_add(reserved)?.to_string(),"owners":owners,
            "ledger_sha256":digest.hex(),"status":status,"credited":credit.to_string(),"events":self.log}),
        )
    }
}

pub fn replay(spec: &Request) -> Result<Value> {
    let mut s = Session::open(spec)?;
    let mut seen = Map::new();
    let mut previous = None;
    let mut stamp = None;
    for row in &spec.tape {
        let e = &row.event;
        let at = e.available_at_ns.ok_or("explicit availability required")?;
        if at < 0 || at > spec.through_ns {
            return Err("tape outside replay range".into());
        }
        if let Some(old) = seen.insert((&e.source, &e.id), fingerprint(row)) {
            if old != fingerprint(row) {
                return Err("event identity conflict".into());
            }
            continue;
        }
        let key = (at, &e.source, e.seq, &e.id);
        if previous.is_some_and(|k| k >= key) {
            return Err("unstable tape order".into());
        }
        previous = Some(key);
        if stamp != Some(at) {
            s.through(at)?;
            stamp = Some(at);
        }
        s.observe(row)?;
    }
    s.through(spec.through_ns)?;
    s.finish()
}
