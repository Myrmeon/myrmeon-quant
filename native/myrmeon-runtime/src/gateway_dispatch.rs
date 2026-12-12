use super::*;
use myrmeon_core::ids::InstrumentId;
use std::{collections::VecDeque, sync::Condvar};

#[derive(Default)]
struct State {
    pending: VecDeque<GatewayOrder>,
    instruments: BTreeSet<InstrumentId>,
    orders: BTreeSet<LogicalOrderId>,
    closed: bool,
}

/// One capacity across all keys. No sharding collisions and no unbounded
/// dispatcher backlog. A cancel uses the target instrument and logical id.
pub(super) struct Dispatch {
    state: Mutex<State>,
    ready: Condvar,
    capacity: usize,
}
pub(super) struct Active<'a>(&'a Dispatch, InstrumentId, LogicalOrderId);
impl Drop for Active<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap();
        state.instruments.remove(&self.1);
        state.orders.remove(&self.2);
        if std::thread::panicking() {
            state.closed = true;
            self.0.ready.notify_all();
        }
        self.0.ready.notify_one();
    }
}
impl Dispatch {
    pub(super) fn new(capacity: usize) -> Self {
        Self { state: Mutex::default(), ready: Condvar::new(), capacity }
    }
    pub(super) fn try_send(&self, item: GatewayOrder) -> std::result::Result<(), mpsc::TrySendError<GatewayOrder>> {
        let mut state = self.state.lock().unwrap();
        if state.closed { return Err(mpsc::TrySendError::Disconnected(item)); }
        if state.pending.len() >= self.capacity { return Err(mpsc::TrySendError::Full(item)); }
        state.pending.push_back(item);
        self.ready.notify_one();
        Ok(())
    }
    pub(super) fn next(&self) -> Option<(GatewayOrder, Active<'_>)> {
        let mut state = self.state.lock().unwrap();
        loop {
            if let Some(index) = state.pending.iter().position(|item| {
                !state.instruments.contains(&item.order.instrument)
                    && !state.orders.contains(&item.order.logical_order_id)
            }) {
                let item = state.pending.remove(index).unwrap();
                if state.closed && state.pending.is_empty() { self.ready.notify_all(); }
                let key = item.order.instrument.clone();
                let id = item.order.logical_order_id;
                state.instruments.insert(key.clone());
                state.orders.insert(id);
                return Some((item, Active(self, key, id)));
            }
            if state.closed && state.pending.is_empty() { return None; }
            state = self.ready.wait(state).unwrap();
        }
    }
    pub(super) fn close(&self) {
        self.state.lock().unwrap().closed = true;
        self.ready.notify_all();
    }
}
