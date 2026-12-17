//! Risk, capital authorization and the shared send-rate limiter primitives.

use crate::error::{EconError, Result};
use crate::fixed::{Bps, Cash, Price, Qty};
use crate::ids::Side;

/// How realized profit may be redeployed. Floating PnL never raises the cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapitalPolicy {
    FixedCapital,
    ReinvestRealized,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapitalAuthorization {
    pub policy: CapitalPolicy,
    /// Maximum currently deployed economic occupation, not lifetime turnover.
    pub cap: Cash,
    /// REINVEST_REALIZED requires explicit prior approval.
    pub reinvest_realized_approved: bool,
    pub max_cumulative_notional: Option<Cash>,
}

impl CapitalAuthorization {
    pub fn fixed(cap: Cash) -> CapitalAuthorization {
        CapitalAuthorization {
            policy: CapitalPolicy::FixedCapital,
            cap,
            reinvest_realized_approved: false,
            max_cumulative_notional: None,
        }
    }

    pub fn remaining_budget(
        &self,
        actual_free: Cash,
        realized_pnl: Cash,
        occupied: Cash,
    ) -> Result<Cash> {
        let limit =
            if self.policy == CapitalPolicy::ReinvestRealized && self.reinvest_realized_approved {
                self.cap.checked_add(realized_pnl.max(Cash::ZERO))?
            } else {
                self.cap
            };
        Ok(limit
            .checked_sub(occupied)?
            .max(Cash::ZERO)
            .min(actual_free.max(Cash::ZERO)))
    }

    /// Spending budget = min(actual free assets, authorized cap + approved realized gain).
    pub fn available_budget(&self, actual_free_assets: Cash, realized_pnl: Cash) -> Cash {
        self.remaining_budget(actual_free_assets, realized_pnl, Cash::ZERO)
            .unwrap_or(Cash::ZERO)
    }
}

/// Hard risk limits approved for one risk domain. Values are installed, never
/// derived from floating PnL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RiskLimits {
    pub max_order_notional: Cash,
    pub min_order_notional: Cash,
    pub max_in_flight_notional: Cash,
    pub max_open_orders: usize,
    pub max_position_notional: Cash,
    pub max_account_position_notional: Cash,
    pub price_band_bps: Option<Bps>,
}

impl Default for RiskLimits {
    fn default() -> Self {
        RiskLimits {
            max_order_notional: Cash::from_raw(1_000_000_000_000_000),
            min_order_notional: Cash::ZERO,
            max_in_flight_notional: Cash::from_raw(10_000_000_000_000_000),
            max_open_orders: 1024,
            max_position_notional: Cash::ZERO,
            max_account_position_notional: Cash::ZERO,
            price_band_bps: Some(Bps::ONE_HUNDRED_PERCENT),
        }
    }
}

/// Current risk occupancy of one domain/strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RiskView {
    pub open_orders: usize,
    pub in_flight_notional: Cash,
    pub position_notional: Cash,
    pub capital_task_in_flight: Cash,
}

impl RiskLimits {
    /// A personally reviewed single ticket may repair an impossible local
    /// floor. The original ceilings and every other risk check still apply.
    pub fn with_ticket_floor(&self, floor: Cash) -> Result<Self> {
        let ceiling = self.max_order_notional.min(self.max_in_flight_notional);
        if self.min_order_notional <= ceiling || !floor.is_positive() || floor > ceiling {
            return Err(EconError::Unsupported("INVALID_TICKET_FLOOR_REPAIR"));
        }
        Ok(Self { min_order_notional: floor, ..self.clone() })
    }

    pub fn check_order(
        &self,
        side: Side,
        price: Price,
        qty: Qty,
        reference_price: Option<Price>,
        view: RiskView,
    ) -> Result<()> {
        if !price.is_positive() {
            return Err(EconError::InvalidInput("price must be positive".into()));
        }
        if !qty.is_positive() {
            return Err(EconError::InvalidInput("quantity must be positive".into()));
        }
        self.check_order_notional(side,price,price.mul_qty_ceil(qty)?,reference_price,view)
    }

    pub(crate) fn check_order_notional(&self,side:Side,price:Price,notional:Cash,reference_price:Option<Price>,view:RiskView)->Result<()> {
        if !notional.is_positive() || !price.is_positive() {return Err(EconError::InvalidInput("positive price and notional required".into()));}
        if notional < self.min_order_notional {
            return Err(EconError::LimitExceeded {
                rule: "min_order_notional",
                limit: self.min_order_notional.to_canonical(),
                observed: notional.to_canonical(),
            });
        }
        if notional > self.max_order_notional {
            return Err(EconError::LimitExceeded {
                rule: "max_order_notional",
                limit: self.max_order_notional.to_canonical(),
                observed: notional.to_canonical(),
            });
        }
        if view.open_orders >= self.max_open_orders {
            return Err(EconError::LimitExceeded {
                rule: "max_open_orders",
                limit: self.max_open_orders.to_string(),
                observed: view.open_orders.to_string(),
            });
        }
        let in_flight = view.in_flight_notional.checked_add(notional)?;
        if in_flight > self.max_in_flight_notional {
            return Err(EconError::LimitExceeded {
                rule: "max_in_flight_notional",
                limit: self.max_in_flight_notional.to_canonical(),
                observed: in_flight.to_canonical(),
            });
        }
        self.check_price_band(price, reference_price)?;
        if side == Side::Sell {
            // Position reduction is always allowed; no additional position cap for sells.
            return Ok(());
        }
        Ok(())
    }

    pub(crate) fn check_price_band(&self, price: Price, reference_price: Option<Price>) -> Result<()> {
        if let (Some(reference), Some(bps)) = (reference_price, self.price_band_bps) {
            if reference.is_positive() {
                let delta = if price > reference {
                    price.checked_sub(reference)?
                } else {
                    reference.checked_sub(price)?
                };
                let delta_cash = Cash::from(delta);
                let band = Cash::from(reference).fee_ceil(bps)?;
                if delta_cash > band {
                    return Err(EconError::LimitExceeded {
                        rule: "price_band",
                        limit: band.to_canonical(),
                        observed: delta_cash.to_canonical(),
                    });
                }
            }
        }
        Ok(())
    }

    pub fn check_position(&self, position_notional: Cash, delta_notional: Cash) -> Result<()> {
        if !self.max_position_notional.is_positive() {
            return Ok(());
        }
        let total = position_notional.checked_add(delta_notional)?;
        if total > self.max_position_notional {
            return Err(EconError::LimitExceeded {
                rule: "max_position_notional",
                limit: self.max_position_notional.to_canonical(),
                observed: total.to_canonical(),
            });
        }
        Ok(())
    }
}

/// Integer token bucket for the actual shared writer (per account/IP scope).
/// Tokens are in micro-units to avoid floating point entirely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenBucket {
    pub capacity_micro: u64,
    pub tokens_micro: u64,
    pub refill_per_second: u64,
    pub last_refill_ns: i64,
}

impl TokenBucket {
    pub fn new(capacity: u64, refill_per_second: u64, now_ns: i64) -> TokenBucket {
        TokenBucket {
            capacity_micro: capacity.saturating_mul(1_000_000),
            tokens_micro: capacity.saturating_mul(1_000_000),
            refill_per_second,
            last_refill_ns: now_ns,
        }
    }

    fn refill(&mut self, now_ns: i64) {
        if now_ns <= self.last_refill_ns {
            return;
        }
        let elapsed = (now_ns - self.last_refill_ns) as u128;
        let gained = elapsed
            .saturating_mul(self.refill_per_second as u128)
            .saturating_mul(1_000_000)
            / 1_000_000_000u128;
        let gained = gained.min(u64::MAX as u128) as u64;
        self.tokens_micro = self
            .tokens_micro
            .saturating_add(gained)
            .min(self.capacity_micro);
        self.last_refill_ns = now_ns;
    }

    /// Try to acquire `weight` tokens (weight 1 = one order). Never blocks.
    pub fn try_acquire(&mut self, weight: u64, now_ns: i64) -> bool {
        self.refill(now_ns);
        let cost = weight.saturating_mul(1_000_000);
        if self.tokens_micro >= cost {
            self.tokens_micro -= cost;
            true
        } else {
            false
        }
    }

    pub fn available(&self) -> u64 {
        self.tokens_micro / 1_000_000
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn impossible_ticket_floor_repair_preserves_every_ceiling() {
        let mut limits = RiskLimits::default();
        let one=Cash::parse("1").unwrap();
        let cap=Cash::parse("0.05").unwrap();
        limits.min_order_notional=one;
        assert!(limits.with_ticket_floor(cap).is_err());
        limits.max_order_notional=cap;
        limits.max_in_flight_notional=cap;
        for bad in ["0","-0.01","0.05000001"] {
            assert!(limits.with_ticket_floor(Cash::parse(bad).unwrap()).is_err());
        }
        let fixed=limits.with_ticket_floor(cap).unwrap();
        assert_eq!(limits.min_order_notional,one);
        limits.min_order_notional=cap;
        assert_eq!(limits,fixed);
        assert!(fixed.with_ticket_floor(Cash::parse("0.01").unwrap()).is_err());
    }

    #[test]
    fn capital_policy_never_uses_floating_pnl() {
        let fixed = CapitalAuthorization::fixed(Cash::parse("5000").unwrap());
        assert_eq!(
            fixed
                .available_budget(Cash::parse("6000").unwrap(), Cash::parse("1000").unwrap())
                .to_canonical(),
            "5000"
        );
        let mut reinvest = CapitalAuthorization {
            policy: CapitalPolicy::ReinvestRealized,
            cap: Cash::parse("5000").unwrap(),
            reinvest_realized_approved: true,
            max_cumulative_notional: None,
        };
        assert_eq!(
            reinvest
                .available_budget(Cash::parse("6000").unwrap(), Cash::parse("1000").unwrap())
                .to_canonical(),
            "6000"
        );
        // Losing more than the cap never authorizes more than actual assets.
        assert_eq!(
            reinvest
                .available_budget(Cash::parse("3000").unwrap(), Cash::parse("-500").unwrap())
                .to_canonical(),
            "3000"
        );
        reinvest.reinvest_realized_approved = false;
        assert_eq!(
            reinvest
                .available_budget(Cash::parse("6000").unwrap(), Cash::parse("1000").unwrap())
                .to_canonical(),
            "5000"
        );
    }

    #[test]
    fn optional_band_distinguishes_explicit_zero() {
        let mut l=RiskLimits::default();
        let price=Price::parse("0.42").unwrap();
        let reference=Some(Price::parse("0.10").unwrap());
        for band in [0,500,10000] {
            l.price_band_bps=Some(Bps(band));
            assert!(l.check_price_band(price,reference).is_err());
        }
        l.price_band_bps=None;
        assert!(l.check_price_band(price,reference).is_ok());
    }

    #[test]
    fn limits_reject_out_of_band_and_oversized_orders() {
        let limits = RiskLimits {
            max_order_notional: Cash::parse("1000").unwrap(),
            min_order_notional: Cash::parse("1").unwrap(),
            max_in_flight_notional: Cash::parse("2000").unwrap(),
            max_open_orders: 2,
            max_position_notional: Cash::ZERO,
            max_account_position_notional: Cash::ZERO,
            price_band_bps: Some(Bps(100)),
        };
        let price = Price::parse("100").unwrap();
        let qty = Qty::parse("1").unwrap();
        limits
            .check_order(Side::Buy, price, qty, Some(price), RiskView::default())
            .unwrap();
        assert!(limits
            .check_order(
                Side::Buy,
                Price::parse("150").unwrap(),
                qty,
                Some(price),
                RiskView::default()
            )
            .is_err());
        assert!(limits
            .check_order(
                Side::Buy,
                price,
                Qty::parse("20").unwrap(),
                Some(price),
                RiskView::default()
            )
            .is_err());
        assert!(limits
            .check_order(
                Side::Buy,
                price,
                qty,
                Some(price),
                RiskView {
                    open_orders: 2,
                    ..RiskView::default()
                }
            )
            .is_err());
    }

    #[test]
    fn token_bucket_refills_without_floats() {
        let mut bucket = TokenBucket::new(2, 10, 0);
        assert!(bucket.try_acquire(1, 0));
        assert!(bucket.try_acquire(1, 0));
        assert!(!bucket.try_acquire(1, 0));
        // After 100 ms at 10/s, one token is available.
        assert!(bucket.try_acquire(1, 100_000_000));
        assert!(!bucket.try_acquire(1, 100_000_000));
        // Capacity is never exceeded.
        assert_eq!(bucket.available(), 0);
        assert!(bucket.try_acquire(2, 10_000_000_000));
        assert_eq!(bucket.available(), 0);
    }
}
