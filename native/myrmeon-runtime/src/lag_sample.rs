//! Opt-in local publication-to-worker age. Never an economic clock or a gate.
use myrmeon_core::json::Json;
use std::{io::Write, sync::mpsc, time::{Duration, Instant}};

pub(crate) struct Sampler {
    count: u64,
    dropped: u64,
    tx: mpsc::SyncSender<(u64, i64, u64)>,
}
impl Sampler {
    pub(crate) fn open() -> Option<Self> {
        let dir = std::env::var_os("MYRMEON_EXEC_SAMPLE_DIR").filter(|v| !v.is_empty())?;
        let path = std::path::Path::new(&dir).join(format!("worker-age-{}.csv", std::process::id()));
        let (tx, rx) = mpsc::sync_channel::<(u64, i64, u64)>(64);
        std::thread::Builder::new().name("age-summary".into()).spawn(move || {
            let Ok(mut out) = std::fs::OpenOptions::new().create_new(true).write(true).open(path) else { return };
            let _ = writeln!(out, "input_count,samples,mean_age_ns,max_age_ns,dropped");
            loop {
                let until = Instant::now() + Duration::from_secs(1);
                let (mut count, mut n, mut sum, mut peak, mut dropped) = (0, 0, 0i128, 0, 0);
                let closed = loop {
                    match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
                        Ok((i, age, lost)) => {
                            count = i; n += 1; sum += i128::from(age); peak = peak.max(age); dropped = lost;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break true,
                        Err(mpsc::RecvTimeoutError::Timeout) => break false,
                    }
                    if Instant::now() >= until { break false; }
                };
                if n > 0 && writeln!(out, "{count},{n},{},{peak},{dropped}", sum/n).is_err() { return; }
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
            if age < 0 || self.tx.try_send((self.count, age, self.dropped)).is_err() {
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
