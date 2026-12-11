use sha2::{Digest, Sha256};
use std::fmt::Write;

use crate::{Level, MarketState};

/// Internal archive unit specification: the quantity increment is unsigned.
#[derive(Clone, Copy)]
pub struct Units {
    pub price: i64,
    pub quantity: u64,
    pub price_exponent: i32,
    pub quantity_exponent: i32,
}

/// C ABI unit specification: unchanged layout and signed fields. A negative increment
/// is refused at the boundary, so old callers keep their error behaviour.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CUnits {
    pub price: i64,
    pub quantity: i64,
    pub price_exponent: i32,
    pub quantity_exponent: i32,
}

impl Units {
    fn from_c(units: &CUnits) -> Option<Units> {
        Some(Units {
            price: units.price,
            quantity: u64::try_from(units.quantity).ok()?,
            price_exponent: units.price_exponent,
            quantity_exponent: units.quantity_exponent,
        })
    }
}

fn exact<T: Into<i128>>(ticks: T, increment: T, increment_exponent: i32, exponent: i32) -> Option<String> {
    let ticks: i128 = ticks.into();
    let increment: i128 = increment.into();
    let mut number = ticks * increment;
    let shift = increment_exponent.checked_sub(exponent)?;
    if !(-128..=128).contains(&shift) || !(-128..=128).contains(&exponent) {
        return None;
    }
    if shift >= 0 {
        for _ in 0..shift {
            number = number.checked_mul(10)?;
        }
    } else {
        for _ in shift..0 {
            if number % 10 != 0 {
                return None;
            }
            number /= 10;
        }
    }
    let digits = number.to_string();
    let adjusted = exponent + digits.len() as i32 - 1;
    if exponent > 0 || adjusted < -6 {
        let tail = if digits.len() == 1 { String::new() } else { format!(".{}", &digits[1..]) };
        return Some(format!("{}{tail}E{adjusted:+}", &digits[..1]));
    }
    if exponent == 0 {
        return Some(digits);
    }
    if adjusted < 0 {
        return Some(format!("0.{}{digits}", "0".repeat((-adjusted - 1) as usize)));
    }
    let middle = (adjusted + 1) as usize;
    Some(format!("{}.{}", &digits[..middle], &digits[middle..]))
}

fn encode_side<'a>(rows: impl Iterator<Item = &'a Level>, units: &Units, objects: bool) -> Option<String> {
    let mut encoded = String::from("[");
    for (index, row) in rows.enumerate() {
        let price = exact(row.price, units.price, units.price_exponent, row.price_exponent)?;
        let quantity = exact(row.quantity, units.quantity, units.quantity_exponent, row.quantity_exponent)?;
        if index > 0 {
            encoded.push(',');
        }
        if objects {
            write!(&mut encoded, "{{\"price\":\"{price}\",\"quantity\":\"{quantity}\",\"schema_version\":\"1.0\"}}").ok()?;
        } else {
            write!(&mut encoded, "[\"{price}\",\"{quantity}\"]").ok()?;
        }
    }
    encoded.push(']');
    Some(encoded)
}

#[no_mangle]
pub unsafe extern "C" fn myrmeon_market_archive_hash(
    state: *mut MarketState, units: *const CUnits, template: *const u8,
    template_len: usize, objects: u8, digest: *mut [u8; 32],
) -> i32 {
    let (Some(state), Some(units), Some(output)) = (state.as_mut(), units.as_ref(), digest.as_mut())
        else { return -1 };
    let Some(units) = Units::from_c(units) else { return -1 };
    if template.is_null() || template_len > 4096 || objects > 1 {
        return -1;
    }
    let Ok(template) = std::str::from_utf8(std::slice::from_raw_parts(template, template_len))
        else { return -1 };
    if template.matches("\"asks\":null").count() != 1 || template.matches("\"bids\":null").count() != 1 {
        return -1;
    }
    let mode = objects as usize;
    if state.archive_levels[mode].is_none() {
        let (Some(bids), Some(asks)) = (
            encode_side(state.ladders[0].values().rev(), &units, objects != 0),
            encode_side(state.ladders[1].values(), &units, objects != 0),
        ) else { return -2 };
        state.archive_levels[mode] = Some((bids, asks));
    }
    let (bids, asks) = state.archive_levels[mode].as_ref().unwrap();
    let assembled = template.replace("\"asks\":null", &format!("\"asks\":{asks}"))
        .replace("\"bids\":null", &format!("\"bids\":{bids}"));
    *output = Sha256::digest(assembled.as_bytes()).into();
    0
}

#[cfg(test)]
mod tests {
    use super::exact;

    #[test]
    fn quantity_spelling_is_pinned_for_legacy_and_wide_values() {
        // The archive digest is SHA-256 over these exact decimal strings, so pinning the
        // spelling pins the digest: legal legacy books keep byte-identical hashes.
        assert_eq!(exact(100i64, 1i64, 0, 0).unwrap(), "100");
        assert_eq!(exact(1234i64, 1i64, -2, -2).unwrap(), "12.34");
        assert_eq!(exact(5i64, 1i64, 0, -6).unwrap(), "5.000000");
        assert_eq!(exact(5000i64, 1i64, 0, 3).unwrap(), "5E+3");
        // Values above i64::MAX render exactly rather than wrapping.
        assert_eq!(
            exact(u64::MAX, 1u64, 0, 0).unwrap(),
            "18446744073709551615"
        );
    }
}