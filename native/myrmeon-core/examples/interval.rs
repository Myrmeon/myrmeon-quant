//! Explicit watermarks for read-only streams; sorted auto-clock for frozen replay.
use myrmeon_core::strategy::interval::{catalog, Engine, Event, Plan};
use serde_json::Value;
use std::io::{self, BufRead};
fn out(v: Value) {
    println!("{v}")
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mode = std::env::args()
        .nth(1)
        .ok_or("catalog|compile|replay|shadow|timer|signals")?;
    if mode == "catalog" {
        out(catalog());
        return Ok(());
    }
    let mut lines = io::BufReader::new(io::stdin()).lines();
    if mode == "quote" {
        for line in lines {
            out(myrmeon_core::strategy::interval::quote::quote(
                &serde_json::from_str(&line?)?,
            )?)
        }
        return Ok(());
    }
    let plan: Plan = serde_json::from_str(&lines.next().ok_or("plan")??)?;
    let end = plan.clock.end_ns;
    let mut engine = Engine::compile(plan)?;
    if mode == "compile" {
        out(engine.describe());
        return Ok(());
    }
    if mode == "timer" {
        if !engine.eligible_for_timer() || !engine.strict() {
            return Err("timer requires recorded sources and strict visibility".into());
        }
        return timer(engine, lines);
    }
    let compact = mode == "signals";
    if !matches!(mode.as_str(), "shadow" | "replay" | "signals") {
        return Err("bad mode".into());
    }
    for line in lines {
        let line = line?;
        let v: Value = serde_json::from_str(&line)?;
        if v.get("through_ns").is_some() {
            let now = if mode == "shadow" {
                Some(v["now_ns"].as_i64().ok_or("now_ns")?)
            } else {
                None
            };
            engine.advance(
                v["through_ns"].as_i64().ok_or("through_ns")?,
                now,
                compact,
                out,
            )?;
        } else {
            let e: Event = serde_json::from_value(v)?;
            if mode == "shadow" {
                engine.ingest(e)?
            } else {
                engine.push(e, compact, out)?
            }
        }
    }
    if mode != "shadow" && engine.next_ns().is_some() {
        engine.advance(end, None, compact, out)?
    }
    Ok(())
}

// This adapter owns the availability timestamp. A late stdin producer cannot backdate a tick.
fn timer(
    mut engine: Engine,
    lines: impl Iterator<Item = io::Result<String>> + Send + 'static,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::{
        sync::mpsc::{sync_channel, RecvTimeoutError},
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };
    let (tx, rx) = sync_channel(256);
    std::thread::spawn(move || {
        for line in lines {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let base = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos())?;
    let origin = Instant::now();
    let now = || base + origin.elapsed().as_nanos() as i64;
    let mut disconnected = false;
    while let Some(t) = engine.next_ns() {
        let before = now();
        if t <= before {
            engine.advance(before, Some(before), false, out)?;
            continue;
        }
        let wait = Duration::from_nanos((t - before) as u64);
        if disconnected {
            std::thread::sleep(wait);
            continue;
        }
        match rx.recv_timeout(wait) {
            Ok(line) => {
                let mut event: Event = serde_json::from_str(&line?)?;
                if event.available_at_ns.is_some() {
                    return Err("timer stamps available_at_ns at admission".into());
                }
                let at = now();
                engine.advance(at, Some(at), false, out)?;
                if engine.next_ns().is_none() {
                    break;
                }
                event.available_at_ns = Some(at);
                engine.ingest(event)?;
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => disconnected = true,
        }
    }
    Ok(())
}
