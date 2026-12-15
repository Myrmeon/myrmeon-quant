//! Opt-in public snapshot acquisition. No private endpoints or order access.
use super::{Duration, Instant, Result, Value};
use crate::jsonutil::now_ns;
use std::thread;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Stream,
    Snapshot,
    Freshest,
}

#[derive(Clone, Copy)]
pub(super) struct Policy {
    pub mode: Mode,
    pub interval_ms: u64,
    pub timeout_ms: u64,
}
impl Policy {
    pub fn parse(spec: &Value, venue: &str) -> Result<Self> {
        let mut p = Self {
            mode: Mode::Stream,
            interval_ms: 0,
            timeout_ms: 0,
        };
        let Some(all) = spec.get("book_sources") else {
            return Ok(p);
        };
        if all
            .as_object()
            .ok_or("book_sources must be an object")?
            .keys()
            .any(|k| !matches!(k.as_str(), "polymarket" | "binance-spot" | "binance-usdm"))
        {
            return Err("unsupported book_sources venue".into());
        }
        let Some(row) = all.get(venue) else {
            return Ok(p);
        };
        if row
            .as_object()
            .ok_or("book_sources venue must be an object")?
            .keys()
            .any(|k| !matches!(k.as_str(), "mode" | "interval_ms" | "timeout_ms"))
        {
            return Err("unknown book_sources parameter".into());
        }
        p.mode = match row["mode"].as_str() {
            Some("stream_only") if row.as_object().unwrap().len() == 1 => return Ok(p),
            Some("snapshot_only") => Mode::Snapshot,
            Some("freshest") => Mode::Freshest,
            _ => return Err("book_sources mode or parameters".into()),
        };
        p.interval_ms = row["interval_ms"]
            .as_u64()
            .filter(|n| (250..=60000).contains(n))
            .ok_or("book_sources.interval_ms must be 250..60000")?;
        p.timeout_ms = row
            .get("timeout_ms")
            .map_or(Some(2500), Value::as_u64)
            .filter(|n| (100..=10000).contains(n))
            .ok_or("book_sources.timeout_ms must be 100..10000")?;
        Ok(p)
    }
    pub fn client(self) -> Result<ureq::Agent> {
        Ok(ureq::Agent::new_with_config(
            ureq::config::Config::builder()
                .proxy(crate::exchange_network::http_proxy()?)
                .http_status_as_error(false)
                .max_redirects(0)
                .timeout_global(Some(Duration::from_millis(self.timeout_ms)))
                .build(),
        ))
    }
    /// One outstanding request per subscription. Never catch up missed slots.
    pub fn poll(
        self,
        client: ureq::Agent,
        url: &str,
        body: Option<&str>,
        end: i64,
        mut consume: impl FnMut(i64, i64, std::result::Result<String, String>) -> bool,
    ) {
        let mut backoff = 0;
        while now_ns() < end {
            let start = Instant::now();
            let request = now_ns();
            let mut retry = 0;
            let value = (|| -> Result<String> {
                let mut response = match body {
                    Some(text) => client
                        .post(url)
                        .header("Content-Type", "application/json")
                        .send(text)?,
                    None => client.get(url).call()?,
                };
                let status = response.status().as_u16();
                if status != 200 {
                    let delay = response
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0)
                        .saturating_mul(1000);
                    retry = delay.max(match status {
                        418 => u64::MAX,
                        429 => 60000,
                        _ => 0,
                    });
                    return Err(format!("snapshot HTTP {status}").into());
                }
                Ok(response
                    .body_mut()
                    .with_config()
                    .limit(1 << 20)
                    .read_to_string()?)
            })();
            let received = now_ns();
            backoff = if value.is_ok() {
                0
            } else {
                (backoff * 2u64).clamp(1000, 60000)
            };
            if received >= end || !consume(request, received, value.map_err(|e| e.to_string())) {
                return;
            }
            let wait = Duration::from_millis(self.interval_ms)
                .saturating_sub(start.elapsed())
                .max(Duration::from_millis(retry.max(backoff)));
            if wait >= Duration::from_nanos(end.saturating_sub(now_ns()).max(0) as u64) {
                return;
            }
            thread::sleep(wait)
        }
    }
}

/// A clock high-water mark never authorizes a regression, even after a reconnect.
/// A gap retires only the affected stream. No delta ever patches a REST image.
#[derive(Default)]
pub(super) struct Cursor {
    pub sequence: u64,
    pub latest: Option<i64>,
    pub resync: bool,
    stream_stamp: Option<i64>,
    pub end: i64,
}
impl Cursor {
    pub fn accept(&mut self, stamp: i64, rest: bool, full: bool, valid: bool) -> bool {
        if !rest && self.resync && !full {
            return false;
        }
        if !rest {
            if !valid || self.stream_stamp.is_some_and(|x| stamp < x) {
                self.resync = true;
                return false;
            }
            self.stream_stamp = Some(stamp);
            self.resync = false;
        }
        if !valid
            || self
                .latest
                .is_some_and(|x| stamp < x || (rest && stamp == x))
        {
            return false;
        }
        self.latest = Some(stamp);
        self.sequence += 1;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn explicit_per_venue() {
        let p = json!({"book_sources":{"polymarket":{"mode":"freshest","interval_ms":400},"binance-spot":{"mode":"snapshot_only","interval_ms":1000}}});
        assert_eq!(
            Policy::parse(&p, "polymarket").unwrap().mode,
            Mode::Freshest
        );
        assert_eq!(
            Policy::parse(&p, "binance-spot").unwrap().mode,
            Mode::Snapshot
        );
        assert_eq!(
            Policy::parse(&p, "binance-usdm").unwrap().mode,
            Mode::Stream
        );
        for invalid in [
            json!({"unknown":{}}),
            json!({"polymarket":{"mode":"freshest","interval_ms":0}}),
            json!({"polymarket":{"mode":"stream_only","url":"unapproved"}}),
        ] {
            assert!(Policy::parse(&json!({"book_sources":invalid}), "polymarket").is_err())
        }
    }
    #[test]
    fn stream_only_regression_needs_a_fresh_snapshot() {
        let mut c = Cursor::default();
        assert!(c.accept(1000, false, true, true));
        assert!(!c.accept(990, false, true, true));
        assert!(c.resync);
        assert!(!c.accept(1001, false, false, true));
        assert_eq!((c.latest, c.sequence), (Some(1000), 1));
        assert!(c.accept(1002, false, true, true));
        assert!(!c.resync);
        assert_eq!(c.sequence, 2);
    }
    #[test]
    fn healthy_stream_may_catch_up_after_snapshot() {
        let mut c = Cursor::default();
        assert!(c.accept(100, false, true, true));
        assert!(c.accept(103, true, true, true));
        assert!(!c.accept(101, false, false, true));
        assert!(!c.resync);
        assert!(c.accept(104, false, false, true));
    }
    #[test]
    fn lagged_delta_never_repairs_a_gap() {
        let mut c = Cursor::default();
        assert!(c.accept(100, false, true, true));
        assert!(!c.accept(99, false, false, true));
        assert!(c.resync);
        assert!(c.accept(103, true, true, true));
        assert!(!c.accept(103, true, true, true));
        assert!(!c.accept(104, false, false, true));
        assert!(!c.accept(105, true, true, false));
        assert!(!c.accept(98, false, true, true));
        assert!(c.resync);
        assert!(c.accept(106, false, true, true));
        assert!(c.accept(107, false, false, true));
        assert_eq!(c.sequence, 4);
    }
}
