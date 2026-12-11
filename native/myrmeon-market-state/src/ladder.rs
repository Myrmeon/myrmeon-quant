use std::sync::Arc;

use super::Level;

const PAGE_LEVELS: usize = 64;

/// One authoritative sorted ladder. A captured version shares the unchanged
/// pages and a new edit copies only a shared directory and its affected page.
#[derive(Clone, Default)]
pub struct Ladder {
    pages: Arc<Vec<Arc<Vec<Level>>>>,
    len: usize,
}

impl Ladder {
    pub fn len(&self) -> usize {
        self.len
    }

    fn page(&self, price: i64) -> usize {
        self.pages.partition_point(|page| page[page.len() - 1].price < price)
    }

    pub fn get(&self, price: i64) -> Option<&Level> {
        let page = self.pages.get(self.page(price))?;
        let slot = page.binary_search_by_key(&price, |level| level.price).ok()?;
        Some(&page[slot])
    }

    pub fn values(&self) -> impl DoubleEndedIterator<Item = &Level> {
        self.pages.iter().flat_map(|page| page.iter())
    }

    pub fn best(&self, descending: bool) -> Option<&Level> {
        if descending {
            self.pages.last()?.last()
        } else {
            self.pages.first()?.first()
        }
    }

    pub fn edit(&mut self, price: i64, replacement: Option<Level>) {
        let mut index = self.page(price);
        let pages = Arc::make_mut(&mut self.pages);
        if index == pages.len() {
            let Some(level) = replacement else { return };
            if pages.last().is_none_or(|last| last.len() == PAGE_LEVELS) {
                pages.push(Arc::new(vec![level]));
                self.len += 1;
                return;
            }
            index -= 1;
        }
        let page = Arc::make_mut(&mut pages[index]);
        match (page.binary_search_by_key(&price, |level| level.price), replacement) {
            (Ok(slot), Some(level)) => page[slot] = level,
            (Err(slot), Some(level)) => {
                page.insert(slot, level);
                self.len += 1;
                if page.len() > PAGE_LEVELS {
                    let upper = page.split_off(PAGE_LEVELS / 2);
                    pages.insert(index + 1, Arc::new(upper));
                }
            }
            (Ok(slot), None) => {
                page.remove(slot);
                self.len -= 1;
                if page.is_empty() {
                    pages.remove(index);
                } else {
                    rebalance(pages, index);
                }
            }
            (Err(_), None) => {}
        }
    }
}

fn rebalance(pages: &mut Vec<Arc<Vec<Level>>>, lower: usize) {
    let upper = lower + 1;
    if upper >= pages.len() || pages[lower].len() >= PAGE_LEVELS / 2 {
        return;
    }
    if pages[lower].len() + pages[upper].len() <= PAGE_LEVELS {
        let next = pages.remove(upper);
        Arc::make_mut(&mut pages[lower]).extend_from_slice(&next);
    } else {
        let shortage = PAGE_LEVELS / 2 - pages[lower].len();
        let (first, second) = pages.split_at_mut(upper);
        Arc::make_mut(&mut first[lower]).extend(Arc::make_mut(&mut second[0]).drain(..shortage));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_directory_and_changed_page_are_freed_after_last_consumer_drops() {
        use crate::safe::BookRow;
        let mut state = crate::MarketState::default();
        state.apply_book_rows(&[BookRow::bid(100, 5)], true).unwrap();
        let slow = state.pin_book_version();
        let second = state.pin_book_version();
        let directory = Arc::downgrade(&slow.ladders[0].pages);
        let page = Arc::downgrade(&slow.ladders[0].pages[0]);
        state.apply_book_rows(&[BookRow::bid(100, 8)], false).unwrap();
        drop(second);
        assert_eq!(slow.best_book_level(0).unwrap().quantity, 5);
        assert_eq!(state.best_book_level(0).unwrap().quantity, 8);
        assert!(directory.upgrade().is_some());
        drop(slow);
        assert!(directory.upgrade().is_none());
        assert!(page.upgrade().is_none());
    }
}
