//! Read-only replay of virtual order groups. Never connects to an account.
use super::{required, EconError, Json, Product, Result};
use myrmeon_core::{
    fixed::{Cash, Price, Qty},
    ids::{Digest, InstrumentId, Side, VenueId},
    strategy::{
        exit_orders::{Group, GroupEvent, GroupReplay, Leg, Link, Outcome},
        ExecutionScope, TruthValue,
    },
};

fn invalid(field: &str) -> EconError {
    EconError::InvalidInput(format!("invalid exit_group {field}"))
}
fn truth(d: &Json, k: &str) -> Result<TruthValue> {
    Ok(match required(d, k)? {
        Json::Bool(true) => TruthValue::True,
        Json::Bool(false) => TruthValue::False,
        Json::Null => TruthValue::Unknown,
        _ => return Err(invalid(k)),
    })
}

fn parse_event(d: &Json) -> Result<GroupEvent> {
    let fields = |names: &[&str]| d.config_fields("exit event", names);
    Ok(match d.str_field("type")? {
        "PARENT" => {
            fields(&["seq", "type", "cumulative"])?;
            GroupEvent::Parent {
                cumulative: Qty::parse(d.str_field("cumulative")?)?,
            }
        }
        "DECISION" => {
            fields(&[
                "seq",
                "type",
                "position",
                "available",
                "clear",
                "stop",
                "take",
                "limit",
            ])?;
            let position = Cash::parse(d.str_field("position")?)?.raw();
            if position.unsigned_abs() > u64::MAX as u128 {
                return Err(invalid("position"));
            }
            GroupEvent::Decision {
                position,
                available: Qty::parse(d.str_field("available")?)?,
                clear: d.bool_field("clear")?,
                stop: truth(d, "stop")?,
                take: truth(d, "take")?,
                limit: Price::parse(d.str_field("limit")?)?,
            }
        }
        "REPORT" => {
            fields(&["seq", "type", "attempt", "cumulative", "terminal"])?;
            GroupEvent::Report {
                attempt: d.int_field("attempt")?,
                cumulative: Qty::parse(d.str_field("cumulative")?)?,
                terminal: d.bool_field("terminal")?,
            }
        }
        _ => return Err(invalid("event type")),
    })
}

pub(super) fn evaluate(d: &Json) -> Result<Json> {
    d.config_fields(
        "exit_group",
        &[
            "action",
            "group_id",
            "venue",
            "instrument",
            "product",
            "close_side",
            "link",
            "cap",
            "snapshot",
            "snapshot_sha256",
            "events",
        ],
    )?;
    let id = d.str_field("group_id")?;
    if id.trim().is_empty() || id.len() > 256 {
        return Err(invalid("group_id"));
    }
    let identity = Digest::of(id.as_bytes());
    let scope = ExecutionScope {
        venue: VenueId::new(d.str_field("venue")?)?,
        instrument: InstrumentId::new(d.str_field("instrument")?)?,
        product: Product::parse(d.str_field("product")?)?,
    };
    let group = Group {
        close_side: Side::parse(d.str_field("close_side")?)?,
        cap: Qty::parse(d.str_field("cap")?)?,
        link: match d.str_field("link")? {
            "OTO_STOP" => Link::Oto(Leg::Stop),
            "OTO_TAKE" => Link::Oto(Leg::Take),
            "OCO" => Link::Oco,
            "OUO" => Link::Ouo,
            _ => return Err(invalid("link")),
        },
    };
    let mut replay = match (d.get("snapshot"), d.config_str("snapshot_sha256")?) {
        (None, None) => GroupReplay::new(identity, scope, group)?,
        (Some(s), Some(h)) => {
            GroupReplay::restore(identity, scope, group, s, Digest::parse_hex(h)?)?
        }
        _ => return Err(invalid("checkpoint pair")),
    };
    let events = required(d, "events")?
        .as_array()
        .ok_or_else(|| invalid("events"))?;
    if events.len() > 4096 {
        return Err(invalid("events length"));
    }
    let mut rows = Vec::new();
    let mut last = 0;
    for event in events {
        let seq = event.int_field("seq")?;
        if seq <= last {
            return Err(invalid("sequence order"));
        }
        last = seq;
        if let Some(out) = replay.apply(identity, seq, parse_event(event)?)? {
            let mut row = Json::object().set("seq", Json::int(seq));
            let status = match out {
                Outcome::Waiting => "WAITING",
                Outcome::Blocked => "BLOCKED",
                Outcome::Armed => "ARMED",
                Outcome::Exhausted => "EXHAUSTED",
                Outcome::Reduce(leg, action) => {
                    row = row
                        .set(
                            "leg",
                            Json::str(if leg == Leg::Stop { "STOP" } else { "TAKE" }),
                        )
                        .set("proposal", action.to_json());
                    "REDUCE"
                }
            };
            rows.push(row.set("status", Json::str(status)));
        }
    }
    let snap = replay.snapshot();
    Ok(Json::object()
        .set("schema", Json::str("myrmeon-exit-group-report/1"))
        .set("decisions", Json::array(rows))
        .set(
            "pending_attempt",
            replay.pending_attempt().map_or(Json::Null, Json::int),
        )
        .set("snapshot_sha256", Json::str(Digest::of_json(&snap).hex()))
        .set("snapshot", snap))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn example() -> Json {
        Json::parse(include_str!("../../../examples/exit-group.synthetic.json")).unwrap()
    }
    #[test]
    fn resume_pending_and_catch_up() {
        let doc = example();
        let events = doc.get("events").unwrap().as_array().unwrap();
        let partial =
            evaluate(&doc.clone().set("events", Json::array(events[..3].to_vec()))).unwrap();
        assert_eq!(partial.int_field("pending_attempt").unwrap(), 2);
        let all = evaluate(&doc).unwrap();
        let resume = doc
            .clone()
            .set("snapshot", partial.get("snapshot").unwrap().clone())
            .set(
                "snapshot_sha256",
                partial.get("snapshot_sha256").unwrap().clone(),
            );
        let report = evaluate(&resume).unwrap();
        assert_eq!(report.get("snapshot"), all.get("snapshot"));
        let rows = report.get("decisions").unwrap().as_array().unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].str_field("status").unwrap(), "BLOCKED");
        assert_eq!(rows[1].str_field("leg").unwrap(), "STOP");
        assert_eq!(
            rows[1].get("proposal").unwrap().str_field("qty").unwrap(),
            "6"
        );
        assert_eq!(rows[2].str_field("status").unwrap(), "EXHAUSTED");
        assert!(evaluate(&resume.clone().set("link", Json::str("OCO"))).is_err());
        assert!(evaluate(&resume.set("snapshot_sha256", Json::str("0".repeat(64)))).is_err());
    }
    #[test]
    fn fail_closed_on_unknown_inputs() {
        let doc = example();
        let events = doc.get("events").unwrap().as_array().unwrap();
        let mut list = events[..2].to_vec();
        list[1] = list[1].clone().set("stop", Json::Null);
        let data = evaluate(&doc.clone().set("events", Json::array(list.clone()))).unwrap();
        assert_eq!(data.get("pending_attempt"), Some(&Json::Null));
        list[1] = list[1].clone().set("stop", Json::str("false"));
        assert!(evaluate(&doc.clone().set("events", Json::array(list))).is_err());
        assert!(evaluate(&doc.clone().set("events", Json::array(events[1..].to_vec()))).is_err());
    }
}
