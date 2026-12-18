//! One coalesced request per observer. This is scheduling only. No evidence,
//! reservation, authority or expiry is changed by an expedited read.
#[derive(Default, Debug)]
pub(crate) struct Recheck {
    pending: bool,
    requested: u64,
    dispatched: u64,
}

impl Recheck {
    pub(crate) fn request(&mut self) {
        self.pending = true;
        self.requested = self.requested.saturating_add(1);
    }

    pub(crate) fn counters(&self) -> (bool, i64, i64) {
        (self.pending, self.requested.min(i64::MAX as u64) as i64,
         self.dispatched.min(i64::MAX as u64) as i64)
    }

    // The hint cadence is shared. A local event cannot consume an external
    // hint or make the observer dispatch a second concurrent read.
    pub(crate) fn deadline(&self, now: i64, next: i64, last_sent: i64, interval: i64,
                           eligible: bool) -> i64 {
        if !eligible || !self.pending || interval <= 0 || now < last_sent {
            return next;
        }
        next.min(now.max(last_sent.saturating_add(min_gap(interval))))
    }

    // Clear only on successful dispatch. Requests raised after dispatch, e.g.
    // a fill overtaking that read, belong to the next dispatch.
    pub(crate) fn sent(&mut self) {
        if std::mem::take(&mut self.pending) {
            self.dispatched = self.dispatched.saturating_add(1);
        }
    }
}

pub(crate) fn min_gap(interval: i64) -> i64 {
    (interval / 4).max(250_000_000).min(interval)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r2_overlap_coalesces_and_only_dispatch_consumes() {
        let mut q = Recheck::default();
        for _ in 0..100 { q.request(); }
        for _ in 0..3 {
            assert_eq!(q.deadline(11, 5_000_000_010, 10, 5_000_000_000, true), 1_250_000_010);
        }
        assert_eq!(q.counters(), (true, 100, 0));
        q.sent();
        q.sent();
        assert_eq!(q.counters(), (false, 100, 1));
        assert_eq!(q.deadline(11, 900, 10, 20, true), 900);
        q.request();
        assert_eq!(q.counters(), (true, 101, 1));
    }

    #[test]
    fn r2_no_early_retry_on_backoff_no_late_retry_on_short_interval() {
        let mut q = Recheck::default();
        q.request();
        assert_eq!(q.deadline(500, 900, 20, 100, false), 900);
        assert_eq!(q.deadline(500, 900, 20, 100, true), 500);
        assert_eq!(q.deadline(500, 400, 20, 100, true), 400);
        assert_eq!(q.deadline(500, 900, 501, 100, true), 900);
        assert_eq!(q.deadline(10, 110, 10, 100, true), 110);
        assert_eq!(q.deadline(i64::MAX - 1, i64::MAX, i64::MAX - 1, 20, true), i64::MAX);
    }

    #[test]
    fn r2_repeated_crossings_respect_shared_read_cadence() {
        for interval in [50_000_000, 300_000_000, 1_000_000_000, 5_000_000_000, 30_000_000_000] {
            let mut q = Recheck::default();
            let mut last = 0;
            let mut reads = 0;
            for now in (0..interval).step_by(1_000_000) {
                q.request();
                if q.deadline(now, last + interval, last, interval, true) <= now {
                    q.sent();
                    reads += 1;
                    assert!(now - last >= min_gap(interval));
                    last = now;
                }
            }
            assert!(reads <= 3);
        }
    }
}
