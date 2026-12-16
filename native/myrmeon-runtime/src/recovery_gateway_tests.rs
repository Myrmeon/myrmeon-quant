use super::*;
use crate::gateway::{
    FirstWrite, GatewayEvent, GatewayWriter, GatewayWriterConfig, VenueTransport,
};
use myrmeon_core::event::TransportKind;
use myrmeon_core::time::AuthorityClockHandle;
use std::sync::{mpsc, Arc};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Cut {
    Zero,
    FirstUnobserved,
    Partial,
    NoReply,
}

struct Peer(Cut, mpsc::Sender<usize>);

impl VenueTransport for Peer {
    fn endpoint(&self) -> String {
        "in-memory".into()
    }

    fn send_order(&self, message: &Json, first: &mut FirstWrite<'_>) -> std::io::Result<()> {
        first(&mut || {
            if self.0 == Cut::Zero {
                return Err(std::io::ErrorKind::ConnectionReset.into());
            }
            let bytes = if self.0 == Cut::NoReply {
                message.canonical_string().len()
            } else {
                1
            };
            self.1.send(bytes).unwrap();
            if self.0 == Cut::FirstUnobserved {
                panic!("simulated interruption before prefix length returned");
            }
            Ok(bytes)
        })?;
        if self.0 == Cut::Partial {
            return Err(std::io::ErrorKind::ConnectionReset.into());
        }
        Ok(())
    }
}

#[test]
fn w3_gateway_restart_without_receipt() {
    for cut in [Cut::Zero, Cut::FirstUnobserved, Cut::Partial, Cut::NoReply] {
        let mut live = core_fixture();
        let proposal = core_proposal(&live, 0, Side::Buy, "100", "1");
        let receipt = live
            .core
            .admit(
                &proposal,
                &live.logical,
                &live.mono,
                Some(Price::parse("100").unwrap()),
            )
            .unwrap();
        let order = receipt.order_refs[0].clone();
        let client = order.client_order_id.as_str().to_owned();
        let mut events = live.core.drain_events();
        let installed = events.len();
        let (tx, rx) = mpsc::channel();
        let (peer, bytes) = mpsc::channel();
        let mut config = GatewayWriterConfig::new("w3", Mode::Paper, "acct-sim", "in-memory");
        config.initial_auth_generation = order.auth_generation;
        let mut writer = GatewayWriter::spawn(
            config,
            Arc::new(Peer(cut, peer)),
            AuthorityClockHandle::new("boot-test"),
            Box::new(move |event| tx.send(event).unwrap()),
        );
        assert!(writer.submit(order.clone(), 0));
        writer.shutdown();
        let mut kinds = vec![];
        let mut failed = false;
        for event in rx.try_iter() {
            match event {
                GatewayEvent::Fact(fact) => {
                    kinds.push(fact.kind);
                    live.core
                        .install_transport_fact(&fact, &live.logical, &live.mono)
                        .unwrap();
                }
                GatewayEvent::TransportError(_) => failed = true,
            }
        }
        let seen: Vec<_> = bytes.try_iter().collect();
        println!("W3 {cut:?} client={client} peer_bytes={seen:?} facts={kinds:?}");
        assert_eq!(failed, cut == Cut::FirstUnobserved);
        assert_eq!(
            writer.send_started_count(),
            u64::from(matches!(cut, Cut::Partial | Cut::NoReply))
        );
        use TransportKind::*;
        match cut {
            Cut::Zero => {
                assert!(seen.is_empty());
                assert_eq!(kinds, [ProvenNotSent]);
            }
            Cut::FirstUnobserved | Cut::Partial => {
                assert_eq!(seen, [1]);
                assert_eq!(kinds, [WriterStarted, PossiblySent]);
            }
            Cut::NoReply => {
                assert_eq!(seen.len(), 1);
                assert!(seen[0] > 1);
                assert_eq!(kinds, [WriterStarted, HandedOff]);
            }
        }
        events.extend(live.core.drain_events());
        // Crash before any transport event becomes durable, between facts, or after handoff.
        for end in installed..=events.len() {
            if cut == Cut::Zero && end != events.len() {
                continue;
            }
            let decoded = events[..end]
                .iter()
                .map(|e| {
                    DomainEvent::from_json(&Json::parse(&e.to_json().canonical_string()).unwrap())
                        .unwrap()
                })
                .collect();
            let mut fresh = core_fixture();
            let replay =
                replay_durable_epochs(&captured_core_epochs(decoded), &mut fresh.core).unwrap();
            if end == events.len() {
                assert_eq!(replay.semantic_digest, live.core.semantic_digest());
            }
            if cut == Cut::Zero {
                assert!(fresh.core.open_client_order_ids().is_empty());
                continue;
            }
            assert_eq!(fresh.core.open_client_order_ids(), [client.clone()]);
            let dir = temp_dir("w3-recovery");
            let tape = dir.join("peer.jsonl");
            drop(DurableLog::open(&tape).unwrap());
            let missing =
                reconcile_venue_tape(&mut fresh.core, &tape, &fresh.timeline, "restart", 2000, 0)
                    .unwrap();
            assert!(!missing.complete);
            assert_eq!(fresh.core.open_client_order_ids(), [client.clone()]);
            let trade = tape_payload(&client, "w3-fill", "1", "100", "0.1");
            DurableLog::open(&tape)
                .unwrap()
                .append(&trade, true)
                .unwrap();
            let found =
                reconcile_venue_tape(&mut fresh.core, &tape, &fresh.timeline, "restart", 3000, 0)
                    .unwrap();
            assert!(found.complete, "{found:?}");
            assert_eq!(found.installed_fills, ["w3-fill"]);
            assert!(fresh.core.open_client_order_ids().is_empty());
            let before = fresh.core.semantic_digest();
            let duplicate =
                reconcile_venue_tape(&mut fresh.core, &tape, &fresh.timeline, "restart", 4000, 0)
                    .unwrap();
            assert!(duplicate.installed_fills.is_empty());
            assert_eq!(before, fresh.core.semantic_digest());
            println!("W3 prefix={end} missing_gate=false late_fill=1 duplicate=0");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }
}

#[test]
fn w3_legacy_events_and_duplicate_replay() {
    // Synthetic 2.2.3 live_core_session snapshot, captured once before changing the core.
    let rows = r#"
{"attempt_ref":null,"auth_generation":1,"causal_refs":[],"domain_id":"risk-sim","event_id":"3f12042adf80ea36eca7532e696169e308db92087e96266f4d8f26356b42d278","fill_ref":null,"financial_revision":1,"logical_run":"run-1","logical_time":{"ticks_ns":1000,"timeline":"tl-core-recovery"},"mono_time":{"boot":"boot-test","ticks_ns":1000},"order_ref":null,"payload":{"actions":1,"decision_key":"d34569c08f8d370dcae24b31c3afb18abae02bbe7818a8ac77a147cac08dc321","next_client_ordinal":2,"orders":["883234b93a642344416f2b71e5e211362a99b89aa6e38a418272b141bd923f31"],"original_proposal":{"actions":[{"instrument":"BTCUSDT","kind":"PLACE_IOC","price":"100","product":"SPOT","qty":"2","side":"BUY","venue":"sim"}],"auth_generation":1,"cut_ref":{"apply_sequence":1,"available_at_ns":1,"digest":"996cb2f95ea154e0fa211360785f8134c334bed46f70b423646290e75893b48c","logical_time":{"ticks_ns":1,"timeline":"tl-core-recovery"},"occurred_at_ns":1,"original_deadline_ns":5000000001,"received_at_ns":1,"rules_version":"rules-1","schedule_digest":"5f72005e81c4ecbd5aa3588e80e3daf0df068ce0cf5638944508a0165fea609a","schema":"myrmeon-exact-cut/1","scope":"sim-BTCUSDT","source_generation":1,"source_identity":"sim-BTCUSDT:1"},"decision_key":{"decision_slot":0,"predecessor_revision":0,"schema":"myrmeon-decision/1","strategy_id":"s1","strategy_version":"1","trigger_digest":"0a6caab2e8ace200483a73c9582ab370c2ba5bb24df8c2f794e0539f7e061304"},"dependencies":[],"logical_run":"run-1","payload_digest":"731e6a1ae51ebbbcf072544b1b4bbe40255b8c042845861c6cb9b5589312b43d","predecessor_revision":0,"proposed_state_after_ref":"f39592393ef0859cb196a52693d2cea00fb2df784b3c04ae54aa7cadb8e562f8","schema":"myrmeon-decision-proposal/1","state_before_ref":"0000000000000000000000000000000000000000000000000000000000000000","strategy_instance":"s1","trigger_key":{"canonical_occurrence_key":"trade:0","channel":"trade","logical_run":"run-1","mode":"PAPER","schedule_digest":"5f72005e81c4ecbd5aa3588e80e3daf0df068ce0cf5638944508a0165fea609a","schema":"myrmeon-trigger/1","scope":"sim-BTCUSDT"}},"payload_digest":"731e6a1ae51ebbbcf072544b1b4bbe40255b8c042845861c6cb9b5589312b43d","receipt":{"accepted_cursor":2,"decision_key":"d34569c08f8d370dcae24b31c3afb18abae02bbe7818a8ac77a147cac08dc321","disposition":{"code":null,"disposition":"ACCEPTED"},"economic_revision":1,"order_refs":[{"auth_generation":1,"client_order_id":"acct.run-1","deadline_mono_ns":5000000001,"domain":"risk-sim","economic_revision":1,"instrument":"BTCUSDT","logical_order_id":"883234b93a642344416f2b71e5e211362a99b89aa6e38a418272b141bd923f31","logical_payload_digest":"731e6a1ae51ebbbcf072544b1b4bbe40255b8c042845861c6cb9b5589312b43d","mode":"PAPER","price":"100","product":"SPOT","qty":"2","reserved_cash":"200.2","reserved_qty":"0","risk_contract_version":"risk/1","side":"BUY","strategy_instance":"s1","venue":"sim"}],"schema":"myrmeon-decision-receipt/1"}},"payload_digest":"6977e637c19d9bf0daa910237de917663d8cad1a100738913c42ba04331283a4","provenance":"economic-core","schema":"myrmeon-domain-event/1","sequence":1,"strategy_instance":"s1","stream_epoch":1,"type":"DECISION_ACCEPTED"}
{"attempt_ref":null,"auth_generation":1,"causal_refs":[],"domain_id":"risk-sim","event_id":"0852ca0e0b539e4fbe27a796fa2ed9704acef1e548d9fff1ac307ded5fb1de93","fill_ref":null,"financial_revision":1,"logical_run":"run-1","logical_time":{"ticks_ns":1000,"timeline":"tl-core-recovery"},"mono_time":{"boot":"boot-test","ticks_ns":1000},"order_ref":"883234b93a642344416f2b71e5e211362a99b89aa6e38a418272b141bd923f31","payload":{"auth_generation":1,"client_order_id":"acct.run-1","close_only":false,"created_logical_ns":1000,"deadline_mono_ns":5000000001,"decision_key":"d34569c08f8d370dcae24b31c3afb18abae02bbe7818a8ac77a147cac08dc321","instrument":"BTCUSDT","order_id":"883234b93a642344416f2b71e5e211362a99b89aa6e38a418272b141bd923f31","price":"100","product":"SPOT","qty":"2","reduce_only":false,"reserved_cash":"200.2","reserved_qty":"0","side":"BUY","strategy":"s1","venue":"sim"},"payload_digest":"f2897ec4c65fe3ebe76930d353ac5681fb34087b3b2e81284b8d5c3227d729d4","provenance":"economic-core","schema":"myrmeon-domain-event/1","sequence":2,"strategy_instance":"s1","stream_epoch":1,"type":"ORDER_INSTALLED"}
{"attempt_ref":null,"auth_generation":1,"causal_refs":[],"domain_id":"risk-sim","event_id":"61373c8cab1136f55e3a501dd091c42dea2683e8592c989b02dd9403b4119df5","fill_ref":"c385e069988f1cc6a795e1716e49cafd0fb9a42c439a4636295538dfe2ddff70","financial_revision":2,"logical_run":"run-1","logical_time":{"ticks_ns":1000,"timeline":"tl-core-recovery"},"mono_time":{"boot":"boot-test","ticks_ns":1000},"order_ref":"883234b93a642344416f2b71e5e211362a99b89aa6e38a418272b141bd923f31","payload":{"client_order_id":"acct.run-1","economic_fill_id":{"account":"acct-sim","instrument":"BTCUSDT","native_trade_id":"simt-a","product":"SPOT","risk_domain":"risk-sim","venue":"sim"},"fee":"0.2","fill_ref":"c385e069988f1cc6a795e1716e49cafd0fb9a42c439a4636295538dfe2ddff70","kind":"FILLED","native_trade_id":"simt-a","price":"100","product":"SPOT","qty":"2","report":{"account":"acct-sim","client_order_id":"acct.run-1","fee":"0.2","fee_asset":"USDT","instrument":"BTCUSDT","kind":"FILLED","native_trade_id":"simt-a","price":"100","provenance":"sim","qty":"2","schema":"myrmeon-venue-report/1","time":{"ticks_ns":1000,"timeline":"tl-core-recovery"},"venue":"sim","venue_order_id":"v-simt-a"},"settlement":{"cost_basis":"200","fee":"0.2","realized_pnl":"0","released_reservation":"0"}},"payload_digest":"eb278192d1da095d6514850c6c4fc6496538dd98d093ae4ced881b114a5935e4","provenance":"economic-core","schema":"myrmeon-domain-event/1","sequence":3,"strategy_instance":"s1","stream_epoch":1,"type":"FILL_APPLIED"}
{"attempt_ref":null,"auth_generation":1,"causal_refs":[],"domain_id":"risk-sim","event_id":"45d3fdef7838a3e60e2219aded28c9c7ca0b77fa7a6cadc028e951886d6dee16","fill_ref":null,"financial_revision":3,"logical_run":"run-1","logical_time":{"ticks_ns":1000,"timeline":"tl-core-recovery"},"mono_time":{"boot":"boot-test","ticks_ns":1000},"order_ref":"883234b93a642344416f2b71e5e211362a99b89aa6e38a418272b141bd923f31","payload":{"filled_qty":"2","product":"SPOT","released":"0","report":{"account":"acct-sim","client_order_id":"acct.run-1","fee":"0.2","fee_asset":"USDT","instrument":"BTCUSDT","kind":"FILLED","native_trade_id":"simt-a","price":"100","provenance":"sim","qty":"2","schema":"myrmeon-venue-report/1","time":{"ticks_ns":1000,"timeline":"tl-core-recovery"},"venue":"sim","venue_order_id":"v-simt-a"},"state":"FILLED"},"payload_digest":"919822dcd6f6fd66c40d8572c2144ef3c9dfc347cd822d65c2beb88b2e56bdba","provenance":"economic-core","schema":"myrmeon-domain-event/1","sequence":4,"strategy_instance":"s1","stream_epoch":1,"type":"ORDER_TERMINAL"}
{"attempt_ref":null,"auth_generation":1,"causal_refs":[],"domain_id":"risk-sim","event_id":"7bd5e4b017e43956760559ff7cf0403b7d6c44ac2d1f6de9cdaf5c8bfe71ff3f","fill_ref":null,"financial_revision":4,"logical_run":"run-1","logical_time":{"ticks_ns":1000,"timeline":"tl-core-recovery"},"mono_time":{"boot":"boot-test","ticks_ns":1000},"order_ref":null,"payload":{"actions":1,"decision_key":"f55b55d9b6ddb8dcc3dc9ee36e9cfac2b48687e7a45bda804ca078cb242f3dfa","next_client_ordinal":3,"orders":["176a848636348c900ce9c0952f086693df7ea3920d9b0ce3fa46210c7ed044ad"],"original_proposal":{"actions":[{"instrument":"BTCUSDT","kind":"PLACE_IOC","price":"100","product":"SPOT","qty":"1","side":"BUY","venue":"sim"}],"auth_generation":1,"cut_ref":{"apply_sequence":2,"available_at_ns":2,"digest":"faa8b816f6fdcbde2a2c040add8185703d651fa6922bdf382235a2fbeb3e1155","logical_time":{"ticks_ns":2,"timeline":"tl-core-recovery"},"occurred_at_ns":2,"original_deadline_ns":5000000002,"received_at_ns":2,"rules_version":"rules-1","schedule_digest":"5f72005e81c4ecbd5aa3588e80e3daf0df068ce0cf5638944508a0165fea609a","schema":"myrmeon-exact-cut/1","scope":"sim-BTCUSDT","source_generation":1,"source_identity":"sim-BTCUSDT:2"},"decision_key":{"decision_slot":1,"predecessor_revision":0,"schema":"myrmeon-decision/1","strategy_id":"s1","strategy_version":"1","trigger_digest":"b6e7aca480828ccb45d077b54c87cab430a182ed966ae652420cfc22c52e9eda"},"dependencies":[],"logical_run":"run-1","payload_digest":"598c0351f9305f21bd052c4929c3ce894afb33fcf4a438a191158827fc071627","predecessor_revision":0,"proposed_state_after_ref":"f39592393ef0859cb196a52693d2cea00fb2df784b3c04ae54aa7cadb8e562f8","schema":"myrmeon-decision-proposal/1","state_before_ref":"0000000000000000000000000000000000000000000000000000000000000000","strategy_instance":"s1","trigger_key":{"canonical_occurrence_key":"trade:1","channel":"trade","logical_run":"run-1","mode":"PAPER","schedule_digest":"5f72005e81c4ecbd5aa3588e80e3daf0df068ce0cf5638944508a0165fea609a","schema":"myrmeon-trigger/1","scope":"sim-BTCUSDT"}},"payload_digest":"598c0351f9305f21bd052c4929c3ce894afb33fcf4a438a191158827fc071627","receipt":{"accepted_cursor":6,"decision_key":"f55b55d9b6ddb8dcc3dc9ee36e9cfac2b48687e7a45bda804ca078cb242f3dfa","disposition":{"code":null,"disposition":"ACCEPTED"},"economic_revision":4,"order_refs":[{"auth_generation":1,"client_order_id":"acct.run-2","deadline_mono_ns":5000000002,"domain":"risk-sim","economic_revision":4,"instrument":"BTCUSDT","logical_order_id":"176a848636348c900ce9c0952f086693df7ea3920d9b0ce3fa46210c7ed044ad","logical_payload_digest":"598c0351f9305f21bd052c4929c3ce894afb33fcf4a438a191158827fc071627","mode":"PAPER","price":"100","product":"SPOT","qty":"1","reserved_cash":"100.1","reserved_qty":"0","risk_contract_version":"risk/1","side":"BUY","strategy_instance":"s1","venue":"sim"}],"schema":"myrmeon-decision-receipt/1"}},"payload_digest":"0dd708c6c14868a25333cf0eba65590e57942dbc06fbb7ee3c2dfb393c33a747","provenance":"economic-core","schema":"myrmeon-domain-event/1","sequence":5,"strategy_instance":"s1","stream_epoch":1,"type":"DECISION_ACCEPTED"}
{"attempt_ref":null,"auth_generation":1,"causal_refs":[],"domain_id":"risk-sim","event_id":"f157fd441d3eb1b7befe64e7a69cfa14af910779aab78796a3aa527989e63a08","fill_ref":null,"financial_revision":4,"logical_run":"run-1","logical_time":{"ticks_ns":1000,"timeline":"tl-core-recovery"},"mono_time":{"boot":"boot-test","ticks_ns":1000},"order_ref":"176a848636348c900ce9c0952f086693df7ea3920d9b0ce3fa46210c7ed044ad","payload":{"auth_generation":1,"client_order_id":"acct.run-2","close_only":false,"created_logical_ns":1000,"deadline_mono_ns":5000000002,"decision_key":"f55b55d9b6ddb8dcc3dc9ee36e9cfac2b48687e7a45bda804ca078cb242f3dfa","instrument":"BTCUSDT","order_id":"176a848636348c900ce9c0952f086693df7ea3920d9b0ce3fa46210c7ed044ad","price":"100","product":"SPOT","qty":"1","reduce_only":false,"reserved_cash":"100.1","reserved_qty":"0","side":"BUY","strategy":"s1","venue":"sim"},"payload_digest":"0fd3270d1932601c669f552c3b4860b85441eeeaf4d8fa570a537b4d788db284","provenance":"economic-core","schema":"myrmeon-domain-event/1","sequence":6,"strategy_instance":"s1","stream_epoch":1,"type":"ORDER_INSTALLED"}
"#;
    let events = rows.trim().lines().map(|row| {
        DomainEvent::from_json(&Json::parse(row).unwrap()).unwrap()
    }).collect();
    let epochs = captured_core_epochs(events);
    let mut fresh = core_fixture();
    for _ in 0..2 {
        let replay = replay_durable_epochs(&epochs, &mut fresh.core).unwrap();
        assert_eq!(replay.semantic_digest.hex(), "5a64a1107eade06ab8aadf520e875af1c3ed30e46a651f46bcb23737b6dc2b7f");
        assert_eq!(fresh.core.open_client_order_ids().len(), 1);
    }
}
