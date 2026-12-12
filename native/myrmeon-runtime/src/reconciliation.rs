//! Bounded by a permit per tracked order, including restored orders.
//! Each job owns one state machine. A due poll never occupies a sleeping
//! thread. Two independent pools keep slow history reads out of reply intake.
use std::{
    collections::BTreeMap, io,
    sync::{Arc, Condvar, Mutex}, thread,
    time::{Duration, Instant},
};

pub(crate) fn capacity() -> usize {
    std::env::var("MYRMEON_RECONCILIATION_CAPACITY").ok()
        .and_then(|s| s.parse().ok()).filter(|n| (1..=4096).contains(n)).unwrap_or(256)
}

#[derive(Debug)]
pub(crate) struct Exhausted;
impl std::fmt::Display for Exhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("native reconciliation capacity occupied")
    }
}
impl std::error::Error for Exhausted {}
pub(crate) fn exhausted() -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, Exhausted)
}

type Job = Box<dyn FnMut() -> Option<Duration> + Send>;
#[derive(Default)]
struct State {
    jobs: BTreeMap<(Instant, u64), Job>,
    seq: u64,
    closed: bool,
}
#[derive(Default)]
struct Queue {
    state: Mutex<State>,
    ready: Condvar,
}
impl Queue {
    fn push(&self, delay: Duration, job: Job) {
        let mut state = self.state.lock().unwrap();
        if state.closed { return; }
        state.seq += 1;
        let seq = state.seq;
        state.jobs.insert((Instant::now() + delay, seq), job);
        self.ready.notify_one();
    }
    fn take(&self) -> Option<Job> {
        let mut state = self.state.lock().unwrap();
        loop {
            if state.closed { return None; }
            state = match state.jobs.first_key_value() {
                None => self.ready.wait(state).unwrap(),
                Some((&(at, _), _)) => {
                    let delay = at.saturating_duration_since(Instant::now());
                    if delay.is_zero() { return state.jobs.pop_first().map(|(_, job)| job); }
                    self.ready.wait_timeout(state, delay).unwrap().0
                }
            };
        }
    }
    fn close(&self) {
        let mut state = self.state.lock().unwrap();
        state.closed = true;
        let pending = std::mem::take(&mut state.jobs);
        self.ready.notify_all();
        drop(state);
        drop(pending);
    }
}

#[derive(Default)]
pub(crate) struct Scheduler {
    response_slots: Arc<std::sync::atomic::AtomicUsize>,
    replies: Arc<Queue>,
    reads: Arc<Queue>,
}
const REPLY_WORKERS: usize = 8;
pub(crate) struct ResponseSlot(Arc<std::sync::atomic::AtomicUsize>);
impl Drop for ResponseSlot {
    fn drop(&mut self) { self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel); }
}
impl Scheduler {
    // Never send an order whose reply would have to queue behind another
    // socket timeout. Release this slot before any follow-up query.
    pub(crate) fn response_slot(&self) -> io::Result<ResponseSlot> {
        reserve(&self.response_slots, REPLY_WORKERS, false)?;
        Ok(ResponseSlot(self.response_slots.clone()))
    }

    pub(crate) fn new() -> io::Result<Self> {
        let s = Self::default();
        for (name, input, count) in [("venue-reply", &s.replies, REPLY_WORKERS), ("venue-reconcile", &s.reads, 4)] {
            for _ in 0..count {
                let input = input.clone();
                let reads = s.reads.clone();
                thread::Builder::new().name(name.into()).spawn(move || {
                    while let Some(mut job) = input.take() {
                        if let Some(delay) = job() { reads.push(delay, job); }
                    }
                })?;
            }
        }
        Ok(s)
    }
    pub(crate) fn submit(&self, restored: bool, job: impl FnMut() -> Option<Duration> + Send + 'static) {
        let queue = if restored { &self.reads } else { &self.replies };
        queue.push(Duration::ZERO, Box::new(job));
    }
}
impl Drop for Scheduler {
    fn drop(&mut self) {
        self.replies.close();
        self.reads.close();
    }
}

/// Recovery may outnumber a reduced new-order budget. Existing obligations
/// still consume slots, so fresh placements cannot grow that excess.
pub(crate) fn reserve(active: &std::sync::atomic::AtomicUsize, limit: usize, restored: bool) -> io::Result<()> {
    use std::sync::atomic::Ordering;
    active.try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
        if restored || n < limit { n.checked_add(1) } else { None }
    }).map(|_| ()).map_err(|_| exhausted())
}

#[test]
fn reduced_capacity_allows_recovery_and_defers_new_risk() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let active = AtomicUsize::new(0);
    for _ in 0..257 { reserve(&active, 1, true).unwrap(); }
    assert_eq!(active.load(Ordering::Acquire), 257);
    assert_eq!(reserve(&active, 1, false).unwrap_err().kind(), io::ErrorKind::WouldBlock);
    active.fetch_sub(256, Ordering::AcqRel);
    assert!(reserve(&active, 1, false).is_err());
    active.fetch_sub(1, Ordering::AcqRel);
    reserve(&active, 1, false).unwrap();
}

#[test]
fn a_ninth_pending_reply_cannot_start_its_socket_deadline() {
    let pool = Scheduler::new().unwrap();
    let mut held: Vec<_> = (0..REPLY_WORKERS).map(|_| pool.response_slot().unwrap()).collect();
    assert!(pool.response_slot().is_err());
    held.pop();
    assert!(pool.response_slot().is_ok());
}
