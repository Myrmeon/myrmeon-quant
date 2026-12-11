//! Exact fixed-point financial values (scale 1e-8). No floats, all arithmetic checked.
//!
//! `Price` and `Qty` use an `i64` mantissa, `Cash` uses `i128`. All public
//! constructors validate the range, and every operation that can overflow
//! returns `EconError::Overflow` instead of wrapping.

use crate::error::{EconError, Result};
use std::fmt;
use std::str::FromStr;

/// Number of decimal digits of the fixed-point representation.
pub const SCALE_DIGITS: u32 = 8;
/// Mantissa units per whole unit.
pub const SCALE: i128 = 100_000_000;

fn div_floor(a: i128, b: i128) -> Option<i128> {
    if b == 0 {
        return None;
    }
    let q = a / b;
    let r = a % b;
    Some(if r != 0 && ((r < 0) != (b < 0)) { q - 1 } else { q })
}

fn div_ceil(a: i128, b: i128) -> Option<i128> {
    if b == 0 {
        return None;
    }
    let q = a / b;
    let r = a % b;
    Some(if r != 0 && ((r < 0) == (b < 0)) { q + 1 } else { q })
}

fn parse_fixed(text: &str) -> Result<i128> {
    let s = text.trim();
    if s.is_empty() {
        return Err(EconError::InvalidDecimal(text.to_string()));
    }
    let (negative, body) = match s.as_bytes()[0] {
        b'-' => (true, &s[1..]),
        b'+' => (false, &s[1..]),
        _ => (false, s),
    };
    if body.is_empty() {
        return Err(EconError::InvalidDecimal(text.to_string()));
    }
    let mut parts = body.split('.');
    let int_part = parts.next().unwrap_or("");
    let frac_part = parts.next().unwrap_or("");
    if parts.next().is_some() || (int_part.is_empty() && frac_part.is_empty()) {
        return Err(EconError::InvalidDecimal(text.to_string()));
    }
    for c in int_part.chars().chain(frac_part.chars()) {
        if !c.is_ascii_digit() {
            return Err(EconError::InvalidDecimal(text.to_string()));
        }
    }
    if frac_part.len() > SCALE_DIGITS as usize {
        return Err(EconError::InvalidDecimal(text.to_string()));
    }
    let int_value: i128 = if int_part.is_empty() {
        0
    } else {
        int_part
            .parse::<i128>()
            .map_err(|_| EconError::InvalidDecimal(text.to_string()))?
    };
    let mut frac_value: i128 = if frac_part.is_empty() {
        0
    } else {
        frac_part
            .parse::<i128>()
            .map_err(|_| EconError::InvalidDecimal(text.to_string()))?
    };
    let mut digits = frac_part.len() as u32;
    while digits < SCALE_DIGITS {
        frac_value = frac_value
            .checked_mul(10)
            .ok_or(EconError::Overflow("decimal fraction"))?;
        digits += 1;
    }
    let magnitude = int_value
        .checked_mul(SCALE)
        .and_then(|v| v.checked_add(frac_value))
        .ok_or(EconError::Overflow("decimal magnitude"))?;
    Ok(if negative { -magnitude } else { magnitude })
}

fn format_fixed(value: i128) -> String {
    let negative = value < 0;
    let magnitude = value.unsigned_abs();
    let whole = magnitude / SCALE as u128;
    let frac = magnitude % SCALE as u128;
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    out.push_str(&whole.to_string());
    if frac != 0 {
        let mut digits = format!("{frac:08}");
        while digits.ends_with('0') {
            digits.pop();
        }
        out.push('.');
        out.push_str(&digits);
    }
    out
}

/// Basis points (1 bp = 0.01%).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Bps(pub i64);

impl Bps {
    pub const ZERO: Bps = Bps(0);
    pub const ONE_HUNDRED_PERCENT: Bps = Bps(10_000);
    pub fn new(raw: i64) -> Result<Self> {
        if !(0..=10_000).contains(&raw) {
            return Err(EconError::InvalidInput(format!("bps out of range: {raw}")));
        }
        Ok(Bps(raw))
    }
    pub fn raw(self) -> i64 {
        self.0
    }
}

macro_rules! fp_type {
    ($name:ident, $inner:ty, $ctx:literal) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
        pub struct $name(pub $inner);

        impl $name {
            pub const ZERO: $name = $name(0);

            pub fn from_raw(raw: $inner) -> Self {
                $name(raw)
            }

            pub fn raw(self) -> $inner {
                self.0
            }

            pub fn parse(text: &str) -> Result<Self> {
                let raw = parse_fixed(text)?;
                let narrowed: $inner = <$inner>::try_from(raw)
                    .map_err(|_| EconError::Overflow($ctx))?;
                Ok($name(narrowed))
            }

            pub fn to_canonical(self) -> String {
                format_fixed(self.0 as i128)
            }

            pub fn checked_add(self, other: Self) -> Result<Self> {
                self.0
                    .checked_add(other.0)
                    .map($name)
                    .ok_or(EconError::Overflow($ctx))
            }

            pub fn checked_sub(self, other: Self) -> Result<Self> {
                self.0
                    .checked_sub(other.0)
                    .map($name)
                    .ok_or(EconError::Overflow($ctx))
            }

            pub fn checked_neg(self) -> Result<Self> {
                self.0
                    .checked_neg()
                    .map($name)
                    .ok_or(EconError::Overflow($ctx))
            }

            pub fn is_zero(self) -> bool {
                self.0 == 0
            }

            pub fn is_positive(self) -> bool {
                self.0 > 0
            }

            pub fn is_negative(self) -> bool {
                self.0 < 0
            }

            pub fn min(self, other: Self) -> Self {
                if self.0 <= other.0 {
                    self
                } else {
                    other
                }
            }

            pub fn max(self, other: Self) -> Self {
                if self.0 >= other.0 {
                    self
                } else {
                    other
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&format_fixed(self.0 as i128))
            }
        }

        impl FromStr for $name {
            type Err = EconError;
            fn from_str(s: &str) -> Result<Self> {
                $name::parse(s)
            }
        }
    };
}

/// Unsigned fixed-point value: the same decimal semantics and checked arithmetic as
/// [`fp_type!`], minus the signed-only operations. Used for quantities, whose domain
/// is non-negative: a negative quantity is not representable rather than merely
/// rejected by call-site checks.
macro_rules! fp_type_unsigned {
    ($name:ident, $inner:ty, $ctx:literal) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
        pub struct $name(pub $inner);

        impl $name {
            pub const ZERO: $name = $name(0);

            pub fn from_raw(raw: $inner) -> Self {
                $name(raw)
            }

            pub fn raw(self) -> $inner {
                self.0
            }

            /// Decimal text in, checked `u64` out: negative spellings are rejected by
            /// the narrowing conversion, exactly like out-of-range magnitudes.
            pub fn parse(text: &str) -> Result<Self> {
                let raw = parse_fixed(text)?;
                let narrowed: $inner = <$inner>::try_from(raw)
                    .map_err(|_| EconError::Overflow($ctx))?;
                Ok($name(narrowed))
            }

            pub fn to_canonical(self) -> String {
                format_fixed(i128::from(self.0))
            }

            pub fn checked_add(self, other: Self) -> Result<Self> {
                self.0
                    .checked_add(other.0)
                    .map($name)
                    .ok_or(EconError::Overflow($ctx))
            }

            pub fn checked_sub(self, other: Self) -> Result<Self> {
                self.0
                    .checked_sub(other.0)
                    .map($name)
                    .ok_or(EconError::Overflow($ctx))
            }

            pub fn is_zero(self) -> bool {
                self.0 == 0
            }

            pub fn is_positive(self) -> bool {
                self.0 > 0
            }

            pub fn min(self, other: Self) -> Self {
                if self.0 <= other.0 {
                    self
                } else {
                    other
                }
            }

            pub fn max(self, other: Self) -> Self {
                if self.0 >= other.0 {
                    self
                } else {
                    other
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&format_fixed(i128::from(self.0)))
            }
        }

        impl FromStr for $name {
            type Err = EconError;
            fn from_str(s: &str) -> Result<Self> {
                $name::parse(s)
            }
        }
    };
}

fp_type!(Price, i64, "price");
fp_type_unsigned!(Qty, u64, "qty");
fp_type!(Cash, i128, "cash");

impl Price {
    /// Exact notional `price * qty`, floored toward -infinity (positive values floor).
    pub fn mul_qty_floor(self, qty: Qty) -> Result<Cash> {
        let product = i128::from(self.0)
            .checked_mul(i128::from(qty.0))
            .ok_or(EconError::Overflow("notional"))?;
        div_floor(product, SCALE)
            .map(Cash)
            .ok_or(EconError::DivisionByZero("notional"))
    }

    /// Exact notional `price * qty`, ceiled toward +infinity (worst-case reservation).
    pub fn mul_qty_ceil(self, qty: Qty) -> Result<Cash> {
        let product = i128::from(self.0)
            .checked_mul(i128::from(qty.0))
            .ok_or(EconError::Overflow("notional"))?;
        div_ceil(product, SCALE)
            .map(Cash)
            .ok_or(EconError::DivisionByZero("notional"))
    }

    /// Divide price by an integer count, floored (used for VWAP-style fan-out).
    pub fn div_int(self, divider: i64) -> Result<Price> {
        if divider == 0 {
            return Err(EconError::DivisionByZero("price / int"));
        }
        let raw = div_floor(self.0 as i128, divider as i128)
            .ok_or(EconError::DivisionByZero("price / int"))?;
        let narrowed = i64::try_from(raw).map_err(|_| EconError::Overflow("price / int"))?;
        Ok(Price(narrowed))
    }
}

impl Qty {
    /// Split quantity into `n` deterministic parts (first parts carry the remainder).
    pub fn split_even(self, n: usize) -> Result<Vec<Qty>> {
        if n == 0 {
            return Err(EconError::InvalidInput("split_even(0)".into()));
        }
        let n_u = u64::try_from(n).map_err(|_| EconError::Overflow("split_even"))?;
        let base = self.0 / n_u;
        let rem = self.0 % n_u;
        let mut out = Vec::with_capacity(n);
        for idx in 0..n {
            let extra = if (idx as u64) < rem { 1 } else { 0 };
            out.push(Qty(base + extra));
        }
        Ok(out)
    }
}

impl Cash {
    pub fn abs(self) -> Result<Cash> {
        if self.0 < 0 {
            self.checked_neg()
        } else {
            Ok(self)
        }
    }

    /// Checked `Cash -> Qty`: the single non-negative narrowing conversion used by the
    /// ledger, the perpetual domain and the worker bridge. A negative or oversized
    /// amount is an error, never a silently negated quantity.
    pub fn to_qty(self) -> Result<Qty> {
        let raw = u64::try_from(self.0).map_err(|_| EconError::Overflow("cash to qty"))?;
        Ok(Qty::from_raw(raw))
    }

    /// Fee on a notional in basis points. Ceiled so a reservation never under-covers fees.
    pub fn fee_ceil(self, bps: Bps) -> Result<Cash> {
        let product = self
            .0
            .checked_mul(bps.0 as i128)
            .ok_or(EconError::Overflow("fee"))?;
        div_ceil(product, 10_000)
            .map(Cash)
            .ok_or(EconError::DivisionByZero("fee"))
    }

    /// Fee on a notional in basis points, floored (venue-reported exact fee helper).
    pub fn fee_floor(self, bps: Bps) -> Result<Cash> {
        let product = self
            .0
            .checked_mul(bps.0 as i128)
            .ok_or(EconError::Overflow("fee"))?;
        div_floor(product, 10_000)
            .map(Cash)
            .ok_or(EconError::DivisionByZero("fee"))
    }

    pub fn add_assign(&mut self, other: Cash) -> Result<()> {
        self.0 = self
            .0
            .checked_add(other.0)
            .ok_or(EconError::Overflow("cash add_assign"))?;
        Ok(())
    }

    pub fn sub_assign(&mut self, other: Cash) -> Result<()> {
        self.0 = self
            .0
            .checked_sub(other.0)
            .ok_or(EconError::Overflow("cash sub_assign"))?;
        Ok(())
    }
}

impl From<Price> for Cash {
    fn from(value: Price) -> Cash {
        Cash(value.0 as i128)
    }
}

impl From<Qty> for Cash {
    fn from(value: Qty) -> Cash {
        Cash(i128::from(value.0))
    }
}

/// Integer ratio conversion with explicit rounding; used by cross-asset valuation
/// only where the operating contract fixes the exact basis.
pub fn scale_ratio(value: Cash, numerator: i128, denominator: i128, ceil: bool) -> Result<Cash> {
    if denominator == 0 {
        return Err(EconError::DivisionByZero("ratio denominator"));
    }
    let product = value
        .0
        .checked_mul(numerator)
        .ok_or(EconError::Overflow("ratio"))?;
    let out = if ceil {
        div_ceil(product, denominator)
    } else {
        div_floor(product, denominator)
    };
    out.map(Cash).ok_or(EconError::DivisionByZero("ratio"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_format_roundtrip() {
        for text in [
            "0",
            "1",
            "0.1",
            "0.00000001",
            "-0.00000001",
            "123456.789",
            "92233720368.54775807",
            "-92233720368.54775808",
        ] {
            let v = Cash::parse(text).unwrap();
            assert_eq!(v.to_canonical(), text.trim_start_matches('+'));
        }
    }

    #[test]
    fn rejects_float_and_exponent_forms() {
        for text in ["1e-8", "NaN", "inf", "0.000000001", "", "1.2.3", "1 2", "--1"] {
            assert!(Cash::parse(text).is_err(), "accepted {text}");
        }
    }

    #[test]
    fn notional_rounding_is_exact() {
        let price = Price::parse("100.00000001").unwrap();
        let qty = Qty::parse("3").unwrap();
        assert_eq!(price.mul_qty_floor(qty).unwrap().to_canonical(), "300.00000003");
        let price = Price::parse("0.00000001").unwrap();
        let qty = Qty::parse("0.00000001").unwrap();
        assert_eq!(price.mul_qty_floor(qty).unwrap().to_canonical(), "0");
        assert_eq!(price.mul_qty_ceil(qty).unwrap().to_canonical(), "0.00000001");
    }

    #[test]
    fn fee_ceil_never_under_covers() {
        let notional = Cash::parse("100").unwrap();
        assert_eq!(notional.fee_ceil(Bps(1)).unwrap().to_canonical(), "0.01");
        let tiny = Cash::parse("0.00000001").unwrap();
        assert_eq!(tiny.fee_ceil(Bps(1)).unwrap().to_canonical(), "0.00000001");
        assert_eq!(tiny.fee_floor(Bps(1)).unwrap().to_canonical(), "0");
    }

    #[test]
    fn overflow_is_reported() {
        let max = Cash::from_raw(i128::MAX);
        assert!(max.checked_add(Cash(1)).is_err());
        let big_price = Price::from_raw(i64::MAX);
        let big_qty = Qty::from_raw(u64::MAX);
        // The whole legal `Price x Qty` domain still fits the i128 product, so the
        // notional itself is exact; the raw magnitude is consumed by the following
        // fixed-point division, not by the multiply.
        assert!(big_price.mul_qty_floor(big_qty).is_ok());
        assert!(big_price.mul_qty_ceil(big_qty).is_ok());
        assert!(Price::parse("92233720369").is_err());
    }

    #[test]
    fn qty_text_is_non_negative_and_bounded() {
        // Negative spellings are not representable: the narrowing conversion rejects them.
        assert!(Qty::parse("-1").is_err());
        assert!(Qty::parse("-0.00000001").is_err());
        // The previous i64 ceiling is now comfortably inside the domain (range doubled).
        let legacy = "92233720368.54775807";
        assert_eq!(Qty::parse(legacy).unwrap().raw(), i64::MAX as u64);
        // u64::MAX is the inclusive ceiling; one atom past it is rejected, not truncated.
        assert_eq!(Qty::parse("184467440737.09551615").unwrap().raw(), u64::MAX);
        assert!(Qty::parse("184467440737.09551616").is_err());
    }

    #[test]
    fn cash_to_qty_rejects_negative_and_oversized_amounts() {
        assert!(Cash::parse("-1").unwrap().to_qty().is_err());
        assert!(Cash::from_raw(i128::MAX).to_qty().is_err());
        assert_eq!(
            Cash::parse("2").unwrap().to_qty().unwrap(),
            Qty::parse("2").unwrap()
        );
        assert_eq!(Cash::from(Qty::ZERO).to_qty().unwrap(), Qty::ZERO);
    }

    #[test]
    fn split_even_is_conserving() {
        let qty = Qty::parse("10").unwrap();
        let parts = qty.split_even(3).unwrap();
        assert_eq!(parts.iter().map(|q| q.raw()).sum::<u64>(), qty.raw());
        assert_eq!(parts[0], Qty::parse("3.33333334").unwrap());
    }
}
