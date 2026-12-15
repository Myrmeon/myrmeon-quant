//! JSONL replay and injected read-only shadow for a rolling interval policy.
#[cfg(feature = "interval")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use myrmeon_core::strategy::interval::rollover::{Calendar, Input, Rollover};
    use serde_json::Value;
    use std::io::{self, BufRead};

    let mode = std::env::args().nth(1).ok_or("expected replay or shadow")?;
    if mode != "replay" && mode != "shadow" {
        return Err("expected replay or shadow".into());
    }
    let mut lines = io::stdin().lock().lines();
    let calendar: Calendar = serde_json::from_str(&lines.next().ok_or("missing calendar")??)?;
    let mut engine = Rollover::compile(calendar)?;
    let out = |row: Value| println!("{row}");
    for line in lines {
        let row: Value = serde_json::from_str(&line?)?;
        if let Some(through) = row.get("through_ns") {
            let through = through.as_i64().ok_or("invalid through_ns")?;
            let now = if mode == "shadow" {
                Some(
                    row["now_ns"]
                        .as_i64()
                        .ok_or("shadow watermark requires now_ns")?,
                )
            } else {
                None
            };
            engine.advance(through, now, out)?;
        } else {
            let input: Input = serde_json::from_value(row)?;
            if mode == "shadow" {
                engine.ingest(input, out)?;
            } else {
                engine.push(input, out)?;
            }
        }
    }
    Ok(())
}

#[cfg(not(feature = "interval"))]
fn main() {
    eprintln!("interval_rollover requires --features interval");
    std::process::exit(2);
}
