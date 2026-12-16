//! Generic exit recipes. These are decision checks, not simulated venue receipts.
mod mc_support;
use mc_support::*;
use myrmeon_core::{
    event::Action,
    fixed::Cash,
    ids::{Product, Side},
    json::Json,
    market::ChannelKind,
    strategy::{rust_extension, EconomicInputs, Operand, StrategyEngine, WorkerState},
};

fn econ(name: &str) -> Json {
    Json::object()
        .set("kind", Json::str("ECONOMIC"))
        .set("field", Json::str(name))
}
fn calc(op: &str, x: Json, y: Json) -> Json {
    Json::object()
        .set("kind", Json::str("CALC"))
        .set("op", Json::str(op))
        .set("left", x)
        .set("right", y)
}
fn relative(x: Json, y: Json) -> Json {
    let catalog = rust_extension::catalog();
    let row = catalog
        .get("functions")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v.str_field("name") == Ok("relative_change"))
        .unwrap();
    Json::object()
        .set("kind", Json::str("RUST_CALL"))
        .set("name", Json::str("relative_change"))
        .set("version", Json::int(1))
        .set("source_sha256", row.get("source_sha256").unwrap().clone())
        .set("inputs", Json::array(vec![x, y]))
}
fn assign(id: &str, value: Json) -> Json {
    Json::object()
        .set("id", Json::str(id))
        .set("when", Json::object().set("kind", Json::str("ALWAYS")))
        .set(
            "action",
            Json::object()
                .set("kind", Json::str("SET_STATE"))
                .set("name", Json::str(id))
                .set("value", value),
        )
}
fn state(id: &str) -> Json {
    Json::object()
        .set("kind", Json::str("STATE"))
        .set("name", Json::str(id))
        .set("initial", Json::str("0"))
}
fn target(id: &str, when: Json, quantity: Json) -> Json {
    Json::object()
        .set("id", Json::str(id))
        .set("when", when)
        .set(
            "action",
            Json::object()
                .set("kind", Json::str("TARGET_POSITION_IOC"))
                .set("quantity", quantity)
                .set("price_offset_bps", Json::int(0)),
        )
}

#[test]
fn rust_call_binds_version_source_arity_and_forbids_runtime_code() {
    let valid = relative(constant("1"), constant("2"));
    assert_eq!(Operand::from_json(&valid).unwrap().to_json(), valid);
    for (key, value) in [
        ("version", Json::int(2)),
        ("name", Json::str("nonexistent")),
        ("source_sha256", Json::str("wrong")),
        ("inputs", Json::array(vec![])),
        ("path", Json::str("user.dll")),
    ] {
        assert!(
            Operand::from_json(&valid.clone().set(key, value)).is_err(),
            "{key}"
        );
    }
}

// A fresh engine restores the state after each sample. The final observation
// must agree with an uninterrupted process, including the checkpoint.
fn run(rules: Vec<Json>, ticks: &[(&str, &str, &str, &str, Option<&str>)]) {
    let book = spot_book(2_000_000_000);
    let plan = plan(vec![], vec![]);
    let manifest = component_manifest(
        plan.clone(),
        vec![book.clone()],
        vec![ChannelKind::BookSnapshot],
        Product::Spot,
        vec!["SPOT_IOC"],
    );
    let p = program(rules);
    let create = || engine(p.clone(), &manifest, &plan);
    let mut uninterrupted = create();
    let mut state = WorkerState::default();
    let mut restored = create();
    let mut other = WorkerState::default();
    for (offset, &(bid, ask, holding, pnl, expected)) in ticks.iter().enumerate() {
        let i = offset as u64 + 1;
        let t = i as i64 * 1_000_000_000;
        let mut s = input(
            cut(t, bid, ask, None, i),
            t,
            vec![book_event(book.clone(), i, t, bid, ask)],
            "1000",
            holding,
        );
        s.account.position = Cash::parse(holding).unwrap().raw();
        s.account.projected_position = Some(s.account.position);
        let mut row = Json::object();
        for key in [
            "POSITION_COST_BASIS",
            "REALIZED_PNL",
            "CASH_RESERVED",
            "PROJECTED_POSITION",
            "PENDING_NET_QUANTITY",
            "EXECUTION_SCOPE_EQUITY",
        ] {
            row = row.set(key, Json::Null);
        }
        // The caller cannot inject a decision time into the clock.
        row = row
            .set("POSITION_AVG_ENTRY_PRICE", Json::str("100"))
            .set("UNREALIZED_PNL", Json::str(pnl))
            .set("DECISION_TIME_SECONDS", Json::str("9999"))
            .set("OPEN_ORDER_QUANTITY", Json::str("0"));
        if i == 2 {
            row = row.set("EXIT_REQUESTED", Json::str("1"))
        }
        s.account.economic = Some(EconomicInputs::decode(&row).unwrap());
        let clock = virtual_clock(t);
        let draft = uninterrupted.on_event(&mut state, &s, &clock).unwrap();
        let after = restored.on_event(&mut other, &s, &clock).unwrap();
        assert_eq!(draft.actions, after.actions);
        match expected {
            Some(q) => assert!(
                matches!(&draft.actions[..],[Action::PlaceIoc{side:Side::Sell,qty,..}] if Cash::from(*qty)==Cash::parse(q).unwrap()),
                "tick {i} expected sell {q}, got {:?}",
                draft.actions
            ),
            None => assert_eq!(draft.actions, vec![Action::NoOrder], "tick {i}"),
        }
        let snapshot = uninterrupted.snapshot(&state);
        assert_eq!(snapshot, restored.snapshot(&other));
        restored = create();
        other = restored.restore(&snapshot, 0).unwrap();
    }
}

#[test]
fn rust_call_preserves_unknown_inputs_and_drives_a_dynamic_position() {
    let bid = raw_operand("spot-book", "best_bid");
    for reference in [constant("0"), econ("POSITION_COST_BASIS")] {
        run(
            vec![target(
                "no-input",
                compare(relative(bid.clone(), reference), "LE", constant("0")),
                constant("0"),
            )],
            &[("90", "91", "1", "-10", None)],
        );
    }
    let change = relative(bid, econ("POSITION_AVG_ENTRY_PRICE"));
    run(
        vec![target(
            "dynamic",
            compare(change.clone(), "LT", constant("0")),
            calc("ADD", constant("1"), change),
        )],
        &[
            ("100", "101", "1", "0", None),
            ("90", "91", "1", "-10", Some("0.1")),
            ("90", "91", "0.9", "-9", None),
        ],
    );
}

#[test]
fn composed_protection_replays_trailing_breakeven_and_profit_giveback() {
    let bid = raw_operand("spot-book", "best_bid");
    let peak = state("peak");
    let high = assign("peak", calc("MAX", peak.clone(), bid.clone()));
    let last = target(
        "trailing",
        compare(relative(bid.clone(), peak), "LE", constant("-0.05")),
        constant("0"),
    );
    run(
        vec![high, last],
        &[
            ("110", "111", "1", "10", None),
            ("104", "105", "1", "4", Some("1")),
        ],
    );
    let pnl = econ("UNREALIZED_PNL");
    let peak = state("gain");
    let remember = assign("gain", calc("MAX", peak.clone(), pnl.clone()));
    let protect = Json::object().set("kind", Json::str("AND")).set(
        "items",
        Json::array(vec![
            compare(peak.clone(), "GE", constant("5")),
            compare(
                bid,
                "LE",
                calc("ADD", econ("POSITION_AVG_ENTRY_PRICE"), constant("0.2")),
            ),
        ]),
    );
    run(
        vec![
            remember.clone(),
            target("breakeven", protect, constant("0")),
        ],
        &[
            ("100", "101", "1", "0", None),
            ("108", "109", "1", "8", None),
            ("100.2", "101", "1", "0.2", Some("1")),
        ],
    );
    run(
        vec![
            remember,
            target(
                "giveback",
                compare(calc("SUB", peak, pnl), "GE", constant("4")),
                constant("0"),
            ),
        ],
        &[
            ("108", "109", "1", "8", None),
            ("104", "105", "1", "4", Some("1")),
        ],
    );
}

#[test]
fn observed_position_cycle_scales_out_resets_and_restores() {
    let terms = [
        ("POSITION_INITIAL_QUANTITY", "1"),
        ("POSITION_HELD_SECONDS", "2"),
        ("POSITION_HIGH", "110"),
        ("POSITION_LOW", "96"),
        ("MAX_UNREALIZED_PNL", "20"),
        ("MIN_UNREALIZED_PNL", "-4"),
    ];
    let ready = Json::object().set("kind", Json::str("AND")).set(
        "items",
        Json::array(
            terms
                .into_iter()
                .map(|(field, n)| compare(econ(field), "EQ", constant(n)))
                .collect(),
        ),
    );
    run(
        vec![target("window", ready, constant("0"))],
        &[
            ("120", "121", "0", "0", None),
            ("96", "97", "1", "-4", None),
            ("110", "111", "2", "20", None),
            ("101", "102", "0.5", "0.5", Some("0.5")),
            ("99", "100", "0", "0", None),
            ("105", "106", "1", "5", None),
            ("106", "107", "1", "6", None),
            ("100", "101", "1", "0", None),
        ],
    );
}

#[test]
fn scheduled_slice_reduces_with_a_checkpointed_clock() {
    for algo in [
        Json::object().set("kind",Json::str("TWAP")).set("slices",Json::int(2)),
        Json::object().set("kind",Json::str("VWAP")).set("profile",Json::array(vec![Json::int(1),Json::int(1)])),
        Json::object().set("kind",Json::str("ICEBERG")),
    ] {
        let slice=Json::object().set("kind",Json::str("EXIT_SLICE")).set("algorithm",algo)
            .set("register",Json::str("last")).set("initial",Json::str("2"))
            .set("lot",Json::str("1")).set("clip",Json::str("1"))
            .set("start_ns",Json::int(1_000_000_000)).set("deadline_ns",Json::int(5_000_000_000))
            .set("interval_ns",Json::int(1_500_000_000));
        let ready=compare(slice.clone(),"GT",constant("0"));
        let remaining=calc("SUB",Json::object().set("kind",Json::str("POSITION")),slice);
        run(vec![assign("last",econ("DECISION_TIME_SECONDS")).set("when",ready.clone()),
                 target("reduce",ready,remaining)], &[
            ("100","101","2","0",Some("1")),
            ("100","101","1","0",None),
            ("100","101","1","0",Some("1")),
            ("100","101","0","0",None),
            ("100","101","1","0",None),
        ]);
    }
}

#[test]
fn estimated_exit_can_trigger_an_actual_reduction_rule() {
    let cost = Json::object()
        .set("kind", Json::str("EXIT_ESTIMATE"))
        .set("field", Json::str("COST"))
        .set("fee_bps", Json::int(100));
    run(vec![target("exit-cost", compare(cost, "GE", constant("1")), constant("0"))],
        &[("99","100","1","-1",None),("100","101","1","0",Some("1"))]);
}

#[test]
fn exit_conditions_are_data_driven() {
    let bid = raw_operand("spot-book", "best_bid");
    let spread = raw_operand("spot-book", "spread");
    let prior = state("previous");
    let observed = assign("previous", bid.clone());
    let volatility = calc(
        "MAX",
        constant("0"),
        calc("SUB", prior.clone(), bid.clone()),
    );
    let stop = calc(
        "SUB",
        econ("POSITION_AVG_ENTRY_PRICE"),
        calc("MUL", volatility, constant("0.5")),
    );
    let time = econ("DECISION_TIME_SECONDS");
    for (name, cond) in [
        ("fixed", compare(bid.clone(), "LE", constant("98"))),
        ("volatility", compare(bid.clone(), "LT", stop)),
        ("reversal", compare(bid.clone(), "LT", prior)),
        (
            "lost-edge",
            compare(
                calc("SUB", bid.clone(), constant("96")),
                "LT",
                constant("2"),
            ),
        ),
        (
            "time",
            compare(
                calc("SUB", time.clone(), constant("1")),
                "GE",
                constant("1"),
            ),
        ),
        (
            "expiry",
            compare(calc("SUB", constant("3"), time), "LE", constant("1")),
        ),
        ("liquidity", compare(spread, "GT", constant("2"))),
        (
            "operator",
            compare(econ("EXIT_REQUESTED"), "EQ", constant("1")),
        ),
    ] {
        run(
            vec![observed.clone(), target(name, cond, constant("0"))],
            &[
                ("100", "101", "1", "0", None),
                ("97", "101", "1", "-3", Some("1")),
            ],
        );
    }
    // Mutually exclusive stages consume actual post-fill quantities.
    let stage = Json::object().set("kind", Json::str("AND")).set(
        "items",
        Json::array(vec![
            compare(bid.clone(), "GE", constant("105")),
            compare(bid.clone(), "LT", constant("110")),
        ]),
    );
    run(
        vec![
            target("first", stage, constant("0.5")),
            target("last", compare(bid, "GE", constant("110")), constant("0")),
        ],
        &[
            ("105", "106", "1", "5", Some("0.5")),
            ("106", "107", "0.5", "3", None),
            ("110", "111", "0.5", "5", Some("0.5")),
        ],
    );
}
