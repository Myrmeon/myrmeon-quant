//! Public CLOB batched snapshots. Keep the raw receipt independent of the WS sequence.
use super::{
    book_sources::Policy,
    series::{Contract, Msg},
    *,
};
use crate::{jsonutil::now_ns, market_adapter::RawArchive, polymarket::feed::Feed};
use myrmeon_core::{ids::Digest, Price, Qty};
use std::{path::Path, sync::mpsc::SyncSender, thread};

fn check(row: &Value, condition: &str, tick: &str, minimum: &str, recv: i64) -> Result<()> {
    if row["market"] != condition
        || row["neg_risk"] != false
        || row["version"] != "v2"
        || Price::parse(row["tick_size"].as_str().ok_or("tick_size")?)? != Price::parse(tick)?
        || Qty::parse(row["min_order_size"].as_str().ok_or("min_order_size")?)?
            != Qty::parse(minimum)?
        || row.get("event_type").is_some_and(|s| s != "book")
        || row["timestamp"]
            .as_str()
            .and_then(|v| v.parse::<i64>().ok())
            .and_then(|n| n.checked_mul(1_000_000))
            .is_none_or(|n| n <= 0 || n > recv)
    {
        return Err("snapshot market terms or clock".into());
    }
    let mut best = [None, None];
    for (i, key) in ["bids", "asks"].iter().enumerate() {
        let mut seen = std::collections::BTreeSet::new();
        for v in row[*key].as_array().ok_or("missing side")? {
            let p = Price::parse(v["price"].as_str().ok_or("price")?)?;
            let q = Qty::parse(v["size"].as_str().ok_or("size")?)?;
            if !p.is_positive() || p >= Price::parse("1")? || !q.is_positive() || !seen.insert(p) {
                return Err("invalid snapshot level".into());
            }
        }
        best[i] = if i == 0 {
            seen.last().copied()
        } else {
            seen.first().copied()
        };
    }
    if matches!(best,[Some(b),Some(a)] if b>=a) {
        return Err("crossed snapshot".into());
    }
    Ok(())
}
fn terms(row: &Value) -> Result<(&str, &str)> {
    let t = row["tick_size"].as_str().ok_or("tick_size")?;
    let m = row["min_order_size"].as_str().ok_or("min_order_size")?;
    if !Price::parse(t)?.is_positive() || !Qty::parse(m)?.is_positive() {
        return Err("non-positive book terms".into());
    }
    Ok((t, m))
}
pub(super) fn matches_terms(c: &Contract, t: &str, m: &str) -> Result<bool> {
    Ok(Price::parse(t)? == Price::parse(&c.tick)? && Qty::parse(m)? == Qty::parse(&c.minimum)?)
}
fn validate<'a>(text: &'a Value, c: &Contract, recv: i64) -> Result<BTreeMap<String, &'a Value>> {
    let mut rows = BTreeMap::new();
    let (tick, min) = terms(&text[0])?;
    for row in text.as_array().ok_or("batch expected")? {
        check(row, &c.market.id, tick, min, recv)?;
        let id = row["asset_id"].as_str().ok_or("missing asset")?;
        if !c.assets.values().any(|x| x == id) || rows.insert(id.into(), row).is_some() {
            return Err("unexpected or duplicate token".into());
        }
    }
    if rows.len() != 2 {
        return Err("incomplete pair".into());
    }
    Ok(rows)
}
pub(super) fn spawn(
    c: Contract,
    labels: Vec<String>,
    path: &Path,
    compressed: bool,
    policy: Policy,
    end: i64,
    tx: SyncSender<Msg>,
) -> Result<thread::JoinHandle<()>> {
    let start = c.market.start_ns;
    let until = end.min(c.market.end_ns);
    let generation = now_ns();
    let suffix = if compressed { "jsonl.zst" } else { "jsonl" };
    let sink = RawArchive::spawn(
        path.join(format!("rest-{start}-{generation}.{suffix}")),
        128,
    )?;
    let mut feeds = vec![];
    for label in labels {
        let ins = c.market.bindings[&label]
            .split('/')
            .nth(2)
            .ok_or("instrument")?;
        let cfg = series::public_reader(&c.wire, ins, path, generation, until)?;
        feeds.push((c.assets[&label].clone(), Feed::new(&cfg, &sink)?));
    }
    let client = policy.client()?;
    let body =
        Value::Array(c.assets.values().map(|id| json!({"token_id":id})).collect()).to_string();
    Ok(thread::spawn(move || {
        let mut archive_failed = false;
        policy.poll(client,"https://clob.polymarket.com/books",Some(&body),until,|request,recv,text|{
        let result=(||->Result<Msg>{
          let text=text?;
          let record=Json::object().set("schema",Json::str("interval-rest-books/1"))
            .set("request_at_ns",Json::int(request)).set("received_at_ns",Json::int(recv))
            .set("wire_sha256",Json::str(Digest::of(text.as_bytes()).hex())).set("text",Json::str(&text));
          if sink.append(&record).is_err(){archive_failed=true;return Err("REST archive blocked".into())}
          let doc:Value=serde_json::from_str(&text)?;
          let rows=validate(&doc,&c,recv)?;
          let mut frame=Vec::new();
          for (id,f) in &mut feeds{
             let row=Json::parse(&rows[id].to_string())?;
             frame.push((f.rest_snapshot(&row,recv,now_ns())?,None));
          }
          let (tick,min)=terms(&doc[0])?;
 Ok(Msg::Snapshot(start,frame,tick.into(),min.into()))
        })();
        let msg=result.unwrap_or_else(|e|Msg::Note(json!({"type":"snapshot_error","at":recv,"start_ns":start,"reason":e.to_string()})));
        tx.send(msg).is_ok() && !archive_failed
    });
        drop(feeds);
        let r = sink.finish();
        emit(
            json!({"type":"archive","integrity":r.integrity,"source":"REST","start_ns":start,"frames":r.written,"missing":r.offered-r.written,"digest":r.content_sha256,"close_error":r.close_error}),
        );
        assert!(
            !archive_failed && r.complete(),
            "snapshot archive incomplete"
        );
    }))
}

#[test]
fn reject_crossed_outdated_or_misbound_images() {
    let mut row = json!({"market":"test","version":"v2","neg_risk":false,"tick_size":"0.01","min_order_size":"5","timestamp":"20","bids":[{"price":"0.4","size":"6"}],"asks":[{"price":"0.6","size":"7"}]});
    let valid = |r: &Value| check(r, "test", "0.01", "5", 21_000_000).is_ok();
    assert!(valid(&row));
    for (key, v) in [
        ("market", json!("other")),
        ("timestamp", json!("22")),
        ("tick_size", json!("0.001")),
        ("asks", Value::Null),
    ] {
        let mut bad = row.clone();
        bad[key] = v;
        assert!(!valid(&bad));
    }
    row["asks"][0]["price"] = json!("0.39");
    assert!(!valid(&row));
}
