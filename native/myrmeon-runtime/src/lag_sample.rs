//! Opt-in local publication-to-worker age. Never an economic clock or a gate.
use myrmeon_core::json::Json;
use std::{io::Write, sync::mpsc, time::{Duration, Instant}};

pub(crate) struct Sampler {
    count: u64,
    dropped: u64,
    tx: mpsc::SyncSender<(u64, i64, u64, Option<i64>)>,
}
impl Sampler {
    pub(crate) fn open() -> Option<Self> {
        let dir = std::env::var_os("MYRMEON_EXEC_SAMPLE_DIR").filter(|v| !v.is_empty())?;
        let path = std::path::Path::new(&dir).join(format!("worker-age-{}.csv", std::process::id()));
        let (tx, rx) = mpsc::sync_channel::<(u64, i64, u64, Option<i64>)>(64);
        std::thread::Builder::new().name("age-summary".into()).spawn(move || {
            let Ok(mut out) = std::fs::OpenOptions::new().create_new(true).write(true).open(path) else { return };
            let _ = writeln!(out, "input_count,samples,mean_age_ns,max_age_ns,dropped,reader_samples,reader_max_ns");
            loop {
                let until = Instant::now() + Duration::from_secs(1);
                let (mut count, mut n, mut sum, mut peak, mut dropped) = (0, 0, 0i128, 0, 0);
                let (mut reader_n, mut reader_peak) = (0, 0);
                let closed = loop {
                    match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
                        Ok((i, age, lost, upstream)) => {
                            if let Some(elapsed) = upstream {
                                reader_n += 1;
                                reader_peak = reader_peak.max(elapsed);
                            }
                            count = i; n += 1; sum += i128::from(age); peak = peak.max(age); dropped = lost;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break true,
                        Err(mpsc::RecvTimeoutError::Timeout) => break false,
                    }
                    if Instant::now() >= until { break false; }
                };
                if n > 0 && writeln!(out, "{count},{n},{},{peak},{dropped},{reader_n},{reader_peak}", sum/n).is_err() { return; }
                if closed { return; }
            }
        }).ok()?;
        Some(Self { count: 0, dropped: 0, tx })
    }
    pub(crate) fn observe(&mut self, message: &Json) {
        self.count = self.count.wrapping_add(1);
        if self.count % 1024 != 1 { return; }
        if let Ok(sent) = message.int_field("published_utc_ns") {
            let age = crate::jsonutil::now_ns().saturating_sub(sent);
            // Exclude historical event clocks and clock reversals. Only the
            // process-local receive stamp is compared to local publication.
            let receipt = message.get("cut").and_then(|cut| cut.get("cut_ref"))
                .and_then(|cut| cut.int_field("received_at_ns").ok())
                .or_else(|| message.get("events")?.as_array()?.iter()
                    .filter_map(|e| e.int_field("received_at_ns").ok()).min());
            let upstream = receipt.and_then(|t| sent.checked_sub(t))
                .filter(|v| (0..86_400_000_000_000).contains(v));
            if age < 0 || self.tx.try_send((self.count, age, self.dropped, upstream)).is_err() {
                self.dropped += 1;
            }
        }
    }
}

#[test]
fn samples_are_sparse_and_a_full_channel_only_drops_telemetry() {
    let (tx, rx) = mpsc::sync_channel(1);
    let mut s = Sampler { count: 0, dropped: 0, tx };
    let frame = Json::object().set("published_utc_ns", Json::int(crate::jsonutil::now_ns()));
    for _ in 0..102_400 { s.observe(&frame); }
    assert_eq!(rx.try_recv().unwrap().0, 1);
    assert_eq!(s.dropped, 99);
}

/// Convert an authenticated local book receipt once, then carry the tighter
/// monotonic deadline through admission and every actual socket prefix.
pub(crate) fn book_deadline(origin_mono: i64, origin_wall: i64, now: i64,
    received: i64, budget: i64, prior: i64) -> Option<i64> {
    if received <= 0 || budget <= 0 { return None; }
    let stamp = i128::from(origin_mono) + i128::from(received) - i128::from(origin_wall);
    if stamp > i128::from(now) { return None; }
    let result = (stamp + i128::from(budget)).min(i128::from(prior));
    if result <= i128::from(now) { return None; }
    i64::try_from(result).ok()
}

#[test]
fn stale_or_future_books_never_extend_authority() {
    assert_eq!(book_deadline(10,1000,40,1005,25,90), None);
    assert_eq!(book_deadline(10,1000,40,1031,25,90), None);
    assert_eq!(book_deadline(10,1000,40,1025,25,90), Some(60));
    assert_eq!(book_deadline(10,1000,40,1025,25,50), Some(50));
}
