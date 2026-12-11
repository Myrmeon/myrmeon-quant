//! Safe Rust access to the real paged copy-on-write ladder.
//!
//! The historical crate exposed only a C ABI with raw pointers. The Reader needs safe,
//! in-process access to the same authoritative `MarketState`: it applies wire book
//! updates to this ladder and publishes exact compact cuts from a pinned immutable
//! version. No native pointer or `Arc` is ever handed to another process; a
//! [`MarketVersion`] is an owned, cheaply cloned snapshot of shared immutable pages.
//!
//! Prices and quantities are exact integers in the candidate fixed-point unit
//! (`1e-8`); the level spelling exponents are kept zero by this API because the Reader
//! normalizes wire decimals before applying them.

use crate::ladder::Ladder;
use crate::{apply_level_rows, Level, LEVEL_LIMIT};

pub use crate::{MarketState, MarketVersion};

/// Default per-side level limit and half of the maximum edit batch size.
pub const MAX_LEVELS: usize = LEVEL_LIMIT;

/// One normalized level row in the safe API: raw price/quantity (1e-8 units).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BookLevel {
    pub price: i64,
    pub quantity: u64,
}

/// One book edit. `side` 0 = bids, 1 = asks; `quantity == 0` deletes the level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BookRow {
    pub side: u8,
    pub price: i64,
    pub quantity: u64,
}

impl BookRow {
    pub fn bid(price: i64, quantity: u64) -> BookRow {
        BookRow {
            side: 0,
            price,
            quantity,
        }
    }

    pub fn ask(price: i64, quantity: u64) -> BookRow {
        BookRow {
            side: 1,
            price,
            quantity,
        }
    }
}

fn raw_level(row: BookRow) -> Level {
    Level {
        price: row.price,
        quantity: row.quantity,
        price_exponent: 0,
        quantity_exponent: 0,
        side: row.side as u32,
    }
}

fn book_level(level: &Level) -> BookLevel {
    BookLevel {
        price: level.price,
        quantity: level.quantity,
    }
}

fn read_levels(ladder: &Ladder, side: u8, limit: usize) -> Vec<BookLevel> {
    if side == 0 {
        ladder.values().rev().take(limit).map(book_level).collect()
    } else {
        ladder.values().take(limit).map(book_level).collect()
    }
}

fn best_level(ladder: &Ladder, side: u8) -> Option<BookLevel> {
    ladder.best(side == 0).map(book_level)
}

impl MarketState {
    /// Binance REST snapshots are bounded, while later diff frames introduce new prices.
    /// Keep those prices until deletion or a fresh snapshot.
    pub fn for_binance_reader() -> Self {
        Self { unbounded_book_levels: true, ..Self::default() }
    }

    pub fn for_usdm_reader() -> Self {
        Self::for_binance_reader()
    }

    /// Apply a batch of level edits in one atomic paged-COW step.
    ///
    /// `reset` replaces the whole book before applying the batch (snapshot). Errors are
    /// explicit: invalid row, per-side cardinality limit, or quantity-total overflow.
    pub fn apply_book_rows(&mut self, rows: &[BookRow], reset: bool) -> Result<(), &'static str> {
        if !self.unbounded_book_levels && rows.len() > 2 * MAX_LEVELS {
            return Err("level batch exceeds the paged ladder capacity");
        }
        let levels: Vec<Level> = rows.iter().map(|row| raw_level(*row)).collect();
        match apply_level_rows(self, &levels, reset) {
            0 => Ok(()),
            -2 => Err("invalid book level row"),
            -3 => Err("per-side level cardinality limit exceeded"),
            -4 => Err("quantity total overflow"),
            _ => Err("book level apply failed"),
        }
    }

    /// Best bid (`side == 0`) or best ask (`side == 1`) level.
    pub fn best_book_level(&self, side: u8) -> Option<BookLevel> {
        self.ladders
            .get(side as usize)
            .and_then(|ladder| best_level(ladder, side))
    }

    /// Best-first levels up to `depth` (bids descending, asks ascending).
    pub fn top_book_levels(&self, side: u8, depth: usize) -> Vec<BookLevel> {
        self.ladders
            .get(side as usize)
            .map(|ladder| read_levels(ladder, side, depth))
            .unwrap_or_default()
    }

    /// Number of levels on one side.
    pub fn book_level_count(&self, side: u8) -> usize {
        self.ladders.get(side as usize).map(Ladder::len).unwrap_or(0)
    }

    /// Exact total visible quantity on one side (1e-8 units).
    pub fn book_quantity_total(&self, side: u8) -> i128 {
        self.quantity_ticks
            .get(side as usize)
            .copied()
            .unwrap_or(0)
    }

    /// Restore the full retained Binance ladder and its original REST coverage.
    /// A certified prefix alone is not enough: deleting the original outer level
    /// must not move the seed boundary, and known levels outside it are retained.
    /// Build/validate in a fresh state; an invalid certificate cannot mutate self.
    pub fn restore_binance_book(&mut self, rows: &[BookRow], seed: [Option<i64>; 2],
        expected: [usize; 2]) -> Result<(), &'static str> {
        if rows.iter().any(|row| row.quantity == 0 || row.price <= 0 || row.side > 1)
            || seed.iter().flatten().any(|price| *price <= 0) {
            return Err("invalid retained Binance ladder");
        }
        let mut restored = Self::for_binance_reader();
        restored.apply_book_rows(rows, true)?;
        if restored.book_level_count(0) + restored.book_level_count(1) != rows.len() {
            return Err("duplicate retained Binance level");
        }
        let mut actual = [0usize; 2];
        for side in 0..2 {
            actual[side] = restored.ladders[side].values().filter(|level|
                seed[side].is_none_or(|bound| if side == 0 { level.price >= bound } else { level.price <= bound })
            ).count();
        }
        if actual != expected { return Err("retained Binance coverage mismatch"); }
        restored.seed_boundary = seed;
        restored.certified_depth = actual;
        *self = restored;
        Ok(())
    }

    /// Pin an immutable copy-on-write version. Later edits copy only affected pages;
    /// the pinned version keeps the exact levels it was pinned from.
    pub fn pin_book_version(&self) -> MarketVersion {
        MarketVersion {
            ladders: self.ladders.clone(),
            certified_depth: self.certified_depth,
            seed_boundary: self.seed_boundary,
        }
    }
}

impl MarketVersion {
    pub fn seed_boundary(&self, side: u8) -> Option<i64> {
        self.seed_boundary.get(side as usize).copied().flatten()
    }

    /// Number of leading levels for which an unobserved price cannot intervene.
    pub fn certified_depth(&self, side: u8) -> usize {
        self.certified_depth.get(side as usize).copied().unwrap_or(0)
    }

    pub fn best_book_level(&self, side: u8) -> Option<BookLevel> {
        self.ladders
            .get(side as usize)
            .and_then(|ladder| best_level(ladder, side))
    }

    pub fn top_book_levels(&self, side: u8, depth: usize) -> Vec<BookLevel> {
        self.ladders
            .get(side as usize)
            .map(|ladder| read_levels(ladder, side, depth))
            .unwrap_or_default()
    }

    pub fn book_level_count(&self, side: u8) -> usize {
        self.ladders.get(side as usize).map(Ladder::len).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MarketState;

    fn state() -> MarketState {
        MarketState::default()
    }

    #[test]
    fn refresh_restore_preserves_deleted_seed_boundary_and_uncertified_levels() {
        let mut live = MarketState::for_binance_reader();
        live.apply_book_rows(&[BookRow::bid(100, 5), BookRow::bid(95, 5), BookRow::ask(101, 5)], true).unwrap();
        live.apply_book_rows(&[BookRow::bid(95, 0), BookRow::bid(90, 2), BookRow::ask(106, 1)], false).unwrap();
        let pin = live.pin_book_version();
        assert_eq!(pin.seed_boundary(0), Some(95));
        let rows = [BookRow::bid(100, 5), BookRow::bid(90, 2), BookRow::ask(101, 5), BookRow::ask(106, 1)];
        let mut replay = MarketState::for_binance_reader();
        replay.restore_binance_book(&rows, [Some(95), Some(101)], [1, 1]).unwrap();
        assert!(replay.restore_binance_book(&rows, [Some(95), Some(101)], [2, 1]).is_err());
        let edits = [BookRow::bid(97, 3), BookRow::ask(106, 0)];
        live.apply_book_rows(&edits, false).unwrap();
        replay.apply_book_rows(&edits, false).unwrap();
        for side in 0..2 {
            assert_eq!(live.top_book_levels(side, 99), replay.top_book_levels(side, 99));
            assert_eq!(live.pin_book_version().certified_depth(side), replay.pin_book_version().certified_depth(side));
        }
        assert_eq!(replay.pin_book_version().certified_depth(0), 2);
        assert_eq!(pin.certified_depth(0), 1);
    }

    #[test]
    fn bounded_seed_keeps_outer_edits_without_claiming_their_rank() {
        let mut state = MarketState::for_binance_reader();
        state.apply_book_rows(&[BookRow::bid(100, 5), BookRow::bid(95, 5), BookRow::ask(101, 5)], true).unwrap();
        let seed = state.pin_book_version();
        state.apply_book_rows(&[BookRow::bid(100, 0), BookRow::bid(95, 0), BookRow::bid(90, 2), BookRow::ask(106, 1)], false).unwrap();
        let sparse = state.pin_book_version();
        assert_eq!(sparse.best_book_level(0).unwrap().price, 90);
        assert_eq!((sparse.certified_depth(0), sparse.certified_depth(1)), (0, 1));
        state.apply_book_rows(&[BookRow::bid(98, 3)], false).unwrap();
        assert_eq!(state.pin_book_version().certified_depth(0), 1);
        assert_eq!(seed.certified_depth(0), 2);
    }

    #[test]
    fn usdm_retention_accepts_contiguous_edits_past_the_default_bound() {
        let initial = (1..=MAX_LEVELS as i64).map(|price| BookRow::bid(price, 2)).collect::<Vec<_>>();
        let edit = [BookRow::bid(MAX_LEVELS as i64 + 1, 3), BookRow::bid(1, 7)];
        let mut usual = MarketState::default();
        usual.apply_book_rows(&initial, true).unwrap();
        let mut usdm = MarketState::for_usdm_reader();
        usdm.apply_book_rows(&initial, true).unwrap();
        let original = usdm.pin_book_version();
        assert_eq!(usual.apply_book_rows(&edit, false), Err("per-side level cardinality limit exceeded"));
        assert_eq!(usual.book_quantity_total(0), 2 * MAX_LEVELS as i128);
        usdm.apply_book_rows(&edit, false).unwrap();
        assert_eq!(usdm.book_level_count(0), MAX_LEVELS + 1);
        assert_eq!(usdm.best_book_level(0).unwrap().price, MAX_LEVELS as i64 + 1);
        assert_eq!(usdm.book_quantity_total(0), 2 * MAX_LEVELS as i128 + 8);
        assert_eq!(original.best_book_level(0).unwrap().price, MAX_LEVELS as i64);
        assert_eq!(original.book_level_count(0), MAX_LEVELS);
        let total = 33_000_i64;
        let more = (MAX_LEVELS as i64 + 2..=total).map(|price| BookRow::bid(price, 2)).collect::<Vec<_>>();
        for edits in more.chunks(1024) {
            usdm.apply_book_rows(edits, false).unwrap();
        }
        assert_eq!(usdm.book_level_count(0), total as usize);
        assert_eq!(usdm.best_book_level(0).unwrap().price, total);
        assert_eq!(original.book_level_count(0), MAX_LEVELS);
        // Side totals are held wide: one legal per-level quantity no longer trips an
        // i64 side-total cap, and the accumulated total stays exact.
        let before = usdm.book_quantity_total(0);
        let large = [BookRow::bid(total + 1, i64::MAX as u64)];
        usdm.apply_book_rows(&large, false).unwrap();
        assert_eq!(usdm.book_level_count(0), total as usize + 1);
        assert_eq!(
            usdm.book_quantity_total(0),
            before + i128::from(i64::MAX as u64)
        );
        assert!(usdm.book_quantity_total(0) > i128::from(i64::MAX));
    }

    #[test]
    fn snapshot_delta_and_pinned_cow_version() {
        let mut book = state();
        book.apply_book_rows(
            &[
                BookRow::bid(100_0000_0000, 5),
                BookRow::bid(99_0000_0000, 7),
                BookRow::ask(101_0000_0000, 3),
                BookRow::ask(102_0000_0000, 4),
            ],
            true,
        )
        .unwrap();
        assert_eq!(book.best_book_level(0).unwrap().price, 100_0000_0000);
        assert_eq!(book.best_book_level(1).unwrap().price, 101_0000_0000);
        let pinned = book.pin_book_version();
        // Delta: delete best bid, replace best ask quantity.
        book.apply_book_rows(
            &[
                BookRow::bid(100_0000_0000, 0),
                BookRow::ask(101_0000_0000, 9),
                BookRow::ask(101_5000_0000, 1),
            ],
            false,
        )
        .unwrap();
        assert_eq!(book.best_book_level(0).unwrap().price, 99_0000_0000);
        assert_eq!(book.best_book_level(1).unwrap().quantity, 9);
        // The pinned version is immutable and keeps the exact old cut.
        assert_eq!(pinned.best_book_level(0).unwrap().price, 100_0000_0000);
        assert_eq!(pinned.best_book_level(1).unwrap().quantity, 3);
        assert_eq!(pinned.top_book_levels(1, 2).len(), 2);
        assert_eq!(book.book_quantity_total(1), 9 + 1 + 4);
    }

    #[test]
    fn reset_clears_book_and_invalid_rows_fail_closed() {
        let mut book = state();
        book.apply_book_rows(&[BookRow::bid(100_0000_0000, 5)], true)
            .unwrap();
        book.apply_book_rows(&[BookRow::ask(101_0000_0000, 5)], true)
            .unwrap();
        assert_eq!(book.book_level_count(0), 0);
        assert!(book
            .apply_book_rows(&[BookRow::bid(0, 1)], false)
            .is_err());
        // A negative level quantity is no longer constructible: `BookRow::quantity` is
        // unsigned, so the illegal state cannot be expressed rather than being rejected.
        assert!(book
            .apply_book_rows(&[BookRow { side: 2, price: 1, quantity: 1 }], false)
            .is_err());
        // Zero stays legal and means "delete this level".
        book.apply_book_rows(&[BookRow::bid(100_0000_0000, 0)], false)
            .unwrap();
        assert_eq!(book.book_level_count(0), 0);
    }
}
