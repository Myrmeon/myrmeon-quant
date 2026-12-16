use super::{required, EconError, Json, Result};
use myrmeon_core::{
    exit_schedule::{Algorithm, Decision, ExitSchedule, Leg, OrderState},
    fixed::{Bps, Cash, Qty},
};

fn invalid(field: &str) -> EconError {
    EconError::InvalidInput(format!("invalid exit_schedule {field}"))
}

fn position(doc: &Json, key: &str) -> Result<i128> {
    let n = Cash::parse(doc.str_field(key)?)?.raw();
    if n.unsigned_abs() > u64::MAX as u128 {
        return Err(invalid(key));
    }
    Ok(n)
}

fn leg(doc: &Json) -> Result<Leg<'_>> {
    doc.config_fields(
        "exit leg",
        &[
            "key",
            "initial",
            "current",
            "target",
            "free",
            "clip",
            "lot",
            "orders",
            "last_attempt_ns",
        ],
    )?;
    let initial = position(doc, "initial")?;
    let current = position(doc, "current")?;
    let target = position(doc, "target")?;
    let free = Qty::parse(doc.str_field("free")?)?;
    if (target != 0 && target.signum() != initial.signum())
        || (current != 0 && current.signum() != initial.signum())
        || initial.unsigned_abs() <= target.unsigned_abs()
        || current.unsigned_abs() < target.unsigned_abs()
        || u128::from(free.raw()) > current.unsigned_abs()
    {
        return Err(invalid("reduction target or position"));
    }
    let remaining = current - target;
    Ok(Leg {
        key: doc.str_field("key")?,
        initial: initial - target,
        current: remaining,
        free: free.min(Qty::from_raw(remaining.unsigned_abs() as u64)),
        clip: Qty::parse(doc.str_field("clip")?)?,
        lot: Qty::parse(doc.str_field("lot")?)?,
        orders: match doc.str_field("orders")? {
            "CLEAR" => OrderState::Clear,
            "WORKING" => OrderState::Working,
            "UNKNOWN" => OrderState::Unknown,
            _ => return Err(invalid("orders")),
        },
        last_attempt_ns: doc
            .config_integer_in("last_attempt_ns", 0, i64::MAX)?
            .map(|t| t as u64),
    })
}

pub(super) fn evaluate(doc: &Json) -> Result<Json> {
    evaluate_with_memory(doc, &mut PaperStream::default())
}

#[derive(Default, Clone)]
pub struct PaperStream {
    previous: Option<u64>,
    total: Cash,
    state: Vec<(i128, Qty, Option<u64>, SimulatedBook, Cash)>,
    plan: Option<Json>,
}

impl PaperStream {
    /// Each caller owns its stream. The plan is immutable, including initial positions.
    pub fn advance(&mut self, plan: &Json, frame: &Json) -> Result<Json> {
        let sim = required(plan, "simulation")?;
        if sim.get("frames").is_some() || self.plan.as_ref().is_some_and(|p| p != plan) {
            return Err(invalid("changed stream plan or embedded frames"));
        }
        let req = plan.clone().set("simulation", sim.clone().set("frames", Json::array(vec![frame.clone()])));
        let result = evaluate_with_memory(&req, self)?;
        if self.plan.is_none() {
            self.plan = Some(plan.clone());
        }
        Ok(result)
    }
}

fn evaluate_with_memory(doc: &Json, memory: &mut PaperStream) -> Result<Json> {
    doc.config_fields(
        "exit_schedule",
        &[
            "action",
            "algorithm",
            "start_ns",
            "deadline_ns",
            "interval_ns",
            "max_lead_bps",
            "now_ns",
            "legs",
            "simulation",
        ],
    )?;
    let algo = required(doc, "algorithm")?;
    let algorithm = match algo.str_field("kind")? {
        "TWAP" => {
            algo.config_fields("TWAP", &["kind", "slices"])?;
            Algorithm::Twap {
                slices: algo.uint_field("slices")?,
            }
        }
        "VWAP" => {
            algo.config_fields("VWAP", &["kind", "profile"])?;
            let weights = required(algo, "profile")?
                .as_array()
                .ok_or_else(|| invalid("profile"))?;
            if weights.len() > 65536 {
                return Err(invalid("profile"));
            }
            Algorithm::Vwap {
                profile: weights
                    .iter()
                    .map(|w| {
                        w.as_i64()
                            .and_then(|n| u32::try_from(n).ok())
                            .ok_or_else(|| invalid("weight"))
                    })
                    .collect::<Result<_>>()?,
            }
        }
        "ICEBERG" => {
            algo.config_fields("ICEBERG", &["kind"])?;
            Algorithm::Iceberg
        }
        _ => return Err(invalid("algorithm")),
    };
    let schedule = ExitSchedule {
        algorithm,
        start_ns: doc.uint_field("start_ns")?,
        deadline_ns: doc.uint_field("deadline_ns")?,
        interval_ns: doc.uint_field("interval_ns")?,
        max_lead: Bps::new(doc.int_field("max_lead_bps")?)?,
    };
    let items = required(doc, "legs")?
        .as_array()
        .ok_or_else(|| invalid("legs"))?;
    if items.len() > 256 {
        return Err(invalid("leg count"));
    }
    let legs = items.iter().map(leg).collect::<Result<Vec<_>>>()?;
    if let Some(sim) = doc.get("simulation") {
        return simulate(doc, schedule, legs, items, sim, memory);
    }
    let mut proposals = vec![];
    let (state, reason) = match schedule.decide(doc.uint_field("now_ns")?, &legs)? {
        Decision::Done => ("DONE", "TARGET_REACHED"),
        Decision::Expired => ("EXPIRED", "DEADLINE_REACHED"),
        Decision::Reconcile => (
            "RECONCILE",
            if legs.iter().any(|l| l.orders == OrderState::Unknown) {
                "UNKNOWN_ORDER"
            } else {
                "WORKING_ORDER"
            },
        ),
        Decision::Wait => ("WAIT", "NOT_DUE_OR_COOLDOWN"),
        Decision::Residual => ("RESIDUAL", "FREE_QUANTITY_LOT_OR_LEAD_LIMIT"),
        Decision::Reduce(reductions) => {
            for r in reductions {
                proposals.push(
                    Json::object()
                        .set("key", Json::str(r.key))
                        .set("side", Json::str(r.side.as_str()))
                        .set("quantity", Json::str(r.qty.to_string()))
                        .set("slot", Json::int(r.slot as i64))
                        .set("reduce_only", Json::Bool(true)),
                );
            }
            ("REDUCE", "SLICE_DUE")
        }
    };
    Ok(Json::object()
        .set("schema", Json::str("myrmeon-exit-schedule/1"))
        .set("status", Json::str(state))
        .set("reason", Json::str(reason))
        .set("proposals", Json::array(proposals)))
}

use myrmeon_core::{
    event::Level,
    fixed::Price,
    ids::Side,
    simulation::{FeeSchedule, SimulatedBook},
};

fn levels(book: &Json, key: &str, lot: Qty) -> Result<Vec<Level>> {
    required(book, key)?
        .as_array()
        .ok_or_else(|| invalid(key))?
        .iter()
        .map(|v| {
            v.config_fields("level", &["price", "qty"])?;
            let x = Level::from_json(v)?;
            if x.qty.raw() % lot.raw() != 0 {
                return Err(invalid("depth lot"));
            }
            Ok(x)
        })
        .collect()
}

struct Market<'a> {
    id: &'a str,
    limit: Price,
    fees: FeeSchedule,
    depth: SimulatedBook,
    target: i128,
    start: i128,
    paid: Cash,
}

fn simulate(
    doc: &Json,
    schedule: ExitSchedule,
    mut legs: Vec<Leg<'_>>,
    items: &[Json],
    sim: &Json,
    memory: &mut PaperStream,
) -> Result<Json> {
    if doc.get("now_ns").is_some() {
        return Err(invalid("now_ns belongs to each frame"));
    }
    sim.config_fields("simulation", &["quote", "markets", "frames"])?;
    let quote = sim.str_field("quote")?;
    let configs = required(sim, "markets")?
        .as_object()
        .ok_or_else(|| invalid("markets"))?;
    let frames = required(sim, "frames")?
        .as_array()
        .ok_or_else(|| invalid("frames"))?;
    if quote.trim().is_empty()
        || configs.len() != legs.len()
        || frames.is_empty()
        || frames.len() > 4096
        || frames.len() * legs.len() > 16384
    {
        return Err(invalid("quote, market or frame count"));
    }
    if let Algorithm::Vwap { profile } = &schedule.algorithm {
        if frames.len() * profile.len() > 4_000_000 {
            return Err(invalid("VWAP work limit"));
        }
    }
    let mut markets = vec![];
    let mut seen = std::collections::BTreeSet::new();
    for (l, item) in legs.iter().zip(items) {
        let m = configs.get(l.key).ok_or_else(|| invalid("market key"))?;
        m.config_fields(
            "market",
            &["market_id", "product", "limit", "taker_bps", "order_type"],
        )?;
        let id = m.str_field("market_id")?;
        let limit = Price::parse(m.str_field("limit")?)?;
        if id.trim().is_empty()
            || !seen.insert(id)
            || !limit.is_positive()
            || m.str_field("order_type")? != "LIMIT_IOC"
            || !matches!(
                (m.str_field("product")?, l.initial > 0),
                ("SPOT", true) | ("LINEAR_PERP", _)
            )
        {
            return Err(invalid(
                "distinct markets, long spot or linear perp LIMIT_IOC required",
            ));
        }
        markets.push(Market {
            id,
            limit,
            fees: FeeSchedule {
                taker_bps: Bps::new(m.int_field("taker_bps")?)?,
            },
            depth: SimulatedBook::default(),
            target: position(item, "target")?,
            start: l.current,
            paid: Cash::ZERO,
        });
    }
    for ((l,m),(current,free,last,depth,paid)) in legs.iter_mut().zip(&mut markets).zip(&memory.state) {
        l.current = *current;
        l.free = *free;
        l.last_attempt_ns = *last;
        m.depth = depth.clone();
        m.paid = *paid;
    }
    let mut previous = memory.previous;
    let mut total = memory.total;
    let mut events = vec![];
    let mut status = "INCOMPLETE";
    for frame in frames {
        frame.config_fields("frame", &["now_ns", "books"])?;
        let now = frame.uint_field::<u64>("now_ns")?;
        if previous.is_some_and(|t| now <= t) {
            return Err(invalid("frame order"));
        }
        previous = Some(now);
        let decision = schedule.decide(now, &legs)?;
        let books = required(frame, "books")?
            .as_object()
            .ok_or_else(|| invalid("books"))?;
        if books.len() != legs.len() {
            return Err(invalid("incomplete books"));
        }
        for (m, l) in markets.iter_mut().zip(&legs) {
            let b = books.get(m.id).ok_or_else(|| invalid("missing book"))?;
            b.config_fields("book", &["bids", "asks"])?;
            m.depth
                .observe(&levels(b, "bids", l.lot)?, &levels(b, "asks", l.lot)?)?;
        }
        let mut results = vec![];
        let state = match decision {
            Decision::Done => "DONE",
            Decision::Expired => "EXPIRED",
            Decision::Reconcile => "RECONCILE",
            Decision::Residual => "RESIDUAL",
            Decision::Wait => "WAIT",
            Decision::Reduce(slices) => {
                for r in slices {
                    let i = legs
                        .iter()
                        .position(|x| x.key == r.key)
                        .ok_or_else(|| invalid("unknown leg"))?;
                    let l = &mut legs[i];
                    let m = &mut markets[i];
                    let report = m.depth.execute_ioc(r.side, m.limit, r.qty, &m.fees)?;
                    let filled = report.filled_qty()?;
                    l.last_attempt_ns = Some(now);
                    l.current +=
                        i128::from(filled.raw()) * if r.side == Side::Buy { 1 } else { -1 };
                    l.free = l.free.checked_sub(filled)?;
                    let mut fills = vec![];
                    for f in report.fills {
                        total = total.checked_add(f.fee)?;
                        m.paid = m.paid.checked_add(f.fee)?;
                        fills.push(
                            Json::object()
                                .set("price", Json::str(f.price.to_string()))
                                .set("quantity", Json::str(f.qty.to_string()))
                                .set("fee", Json::str(f.fee.to_string())),
                        );
                    }
                    results.push(
                        Json::object()
                            .set("key", Json::str(l.key))
                            .set("side", Json::str(r.side.as_str()))
                            .set("requested", Json::str(r.qty.to_string()))
                            .set("filled", Json::str(filled.to_string()))
                            .set(
                                "cancelled",
                                Json::str(r.qty.checked_sub(filled)?.to_string()),
                            )
                            .set("fills", Json::array(fills)),
                    );
                }
                "REDUCE"
            }
        };
        status = match schedule.decide(now, &legs)? {
            Decision::Done => "DONE",
            Decision::Expired => "EXPIRED",
            Decision::Residual => "RESIDUAL",
            Decision::Reconcile => "RECONCILE",
            _ => "INCOMPLETE",
        };
        events.push(
            Json::object()
                .set("now_ns", Json::int(now as i64))
                .set("decision", Json::str(state))
                .set("orders", Json::array(results)),
        );
    }
    memory.previous = previous;
    memory.total = total;
    memory.state = legs.iter().zip(&markets).map(|(l,m)| (l.current, l.free, l.last_attempt_ns, m.depth.clone(), m.paid)).collect();
    let summary = legs
        .iter()
        .zip(markets)
        .map(|(l, m)| {
            let qty = |v| Json::str(Cash::from_raw(v).to_string());
            Json::object()
                .set("key", Json::str(l.key))
                .set("net_quantity", qty(l.current - m.start))
                .set("position", qty(l.current + m.target))
                .set("target", qty(m.target))
                .set("remaining", qty(l.current.abs()))
                .set("fees", Json::str(m.paid.to_string()))
        })
        .collect();
    Ok(Json::object()
        .set("schema", Json::str("myrmeon-exit-simulation/1"))
        .set("quote", Json::str(quote))
        .set("fees", Json::str(total.to_string()))
        .set("status", Json::str(status))
        .set("legs", Json::array(summary))
        .set("frames", Json::array(events)))
}

#[cfg(test)]
mod simulation_tests {
    use super::*;
    fn scenario() -> Json {
        let mut d = Json::parse(include_str!(
            "../../../examples/exit-schedule.synthetic.json"
        ))
        .unwrap();
        if let Json::Object(map) = &mut d {
            map.remove("now_ns");
        }
        let sim=Json::parse(r#"{"quote":"USD","markets":{
          "demo-a/spot":{"market_id":"a","product":"SPOT","order_type":"LIMIT_IOC","limit":"99","taker_bps":10},
          "demo-b/perp":{"market_id":"b","product":"LINEAR_PERP","order_type":"LIMIT_IOC","limit":"101","taker_bps":10}}}"#).unwrap();
        let books = Json::parse(
            r#"{"a":{"bids":[{"price":"100","qty":"1"},{"price":"99","qty":"1"}],"asks":[]},
              "b":{"bids":[],"asks":[{"price":"101","qty":"3"}]}}"#,
        )
        .unwrap();
        let frames = [1, 2]
            .into_iter()
            .map(|i| {
                Json::object()
                    .set("now_ns", Json::int(i * 1000000000))
                    .set("books", books.clone())
            })
            .collect();
        d.set("simulation", sim.set("frames", Json::array(frames)))
    }
    #[test]
    fn unchanged_books_never_replenish() {
        let res = evaluate(&scenario()).unwrap();
        assert_eq!(res.str_field("status").unwrap(), "INCOMPLETE");
        assert_eq!(res.str_field("fees").unwrap(), "0.502");
        let summary = res.get("legs").unwrap().as_array().unwrap();
        assert_eq!(summary[0].str_field("net_quantity").unwrap(), "-2");
        assert_eq!(summary[1].str_field("remaining").unwrap(), "9");
        let fs = res.get("frames").unwrap().as_array().unwrap();
        assert_eq!(
            fs[0].get("orders").unwrap().as_array().unwrap()[0]
                .get("fills")
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            fs[1].get("orders").unwrap().as_array().unwrap()[0]
                .str_field("filled")
                .unwrap(),
            "0"
        );
    }
    #[test]
    fn four_intervals_reach_signed_targets() {
        let mut input = scenario();
        if let Json::Object(root) = &mut input {
            let sim = root.get_mut("simulation").unwrap();
            let first = sim.get("frames").unwrap().as_array().unwrap()[0].canonical_string();
            let frames = (1..=4).map(|n| {
                Json::parse(&first.replace("1000000000", &(n*1000000000_i64).to_string())
                    .replace("\"qty\":\"1\"", "\"qty\":\"8\"")
                    .replace("\"qty\":\"3\"", "\"qty\":\"12\"")).unwrap()
            }).collect();
            *sim = sim.clone().set("frames", Json::array(frames));
        }
        let res = evaluate(&input).unwrap();
        assert_eq!(res.str_field("status").unwrap(), "DONE");
        assert_eq!(res.str_field("fees").unwrap(), "2.012");
        let summary = res.get("legs").unwrap().as_array().unwrap();
        assert_eq!(summary[0].str_field("position").unwrap(), "2");
        assert_eq!(summary[1].str_field("position").unwrap(), "-2");
    }
    #[test]
    fn invalid_frame_or_unsupported_venue_fails() {
        let s = scenario().canonical_string();
        for (from, to) in [
            ("LINEAR_PERP", "PREDICTION_CLAIM"),
            ("LIMIT_IOC", "FOK"),
            ("2000000000", "1000000000"),
            ("\"market_id\":\"b\"", "\"market_id\":\"a\""),
        ] {
            let input = Json::parse(&s.replace(from, to)).unwrap();
            assert!(evaluate(&input).is_err());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> Json {
        Json::parse(include_str!(
            "../../../examples/exit-schedule.synthetic.json"
        ))
        .unwrap()
    }
    #[test]
    fn coordinated_nonzero_target() {
        let doc = sample();
        for kind in [
            r#"{"kind":"TWAP","slices":4}"#,
            r#"{"kind":"ICEBERG"}"#,
            r#"{"kind":"VWAP","profile":[1,1,1,1]}"#,
        ] {
            let v = evaluate(&doc.clone().set("algorithm", Json::parse(kind).unwrap())).unwrap();
            let p = v.get("proposals").unwrap().as_array().unwrap();
            assert_eq!(p.len(), 2);
            assert_eq!(p[0].str_field("side").unwrap(), "SELL");
            assert_eq!(p[0].str_field("quantity").unwrap(), "2");
            assert_eq!(p[1].str_field("side").unwrap(), "BUY");
            assert_eq!(p[1].str_field("quantity").unwrap(), "3");
        }
    }
    #[test]
    fn stale_and_exposure_increases_block() {
        let doc = sample();
        let first = doc.get("legs").unwrap().as_array().unwrap()[0].clone();
        let one = |l| doc.clone().set("legs", Json::array(vec![l]));
        assert!(evaluate(&one(first.clone().set("target", Json::str("-1")))).is_err());
        assert!(evaluate(&one(first.clone().set("current", Json::str("11")))).is_err());
        let res = evaluate(&one(first.set("orders", Json::str("UNKNOWN")))).unwrap();
        assert_eq!(res.str_field("reason").unwrap(), "UNKNOWN_ORDER");
        assert!(res.get("proposals").unwrap().as_array().unwrap().is_empty());
    }
}
