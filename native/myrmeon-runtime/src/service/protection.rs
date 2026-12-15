//! One bounded observer per configured lane. No posting, no polling on the writer.
use super::*;
pub(super) mod loss;
use crate::account_watch::{unavailable, Fence, Read, Snapshot};

const ACCOUNT: &str = "account-watch";
#[derive(Clone, Copy, PartialEq, Debug, Eq)]
struct Cut {
    epoch: u64,
    generation: u64,
    sequence: u64,
    #[cfg(feature="interval")]
    registered: usize,
    start: i64,
    wall: i64,
}
impl Cut {
    fn here(rt: &Runtime) -> Self {
        Self {
            epoch: rt.restore.epoch,
            generation: rt.core().auth_generation(),
            sequence: rt.core().evidence_sequence(),
            #[cfg(feature="interval")]
            registered: rt.core().rolling_proofs().len(),
            start: rt.authority.now().ticks_ns,
            wall: rt.authority.utc_now_ns(),
        }
    }
    fn matches(&self, end: Self, ttl: i64) -> bool {
        #[cfg(feature="interval")]
        if self.registered!=end.registered {return false}
        self.epoch == end.epoch
            && self.generation == end.generation
            && self.sequence == end.sequence
            && (0..ttl).contains(&end.start.saturating_sub(self.start))
            && (0..ttl).contains(&end.wall.saturating_sub(self.wall))
    }
}
struct Watch {
    tx: mpsc::SyncSender<(Cut,BTreeSet<String>)>,
    rx: mpsc::Receiver<(Cut, Result<Snapshot>)>,
    busy: bool,
    interval: i64,
    ttl: i64,
    next: i64,
    failures: u32,
    outcome: &'static str,
    verified: Option<Cut>,
    suspect: Option<(String, u64)>,
    coverage: Json,
    mark: Option<Cash>,
    public_mark_ns: Option<i64>,
}
impl Watch {
    fn spawn(read: Read, interval: i64, ttl: i64) -> Result<Self> {
        let (tx, input) = mpsc::sync_channel::<(Cut,BTreeSet<String>)>(1);
        let (out, rx) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("account-observer".into())
            .spawn(move || {
                while let Ok((cut, exclusions)) = input.recv() {
                    if out.send((cut, read(exclusions))).is_err() {
                        break;
                    }
                }
            })
            .map_err(|_| unavailable())?;
        Ok(Self {
            tx,
            rx,
            busy: false,
            interval,
            ttl,
            next: 0,
            failures: 0,
            outcome: "UNOBSERVED",
            verified: None,
            suspect: None,
            coverage: Json::Null,
            mark: None,
            public_mark_ns: None,
        })
    }
    fn retry(&mut self, now: i64, reason: &'static str) {
        self.outcome = reason;
        self.failures = self.failures.saturating_add(1);
        self.next = now.saturating_add(
            (self
                .interval
                .saturating_mul(1 << self.failures.saturating_sub(1).min(4)))
            .min(self.ttl / 2),
        );
    }
    fn poll(
        &mut self,
        rt: &Runtime,
        fence: &mut Fence,
        unbroadcast: Option<Digest>,
    ) -> Option<Json> {
        let now = Cut::here(rt);
        if self.busy {
            let (cut, result) = match self.rx.try_recv() {
                Ok(v) => v,
                Err(mpsc::TryRecvError::Empty) => return None,
                Err(_) => {
                    self.outcome = "OBSERVER_OFFLINE";
                    return None;
                }
            };
            self.busy = false;
            if !cut.matches(now, self.ttl) {
                self.retry(now.start, "CUT_CHANGED_OR_STALE");
                return None;
            }
            let Ok((diff, snapshot)) =
                result.and_then(|s| s.compare(rt.core(), unbroadcast).map(|d| (d, s)))
            else {
                self.retry(now.start, "INCOMPLETE_EVIDENCE");
                return None;
            };
            self.coverage = snapshot.summary();
            self.next = now.start.saturating_add(self.interval);
            self.failures = 0;
            if let Some(diff) = diff {
                let confirmed = self.suspect.as_ref() == Some(&(diff.clone(), cut.sequence));
                self.suspect = Some((diff.clone(), cut.sequence));
                self.outcome = if confirmed {
                    "CONFLICT"
                } else {
                    "VERIFYING_DIFFERENCE"
                };
                if confirmed && !fence.conflict {
                    fence.conflict = true;
                    return Some(
                        Json::object()
                            .set("latched", Json::Bool(true))
                            .set("difference", Json::str(diff))
                            .set("cut", Json::int(cut.sequence as i64))
                            .set("observed_ns", Json::int(cut.wall))
                            .set("coverage", self.coverage.clone()),
                    );
                }
            } else {
                self.verified = Some(cut);
                self.suspect = None;
                self.outcome = "MATCHED";
                self.mark = snapshot.mark;
                self.public_mark_ns = snapshot.public_mark_ns;
                fence.valid_until = Some(cut.start.saturating_add(self.ttl));
                fence.proof_generation = Some(cut.generation);
            }
        }
        if !self.busy && now.start >= self.next {
            #[cfg(feature="interval")]
            let exclusions=crate::account_watch::expired_flat(rt.core(),now.wall);
            #[cfg(not(feature="interval"))]
            let exclusions=BTreeSet::new();
            if self.tx.try_send((now,exclusions)).is_ok() {
                self.busy = true;
            } else {
                self.retry(now.start, "OBSERVER_UNAVAILABLE");
            }
        }
        None
    }
}
#[derive(Default)]
pub(super) struct Protection {
    pub(super) unbroadcast: Option<Digest>,
    limits: loss::Limits,
    fence: Fence,
    watch: Option<Watch>,
    blocked: bool,
    release: Option<u64>,
}
pub(super) fn watching(config: &ServiceConfig) -> Result<bool> {
    let Some(v) = &config.execution_risk else {
        return Ok(false);
    };
    v.config_fields(
        "execution_risk",
        &[
            "account_watch",
            "refresh_ms",
            "valid_ms",
            "statistics",
            "max_quote_age_ms",
            "policies",
        ],
    )?;
    Ok(v.config_bool("account_watch")?.unwrap_or(false))
}
pub(super) fn init(rt: &mut Runtime, read: Option<Read>) -> Result<()> {
    let mut p = Protection::default();
    if let Some(row) = rt.core().risk_record(ACCOUNT) {
        p.fence.conflict = row
            .get("value")
            .ok_or_else(unavailable)?
            .bool_field("latched")?;
    }
    if watching(&rt.config)? {
        let v = rt.config.execution_risk.as_ref().unwrap();
        let period = v
            .config_integer_in("refresh_ms", 5000, 300_000)?
            .unwrap_or(30_000);
        let ttl = v
            .config_integer_in("valid_ms", period * 2, 1_800_000)?
            .unwrap_or(period * 4);
        p.watch = Some(Watch::spawn(
            read.ok_or(EconError::Unsupported(
                "account watch requires native venue",
            ))?,
            period * 1_000_000,
            ttl * 1_000_000,
        )?);
        p.fence.valid_until = Some(0);
    }
    loss::init(rt, &mut p)?;
    if p.fence != Fence::default() {
        rt.gateway.set_risk_fence(p.fence.clone());
    }
    rt.protection = p;
    if rt.core().pending_event_count() > 0 {
        flush_core_events(rt);
    }
    Ok(())
}
#[cfg(all(feature="interval",feature="polymarket-native"))]
pub(super) fn registered_pair(rt:&mut Runtime){
    if let Some(w)=rt.protection.watch.as_mut(){
        w.verified=None;
        w.next=0;
        rt.protection.fence.valid_until=Some(0);
        rt.gateway.set_risk_fence(rt.protection.fence.clone());
    }
}
pub(super) fn tick(rt: &mut Runtime) {
    if rt.protection.watch.is_none() {
        return loss::maintain(rt, false);
    }
    let mut p = std::mem::take(&mut rt.protection);
    let old = p.fence.clone();
    if p.release
        .is_some_and(|seq| seq <= rt.journal.durable_prefix())
    {
        p.fence.conflict = false;
        p.release = None;
        // A temporary failure during the ACK window never grants a fresh lease.
        if p.watch.as_ref().is_none_or(|w| {
            w.outcome != "MATCHED" || !w.verified.is_some_and(|c| c.matches(Cut::here(rt), w.ttl))
        }) {
            p.fence.valid_until = Some(0);
        }
    }
    let change = p
        .watch
        .as_mut()
        .unwrap()
        .poll(rt, &mut p.fence, p.unbroadcast);
    let new_proof = old.valid_until != p.fence.valid_until;
    if p.fence != old {
        rt.gateway.set_risk_fence(p.fence.clone());
    }
    if let Some(after) = change {
        let mono = rt.authority.now();
        let logical = rt.visible_time(&mono, None);
        let seq = rt
            .core()
            .risk_record(ACCOUNT)
            .and_then(|v| v.uint_field("sequence").ok())
            .unwrap_or(0);
        if rt
            .core_mut()
            .change_risk(
                ACCOUNT,
                seq,
                "account-observer",
                "confirmed difference",
                None,
                after,
                &logical,
                &mono,
            )
            .is_err()
        {
            p.blocked = true;
        } else {
            flush_core_events(rt);
        }
    }
    rt.protection = p;
    loss::maintain(rt, new_proof);
}
impl Protection {
    pub(super) fn deny(
        &self,
        core: &EconomicCore,
        proposal: &DecisionProposal,
        mono: &MonoTime,
    ) -> bool {
        self.fence != Fence::default()
            && self.fence.proposal(
                core,
                &proposal.strategy_instance,
                &proposal.actions,
                mono.ticks_ns,
                proposal.auth_generation,
            )
    }
    #[cfg(feature="interval")]
    pub(super) fn restart_matched(&self, rt:&Runtime)->bool {
        !self.uncertain(rt) && self.release.is_none() && self.watch.as_ref().is_some_and(|w|
            w.outcome=="MATCHED" && w.verified.is_some_and(|cut|cut.matches(Cut::here(rt),w.ttl)))
    }
    #[cfg(feature="interval")]
    pub(super) fn refresh_after_restart(&mut self) {
        if let Some(w)=&mut self.watch { w.next=0; }
    }
    pub(super) fn uncertain(&self, rt: &Runtime) -> bool {
        self.blocked
            || self.watch.as_ref().is_some_and(|w| w.suspect.is_some())
            || self.fence.conflict
            || self
                .fence
                .stale(rt.core().auth_generation(), rt.authority.now().ticks_ns)
    }
    pub(super) fn status(&self, rt: &Runtime) -> Json {
        let now = rt.authority.now().ticks_ns;
        let valid =
            self.fence.valid_until.is_some() && !self.fence.stale(rt.core().auth_generation(), now);
        let watch = self
            .watch
            .as_ref()
            .map(|w| {
                Json::object()
                    .set("state", Json::str(w.outcome))
                    .set("coverage", w.coverage.clone())
                    .set(
                        "last_match_ns",
                        w.verified.map(|v| Json::int(v.wall)).unwrap_or(Json::Null),
                    )
                    .set(
                        "cut",
                        w.verified
                            .map(|v| Json::int(v.sequence as i64))
                            .unwrap_or(Json::Null),
                    )
                    .set("account", Json::str(&rt.config.account))
                    .set("epoch", Json::int(rt.restore.epoch as i64))
                    .set("trusted", Json::Bool(valid))
                    .set(
                        "remaining_ns",
                        Json::int(
                            self.fence
                                .valid_until
                                .unwrap_or(0)
                                .saturating_sub(now)
                                .max(0),
                        ),
                    )
            })
            .unwrap_or(Json::Null);
        Json::object()
            .set("account_watch", watch)
            .set("loss_limits", self.limits.view(rt))
            .set("conflict", Json::Bool(self.fence.conflict))
            .set("risk_event_error", Json::Bool(self.blocked))
            .set(
                "conflict_record",
                rt.core()
                    .risk_record(ACCOUNT)
                    .cloned()
                    .unwrap_or(Json::Null),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn observer_reads_are_bound_to_cut_and_time_and_failure_never_extends_expiry() {
        let start = Cut {
            epoch: 3,
            generation: 5,
            sequence: 8,
            #[cfg(feature="interval")]
            registered: 0,
            start: 10,
            wall: 12,
        };
        let end = Cut {
            start: 19,
            wall: 21,
            ..start
        };
        assert!(start.matches(end, 10));
        for stale in [
            #[cfg(feature="interval")]
            Cut { registered: 1, ..end },
            Cut { epoch: 4, ..end },
            Cut {
                generation: 6,
                ..end
            },
            Cut { sequence: 9, ..end },
            Cut { start: 20, ..end },
            Cut { wall: 11, ..end },
        ] {
            assert!(!start.matches(stale, 10));
        }
        let mut w = Watch::spawn(Box::new(|_| Err(unavailable())), 5, 30).unwrap();
        w.verified = Some(start);
        for i in 0..100 {
            w.retry(100 + i, "TIMEOUT");
            assert!(w.next <= 100 + i + 15);
        }
        assert_eq!(w.verified, Some(start));
    }
}
