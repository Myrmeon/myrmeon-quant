//! Local order groups with virtual sibling legs. The caller supplies one reconciled
//! order-group projection from the existing journal. No second position ledger.
use super::{ExecutionScope, TruthValue};
use crate::error::{EconError, Result};
use crate::event::Action;
use crate::fixed::{Price, Qty};
use crate::ids::{Product, Side};

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum Leg {
    Stop,
    Take,
}

/// Outer None means missing or conflicting thresholds. Inner None means armed.
pub(super) fn bracket_trigger(
    side: Side,
    px: Price,
    stop: Option<i128>,
    take: Option<i128>,
) -> Option<Option<Leg>> {
    let (s, t) = (stop?, take?);
    let long = side == Side::Sell;
    if s <= 0 || t <= 0 || (if long { s >= t } else { s <= t }) {
        return None;
    }
    let x = i128::from(px.raw());
    Some(if if long { x <= s } else { x >= s } {
        Some(Leg::Stop)
    } else if if long { x >= t } else { x <= t } {
        Some(Leg::Take)
    } else {
        None
    })
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum Link {
    /// Only the selected child is activated by actual parent fills.
    Oto(Leg),
    /// First confirmed child fill retires its sibling permanently.
    Oco,
    /// A partial fill resizes both children to the confirmed residual.
    Ouo,
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub struct Group {
    pub link: Link,
    pub close_side: Side,
    /// Maximum approved exit quantity across both legs.
    pub cap: Qty,
}

/// All quantities are cumulative, deduplicated fill facts for one owner and cycle.
/// For an existing position use its assigned opening quantity as parent_filled.
#[derive(Debug, Copy, Clone)]
pub struct Reconciled {
    pub parent_filled: Qty,
    pub stop_filled: Qty,
    pub take_filled: Qty,
    /// Signed settled quantity of this strategy in raw fixed-point units.
    pub position: i128,
    pub available: Qty,
    /// False for missing evidence, pending sends, working or unknown orders.
    pub clear: bool,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum Outcome {
    Waiting,
    Blocked,
    Armed,
    /// Exhausted the group allocation. This does not establish account flatness.
    Exhausted,
    Reduce(Leg, Action),
}

impl Group {
    /// Evaluate dynamic thresholds against a verified executable quote.
    pub fn bracket(
        &self,
        scope: &ExecutionScope,
        facts: Reconciled,
        quote: Price,
        stop: Price,
        take: Price,
        limit: Price,
    ) -> Result<Outcome> {
        if !quote.is_positive() {
            return Ok(Outcome::Blocked);
        }
        let Some(trigger) = bracket_trigger(
            self.close_side,
            quote,
            Some(stop.raw().into()),
            Some(take.raw().into()),
        ) else {
            return Ok(Outcome::Blocked);
        };
        let truth = |leg| {
            if trigger == Some(leg) {
                TruthValue::True
            } else {
                TruthValue::False
            }
        };
        self.evaluate(scope, facts, truth(Leg::Stop), truth(Leg::Take), limit)
    }

    /// At most one virtual leg can create an IOC intent. No direct transport.
    /// Call once per committed decision and reserve before evaluating again.
    pub fn evaluate(
        &self,
        scope: &ExecutionScope,
        f: Reconciled,
        stop: TruthValue,
        take: TruthValue,
        limit: Price,
    ) -> Result<Outcome> {
        let invalid = || EconError::InvalidInput("inconsistent local exit order group".into());
        if self.cap.is_zero() || self.close_side == Side::Buy && scope.product != Product::Perpetual
        {
            return Err(invalid());
        }
        if !f.clear {
            return Ok(Outcome::Blocked);
        }
        let closed = f.stop_filled.checked_add(f.take_filled)?;
        let allocation = f.parent_filled.min(self.cap);
        if closed > allocation {
            return Err(invalid());
        }
        let selected = match self.link {
            Link::Oto(leg) => {
                if !(if leg == Leg::Stop {
                    f.take_filled
                } else {
                    f.stop_filled
                })
                .is_zero()
                {
                    return Err(invalid());
                }
                Some(leg)
            }
            Link::Oco if !f.stop_filled.is_zero() && !f.take_filled.is_zero() => {
                return Err(invalid())
            }
            Link::Oco if !f.stop_filled.is_zero() => Some(Leg::Stop),
            Link::Oco if !f.take_filled.is_zero() => Some(Leg::Take),
            _ => None,
        };
        if allocation.is_zero() {
            return Ok(Outcome::Waiting);
        }
        let remaining = allocation.checked_sub(closed)?;
        if remaining.is_zero() {
            return Ok(Outcome::Exhausted);
        }
        if f.position == 0
            || (f.position > 0) != (self.close_side == Side::Sell)
            || u128::from(f.available.raw()) > f.position.unsigned_abs()
            || f.available.is_zero()
            || !limit.is_positive()
        {
            return Ok(Outcome::Blocked);
        }
        let stop = if selected == Some(Leg::Take) {
            TruthValue::False
        } else {
            stop
        };
        let take = if selected == Some(Leg::Stop) {
            TruthValue::False
        } else {
            take
        };
        let leg = match (stop, take) {
            (TruthValue::True, _) => Leg::Stop,
            (TruthValue::False, TruthValue::True) => Leg::Take,
            (TruthValue::False, TruthValue::False) => return Ok(Outcome::Armed),
            _ => return Ok(Outcome::Blocked),
        };
        Ok(Outcome::Reduce(
            leg,
            Action::PlaceIoc {
                venue: scope.venue.clone(),
                instrument: scope.instrument.clone(),
                product: scope.product,
                side: self.close_side,
                price: limit,
                qty: remaining.min(f.available),
            },
        ))
    }
}
use crate::ids::Digest;
use crate::json::Json;

/// Ordered per-group projection. Terminal reports must include all confirmed
/// fills and prove the remainder no longer rests. Unknown is never terminal.
#[derive(Clone, Copy, Debug)]
pub enum GroupEvent {
    Parent {
        cumulative: Qty,
    },
    Decision {
        position: i128,
        available: Qty,
        clear: bool,
        stop: TruthValue,
        take: TruthValue,
        limit: Price,
    },
    Report {
        attempt: i64,
        cumulative: Qty,
        terminal: bool,
    },
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
struct Pending {
    attempt: i64,
    leg: Leg,
    sent: Qty,
    filled: Qty,
}

/// Bounded local replay state. The identity must bind the account, strategy
/// revision, group and inventory cycle. The attempt is the decision sequence.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct GroupReplay {
    identity: Digest,
    scope: ExecutionScope,
    group: Group,
    cursor: i64,
    parent: Qty,
    stop: Qty,
    take: Qty,
    pending: Option<Pending>,
}

fn inconsistent() -> EconError {
    EconError::InvalidInput("invalid local exit history, scope or checkpoint".into())
}

impl GroupReplay {
    pub fn new(identity: Digest, scope: ExecutionScope, group: Group) -> Result<Self> {
        if identity == Digest::ZERO
            || group.cap.is_zero()
            || (group.close_side == Side::Buy && scope.product != Product::Perpetual)
        {
            return Err(inconsistent());
        }
        Ok(Self {
            identity,
            scope,
            group,
            cursor: 0,
            parent: Qty(0),
            stop: Qty(0),
            take: Qty(0),
            pending: None,
        })
    }

    pub fn pending_attempt(&self) -> Option<i64> {
        self.pending.map(|p| p.attempt)
    }
    pub fn cursor(&self) -> i64 {
        self.cursor
    }

    /// A committed prefix is inert. A gap or conflicting receipt leaves state unchanged.
    /// Persist before consuming the returned decision. Discard all historical intents
    /// during catch-up. Reconcile pending attempts before issuing a new decision.
    pub fn apply(
        &mut self,
        identity: Digest,
        sequence: i64,
        event: GroupEvent,
    ) -> Result<Option<Outcome>> {
        if self.identity != identity || sequence <= 0 {
            return Err(inconsistent());
        }
        if sequence <= self.cursor {
            return Ok(None);
        }
        if self.cursor.checked_add(1) != Some(sequence) {
            return Err(inconsistent());
        }
        let mut outcome = None;
        match event {
            GroupEvent::Parent { cumulative } => {
                if cumulative < self.parent {
                    return Err(inconsistent());
                }
                self.parent = cumulative;
            }
            GroupEvent::Decision {
                position,
                available,
                clear,
                stop,
                take,
                limit,
            } => {
                let facts = Reconciled {
                    parent_filled: self.parent,
                    stop_filled: self.stop,
                    take_filled: self.take,
                    position,
                    available,
                    clear: clear && self.pending.is_none(),
                };
                let result = self.group.evaluate(&self.scope, facts, stop, take, limit)?;
                if let Outcome::Reduce(leg, Action::PlaceIoc { qty, .. }) = &result {
                    self.pending = Some(Pending {
                        attempt: sequence,
                        leg: *leg,
                        sent: *qty,
                        filled: Qty(0),
                    });
                }
                outcome = Some(result);
            }
            GroupEvent::Report {
                attempt,
                cumulative,
                terminal,
            } => {
                let mut p = self.pending.ok_or_else(inconsistent)?;
                if attempt != p.attempt || cumulative > p.sent || cumulative < p.filled {
                    return Err(inconsistent());
                }
                let leg = if p.leg == Leg::Stop {
                    &mut self.stop
                } else {
                    &mut self.take
                };
                *leg = leg.checked_add(cumulative.checked_sub(p.filled)?)?;
                p.filled = cumulative;
                self.pending = (!terminal).then_some(p);
            }
        }
        self.cursor = sequence;
        Ok(outcome)
    }

    /// Bind a native order chosen by the strategy without fabricating a quote
    /// or converting its type to IOC. The service must persist before dispatch.
    pub fn reserve_child(&mut self, leg: Leg, amount: Qty) -> Result<()> {
        let allowed = match self.group.link {
            Link::Oto(child) => leg == child,
            Link::Oco if leg == Leg::Stop => self.take.is_zero(),
            Link::Oco => self.stop.is_zero(),
            Link::Ouo => true,
        };
        if !allowed || self.pending.is_some() || amount.is_zero()
            || self.stop.checked_add(self.take)?.checked_add(amount)? > self.parent.min(self.group.cap)
        {
            return Err(inconsistent());
        }
        self.cursor = self.cursor.checked_add(1).ok_or_else(inconsistent)?;
        self.pending = Some(Pending { attempt: self.cursor, leg, sent: amount, filled: Qty(0) });
        Ok(())
    }

    /// Canonical, versioned state for an externally persisted, authenticated journal.
    pub fn snapshot(&self) -> Json {
        let link = match self.group.link {
            Link::Oco => "OCO",
            Link::Ouo => "OUO",
            Link::Oto(Leg::Stop) => "OTO_STOP",
            Link::Oto(Leg::Take) => "OTO_TAKE",
        };
        Json::object()
            .set("schema", Json::str("myrmeon-local-exit/1"))
            .set("identity", Json::str(self.identity.hex()))
            .set("venue", Json::str(self.scope.venue.as_str()))
            .set("instrument", Json::str(self.scope.instrument.as_str()))
            .set("product", Json::str(self.scope.product.as_str()))
            .set("side", Json::str(self.group.close_side.as_str()))
            .set("link", Json::str(link))
            .set("cap", Json::str(self.group.cap.to_canonical()))
            .set("cursor", Json::int(self.cursor))
            .set("parent", Json::str(self.parent.to_canonical()))
            .set("stop", Json::str(self.stop.to_canonical()))
            .set("take", Json::str(self.take.to_canonical()))
            .set(
                "pending",
                self.pending.map_or(Json::Null, |p| {
                    Json::object()
                        .set("attempt", Json::int(p.attempt))
                        .set("stop", Json::Bool(p.leg == Leg::Stop))
                        .set("sent", Json::str(p.sent.to_canonical()))
                        .set("filled", Json::str(p.filled.to_canonical()))
                }),
            )
    }

    /// Supply a trusted digest from the committed journal, never from the input itself.
    pub fn restore(
        identity: Digest,
        scope: ExecutionScope,
        group: Group,
        saved: &Json,
        committed: Digest,
    ) -> Result<Self> {
        if Digest::of_json(saved) != committed {
            return Err(inconsistent());
        }
        let mut result = Self::new(identity, scope, group)?;
        result.cursor = saved.int_field("cursor")?;
        result.parent = Qty::parse(saved.str_field("parent")?)?;
        result.stop = Qty::parse(saved.str_field("stop")?)?;
        result.take = Qty::parse(saved.str_field("take")?)?;
        let allocated = result.parent.min(group.cap);
        let closed = result.stop.checked_add(result.take)?;
        if result.cursor < 0
            || closed > allocated
            || (result.cursor == 0 && result.parent.is_positive())
        {
            return Err(inconsistent());
        }
        let allowed = |leg| match group.link {
            Link::Oto(active) => leg == active,
            Link::Ouo => true,
            Link::Oco => {
                if leg == Leg::Stop {
                    result.take.is_zero()
                } else {
                    result.stop.is_zero()
                }
            }
        };
        if result.stop.is_positive() && !allowed(Leg::Stop)
            || result.take.is_positive() && !allowed(Leg::Take)
        {
            return Err(inconsistent());
        }
        if let Some(p) = saved.get("pending").filter(|v| **v != Json::Null) {
            let attempt = p.int_field("attempt")?;
            let sent = Qty::parse(p.str_field("sent")?)?;
            let filled = Qty::parse(p.str_field("filled")?)?;
            let leg = if p.bool_field("stop")? {
                Leg::Stop
            } else {
                Leg::Take
            };
            if attempt <= 0
                || attempt > result.cursor
                || sent.is_zero()
                || !allowed(leg)
                || filled
                    > if leg == Leg::Stop {
                        result.stop
                    } else {
                        result.take
                    }
                || sent.checked_sub(filled)? > allocated.checked_sub(closed)?
            {
                return Err(inconsistent());
            }
            result.pending = Some(Pending {
                attempt,
                leg,
                sent,
                filled,
            });
        }
        if &result.snapshot() != saved {
            return Err(inconsistent());
        }
        Ok(result)
    }
}
#[cfg(test)]
mod recovery_tests {
    use super::*;
    use crate::ids::{InstrumentId, VenueId};
    fn sample() -> GroupReplay {
        GroupReplay::new(
            Digest::of(b"cycle"),
            ExecutionScope {
                venue: VenueId::new("sim").unwrap(),
                instrument: InstrumentId::new("XYZ").unwrap(),
                product: Product::Spot,
            },
            Group {
                link: Link::Ouo,
                close_side: Side::Sell,
                cap: Qty(10),
            },
        )
        .unwrap()
    }
    fn trigger() -> GroupEvent {
        GroupEvent::Decision {
            position: 10,
            available: Qty(10),
            clear: true,
            stop: TruthValue::True,
            take: TruthValue::False,
            limit: Price(98),
        }
    }
    fn restart(g: &GroupReplay) -> GroupReplay {
        let data = g.snapshot();
        let wire = Json::parse(&data.canonical_string()).unwrap();
        GroupReplay::restore(
            g.identity,
            g.scope.clone(),
            g.group,
            &wire,
            Digest::of_json(&data),
        )
        .unwrap()
    }
    #[test]
    fn failed_or_unknown_send_cannot_be_retried_on_restart() {
        let mut state = sample();
        let key = state.identity;
        state
            .apply(
                key,
                1,
                GroupEvent::Parent {
                    cumulative: Qty(10),
                },
            )
            .unwrap();
        let mut replay = restart(&state);
        assert_eq!(
            replay.apply(key, 2, trigger()).unwrap(),
            state.apply(key, 2, trigger()).unwrap()
        );
        assert_eq!(state.pending_attempt(), Some(2));
        state = restart(&state);
        assert_eq!(state.apply(key, 2, trigger()).unwrap(), None);
        assert_eq!(
            state.apply(key, 3, trigger()).unwrap(),
            Some(Outcome::Blocked)
        );
        for seq in 4..=5 {
            state
                .apply(
                    key,
                    seq,
                    GroupEvent::Report {
                        attempt: 2,
                        cumulative: Qty(3),
                        terminal: false,
                    },
                )
                .unwrap();
            state = restart(&state);
        }
        assert_eq!(
            state.apply(key, 6, trigger()).unwrap(),
            Some(Outcome::Blocked)
        );
        state
            .apply(
                key,
                7,
                GroupEvent::Report {
                    attempt: 2,
                    cumulative: Qty(4),
                    terminal: true,
                },
            )
            .unwrap();
        state = restart(&state);
        assert!(matches!(
            state.apply(key, 8, trigger()).unwrap(),
            Some(Outcome::Reduce(_, Action::PlaceIoc { qty: Qty(6), .. }))
        ));
    }
    #[test]
    fn corrupted_snapshot_wrong_cycle_wrong_fill_and_gap_fail_closed() {
        let mut state = sample();
        let key = state.identity;
        state
            .apply(
                key,
                1,
                GroupEvent::Parent {
                    cumulative: Qty(10),
                },
            )
            .unwrap();
        let old = state.snapshot();
        state.apply(key, 2, trigger()).unwrap();
        let snap = state.snapshot();
        let hash = Digest::of_json(&snap);
        let wrong = Digest::of(b"wrong");
        assert!(GroupReplay::restore(key, state.scope.clone(), state.group, &old, hash).is_err());
        assert!(
            GroupReplay::restore(wrong, state.scope.clone(), state.group, &snap, hash).is_err()
        );
        assert!(state.apply(key, 4, trigger()).is_err());
        assert!(state.apply(wrong, 3, trigger()).is_err());
        for (attempt, qty) in [(1, 2), (2, 11)] {
            assert!(state
                .apply(
                    key,
                    3,
                    GroupEvent::Report {
                        attempt,
                        cumulative: Qty(qty),
                        terminal: true
                    }
                )
                .is_err());
        }
        assert_eq!(state.snapshot(), snap);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::{InstrumentId, VenueId};
    use TruthValue::{True, Unknown};

    fn group(link: Link) -> Group {
        Group {
            link,
            close_side: Side::Sell,
            cap: Qty(10),
        }
    }
    fn scope() -> ExecutionScope {
        ExecutionScope {
            venue: VenueId::new("sim").unwrap(),
            instrument: InstrumentId::new("XYZ").unwrap(),
            product: Product::Spot,
        }
    }
    fn facts() -> Reconciled {
        Reconciled {
            parent_filled: Qty(10),
            stop_filled: Qty(0),
            take_filled: Qty(0),
            position: 10,
            available: Qty(10),
            clear: true,
        }
    }
    fn reduction(out: Outcome, leg: Leg, amount: u64) {
        let Outcome::Reduce(chosen, Action::PlaceIoc { qty, .. }) = out else {
            panic!("expected IOC reduction")
        };
        assert_eq!((chosen, qty), (leg, Qty(amount)));
    }
    #[test]
    fn oto_only_arms_confirmed_parent_quantity() {
        let mut f = facts();
        let g = group(Link::Oto(Leg::Take));
        f.parent_filled = Qty(0);
        assert_eq!(
            g.evaluate(&scope(), f, True, True, Price(1)).unwrap(),
            Outcome::Waiting
        );
        f.parent_filled = Qty(3);
        reduction(
            g.evaluate(&scope(), f, True, True, Price(1)).unwrap(),
            Leg::Take,
            3,
        );
    }
    #[test]
    fn bracket_partial_oco_retires_ouo_resizes() {
        let mut f = facts();
        let check = |link, f, x| {
            group(link)
                .bracket(&scope(), f, Price(x), Price(90), Price(110), Price(x))
                .unwrap()
        };
        reduction(check(Link::Oco, f, 110), Leg::Take, 10);
        f.clear = false;
        assert_eq!(check(Link::Ouo, f, 89), Outcome::Blocked);
        f.clear = true;
        f.take_filled = Qty(4);
        f.available = Qty(6);
        f.position = 6;
        assert_eq!(check(Link::Oco, f, 89), Outcome::Armed);
        reduction(check(Link::Oco, f, 111), Leg::Take, 6);
        reduction(check(Link::Ouo, f, 89), Leg::Stop, 6);
        f.stop_filled = Qty(6);
        assert_eq!(check(Link::Ouo, f, 89), Outcome::Exhausted);
        assert!(group(Link::Oco)
            .evaluate(&scope(), f, True, True, Price(1))
            .is_err());
    }
    #[test]
    fn blocked_for_ambiguous_or_wrong_side_position() {
        let g = group(Link::Ouo);
        assert_eq!(
            g.evaluate(&scope(), facts(), Unknown, True, Price(1))
                .unwrap(),
            Outcome::Blocked
        );
        assert_eq!(
            g.evaluate(
                &scope(),
                Reconciled {
                    position: -10,
                    ..facts()
                },
                True,
                True,
                Price(1)
            )
            .unwrap(),
            Outcome::Blocked
        );
        reduction(
            g.evaluate(&scope(), facts(), True, True, Price(1)).unwrap(),
            Leg::Stop,
            10,
        );
        assert_eq!(
            g.bracket(&scope(), facts(), Price(0), Price(1), Price(3), Price(1))
                .unwrap(),
            Outcome::Blocked
        );
    }
    #[test]
    fn short_bracket_uses_reverse_thresholds() {
        let g = Group {
            close_side: Side::Buy,
            ..group(Link::Ouo)
        };
        let f = Reconciled {
            position: -10,
            ..facts()
        };
        let s = ExecutionScope {
            product: Product::Perpetual,
            ..scope()
        };
        reduction(
            g.bracket(&s, f, Price(90), Price(110), Price(90), Price(90))
                .unwrap(),
            Leg::Take,
            10,
        );
        assert_eq!(
            g.bracket(&s, f, Price(90), Price(90), Price(110), Price(90))
                .unwrap(),
            Outcome::Blocked
        );
    }
}
