#![cfg(feature = "interval")]
use myrmeon_core::strategy::interval::*;
use serde_json::{json, Value};
const S: i64 = 1_000_000_000;
fn dual() -> Plan {
    serde_json::from_str(include_str!("../../../examples/interval/dual.json")).unwrap()
}
fn demo() -> Vec<Event> {
    include_str!("../../../examples/interval/demo.jsonl")
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}
fn ev(seq: u64, x: i64, y: i64, p: &str) -> Event {
    Event {
        source: "x".into(),
        seq,
        id: seq.to_string(),
        occurred_at_ns: x,
        received_at_ns: y,
        available_at_ns: Some(y),
        value: Some(p.into()),
        fault: None,
    }
}
fn test_plan(start: i64, nodes: Value) -> Plan {
    let mut p = dual();
    p.clock.start_ns = start;
    p.clock.end_ns = start + 3 * S;
    p.clock.period_ns = S;
    p.sources.get_mut("x").unwrap().max_age_ns = 20 * S;
    p.nodes = serde_json::from_value(nodes).unwrap();
    p.outputs = p.nodes.iter().map(|n| n.id.clone()).collect();
    p.actions.clear();
    p
}
fn run(p: Plan, events: Vec<Event>) -> Vec<Value> {
    let end = p.clock.end_ns;
    let mut e = Engine::compile(p).unwrap();
    let mut ticks = vec![];
    for x in events {
        e.push(x, false, |v| ticks.push(v)).unwrap()
    }
    e.advance(end, None, false, |v| ticks.push(v)).unwrap();
    ticks
}
#[test]
fn t01_correction_visibility_and_closed() {
    let mut p = test_plan(
        3 * S,
        json!([{"id":"a","op":"asof","input":"x","anchor":"start","lag_ns":500000000,"bound":"lt"}]),
    );
    let events = vec![ev(1, S, S, "100"), ev(2, 2 * S, 4 * S, "110")];
    let ticks = run(p.clone(), events.clone());
    assert_eq!(
        ticks
            .iter()
            .map(|x| x["outputs"]["a"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["100", "100", "110"]
    );
    p.clock.visibility = "le".into();
    assert_eq!(run(p, events)[1]["outputs"]["a"], "110");
}
#[test]
fn t02_predecessor_integral() {
    let p = test_plan(
        11 * S,
        json!([
 {"id":"i","op":"integral","input":"x","width_ns":10000000000i64,"lag_ns":1000000000},
 {"id":"m","op":"twap","input":"x","width_ns":10000000000i64,"lag_ns":1000000000},
 {"id":"l","op":"asof","input":"x","bound":"lt","lag_ns":1000000000},
 {"id":"r","op":"asof","input":"x","bound":"le","lag_ns":1000000000}]),
    );
    let mut xs = vec![
        ev(1, 0, 0, "100"),
        ev(2, 2 * S, 2 * S, "104"),
        ev(3, 7 * S, 7 * S, "102"),
        ev(4, 10 * S, 10 * S, "999"),
    ];
    assert_eq!(
        run(p.clone(), xs.clone())[0]["outputs"],
        json!({"i":"1026","m":"102.6","l":"102","r":"999"})
    );
    xs.remove(0);
    assert_eq!(run(p, xs)[0]["outputs"]["i"]["error"], "WARMUP");
}
#[test]
fn t03_t05_t13_grid_and_quiet_session() {
    let ticks = run(dual(), demo());
    assert_eq!(ticks.len(), 10);
    for v in &ticks {
        assert_eq!(v["outputs"]["ms"], "9.66666666");
        assert_eq!(v["outputs"]["sum2"], "29");
    }
    assert_eq!(ticks[0]["actions"][0]["reason"], "CONFIRMING");
    assert_eq!(ticks[1]["actions"][0]["reason"], "SHADOW_ONLY");
    assert_eq!(ticks[3]["outputs"]["y"]["error"], "STALE");
    assert_eq!(ticks[3]["actions"][0]["after"], 0);
    let mut p = dual();
    let n = p.nodes.iter_mut().find(|n| n.op == "resample").unwrap();
    n.exact = true;
    n.bound = "le".into();
    assert!(run(p, demo())[0]["outputs"]["ms"].is_object());
    let mut more = demo();
    more.push(ev(9, 4800000000, 4800000000, "120"));
    assert_eq!(run(dual(), more)[..9], ticks[..9]);
}
#[test]
fn t04_checked_math_and_unknown() {
    let p = test_plan(
        0,
        json!([
 {"id":"z","op":"const","value":"0","unit":"1"},{"id":"s","op":"const","value":"0.01","unit":"1"},
 {"id":"a","op":"const","value":"0.537","unit":"1"},{"id":"b","op":"sub","args":["z","a"]},
 {"id":"f","op":"floor","args":["a","s"]},{"id":"nf","op":"floor","args":["b","s"]},{"id":"c","op":"ceil","args":["a","s"]},
 {"id":"e","op":"exp","args":["z"]},{"id":"l","op":"ln","args":["e"]},{"id":"h","op":"asinh","args":["z"]},
 {"id":"v","op":"sigmoid","args":["z"]},{"id":"d","op":"sqrt","args":["b"]},{"id":"ok","op":"lt","args":["z","a"]},
 {"id":"bad","op":"not","args":["unknown"]},{"id":"unknown","op":"gt","args":["d","a"]},
 {"id":"sel","op":"if","args":["ok","a","d"]},{"id":"four","op":"const","value":"4","unit":"1"},
 {"id":"root","op":"sqrt","args":["four"]},{"id":"large","op":"div","args":["four","s"]},{"id":"overflow","op":"exp","args":["large"]}]),
    );
    let mut p = p;
    p.nodes.swap(13, 14);
    let v = &run(p, vec![])[0]["outputs"];
    for (k, x) in [
        ("f", "0.53"),
        ("nf", "-0.54"),
        ("c", "0.54"),
        ("e", "1"),
        ("l", "0"),
        ("v", "0.5"),
        ("h", "0"),
        ("root", "2"),
        ("sel", "0.537"),
    ] {
        assert_eq!(v[k], x)
    }
    assert_eq!(v["bad"]["error"], "DOMAIN");
    assert_eq!(v["overflow"]["error"], "OVERFLOW");
}
#[test]
fn t06_t09_t13_injection_gap_miss_restart() {
    let expected = run(dual(), demo());
    let mut e = Engine::compile(dual()).unwrap();
    for x in demo() {
        e.ingest(x.clone()).unwrap();
        e.ingest(x).unwrap()
    }
    let mut ticks = vec![];
    for i in 0..10 {
        let t = 4 * S + i * S / 10;
        e.advance(t, Some(t), false, |x| ticks.push(x)).unwrap();
        let cp = e.checkpoint();
        assert!(Engine::resume(dual(), cp.clone(), "wrong").is_err());
        e = Engine::resume(
            dual(),
            cp,
            ticks.last().unwrap()["prefix"].as_str().unwrap(),
        )
        .unwrap();
    }
    assert_eq!(ticks, expected);
    let mut xs = demo();
    xs[4].fault = Some(Fault::Gap);
    assert_eq!(run(dual(), xs)[1]["outputs"]["y"]["error"], "GAP");
    let mut e = Engine::compile(dual()).unwrap();
    for x in demo() {
        e.ingest(x).unwrap()
    }
    e.advance(4 * S, Some(42 * S / 10), false, |v| {
        assert_eq!(v["actions"][0]["reason"], "MISSED")
    })
    .unwrap();
    e.advance(41 * S / 10, Some(42 * S / 10), false, |v| {
        assert_eq!(v["actions"][0]["after"], 1)
    })
    .unwrap();
}
#[test]
fn t15_plan_checks() {
    Engine::compile(dual()).unwrap();
    for i in 0..7 {
        let mut p = dual();
        match i {
            0 => p.schema.push('9'),
            1 => p.nodes[0].input.clear(),
            2 => p.sources.get_mut("x").unwrap().unit = "EUR".into(),
            3 => p.nodes[2].args[0] = p.nodes[2].id.clone(),
            4 => {
                p.nodes
                    .iter_mut()
                    .find(|n| n.value == "0.01")
                    .unwrap()
                    .value = "0".into()
            }
            5 => p.actions[0].target = "x".into(),
            _ => p.nodes[0].lag_ns = 500 * S,
        }
        assert!(Engine::compile(p).is_err(), "case {i}")
    }
}
#[test]
fn t07_t08_native_quote_semantics() {
    use quote::{quote, Buy};
    let mut b:Buy=serde_json::from_value(json!({"intent_id":"demo","decision_ns":1,"arrival_ns":4,"book_ns":3,"max_age_ns":1,"tick":"0.01","impact":"0","cash":"50","fee_model":"prediction-taker/1","fee_bps":0,"limit":"0.50","minimum":"1","tif":"FAK","shares":"10","asks":[["0.40","20"]]})).unwrap();
    assert_eq!(quote(&b).unwrap()["spent"], "4");
    b.total_pusd = Some("5".into());
    assert!(quote(&b).is_err());
    b.shares = None;
    assert_eq!(quote(&b).unwrap()["qty"], "12.5");
    b.minimum = "5".into();
    b.asks[0].1 = "2".into();
    assert_eq!(quote(&b).unwrap()["qty"], "2"); // FAK can fill below submission minimum.
    b.limit = "0.70".into();
    let rounded = quote(&b).unwrap();
    assert_eq!(rounded["max_principal"], "4.99996");
    assert_eq!(rounded["grid_dust"], "0.00004");
    assert_eq!(rounded["fee_reserve"], "0");
    b.minimum = "8".into();
    assert_eq!(quote(&b).unwrap()["state"], "MINIMUM");
    b.limit = "0.50".into();
    b.minimum = "1".into();
    b.total_pusd = None;
    b.shares = Some("10".into());
    b.asks[0].1 = "6".into();
    let v = quote(&b).unwrap();
    assert_eq!(v["qty"], "6");
    assert_eq!(v["remaining_shares"], "4");
    b.tif = "FOK".into();
    assert_eq!(quote(&b).unwrap()["qty"], "0");
    b.asks.push(("0.49".into(), "4".into()));
    b.fee_bps = 500;
    b.impact = "0.01".into();
    let v = quote(&b).unwrap();
    assert_eq!(v["principal"], "4.46");
    assert_eq!(v["fee"], "0.12257");
    assert_eq!(v["cash_after"], "45.41743");
    b.impact = "0.02".into();
    assert_eq!(quote(&b).unwrap()["spent"], "0");
    b.book_ns = 4;
    assert!(quote(&b).is_err())
}

#[test]
fn t06_capacity_fault_recovery_and_source_provenance() {
    let mut p = dual();
    p.sources.get_mut("x").unwrap().capacity = 2;
    let ticks = run(p, demo());
    assert_eq!(ticks[1]["outputs"]["x"]["error"], "CAPACITY");
    assert!(ticks[1]["actions"][0]["intent_id"].is_null());
    let mut p = dual();
    p.sources.get_mut("y").unwrap().synthetic_delay_ns = Some(1);
    let mut e = Engine::compile(p).unwrap();
    assert!(e.ingest(demo()[4].clone()).is_err());
    let mut x = demo();
    x[4].fault = Some(Fault::Gap);
    let mut y = x[4].clone();
    y.seq += 1;
    y.id = "restored".into();
    y.fault = None;
    y.received_at_ns = 4050000000;
    y.occurred_at_ns = y.received_at_ns;
    y.available_at_ns = Some(y.received_at_ns);
    x.push(y);
    let r = run(dual(), x);
    assert_eq!(r[1]["actions"][0]["reason"], "CONFIRMING");
    assert_eq!(r[2]["actions"][0]["reason"], "SHADOW_ONLY");
    assert_eq!(r[2]["observations"]["y"]["point"]["id"], "restored");
}
#[test]
fn t09_restore_binds_plan_and_checkpoint_bytes() {
    let mut e = Engine::compile(dual()).unwrap();
    for x in demo() {
        e.ingest(x).unwrap()
    }
    e.advance(4100000000, None, false, |_| {}).unwrap();
    let mut p = dual();
    p.clock.visibility = "le".into();
    assert!(Engine::resume(p, e.checkpoint(), e.input_digest()).is_err());
    let mut cp = e.checkpoint();
    cp["state"] = json!("corrupt");
    assert!(Engine::resume(dual(), cp, e.input_digest()).is_err())
}
#[test]
#[ignore = "accelerated release timing only"]
fn accelerated_hour() { benchmark_grid(false) }
#[test]
#[ignore="accelerated release timing only"]
fn adaptive_hour() { benchmark_grid(true) }
fn benchmark_grid(adaptive:bool) {
    use std::time::Instant;
    let mut p = dual();
    p.clock.start_ns = 100 * S;
    p.clock.end_ns = 3700 * S;
    let mut z = p.sources["x"].clone();
    z.binding = "third/source".into();
    p.sources.insert("z".into(), z);
    for s in p.sources.values_mut() {
        s.retention_ns = 75 * S;
        s.capacity = 2048
    }
    for n in &mut p.nodes {
        if n.op.starts_with("rolling_") {
            n.count = 60
        }
    }
    p.nodes.push(Node {
        id: "third".into(),
        op: "asof".into(),
        input: "z".into(),
        bound: "lt".into(),
        ..Default::default()
    });
    p.outputs.push("third".into());
    if adaptive {
        for node in [
            json!({"id":"period","op":"const","unit":"1","value":"60"}),
            json!({"id":"vema","op":"adaptive_ema","args":["grid","period"],"count":60}),
            json!({"id":"vmean","op":"adaptive_mean","args":["grid","period"],"count":60})
        ] {p.nodes.push(serde_json::from_value(node).unwrap());}
        p.outputs.extend(["vema".to_owned(),"vmean".to_owned()]);
    }
    let mut e = Engine::compile(p).unwrap();
    let start = Instant::now();
    let mut costs = vec![];
    let mut pauses = vec![];
    let mut count = 0;
    let mut inputs = 0;
    for i in 0..36700i64 {
        let t = 30 * S + i * S / 10;
        for source in ["x", "y", "z"] {
            let at = t - S / 20;
            let mut x = ev(i as u64, at, at, if source == "y" { "99" } else { "102" });
            x.source = source.into();
            e.ingest(x).unwrap();
            inputs += 1;
        }
        let begin = Instant::now();
        e.advance(t, Some(t), false, |x| {
            assert_eq!(x["missed"], false);
            count += 1
        })
        .unwrap();
        if i >= 700 {
            costs.push(begin.elapsed().as_nanos())
        }
        if i % 3600 == 3599 {
            let a = Instant::now();
            std::hint::black_box(e.checkpoint());
            pauses.push(a.elapsed().as_micros())
        }
    }
    assert_eq!(count, 36000);
    costs.sort_unstable();
    println!("ticks={count},inputs={inputs},wall_ms={},p50_ns={},p95_ns={},p99_ns={},max_ns={},checkpoint_us={pauses:?}",start.elapsed().as_millis(),costs[17999],costs[34199],costs[35639],costs[35999]);
}

#[test]
fn t13_fixture_replay_and_injected_shadow_agree() {
    let mut p = dual();
    let mut second = p.actions[0].clone();
    second.group = "independent".into();
    p.actions.push(second);
    let events = demo();
    let mut replay = Engine::compile(p.clone()).unwrap();
    let mut r = vec![];
    for e in events.clone() {
        replay.push(e, true, |v| r.push(v)).unwrap()
    }
    replay.advance(5 * S, None, true, |v| r.push(v)).unwrap();
    let mut shadow = Engine::compile(p).unwrap();
    let mut a = vec![];
    let mut input = events.into_iter().peekable();
    while let Some(t) = shadow.next_ns() {
        while input
            .peek()
            .is_some_and(|v| v.available_at_ns.unwrap_or(v.received_at_ns) < t)
        {
            shadow.ingest(input.next().unwrap()).unwrap();
        }
        shadow.advance(t, Some(t), true, |v| a.push(v)).unwrap();
    }
    assert_eq!(r, a);
    assert_eq!(r.len(), 1);
    assert_eq!(r[0]["t"], 4100000000i64);
    assert_eq!(r[0]["actions"].as_array().unwrap().len(), 2);
    assert_eq!(r[0]["actions"][0]["limit"], "105");
}

#[test]
fn first_match_across_rules_respects_ties_conflicts_and_attempts() {
    let mut p = dual();
    p.sources.get_mut("y").unwrap().max_age_ns = 2 * S;
    p.sources.get_mut("x").unwrap().max_age_ns = 2 * S;
    p.actions[0].group = "secondary".into();
    let mut c = p.actions[0].clone();
    c.group = "primary".into();
    p.actions.push(c);
    p.first_match = vec!["primary".into(), "secondary".into()];
    let fired = |p| {
        run(p, demo())
            .iter()
            .flat_map(|t| t["actions"].as_array().unwrap())
            .filter(|a| a["intent_id"].is_string())
            .map(|a| a["rule"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(fired(p.clone()), ["primary"]);
    p.actions[0].confirm = 1;
    assert_eq!(fired(p.clone()), ["secondary"]);
    p.actions[0].confirm = 2;
    p.sources.get_mut("x").unwrap().role = "target".into();
    p.actions[0].target = "x".into();
    assert!(fired(p.clone()).is_empty());
    assert_eq!(
        run(p.clone(), demo())[1]["actions"][0]["reason"],
        "CONFLICT"
    );
    p.first_match[1] = "primary".into();
    assert!(Engine::compile(p).is_err());
}

#[test]
fn freshness_scenarios_share_features_not_attempts() {
    let mut p = dual();
    let policy = |age, skew| {
        serde_json::from_value::<Freshness>(
            json!({"max_event_age_ns":{"y":age},"skew":[{"left":"x","right":"y","max_ns":skew}]}),
        )
        .unwrap()
    };
    p.freshness_variants
        .insert("boundary".into(), policy(150000000, 450000000));
    p.freshness_variants
        .insert("age".into(), policy(149999999, 450000000));
    p.freshness_variants
        .insert("skew".into(), policy(150000000, 449999999));
    let rows = run(p.clone(), demo());
    let tick = &rows[1];
    assert!(tick["actions"][0]["intent_id"].is_string());
    let variants = &tick["comparisons"];
    assert!(variants["boundary"][0]["intent_id"].is_string());
    assert_ne!(
        variants["boundary"][0]["intent_id"],
        tick["actions"][0]["intent_id"]
    );
    assert_eq!(variants["age"][0]["reason"], "EVENT_AGE");
    assert_eq!(variants["skew"][0]["reason"], "SOURCE_SKEW");
    let mut engine = Engine::compile(p.clone()).unwrap();
    for e in demo() {
        engine.push(e, false, |_| {}).unwrap();
    }
    engine.advance(4 * S, None, false, |_| {}).unwrap();
    let mut recovered =
        Engine::resume(p.clone(), engine.checkpoint(), engine.input_digest()).unwrap();
    let mut next = vec![];
    recovered
        .advance(4 * S + S / 10, None, false, |r| next.push(r))
        .unwrap();
    assert_eq!(next[0], *tick);
    p.freshness = Some(policy(100000000, 450000000));
    assert_eq!(
        run(p.clone(), demo())[1]["comparisons"]["boundary"][0]["reason"],
        "EVENT_AGE"
    );
    p.freshness = Some(policy(-1, 0));
    assert!(Engine::compile(p).is_err());
}

#[test]
fn aggregate_inputs_exclude_missing_and_check_units() {
    let mut p = test_plan(
        3 * S,
        json!([
        {"id":"a","op":"asof","input":"x","bound":"lt"},
        {"id":"b","op":"asof","input":"y","bound":"lt"},
        {"id":"age","op":"source_age","input":"x"},
        {"id":"local","op":"local_age","input":"x"},
        {"id":"w","op":"const","unit":"1","value":"1"},
        {"id":"n","op":"valid_source_count","args":["a","b"]},
        {"id":"m","op":"median","args":["a","b"],"count":1},
        {"id":"wm","op":"weighted_mean","args":["a","w","b","w"]},
        {"id":"basis","op":"basis","args":["a","b"]}
        ]),
    );
    p.sources.get_mut("y").unwrap().max_age_ns = 20 * S;
    let mut y = ev(1, 3 * S, 3 * S, "102");
    y.source = "y".into();
    let ticks = run(p.clone(), vec![ev(1, S, 2 * S, "100"), y]);
    let a = &ticks[0]["outputs"];
    assert_eq!(a["age"], "2");
    assert_eq!(a["local"], "1");
    assert_eq!(a["n"], "1");
    assert_eq!(a["m"], "100");
    assert!(!a["wm"].is_string());
    let b = &ticks[1]["outputs"];
    assert_eq!(b["wm"], "101");
    assert_eq!(b["basis"], "-2");
    assert_eq!(b["n"], "2");
    p.sources.get_mut("y").unwrap().unit = "EUR".into();
    assert!(Engine::compile(p).is_err());
}

#[test]
fn rolling_median_advances_only_at_sample_time() {
    let mut p = test_plan(
        4 * S,
        json!([
        {"id":"g","input":"x","op":"resample","bound":"le","step_ns":S,"anchor":"utc"},
        {"id":"m","op":"rolling_median","count":3,"args":["g"]}
        ]),
    );
    p.clock.period_ns = S / 10;
    let rows = run(
        p,
        vec![
            ev(1, S, S, "1"),
            ev(2, 2 * S, 2 * S, "100"),
            ev(3, 3 * S, 3 * S, "3"),
            ev(4, 4 * S, 4 * S, "2"),
        ],
    );
    assert_eq!(rows[1]["outputs"]["m"], "3");
    assert_eq!(rows[9]["outputs"]["m"], "3");
}

#[test]
fn full_day_dual_outcome_rollover_and_checkpoints() {
    use myrmeon_core::strategy::interval::rollover::{
        Calendar, Input, Market, Observation, Rollover,
    };
    let fixture: Value =
        serde_json::from_str(include_str!("../../../examples/interval/series-paper.json")).unwrap();
    let mut spec = fixture["calendar"].clone();
    let d = 300 * S;
    spec["origin_ns"] = json!(d);
    spec["outcomes"]["z"] = json!("Down");
    let p = &mut spec["template"];
    p["clock"]["period_ns"] = json!(150 * S);
    p["sources"]["z"] = p["sources"]["y"].clone();
    p["sources"]["z"]["binding"] = json!("market/z");
    p["nodes"].as_array_mut().unwrap().extend([
        json!({"id":"z","op":"asof","input":"z","bound":"lt"}),
        json!({"id":"other","op":"le","args":["z","cap"]}),
    ]);
    p["actions"][0]["confirm"] = json!(1);
    let mut other = p["actions"][0].clone();
    other["group"] = json!("other");
    other["condition"] = json!("other");
    other["target"] = json!("z");
    p["actions"].as_array_mut().unwrap().push(other);
    p["first_match"] = json!(["entry", "other"]);
    let cal: Calendar = serde_json::from_value(spec).unwrap();
    // A late public start omits only the unobservable prefix and preserves phase.
    let mut partial = Rollover::compile(cal.clone()).unwrap();
    let mut replay = Rollover::compile(cal.clone()).unwrap();
    partial.start_observation(d + S).unwrap();
    replay.advance(d + S - 1, None, |_| {}).unwrap();
    assert_eq!(partial.next_ns(), replay.next_ns());
    assert_eq!(partial.checkpoint(), replay.checkpoint());
    assert!(partial.start_observation(d + 2 * S).is_err());
    let mut core = Rollover::compile(cal.clone()).unwrap();
    let mut intents = std::collections::BTreeSet::new();
    for i in 1..=288 {
        let start = i * d;
        let id = format!("sim-{i}");
        let market = Market {
            family: cal.family.clone(),
            id: id.clone(),
            start_ns: start,
            end_ns: start + d,
            bindings: [
                ("Up".into(), format!("Y{i}")),
                ("Down".into(), format!("Z{i}")),
            ]
            .into(),
        };
        let at = start - S / 10;
        let mut ingest = |observation| {
            core.push(
                Input {
                    available_at_ns: at,
                    observation,
                },
                |_| {},
            )
            .unwrap()
        };
        ingest(Observation::Metadata {
            market: market.clone(),
            eligible: true,
        });
        for (alias, label, active) in [("y", "Up", i % 2 == 0), ("z", "Down", i % 2 != 0)] {
            let mut event = ev(1, at, at, if active { "0.50" } else { "0.95" });
            event.source = alias.into();
            ingest(Observation::Book {
                market_id: id.clone(),
                start_ns: start,
                binding: market.bindings[label].clone(),
                verified: true,
                event,
            });
        }
        if i % 32 == 0 {
            core = Rollover::resume(cal.clone(), core.checkpoint(), core.input_digest()).unwrap();
        }
        core.advance(start + d / 2, None, |row| {
            if let Some(actions) = row["decision"]["actions"].as_array() {
                for a in actions {
                    if let Some(intent) = a["intent_id"].as_str() {
                        assert_eq!(row["market_id"], id);
                        assert_eq!(a["target"], if i % 2 == 0 { "y" } else { "z" });
                        assert!(intents.insert(intent.to_owned()));
                    }
                }
            }
        })
        .unwrap();
        assert_eq!(intents.len(), i as usize);
    }
}

fn refresh_opposite(e:&mut Engine) {
    let at=e.next_ns().unwrap()-1;
    let mut event=ev(5,at,at,"110");
    event.source="y".into();
    e.ingest(event).unwrap();
}

#[test]
fn paired_conflict_only_skips_one_tick_and_survives_restore() {
    let setup = |age| {
        let mut p = dual();
        p.sources.get_mut("y").unwrap().max_age_ns = age;
        p.sources.get_mut("x").unwrap().max_age_ns = 2 * S;
        let mut e = Engine::compile(p.clone()).unwrap();
        for v in demo() {
            e.ingest(v).unwrap();
        }
        (p, e)
    };
    let (a, x) = setup(S);
    let (b, y) = setup(200_000_000);
    let mut pair = [x, y];
    for reason in ["CONFIRMING", "DIRECTION_CONFLICT"] {
        let ticks = Engine::advance_exclusive_pair(&mut pair, None, true).unwrap();
        for row in ticks {
            assert_eq!(row["actions"][0]["reason"], reason);
            assert!(row["actions"][0]["intent_id"].is_null());
        }
    }
    let restored = |p, e: &Engine| Engine::resume(p, e.checkpoint(), e.input_digest()).unwrap();
    pair = [restored(a.clone(), &pair[0]), restored(b.clone(), &pair[1])];
    let stale=Engine::advance_exclusive_pair(&mut pair,None,true).unwrap();
    assert!(stale.iter().all(|r|r["actions"][0]["intent_id"].is_null()));
    assert_eq!(stale[0]["actions"][0]["reason"],"PAIR_BOOK_NOT_READY");
    refresh_opposite(&mut pair[1]);
    let confirming=Engine::advance_exclusive_pair(&mut pair,None,true).unwrap();
    assert_eq!(confirming[0]["actions"][0]["reason"],"CONFIRMING");
    let row = Engine::advance_exclusive_pair(&mut pair, None, true).unwrap();
    assert!(row[0]["actions"][0]["intent_id"].is_string());
    assert!(row[1]["actions"][0]["intent_id"].is_null());
    pair = [restored(a, &pair[0]), restored(b, &pair[1])];
    let row = Engine::advance_exclusive_pair(&mut pair, None, true).unwrap();
    assert!(row
        .iter()
        .all(|t| t["actions"][0]["reason"] == "ALREADY_ATTEMPTED"));
}

#[test]
fn unregistered_cut_updates_features_but_never_consumes_attempt() {
    let make = |age| {
        let mut p = dual();
        p.sources.get_mut("x").unwrap().max_age_ns = 2 * S;
        p.sources.get_mut("y").unwrap().max_age_ns = age;
        let mut e = Engine::compile(p).unwrap();
        for v in demo() {
            e.ingest(v).unwrap();
        }
        e
    };
    let mut pair = [make(S), make(200_000_000)];
    for _ in 0..3 {
        let rows = Engine::advance_exclusive_pair(&mut pair, None, false).unwrap();
        assert_eq!(rows[0]["outputs"]["x"], "105");
        assert_eq!(rows[0]["actions"][0]["after"], 0);
        assert_eq!(rows[0]["actions"][0]["reason"], "PAIR_BOOK_NOT_READY");
        assert!(rows.iter().all(|t| t["actions"][0]["intent_id"].is_null()));
    }
    refresh_opposite(&mut pair[1]);
    let first = Engine::advance_exclusive_pair(&mut pair, None, true).unwrap();
    assert_eq!(first[0]["actions"][0]["reason"], "CONFIRMING");
    let second = Engine::advance_exclusive_pair(&mut pair, None, true).unwrap();
    assert!(second[0]["actions"][0]["intent_id"].is_string());
}

#[test]
fn adaptive_grid_is_bounded_and_inherits_the_previous_ema() {
    let mut p = test_plan(S,json!([
        {"id":"xg","op":"resample","input":"x","step_ns":S,"anchor":"utc","bound":"lt"},
        {"id":"n","op":"div","args":["xg","unit"]},
        {"id":"e","op":"adaptive_ema","args":["xg","n"],"count":3},
        {"id":"m","op":"adaptive_mean","args":["xg","n"],"count":3}
    ]));
    p.nodes.insert(1,serde_json::from_value(json!({"id":"unit","op":"const","value":"1","unit":"USD"})).unwrap());
    let v=run(p.clone(),vec![ev(1,0,0,"1"),ev(2,S,S,"2"),ev(3,2*S,2*S,"4")]);
    assert_eq!(v[0]["outputs"]["e"],"1");
    assert_eq!(v[1]["outputs"]["e"],"1.66666666");
    assert_eq!(v[1]["outputs"]["m"],"1.5");
    assert_eq!(v[2]["outputs"]["m"]["error"],"DOMAIN");
    let mut engine = Engine::compile(p.clone()).unwrap();
    let mut restored = vec![];
    for row in [ev(1,0,0,"1"),ev(2,S,S,"2"),ev(3,2*S,2*S,"4")] {
        engine.push(row,false,|row| restored.push(row)).unwrap();
        engine = Engine::resume(p.clone(),engine.checkpoint(),engine.input_digest()).unwrap();
    }
    engine.advance(p.clock.end_ns,None,false,|row| restored.push(row)).unwrap();
    assert_eq!(restored,v);
    p.nodes[3].count=0;
    assert!(Engine::compile(p).is_err());
}
