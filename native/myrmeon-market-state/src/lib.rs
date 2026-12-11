use std::collections::{BTreeMap, VecDeque};
use std::slice;

mod archive_hash;
mod ladder;
pub mod safe;

use ladder::Ladder;

pub const LEVEL_LIMIT: usize = 4096;
const TRADE_LIMIT: usize = 4096;

/// Internal book level. `quantity` is unsigned, so a negative level quantity is not
/// representable anywhere in the ladder. The C ABI uses [`CLevel`] with signed fields.
#[derive(Clone, Copy, Default)]
pub struct Level {
    price: i64,
    quantity: u64,
    price_exponent: i32,
    quantity_exponent: i32,
    side: u32,
}

/// C ABI book level: unchanged layout and signed fields. Negative quantities are
/// rejected at the boundary conversion, so old callers keep their error behaviour.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct CLevel {
    price: i64,
    quantity: i64,
    price_exponent: i32,
    quantity_exponent: i32,
    side: u32,
}

/// Internal trade / mark fact. `quantity` is unsigned.
#[derive(Clone, Copy, Default)]
pub struct MarketFact {
    cursor: i64,
    receipt: i64,
    source_ns: i64,
    received_ns: i64,
    price: i64,
    quantity: u64,
    price_exponent: i32,
    quantity_exponent: i32,
}

/// C ABI fact: unchanged layout and signed fields.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct CFact {
    cursor: i64,
    receipt: i64,
    source_ns: i64,
    received_ns: i64,
    price: i64,
    quantity: i64,
    price_exponent: i32,
    quantity_exponent: i32,
}

impl Level {
    fn to_c(self) -> Option<CLevel> {
        Some(CLevel {
            price: self.price,
            quantity: i64::try_from(self.quantity).ok()?,
            price_exponent: self.price_exponent,
            quantity_exponent: self.quantity_exponent,
            side: self.side,
        })
    }

    fn from_c(row: &CLevel) -> Option<Level> {
        Some(Level {
            price: row.price,
            quantity: u64::try_from(row.quantity).ok()?,
            price_exponent: row.price_exponent,
            quantity_exponent: row.quantity_exponent,
            side: row.side,
        })
    }
}

impl MarketFact {
    fn to_c(self) -> Option<CFact> {
        Some(CFact {
            cursor: self.cursor,
            receipt: self.receipt,
            source_ns: self.source_ns,
            received_ns: self.received_ns,
            price: self.price,
            quantity: i64::try_from(self.quantity).ok()?,
            price_exponent: self.price_exponent,
            quantity_exponent: self.quantity_exponent,
        })
    }

    fn from_c(row: &CFact) -> Option<MarketFact> {
        Some(MarketFact {
            cursor: row.cursor,
            receipt: row.receipt,
            source_ns: row.source_ns,
            received_ns: row.received_ns,
            price: row.price,
            quantity: u64::try_from(row.quantity).ok()?,
            price_exponent: row.price_exponent,
            quantity_exponent: row.quantity_exponent,
        })
    }
}

#[derive(Default)]
pub struct MarketState {
    ladders: [Ladder; 2],
    unbounded_book_levels: bool,
    // A bounded Binance seed proves ordering only inside its two outer prices.
    // Later edits outside these bounds still belong in the recorded ladder.
    seed_boundary: [Option<i64>; 2],
    certified_depth: [usize; 2],
    quantity_ticks: [i128; 2],
    quantity_scales: [BTreeMap<i32, usize>; 2],
    trades: VecDeque<MarketFact>,
    mark: Option<MarketFact>,
    archive_levels: [Option<(String, String)>; 2],
}

/// Detached read handle. It owns shared immutable level pages and never
/// stores an address to a live MarketState.
pub struct MarketVersion {
    ladders: [Ladder; 2],
    certified_depth: [usize; 2],
    seed_boundary: [Option<i64>; 2],
}

#[no_mangle]
pub extern "C" fn myrmeon_market_new() -> *mut MarketState {
    Box::into_raw(Box::new(MarketState::default()))
}

#[no_mangle]
pub unsafe extern "C" fn myrmeon_market_free(state: *mut MarketState) {
    if !state.is_null() {
        drop(Box::from_raw(state));
    }
}

#[no_mangle]
pub unsafe extern "C" fn myrmeon_market_levels_apply(
    state: *mut MarketState,
    rows: *const CLevel,
    len: usize,
    reset: u8,
) -> i32 {
    let Some(state) = state.as_mut() else { return -1 };
    if rows.is_null() || len > 2 * LEVEL_LIMIT || reset > 1 {
        return -1;
    }
    let rows = slice::from_raw_parts(rows, len);
    // Signed C input -> unsigned internal levels. A negative quantity is refused exactly
    // as before (-2), so existing C callers keep their behaviour.
    let mut levels = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(level) = Level::from_c(row) else { return -2 };
        levels.push(level);
    }
    apply_level_rows(state, &levels, reset != 0)
}

/// Shared paged-COW level application used by both the C ABI and the safe Rust API.
/// `rows` are individual level edits; `reset` replaces the whole book first.
pub(crate) fn apply_level_rows(state: &mut MarketState, rows: &[Level], reset: bool) -> i32 {
    if rows.iter().any(|row| row.price <= 0 || row.side > 1) {
        return -2;
    }
    let preserve = !reset;
    let mut cardinality = if preserve { state.ladders.each_ref().map(Ladder::len) } else { [0; 2] };
    let mut totals = if preserve { state.quantity_ticks } else { [0i128; 2] };
    // One entry per edited level. Preserve the price spelling until that
    // level is deleted, including when the wire repeats a price in one batch.
    let mut last = BTreeMap::new();
    for row in rows {
        let key = (row.side, row.price);
        let side = row.side as usize;
        let edited = last.entry(key).or_insert_with(|| {
            if preserve { state.ladders[side].get(row.price).copied() } else { None }
        });
        cardinality[side] -= usize::from(edited.is_some());
        totals[side] -= i128::from(edited.map_or(0, |level| level.quantity));
        let mut next = *row;
        next.price_exponent = edited.map_or(row.price_exponent, |level| level.price_exponent);
        *edited = (row.quantity > 0).then_some(next);
        cardinality[side] += usize::from(edited.is_some());
        totals[side] += i128::from(row.quantity);
    }
    if !state.unbounded_book_levels && cardinality.iter().any(|count| *count > LEVEL_LIMIT) {
        return -3;
    }
    if !preserve {
        state.ladders = [Ladder::default(), Ladder::default()];
        state.quantity_scales.iter_mut().for_each(BTreeMap::clear);
    }
    if reset || !rows.is_empty() {
        state.archive_levels = [None, None];
    }
    for ((side, price), row) in last {
        let ladder = &mut state.ladders[side as usize];
        let scales = &mut state.quantity_scales[side as usize];
        if preserve && state.unbounded_book_levels && state.seed_boundary[side as usize]
            .is_none_or(|boundary| if side == 0 { price >= boundary } else { price <= boundary }) {
            state.certified_depth[side as usize] -= usize::from(ladder.get(price).is_some());
            state.certified_depth[side as usize] += usize::from(row.is_some());
        }
        if let Some(previous) = ladder.get(price) {
            let entry = scales.get_mut(&previous.quantity_exponent).expect("live level scale");
            *entry -= 1;
            if *entry == 0 {
                scales.remove(&previous.quantity_exponent);
            }
        }
        if let Some(level) = row {
            *scales.entry(level.quantity_exponent).or_default() += 1;
        }
        ladder.edit(price, row);
    }
    if reset || !state.unbounded_book_levels {
        state.certified_depth = cardinality;
    }
    if reset && state.unbounded_book_levels {
        state.seed_boundary = [state.ladders[0].best(false).map(|l| l.price),
            state.ladders[1].best(true).map(|l| l.price)];
    }
    state.quantity_ticks = totals;
    0
}

#[no_mangle]
pub unsafe extern "C" fn myrmeon_market_levels_count(state: *const MarketState, side: u32) -> i32 {
    match state.as_ref().and_then(|book| book.ladders.get(side as usize)) {
        Some(ladder) => ladder.len() as i32,
        None => -1,
    }
}

#[no_mangle]
pub unsafe extern "C" fn myrmeon_market_best(state: *const MarketState, side: u32, row: *mut CLevel) -> i32 {
    let (Some(ladder), Some(out)) = (state.as_ref().and_then(|book| book.ladders.get(side as usize)), row.as_mut())
        else { return -1 };
    best_level(ladder, side, out)
}

fn best_level(ladder: &Ladder, side: u32, out: &mut CLevel) -> i32 {
    let Some(level) = ladder.best(side == 0) else { return 0 };
    match level.to_c() {
        Some(converted) => {
            *out = converted;
            1
        }
        None => -5,
    }
}

#[no_mangle]
pub unsafe extern "C" fn myrmeon_market_quantity_total(
    state: *const MarketState, side: u32, result: *mut CLevel,
) -> i32 {
    let (Some(state), Some(result)) = (state.as_ref(), result.as_mut())
        else { return -1 };
    let Some(scales) = state.quantity_scales.get(side as usize) else { return -1 };
    // The internal total is wide; the legacy C output is signed. Values that no longer
    // fit the signed view are reported, never silently wrapped.
    let Ok(quantity) = i64::try_from(state.quantity_ticks[side as usize]) else { return -5 };
    result.quantity = quantity;
    result.quantity_exponent = scales.first_key_value().map_or(0, |(exponent, _)| (*exponent).min(0));
    0
}

#[no_mangle]
pub unsafe extern "C" fn myrmeon_market_levels_read(
    state: *const MarketState, side: u32, rows: *mut CLevel, capacity: usize,
) -> i32 {
    let Some(ladder) = state.as_ref().and_then(|book| book.ladders.get(side as usize)) else { return -1 };
    read_levels(ladder, side, rows, capacity)
}

#[no_mangle]
pub unsafe extern "C" fn myrmeon_market_version_pin(state: *const MarketState) -> *mut MarketVersion {
    state.as_ref().map_or(std::ptr::null_mut(), |book| {
        Box::into_raw(Box::new(book.pin_book_version()))
    })
}

#[no_mangle]
pub unsafe extern "C" fn myrmeon_market_version_free(version: *mut MarketVersion) {
    if !version.is_null() {
        drop(Box::from_raw(version));
    }
}

#[no_mangle]
pub unsafe extern "C" fn myrmeon_market_version_levels(
    version: *const MarketVersion, side: u32, rows: *mut CLevel, capacity: usize,
) -> i32 {
    let Some(ladder) = version.as_ref().and_then(|view| view.ladders.get(side as usize)) else { return -1 };
    read_levels(ladder, side, rows, capacity)
}

#[no_mangle]
pub unsafe extern "C" fn myrmeon_market_version_best(
    version: *const MarketVersion, side: u32, row: *mut CLevel,
) -> i32 {
    let (Some(ladder), Some(out)) = (version.as_ref().and_then(|view| view.ladders.get(side as usize)), row.as_mut())
        else { return -1 };
    best_level(ladder, side, out)
}

unsafe fn read_levels(ladder: &Ladder, side: u32, rows: *mut CLevel, capacity: usize) -> i32 {
    if rows.is_null() || capacity < ladder.len() || capacity > LEVEL_LIMIT {
        return -1;
    }
    let rows = slice::from_raw_parts_mut(rows, capacity);
    if side == 0 {
        for (dest, source) in rows.iter_mut().zip(ladder.values().rev()) {
            let Some(converted) = source.to_c() else { return -5 };
            *dest = converted;
        }
    } else {
        for (dest, source) in rows.iter_mut().zip(ladder.values()) {
            let Some(converted) = source.to_c() else { return -5 };
            *dest = converted;
        }
    }
    ladder.len() as i32
}

#[no_mangle]
pub unsafe extern "C" fn myrmeon_market_fact_apply(
    state: *mut MarketState, channel: u32, row: *const CFact,
) -> i32 {
    let (Some(state), Some(row)) = (state.as_mut(), row.as_ref()) else { return -1 };
    let Some(row) = MarketFact::from_c(row) else { return -2 };
    if row.cursor < 0 || row.receipt <= 0 || row.source_ns <= 0 || row.received_ns <= 0 || row.price <= 0 {
        return -2;
    }
    match channel {
        0 if row.quantity > 0 => {
            if state.trades.back().is_some_and(|prev| {
                prev.cursor.checked_add(1) != Some(row.cursor)
            }) {
                return -3;
            }
            if state.trades.len() == TRADE_LIMIT {
                state.trades.pop_front();
            }
            state.trades.push_back(row);
        }
        1 if row.quantity == 0 => {
            if state.mark.is_some_and(|prev| prev.receipt >= row.receipt || prev.source_ns > row.source_ns) {
                return -3;
            }
            state.mark = Some(row);
        }
        _ => return -2,
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn myrmeon_market_fact_latest(
    state: *const MarketState, channel: u32, out: *mut CFact,
) -> i32 {
    let (Some(state), Some(out)) = (state.as_ref(), out.as_mut()) else { return -1 };
    let row = match channel {
        0 => state.trades.back().copied(),
        1 => state.mark,
        _ => return -1,
    };
    match row {
        Some(row) => match row.to_c() {
            Some(converted) => {
                *out = converted;
                1
            }
            None => -5,
        },
        None => 0,
    }
}

#[cfg(test)]
mod abi_tests {
    use super::*;
    use crate::archive_hash::{myrmeon_market_archive_hash, CUnits};
    use crate::safe::BookRow;

    fn level(price: i64, quantity: i64, side: u32) -> CLevel {
        CLevel { price, quantity, price_exponent: 0, quantity_exponent: 0, side }
    }

    #[test]
    fn c_level_with_negative_quantity_is_rejected() {
        let state = myrmeon_market_new();
        let rows = [level(100, -1, 0)];
        let status = unsafe { myrmeon_market_levels_apply(state, rows.as_ptr(), rows.len(), 1) };
        assert_eq!(status, -2);
        unsafe { myrmeon_market_free(state) };
    }

    #[test]
    fn c_round_trip_keeps_the_signed_view_for_legacy_quantities() {
        let state = myrmeon_market_new();
        let rows = [level(100, 5, 0)];
        assert_eq!(unsafe { myrmeon_market_levels_apply(state, rows.as_ptr(), rows.len(), 1) }, 0);
        let mut best = CLevel::default();
        assert_eq!(unsafe { myrmeon_market_best(state, 0, &mut best) }, 1);
        assert_eq!((best.price, best.quantity), (100, 5));
        let mut total = CLevel::default();
        assert_eq!(unsafe { myrmeon_market_quantity_total(state, 0, &mut total) }, 0);
        assert_eq!(total.quantity, 5);
        unsafe { myrmeon_market_free(state) };
    }

    #[test]
    fn quantities_beyond_the_signed_view_are_reported_not_wrapped() {
        let mut book = MarketState::default();
        book.apply_book_rows(&[BookRow::bid(100, u64::MAX)], true).unwrap();
        let state: *mut MarketState = &mut book;
        let mut best = CLevel::default();
        assert_eq!(unsafe { myrmeon_market_best(state, 0, &mut best) }, -5);
        let mut total = CLevel::default();
        assert_eq!(unsafe { myrmeon_market_quantity_total(state, 0, &mut total) }, -5);
        let mut rows = [CLevel::default(); 1];
        assert_eq!(unsafe { myrmeon_market_levels_read(state, 0, rows.as_mut_ptr(), 1) }, -5);
        // The wide internal total is exact; only the legacy signed view is refused.
        assert_eq!(book.book_quantity_total(0), i128::from(u64::MAX));
    }

    #[test]
    fn trade_facts_need_positive_quantity_and_mark_facts_need_zero() {
        let state = myrmeon_market_new();
        let base = CFact {
            cursor: 1, receipt: 1, source_ns: 1, received_ns: 1,
            price: 100, quantity: 0, price_exponent: 0, quantity_exponent: 0,
        };
        assert_eq!(unsafe { myrmeon_market_fact_apply(state, 0, &base) }, -2);
        assert_eq!(unsafe { myrmeon_market_fact_apply(state, 1, &base) }, 0);
        let wrong_mark = CFact { quantity: 5, ..base };
        assert_eq!(unsafe { myrmeon_market_fact_apply(state, 1, &wrong_mark) }, -2);
        let trade = CFact { quantity: 5, ..base };
        assert_eq!(unsafe { myrmeon_market_fact_apply(state, 0, &trade) }, 0);
        let mut latest = CFact::default();
        assert_eq!(unsafe { myrmeon_market_fact_latest(state, 0, &mut latest) }, 1);
        assert_eq!(latest.quantity, 5);
        unsafe { myrmeon_market_free(state) };
    }

    #[test]
    fn archive_hash_refuses_a_negative_quantity_increment() {
        let state = myrmeon_market_new();
        let units = CUnits { price: 1, quantity: -1, price_exponent: 0, quantity_exponent: 0 };
        let template = b"\"asks\":null\"bids\":null";
        let mut digest = [0u8; 32];
        assert_eq!(
            unsafe { myrmeon_market_archive_hash(state, &units, template.as_ptr(), template.len(), 0, &mut digest) },
            -1
        );
        unsafe { myrmeon_market_free(state) };
    }
}