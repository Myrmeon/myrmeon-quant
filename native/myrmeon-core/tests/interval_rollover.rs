#![cfg(feature = "interval")]

use myrmeon_core::strategy::interval::{
    rollover::{Calendar, Input, Market, Observation, Rollover},
    Event, Plan,
};
use serde_json::{json, Value};

const S: i64 = 1_000_000_000;
const TICK: i64 = S / 10;

fn calendar() -> Calendar {
    let mut template: Plan =
        serde_json::from_str(include_str!("../../../examples/interval/dual.json")).unwrap();
    template.sources.get_mut("x").unwrap().max_age_ns = 2 * S;
    template.sources.get_mut("y").unwrap().max_age_ns = S / 2;
    Calendar {
        schema: "interval-rollover/1".into(),
        origin_ns: 4 * S,
        duration_ns: S,
        preload_ns: S / 2,
        family: "example-family".into(),
        outcomes: [("y".into(), "YES".into())].into(),
        references: [("x".into(), "reference/1".into())].into(),
        template,
    }
}

fn market(start_ns: i64, id: &str) -> Market {
    Market {
        family: "example-family".into(),
        id: id.into(),
        start_ns,
        end_ns: start_ns + S,
        bindings: [("YES".into(), format!("synthetic/{id}/YES/BOOK"))].into(),
    }
}

fn meta(at: i64, market: &Market, eligible: bool) -> Input {
    Input {
        available_at_ns: at,
        observation: Observation::Metadata {
            market: market.clone(),
            eligible,
        },
    }
}

fn event(alias: &str, seq: u64, at: i64, value: &str) -> Event {
    Event {
        source: alias.into(),
        seq,
        id: format!("{alias}-{seq}"),
        occurred_at_ns: at - 1,
        received_at_ns: at,
        available_at_ns: None,
        value: Some(value.into()),
        fault: None,
    }
}

fn book(at: i64, market: &Market, seq: u64, ask: &str, verified: bool) -> Input {
    Input {
        available_at_ns: at,
        observation: Observation::Book {
            market_id: market.id.clone(),
            start_ns: market.start_ns,
            binding: market.bindings["YES"].clone(),
            verified,
            event: event("y", seq, at, ask),
        },
    }
}

fn reference(at: i64, seq: u64, value: &str) -> Input {
    Input {
        available_at_ns: at,
        observation: Observation::Reference {
            binding: "venue-a/reference".into(),
            generation: "reference/1".into(),
            verified: true,
            event: event("x", seq, at, value),
        },
    }
}

fn receipt(at: i64, intent_id: &str) -> Input {
    Input {
        available_at_ns: at,
        observation: Observation::Receipt {
            intent_id: intent_id.into(),
            receipt_id: "recorded-fill".into(),
            status: "FILLED".into(),
        },
    }
}

fn tick(rows: &[Value], at: i64) -> &Value {
    rows.iter()
        .find(|row| row["type"] == "tick" && row["t"] == at)
        .unwrap()
}

#[test]
fn t11_replay_shadow_and_restart_preserve_reference_and_old_receipt_owner() {
    let config = calendar();
    let old = market(4 * S, "old");
    let new = market(5 * S, "new");
    let tape = vec![
        reference(S - 1, 1, "100"),
        reference(2 * S - 1, 2, "103"),
        reference(3 * S - 1, 3, "101"),
        meta(4 * S - TICK, &old, true),
        reference(4 * S - TICK / 2, 4, "105"),
        book(4 * S - TICK / 2, &old, 20, "102", true),
        meta(5 * S - TICK, &new, true),
        book(5 * S - TICK / 2, &new, 1, "100", true),
        // The binding and reception sequence reset at the new book. The reference does not.
        reference(5 * S, 5, "107"),
        book(5 * S + TICK / 2, &old, 21, "999", true),
    ];
    let mut replay = Rollover::compile(config.clone()).unwrap();
    let mut expected = vec![];
    for input in &tape {
        replay
            .push(input.clone(), |row| expected.push(row))
            .unwrap();
    }
    let old_intent = tick(&expected, 4 * S + TICK)["decision"]["actions"][0]["intent_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let late = receipt(5 * S + TICK, &old_intent);
    replay.push(late.clone(), |row| expected.push(row)).unwrap();
    replay
        .advance(6 * S, None, |row| expected.push(row))
        .unwrap();

    let mut actual = vec![];
    let mut shadow = Rollover::compile(config.clone()).unwrap();
    for input in tape.into_iter().chain([late]) {
        while shadow.next_ns() <= input.available_at_ns {
            let at = shadow.next_ns();
            shadow
                .advance(at, Some(at), |row| actual.push(row))
                .unwrap();
        }
        shadow.ingest(input, |row| actual.push(row)).unwrap();
        let state = shadow.checkpoint();
        let digest = shadow.input_digest().to_owned();
        assert!(Rollover::resume(config.clone(), state.clone(), "wrong prefix").is_err());
        shadow = Rollover::resume(config.clone(), state, &digest).unwrap();
    }
    while shadow.next_ns() <= 6 * S {
        let at = shadow.next_ns();
        shadow
            .advance(at, Some(at), |row| actual.push(row))
            .unwrap();
    }
    assert_eq!(actual, expected);
    assert_eq!(shadow.checkpoint(), replay.checkpoint());

    let opening = tick(&actual, 5 * S);
    assert_eq!(opening["market_id"], "new");
    assert_eq!(opening["decision"]["outputs"]["x"], "105");
    assert_eq!(opening["decision"]["outputs"]["y"], "100");
    assert_eq!(opening["decision"]["outputs"]["sum2"], "20");
    assert_eq!(opening["decision"]["actions"][0]["before"], 0);
    assert_eq!(opening["decision"]["actions"][0]["reason"], "CONFIRMING");
    let new_action = &tick(&actual, 5 * S + TICK)["decision"]["actions"][0];
    assert_eq!(new_action["reason"], "SHADOW_ONLY");
    assert_eq!(new_action["ask"], "100");
    assert_ne!(new_action["intent_id"], old_intent);
    let reported = actual.iter().find(|row| row["type"] == "receipt").unwrap();
    assert_eq!(reported["owner"]["market_id"], "old");
    assert_eq!(reported["owner"]["binding"], "synthetic/old/YES/BOOK");
    assert_eq!(reported["owner"]["start_ns"], 4 * S);
    assert_eq!(tick(&actual, 6 * S)["status"], "MISSING_METADATA");
}

#[test]
fn blocks_on_missing_ambiguous_unverified_or_changed_domains() {
    let config = calendar();
    let market_a = market(4 * S, "a");
    let market_b = market(4 * S, "b");
    let next = market(5 * S, "next");
    let mut engine = Rollover::compile(config).unwrap();
    let mut rows = vec![];
    for input in [
        reference(4 * S - 2 * TICK, 1, "105"),
        meta(4 * S - TICK, &market_a, true),
        meta(4 * S - TICK, &market_b, true),
        book(4 * S - TICK, &market_a, 1, "102", true),
        meta(4 * S, &market_b, false),
        book(4 * S + TICK, &market_a, 2, "102", false),
        book(4 * S + 2 * TICK, &market_a, 3, "102", true),
        meta(4 * S + 3 * TICK, &market_b, true),
        meta(4 * S + 4 * TICK, &market_a, false),
        meta(5 * S - TICK, &next, true),
        // At the strict boundary this snapshot is only visible to subsequent ticks.
        book(5 * S, &next, 1, "101", true),
        receipt(5 * S + TICK, "unknown"),
    ] {
        engine.push(input, |row| rows.push(row)).unwrap();
    }
    engine
        .advance(5 * S + 2 * TICK, None, |row| rows.push(row))
        .unwrap();

    assert_eq!(tick(&rows, 4 * S)["status"], "AMBIGUOUS_METADATA");
    assert_eq!(tick(&rows, 4 * S + TICK)["status"], "SELECTED");
    assert_eq!(tick(&rows, 4 * S + 2 * TICK)["status"], "BOOK_UNREADY");
    let recovered = tick(&rows, 4 * S + 3 * TICK);
    assert_eq!(recovered["decision"]["actions"][0]["before"], 0);
    assert_eq!(
        tick(&rows, 4 * S + 4 * TICK)["status"],
        "AMBIGUOUS_METADATA"
    );
    assert_eq!(tick(&rows, 4 * S + 5 * TICK)["status"], "MARKET_CHANGED");
    assert_eq!(tick(&rows, 5 * S)["status"], "BOOK_UNREADY");
    assert_eq!(
        tick(&rows, 5 * S + TICK)["decision"]["actions"][0]["reason"],
        "CONFIRMING"
    );
    assert_eq!(
        tick(&rows, 5 * S + 2 * TICK)["decision"]["actions"][0]["reason"],
        "SHADOW_ONLY"
    );
    assert_eq!(
        rows.iter().find(|row| row["type"] == "receipt").unwrap()["owner"],
        json!(null)
    );
}

#[test]
fn strict_watermarks_missed_ticks_and_calendar_validation() {
    let mut config = calendar();
    config.template.clock.phase_ns = TICK / 2;
    let old = market(4 * S, "old");
    let mut rollover = Rollover::compile(config.clone()).unwrap();
    let mut rows = vec![];
    assert!(rollover.ingest(reference(4 * S, 1, "105"), |_| {}).is_err());
    rollover
        .ingest(meta(4 * S - TICK, &old, true), |_| {})
        .unwrap();
    rollover
        .ingest(book(4 * S - TICK, &old, 1, "102", true), |_| {})
        .unwrap();
    rollover
        .advance(4 * S, Some(4 * S), |row| rows.push(row))
        .unwrap();
    assert_eq!(rows[0]["type"], "window");
    rollover.ingest(reference(4 * S, 1, "105"), |_| {}).unwrap();
    rollover
        .advance(4 * S + TICK / 2, Some(4 * S + 3 * TICK), |row| {
            rows.push(row)
        })
        .unwrap();
    assert_eq!(rows[1]["decision"]["actions"][0]["reason"], "MISSED");
    assert_eq!(rows[1]["status"], "MISSED");
    assert!(rollover.ingest(reference(4 * S, 2, "106"), |_| {}).is_err());
    assert!(Rollover::resume(calendar(), rollover.checkpoint(), rollover.input_digest()).is_err());

    config.template.clock.visibility = "le".into();
    assert!(Rollover::compile(config).is_err());
}

#[test]
fn late_complete_metadata_starts_fresh_and_wrong_reference_domain_is_rejected() {
    let market = market(4 * S, "late");
    let mut partial = market.clone();
    partial.bindings.clear();
    let mut engine = Rollover::compile(calendar()).unwrap();
    let mut rows = vec![];
    for input in [
        reference(4 * S - 2 * TICK, 1, "105"),
        meta(4 * S - TICK, &partial, true),
        meta(4 * S, &market, true),
        book(4 * S, &market, 1, "102", true),
    ] {
        engine.push(input, |row| rows.push(row)).unwrap();
    }
    let mut wrong = reference(4 * S, 2, "999");
    if let Observation::Reference { generation, .. } = &mut wrong.observation {
        *generation = "different feed generation".into();
    }
    let before = engine.checkpoint();
    assert!(engine.ingest(wrong, |_| {}).is_err());
    assert_eq!(engine.checkpoint(), before);

    engine
        .advance(4 * S + TICK, None, |row| rows.push(row))
        .unwrap();
    assert_eq!(tick(&rows, 4 * S)["status"], "INCOMPLETE_BINDINGS");
    let first = tick(&rows, 4 * S + TICK);
    assert_eq!(first["decision"]["outputs"]["x"], "105");
    assert_eq!(first["decision"]["actions"][0]["before"], 0);
    assert_eq!(first["decision"]["actions"][0]["reason"], "CONFIRMING");
}
