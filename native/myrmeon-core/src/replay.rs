//! Deterministic replay scheduler with the frozen `myrmeon-replay-order/1` total order:
//! `(dispatch_ns, causal_microstep, phase_priority, source_rank, stable_ordinal, event_id)`.

use crate::error::{EconError, Result};
use crate::ids::Digest;
use crate::json::Json;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Phase {
    MarketState = 10,
    VenueMatch = 20,
    VenueAck = 30,
    CancelResult = 40,
    Settlement = 50,
    Observation = 60,
    Timer = 70,
}

impl Phase {
    pub fn priority(self) -> u8 {
        self as u8
    }

    pub fn parse(text: &str) -> Result<Phase> {
        Ok(match text {
            "MARKET_STATE" => Phase::MarketState,
            "VENUE_MATCH" => Phase::VenueMatch,
            "VENUE_ACK" => Phase::VenueAck,
            "CANCEL_RESULT" => Phase::CancelResult,
            "SETTLEMENT" => Phase::Settlement,
            "OBSERVATION" => Phase::Observation,
            "TIMER" => Phase::Timer,
            other => return Err(EconError::InvalidInput(format!("unknown phase {other}"))),
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Phase::MarketState => "MARKET_STATE",
            Phase::VenueMatch => "VENUE_MATCH",
            Phase::VenueAck => "VENUE_ACK",
            Phase::CancelResult => "CANCEL_RESULT",
            Phase::Settlement => "SETTLEMENT",
            Phase::Observation => "OBSERVATION",
            Phase::Timer => "TIMER",
        }
    }
}

/// Deterministic total order key. All components are reproducible values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OrderKey {
    pub dispatch_ns: i64,
    pub causal_microstep: u32,
    pub phase_priority: u8,
    pub source_rank: u16,
    pub stable_ordinal: u64,
    pub event_id: Digest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledEvent {
    pub key: OrderKey,
    pub kind: String,
    pub payload: Json,
    pub parent_refs: Vec<Digest>,
    pub occurred_at_ns: Option<i64>,
    pub available_at_ns: i64,
}

impl ScheduledEvent {
    pub fn new(
        kind: impl Into<String>,
        dispatch_ns: i64,
        phase: Phase,
        source_rank: u16,
        stable_ordinal: u64,
        event_id: Digest,
        payload: Json,
        occurred_at_ns: impl Into<Option<i64>>,
        available_at_ns: i64,
    ) -> ScheduledEvent {
        ScheduledEvent {
            key: OrderKey {
                dispatch_ns,
                causal_microstep: 0,
                phase_priority: phase.priority(),
                source_rank,
                stable_ordinal,
                event_id,
            },
            kind: kind.into(),
            payload,
            parent_refs: Vec::new(),
            occurred_at_ns: occurred_at_ns.into(),
            available_at_ns,
        }
    }

    /// Derive a child event that may not be ordered before its parent.
    pub fn child_of(
        parent: &ScheduledEvent,
        kind: impl Into<String>,
        phase: Phase,
        source_rank: u16,
        stable_ordinal: u64,
        event_id: Digest,
        payload: Json,
    ) -> ScheduledEvent {
        let same_timestamp = parent.key.dispatch_ns;
        let microstep = parent.key.causal_microstep + 1;
        let mut child = ScheduledEvent {
            key: OrderKey {
                dispatch_ns: same_timestamp,
                causal_microstep: microstep,
                phase_priority: phase.priority(),
                source_rank,
                stable_ordinal,
                event_id,
            },
            kind: kind.into(),
            payload,
            parent_refs: vec![parent.key.event_id],
            occurred_at_ns: parent.occurred_at_ns,
            available_at_ns: parent.available_at_ns,
        };
        child
    }

    /// A child scheduled at a strictly later timestamp keeps microstep 0.
    pub fn child_at(
        parent: &ScheduledEvent,
        dispatch_ns: i64,
        kind: impl Into<String>,
        phase: Phase,
        source_rank: u16,
        stable_ordinal: u64,
        event_id: Digest,
        payload: Json,
    ) -> Result<ScheduledEvent> {
        if dispatch_ns < parent.key.dispatch_ns {
            return Err(EconError::InvalidInput(
                "child event cannot precede its parent".into(),
            ));
        }
        let microstep = if dispatch_ns == parent.key.dispatch_ns {
            parent.key.causal_microstep + 1
        } else {
            0
        };
        Ok(ScheduledEvent {
            key: OrderKey {
                dispatch_ns,
                causal_microstep: microstep,
                phase_priority: phase.priority(),
                source_rank,
                stable_ordinal,
                event_id,
            },
            kind: kind.into(),
            payload,
            parent_refs: vec![parent.key.event_id],
            occurred_at_ns: parent.occurred_at_ns,
            available_at_ns: parent.available_at_ns,
        })
    }
}

impl PartialOrd for ScheduledEvent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ScheduledEvent {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reverse ordering: BinaryHeap is a max-heap and we pop the smallest key.
        other.key.cmp(&self.key)
    }
}

/// Bounded deterministic scheduler. One instance owns exactly one replay run.
pub struct ReplayScheduler {
    heap: BinaryHeap<ScheduledEvent>,
    seen: BTreeSet<Digest>,
    last_dispatched_ns: i64,
    max_events: usize,
    scheduled_total: u64,
    pending_roots: usize,
    horizon_ns: i64,
}

impl ReplayScheduler {
    pub fn new(start_ns: i64, horizon_ns: i64, max_events: usize) -> ReplayScheduler {
        ReplayScheduler {
            heap: BinaryHeap::new(),
            seen: BTreeSet::new(),
            last_dispatched_ns: start_ns,
            max_events,
            scheduled_total: 0,
            pending_roots: 0,
            horizon_ns,
        }
    }

    /// Reserve the original queue footprint of ordered market roots that a caller
    /// will supply incrementally. Child admission still sees the same queue capacity.
    pub fn reserve_ordered_roots(&mut self, count: usize) -> Result<()> {
        if self.scheduled_total != 0 || self.pending_roots != 0 {
            return Err(EconError::Conflict { what: "replay roots must be reserved before scheduling" });
        }
        if count > self.max_events {
            return Err(EconError::LimitExceeded {
                rule: "replay_queue_capacity", limit: self.max_events.to_string(),
                observed: self.max_events.saturating_add(1).to_string(),
            });
        }
        self.pending_roots = count;
        self.scheduled_total = count as u64;
        Ok(())
    }

    pub fn schedule_ordered_root(&mut self, event: ScheduledEvent) -> Result<()> {
        if self.pending_roots == 0 {
            return Err(EconError::Conflict { what: "replay root was not reserved" });
        }
        self.pending_roots -= 1;
        self.insert(event)
    }

    pub fn schedule(&mut self, event: ScheduledEvent) -> Result<()> {
        self.insert(event)?;
        self.scheduled_total += 1;
        Ok(())
    }

    fn insert(&mut self, event: ScheduledEvent) -> Result<()> {
        if event.key.dispatch_ns < self.last_dispatched_ns {
            return Err(EconError::InvalidInput(format!(
                "past insertion: {} < {}",
                event.key.dispatch_ns, self.last_dispatched_ns
            )));
        }
        if event.key.dispatch_ns > self.horizon_ns {
            return Err(EconError::InvalidInput("event beyond run horizon".into()));
        }
        if !self.seen.insert(event.key.event_id) {
            return Err(EconError::DuplicateConflict {
                key: format!("replay event {}", event.key.event_id.hex()),
            });
        }
        if self.len() >= self.max_events {
            return Err(EconError::LimitExceeded {
                rule: "replay_queue_capacity",
                limit: self.max_events.to_string(),
                observed: self.len().saturating_add(1).to_string(),
            });
        }
        self.heap.push(event);
        Ok(())
    }

    pub fn step(&mut self) -> Option<ScheduledEvent> {
        let event = self.heap.pop()?;
        self.last_dispatched_ns = event.key.dispatch_ns;
        Some(event)
    }

    pub fn peek(&self) -> Option<&ScheduledEvent> {
        self.heap.peek()
    }

    pub fn is_empty(&self) -> bool {
        self.heap.is_empty() && self.pending_roots == 0
    }

    pub fn len(&self) -> usize {
        self.heap.len() + self.pending_roots
    }

    pub fn scheduled_total(&self) -> u64 {
        self.scheduled_total
    }

    pub fn last_dispatched_ns(&self) -> i64 {
        self.last_dispatched_ns
    }

    /// Drain every queued event in total order, invoking `handler`.
    pub fn run<F>(&mut self, mut handler: F) -> Result<u64>
    where
        F: FnMut(&ScheduledEvent) -> Result<()>,
    {
        let mut count = 0;
        while let Some(event) = self.step() {
            handler(&event)?;
            count += 1;
        }
        Ok(count)
    }
}

/// Frozen source manifest for replay ordering (`source_rank` is stable, not enumerated).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplaySourceManifest {
    pub sources: Vec<(String, u16)>,
    pub schedule_digest: Digest,
}

impl ReplaySourceManifest {
    pub fn new(mut sources: Vec<(String, u16)>) -> ReplaySourceManifest {
        sources.sort_by_key(|(_, rank)| *rank);
        ReplaySourceManifest {
            sources,
            schedule_digest: Digest::ZERO,
        }
    }

    pub fn rank(&self, source: &str) -> Option<u16> {
        self.sources
            .iter()
            .find(|(id, _)| id == source)
            .map(|(_, rank)| *rank)
    }

    pub fn digest(&self) -> Digest {
        let json = Json::object().set(
            "sources",
            Json::array(
                self.sources
                    .iter()
                    .map(|(id, rank)| {
                        Json::object()
                            .set("id", Json::str(id.clone()))
                            .set("rank", Json::int(*rank as i64))
                    })
                    .collect(),
            ),
        );
        Digest::of_json(&json)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest(byte: u8) -> Digest {
        Digest::from_bytes([byte; 32])
    }

    fn root(ts: i64, phase: Phase, rank: u16, ordinal: u64, id: u8) -> ScheduledEvent {
        ScheduledEvent::new(
            "MARKET_APPLY",
            ts,
            phase,
            rank,
            ordinal,
            digest(id),
            Json::object().set("seq", Json::int(ordinal as i64)),
            ts,
            ts,
        )
    }

    #[test]
    fn total_order_is_lexicographic_by_frozen_key() {
        let mut scheduler = ReplayScheduler::new(0, 100, 64);
        // Same timestamp: phase before source rank, source rank before ordinal.
        scheduler.schedule(root(10, Phase::Observation, 1, 5, 1)).unwrap();
        scheduler.schedule(root(10, Phase::MarketState, 2, 9, 2)).unwrap();
        scheduler.schedule(root(10, Phase::Observation, 0, 7, 3)).unwrap();
        let mut order = Vec::new();
        while let Some(event) = scheduler.step() {
            order.push((event.key.phase_priority, event.key.source_rank, event.key.stable_ordinal));
        }
        assert_eq!(
            order,
            vec![(10, 2, 9), (60, 0, 7), (60, 1, 5)],
            "phase priority, source rank then ordinal"
        );
    }

    #[test]
    fn child_is_never_ordered_before_parent() {
        let parent = root(10, Phase::VenueMatch, 0, 0, 10);
        let child = ScheduledEvent::child_of(
            &parent,
            "VENUE_ACK",
            Phase::VenueAck,
            0,
            1,
            digest(11),
            Json::Null,
        );
        assert_eq!(child.key.dispatch_ns, parent.key.dispatch_ns);
        assert_eq!(child.key.causal_microstep, parent.key.causal_microstep + 1);
        assert_eq!(child.parent_refs, vec![parent.key.event_id]);
        let mut scheduler = ReplayScheduler::new(0, 100, 16);
        let parent_id = parent.key.event_id;
        scheduler.schedule(parent).unwrap();
        let child_id = child.key.event_id;
        scheduler.schedule(child).unwrap();
        let first = scheduler.step().unwrap();
        let second = scheduler.step().unwrap();
        assert_eq!(first.key.event_id, parent_id);
        assert_eq!(second.key.event_id, child_id);
    }

    #[test]
    fn past_and_duplicate_insertions_are_rejected() {
        let mut scheduler = ReplayScheduler::new(10, 100, 16);
        scheduler.schedule(root(10, Phase::MarketState, 0, 0, 1)).unwrap();
        scheduler.step();
        assert!(scheduler
            .schedule(root(9, Phase::MarketState, 0, 0, 2))
            .is_err());
        assert!(scheduler
            .schedule(root(10, Phase::MarketState, 0, 0, 1))
            .is_err());
        // Horizon is enforced.
        assert!(scheduler
            .schedule(root(101, Phase::MarketState, 0, 0, 3))
            .is_err());
    }

    #[test]
    fn repeated_runs_produce_identical_order() {
        let build = || {
            let mut scheduler = ReplayScheduler::new(0, 1000, 256);
            for i in 0..50u64 {
                scheduler
                    .schedule(root(
                        (i % 7) as i64 * 10,
                        if i % 2 == 0 {
                            Phase::Observation
                        } else {
                            Phase::MarketState
                        },
                        (i % 3) as u16,
                        i,
                        (i % 251) as u8,
                    ))
                    .unwrap();
            }
            let mut order = Vec::new();
            while let Some(event) = scheduler.step() {
                order.push(event.key.event_id.hex());
            }
            order
        };
        let first = build();
        for _ in 0..20 {
            assert_eq!(first, build());
        }
    }

    #[test]
    fn queue_capacity_fails_closed() {
        let mut scheduler = ReplayScheduler::new(0, 100, 2);
        scheduler.schedule(root(1, Phase::MarketState, 0, 0, 1)).unwrap();
        scheduler.schedule(root(2, Phase::MarketState, 0, 0, 2)).unwrap();
        assert!(scheduler
            .schedule(root(3, Phase::MarketState, 0, 0, 3))
            .is_err());
    }
}
