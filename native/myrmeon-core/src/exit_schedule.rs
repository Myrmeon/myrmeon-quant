//! Pure exit sizing over reconciled, same-cutoff positions. Never issues orders.
//! Each leg is a distinct execution scope. A portfolio shares one schedule.
use crate::error::{EconError, Result};
use crate::fixed::{Bps, Qty};
use crate::ids::Side;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Algorithm {
    Twap {
        slices: u32,
    },
    /// One weight per interval, fixed before execution. No future realized volumes.
    Vwap {
        profile: Vec<u32>,
    },
    /// Replenish one disclosed clip only after previous orders are resolved.
    Iceberg,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExitSchedule {
    pub algorithm: Algorithm,
    pub start_ns: u64,
    pub deadline_ns: u64,
    pub interval_ns: u64,
    /// Maximum permitted relative progress beyond the slowest portfolio leg.
    pub max_lead: Bps,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderState {
    Clear,
    Working,
    Unknown,
}
#[derive(Debug, Clone, Copy)]
pub struct Leg<'a> {
    /// Stable, fully qualified account, strategy and instrument identity.
    pub key: &'a str,
    /// Positive for long, negative for short. All quantities use raw fixed units.
    pub initial: i128,
    pub current: i128,
    pub free: Qty,
    pub clip: Qty,
    pub lot: Qty,
    pub orders: OrderState,
    /// Most recent committed attempt, including rejected and zero-fill attempts.
    pub last_attempt_ns: Option<u64>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reduction<'a> {
    pub key: &'a str,
    pub side: Side,
    pub qty: Qty,
    pub slot: u64,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision<'a> {
    Done,
    Expired,
    Wait,
    Reconcile,
    Residual,
    Reduce(Vec<Reduction<'a>>),
}
fn invalid() -> EconError {
    EconError::InvalidInput("invalid exit plan or inconsistent position".into())
}

impl ExitSchedule {
    fn fraction(&self, slot: u64) -> Result<(u64, u64)> {
        let (n, d, count) = match &self.algorithm {
            Algorithm::Iceberg => (1, 1, 1),
            Algorithm::Twap { slices } => {
                let d = u64::from(*slices);
                ((slot + 1).min(d), d, d)
            }
            Algorithm::Vwap { profile } => {
                if profile.len() > 65536 {
                    return Err(invalid());
                }
                let mut n = 0;
                let mut d = 0;
                for (i, &w) in profile.iter().enumerate() {
                    d += u64::from(w);
                    if i as u64 <= slot {
                        n = d
                    }
                }
                (n, d, profile.len() as u64)
            }
        };
        if d == 0 || count - 1 > (self.deadline_ns - self.start_ns - 1) / self.interval_ns {
            return Err(invalid());
        }
        Ok((n, d))
    }
    /// Call on a consistent, fresh economic snapshot. Persist each admitted attempt
    /// before dispatch, then refresh the snapshot before making another decision.
    pub fn decide<'a>(&self, now: u64, legs: &[Leg<'a>]) -> Result<Decision<'a>> {
        if self.start_ns >= self.deadline_ns
            || self.interval_ns == 0
            || legs.is_empty()
            || legs.len() > 256
            || self.max_lead.raw() == 0
        {
            return Err(invalid());
        }
        let slot = now.saturating_sub(self.start_ns) / self.interval_ns;
        let (num, den) = self.fraction(slot.min(u64::MAX - 1))?;
        let mut slow = (1u128, 1u128);
        let mut keys = std::collections::BTreeSet::new();
        for l in legs {
            let total = l.initial.unsigned_abs();
            let rem = l.current.unsigned_abs();
            if l.key.is_empty()
                || !keys.insert(l.key)
                || total == 0
                || total > u64::MAX as u128
                || rem > total
                || (rem > 0 && l.current.signum() != l.initial.signum())
                || u128::from(l.free.raw()) > rem
                || l.lot.is_zero()
                || l.clip < l.lot
                || l.last_attempt_ns
                    .is_some_and(|t| t < self.start_ns || t > now)
            {
                return Err(invalid());
            }
            let done = total - rem;
            if done * slow.1 < slow.0 * total {
                slow = (done, total)
            }
        }
        if legs.iter().any(|l| l.orders != OrderState::Clear) {
            return Ok(Decision::Reconcile);
        }
        if slow.0 == slow.1 {
            return Ok(Decision::Done);
        }
        if now >= self.deadline_ns {
            return Ok(Decision::Expired);
        }
        if now < self.start_ns {
            return Ok(Decision::Wait);
        }
        let mut children = Vec::new();
        let mut waiting = false;
        for l in legs {
            if l.current == 0 {
                continue;
            }
            if l.last_attempt_ns
                .is_some_and(|t| now - t < self.interval_ns)
            {
                waiting = true;
                continue;
            }
            let total = l.initial.unsigned_abs();
            let done = total - l.current.unsigned_abs();
            let due = total * u128::from(num) / u128::from(den);
            if due < total {
                waiting = true
            }
            // Round each bound down separately. Even a one-leg fill stays within the lead.
            let bound = if legs.len() == 1 {
                total
            } else {
                total * slow.0 / slow.1 + total * self.max_lead.raw() as u128 / 10000
            };
            let offered = due.min(bound).saturating_sub(done) as u64;
            let lot = l.lot.raw();
            let qty = offered.min(l.clip.raw()).min(l.free.raw()) / lot * lot;
            if qty > 0 {
                children.push(Reduction {
                    key: l.key,
                    side: if l.current > 0 { Side::Sell } else { Side::Buy },
                    qty: Qty::from_raw(qty),
                    slot,
                });
            }
        }
        Ok(if !children.is_empty() {
            Decision::Reduce(children)
        } else if waiting {
            Decision::Wait
        } else {
            Decision::Residual
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        event::Level,
        fixed::{Cash, Price, SCALE},
        simulation::{FeeSchedule, SimulatedBook},
    };
    fn q(n: u64) -> Qty {
        Qty::from_raw(n * SCALE as u64)
    }
    fn schedule(algorithm: Algorithm) -> ExitSchedule {
        ExitSchedule {
            algorithm,
            start_ns: 1,
            deadline_ns: 100,
            interval_ns: 10,
            max_lead: Bps::new(2500).unwrap(),
        }
    }
    fn leg(key: &str, n: i128) -> Leg<'_> {
        Leg {
            key,
            initial: n * SCALE,
            current: n * SCALE,
            free: q(n.unsigned_abs() as u64),
            clip: q(10),
            lot: q(1),
            orders: OrderState::Clear,
            last_attempt_ns: None,
        }
    }
    fn execute(l: &mut Leg, order: &Reduction, now: u64, depth: u64) -> Cash {
        let mut book = SimulatedBook::default();
        let px = Price::parse("100").unwrap();
        let ask = Price::parse("101").unwrap();
        let level = |price| Level {
            price,
            qty: q(depth),
        };
        book.observe(&[level(px)], &[level(ask)]).unwrap();
        let limit = if l.current > 0 { px } else { ask };
        assert_eq!(order.key, l.key);
        let report = book
            .execute_ioc(
                order.side,
                limit,
                order.qty,
                &FeeSchedule {
                    taker_bps: Bps::new(10).unwrap(),
                },
            )
            .unwrap();
        let filled = report.filled_qty().unwrap();
        let sign = if order.side == Side::Buy { 1 } else { -1 };
        l.current += sign * i128::from(filled.raw());
        l.free = l.free.checked_sub(filled).unwrap();
        l.last_attempt_ns = Some(now);
        report.fee_total()
    }
    #[test]
    fn clips_follow_time_volume_and_display_with_real_simulated_fills() {
        for (algo, expected) in [
            (Algorithm::Twap { slices: 3 }, vec![3, 3, 4]),
            (
                Algorithm::Vwap {
                    profile: vec![1, 3, 1],
                },
                vec![2, 6, 2],
            ),
            (Algorithm::Iceberg, vec![4, 4, 2]),
        ] {
            let mut l = leg("spot", 10);
            if algo == Algorithm::Iceberg {
                l.clip = q(4)
            }
            let s = schedule(algo);
            let mut fees = Cash::ZERO;
            for (i, x) in expected.into_iter().enumerate() {
                let now = 1 + 10 * i as u64;
                let Decision::Reduce(v) = s.decide(now, &[l]).unwrap() else {
                    panic!()
                };
                assert_eq!(v[0].qty, q(x));
                fees = fees.checked_add(execute(&mut l, &v[0], now, 10)).unwrap();
                assert!(!matches!(s.decide(now, &[l]).unwrap(), Decision::Reduce(_)));
            }
            assert_eq!(s.decide(31, &[l]).unwrap(), Decision::Done);
            assert_eq!(fees, Cash::parse("1").unwrap());
        }
    }
    #[test]
    fn partial_and_unknown_hold_back_other_leg() {
        let s = schedule(Algorithm::Iceberg);
        let mut a = leg("spot", 8);
        let mut b = leg("perp", -12);
        let Decision::Reduce(v) = s.decide(1, &[a, b]).unwrap() else {
            panic!()
        };
        assert_eq!((v[0].qty, v[1].qty), (q(2), q(3)));
        execute(&mut a, &v[0], 1, 2);
        b.orders = OrderState::Unknown;
        assert_eq!(s.decide(11, &[a, b]).unwrap(), Decision::Reconcile);
        b.orders = OrderState::Clear;
        let Decision::Reduce(retry) = s.decide(11, &[a, b]).unwrap() else {
            panic!()
        };
        assert_eq!(retry.len(), 1);
        assert_eq!(retry[0].side, Side::Buy);
        execute(&mut b, &retry[0], 11, 1);
        assert_eq!(b.current, -11 * SCALE);
        assert_eq!(s.decide(100, &[a, b]).unwrap(), Decision::Expired);
        for t in (21..100).step_by(10) {
            match s.decide(t, &[a, b]).unwrap() {
                Decision::Reduce(v) => {
                    for c in v {
                        execute(if c.key == "spot" { &mut a } else { &mut b }, &c, t, 12);
                    }
                }
                Decision::Done => break,
                _ => panic!(),
            }
        }
        assert_eq!(s.decide(100, &[a, b]).unwrap(), Decision::Done);
    }
    #[test]
    fn invalid_bindings_and_untradeable_dust_do_not_emit_orders() {
        let mut a = leg("a", 3);
        let s = schedule(Algorithm::Iceberg);
        assert!(s.decide(1, &[a, a]).is_err());
        assert!(schedule(Algorithm::Vwap { profile: vec![0] })
            .decide(1, &[a])
            .is_err());
        assert!(schedule(Algorithm::Twap { slices: 0 })
            .decide(1, &[a])
            .is_err());
        a.lot = q(4);
        assert_eq!(s.decide(1, &[a]).unwrap(), Decision::Residual);
        a.current = -a.current;
        assert!(s.decide(1, &[a]).is_err());
    }
}
