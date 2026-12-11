use super::{VenueMarketCommand, VenueMarketWriter};
use crate::{
    adapter::{VenueAdapter, VenueAdapterConfig, VenueAdapterEvent},
    gateway::{
        GatewayEvent, GatewayWriter, GatewayWriterConfig, NotSentReason, SubmitAttemptOutcome,
        WriterBarrier, WriterBarrierPoint,
    },
    market_publication::MarketTicket,
    protocol,
};
use myrmeon_core::{
    core::cut_ref,
    event::{ApprovedOrderRef, Level, MarketCut, TransportKind},
    fixed::{Cash, Price, Qty},
    ids::{
        ClientOrderId, Digest, InstrumentId, LogicalOrderId, Mode, Product, RiskDomainId, Side,
        StrategyId, VenueId,
    },
    json::Json,
    perp::PerpOrderOptions,
    time::{AuthorityClock, AuthorityClockHandle, TimelineId},
};
use myrmeon_platform::ipc::{handshake_server, read_frame, write_frame};
use std::{
    net::{Shutdown, TcpListener},
    sync::{mpsc, Arc},
    thread,
    time::Duration,
};

const LIMIT: Duration = Duration::from_secs(4);

struct Claimed(mpsc::Sender<()>);
impl WriterBarrier for Claimed {
    fn reached(&self, point: WriterBarrierPoint, _: &ApprovedOrderRef) {
        if point == WriterBarrierPoint::ClaimAfterSendBefore {
            self.0.send(()).unwrap();
        }
    }
}

fn book(symbol: &str, generation: u64, seq: u64, price: &str) -> MarketCut {
    let mut cut = cut_ref(
        &format!("sim-{symbol}"),
        seq,
        &TimelineId::new("test").unwrap(),
    )
    .unwrap();
    cut.source_generation = generation;
    MarketCut {
        venue: VenueId::new("sim").unwrap(),
        instrument: InstrumentId::new(symbol).unwrap(),
        cut_ref: cut,
        bids: vec![Level {
            price: Price::parse("90").unwrap(),
            qty: Qty::parse("4").unwrap(),
        }],
        asks: vec![Level {
            price: Price::parse(price).unwrap(),
            qty: Qty::parse("4").unwrap(),
        }],
        last_price: Some(Price::parse(price).unwrap()),
    }
}

fn order(n: u64, deadline: i64) -> ApprovedOrderRef {
    ApprovedOrderRef {
        buy_budget: None,
        native_order: None,
        perp_estimate: None,
        close_authority_ref: None,
        mode: Mode::Paper,
        domain: RiskDomainId::new("fixture-risk").unwrap(),
        logical_order_id: LogicalOrderId(Digest::of(&n.to_le_bytes())),
        client_order_id: ClientOrderId::new("sss", n).unwrap(),
        logical_payload_digest: Digest::of(b"approved"),
        economic_revision: 1,
        deadline_mono_ns: deadline,
        auth_generation: 1,
        risk_contract_version: "risk/1".into(),
        strategy_instance: StrategyId::new("fixture").unwrap(),
        venue: VenueId::new("sim").unwrap(),
        instrument: InstrumentId::new("BTCUSDT").unwrap(),
        product: Product::Spot,
        side: Side::Buy,
        price: Price::parse("102").unwrap(),
        qty: Qty::parse("1").unwrap(),
        reserved_cash: Cash::parse("102").unwrap(),
        reserved_qty: Qty::ZERO,
        reserved_fee: Cash::ZERO,
        perp_options: PerpOrderOptions::default(),
    }
}

#[derive(Debug, PartialEq, Clone, Copy)]
enum Case {
    Written,
    Stop,
    Disconnect,
    Deadline,
    Missing,
}

fn exercise(case: Case) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (connected, socket) = mpsc::channel();
    let (seen, wire) = mpsc::channel();
    let peer = thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        handshake_server(&mut sock, "fixture", "boot").unwrap();
        write_frame(
            &mut sock,
            &protocol::message(protocol::WELCOME).set("instrument_frames_v1", Json::Bool(true)),
        )
        .unwrap();
        connected.send(sock.try_clone().unwrap()).unwrap();
        let mut tape = Vec::new();
        while let Ok(frame) = read_frame(&mut sock) {
            tape.push(frame.clone());
            seen.send(frame).unwrap();
        }
        tape
    });
    let (disconnected, closed) = mpsc::channel();
    let adapter = VenueAdapter::connect(
        &VenueAdapterConfig::new(&address, "fixture", "boot", "publication"),
        Box::new(move |event| {
            if matches!(event,VenueAdapterEvent::Error{ref code,..} if code=="VENUE_DISCONNECTED") {
                let _ = disconnected.send(());
            }
            true
        }),
    )
    .unwrap();
    let remote = socket.recv_timeout(LIMIT).unwrap();
    let transport = adapter.transport();
    let publisher = VenueMarketWriter::spawn(adapter);
    let clock = AuthorityClockHandle::new("boot");
    let (claim, claimed) = mpsc::channel();
    let mut config =
        GatewayWriterConfig::new("sss-writer", Mode::Paper, "fixture-account", address)
            .with_test_barrier(Arc::new(Claimed(claim)));
    config.require_simulated_market = true;
    let (tx, facts) = mpsc::channel();
    let mut gateway = GatewayWriter::spawn(
        config,
        transport,
        clock.clone(),
        Box::new(move |e| {
            if let GatewayEvent::Fact(f) = e {
                tx.send(f).unwrap();
            }
        }),
    );
    // The same symbol from the previous generation and another symbol both already have higher sequence numbers.
    let prior = book("BTCUSDT", 1, 99, "110");
    let other = book("ETHUSDT", 2, 100, "180");
    let submit_book =
        |cut: &MarketCut| publisher.publish(cut, protocol::execution_price_ref(cut, Product::Spot), false);
    submit_book(&prior);
    let other_ticket = submit_book(&other);
    assert_eq!(
        wire.recv_timeout(LIMIT).unwrap().int_field("seq").unwrap(),
        99
    );
    assert_eq!(
        wire.recv_timeout(LIMIT)
            .unwrap()
            .str_field("instrument")
            .unwrap(),
        "ETHUSDT"
    );
    let (arrived, paused) = mpsc::channel();
    let (resume, go) = mpsc::channel();
    publisher
        .tx
        .as_ref()
        .unwrap()
        .send(VenueMarketCommand::Pause(arrived, go))
        .unwrap();
    paused.recv_timeout(LIMIT).unwrap();
    let cut = book("BTCUSDT", 2, 1, "100");
    let ticket = submit_book(&cut);
    let reference = ticket.reference();
    let deadline = if case == Case::Deadline {
        clock.now().ticks_ns + 150_000_000
    } else {
        i64::MAX
    };
    let approved = order(1, deadline);
    let (mut kinds, mut evidence) = (Vec::new(), Vec::new());
    let mut receive = |kind: TransportKind, reason: Option<NotSentReason>| {
        let f = facts.recv_timeout(LIMIT).unwrap();
        assert_eq!(f.kind, kind);
        if let Some(r) = reason {
            assert_eq!(f.wire_digest, r.wire_digest());
        }
        kinds.push(kind);
        evidence.push(f.to_json());
    };
    if case == Case::Missing {
        let (stale, receipt) = MarketTicket::pending(
            Arc::from("an older connection"),
            approved.instrument.clone(),
            reference,
        );
        receipt.written();
        for (n, ticket) in (1..).zip([None, Some(other_ticket), Some(stale)]) {
            assert_eq!(
                gateway.submit_for_market(order(n, deadline), ticket, clock.now().ticks_ns),
                SubmitAttemptOutcome::PendingHandoff
            );
            claimed.recv_timeout(LIMIT).unwrap();
            receive(
                TransportKind::ProvenNotSent,
                Some(NotSentReason::MarketNotWritten),
            );
        }
    } else {
        assert_eq!(
            gateway.submit_for_market(approved.clone(), Some(ticket), clock.now().ticks_ns),
            SubmitAttemptOutcome::PendingHandoff
        );
        claimed.recv_timeout(LIMIT).unwrap();
        assert!(wire.recv_timeout(Duration::from_millis(35)).is_err());
        assert!(facts.try_recv().is_err());
        match case {
            Case::Stop => {
                gateway.stop_strategy(&approved.strategy_instance, "qualification");
                assert_eq!(gateway.resume_strategy(&approved.strategy_instance), 1);
                receive(
                    TransportKind::ProvenNotSent,
                    Some(NotSentReason::StopClosed),
                );
            }
            Case::Disconnect => {
                remote.shutdown(Shutdown::Both).unwrap();
                closed.recv_timeout(LIMIT).unwrap();
            }
            Case::Deadline => receive(
                TransportKind::ProvenNotSent,
                Some(NotSentReason::DeadlineExpired),
            ),
            _ => {}
        }
    }
    resume.send(()).unwrap();
    if case == Case::Disconnect {
        receive(
            TransportKind::ProvenNotSent,
            Some(NotSentReason::MarketNotWritten),
        );
    } else {
        let market = wire.recv_timeout(LIMIT).unwrap();
        assert_eq!(market.str_field("type").unwrap(), protocol::VENUE_MARKET);
        assert_eq!(
            market.str_field("execution_market_ref").unwrap(),
            reference.hex()
        );
        if case == Case::Written {
            let order = wire.recv_timeout(LIMIT).unwrap();
            assert_eq!(order.str_field("type").unwrap(), protocol::VENUE_ORDER);
            assert_eq!(
                order.str_field("execution_market_ref").unwrap(),
                reference.hex()
            );
            receive(TransportKind::WriterStarted, None);
            receive(TransportKind::HandedOff, None);
        }
    }
    gateway.shutdown();
    // Half-close the peer's report side while its independent reader drains every
    // already-written client frame to EOF, including any unexpected extra order.
    let _=remote.shutdown(Shutdown::Write);
    publisher.shutdown();
    let tape = peer.join().unwrap();
    assert_eq!(
        tape.iter()
            .filter(|f| f.str_field("type").unwrap() == protocol::VENUE_ORDER)
            .count(),
        usize::from(case == Case::Written)
    );
    if let Some(path) = std::env::var_os("MYRMEON_SSS_PUBLICATION_EVIDENCE") {
        let dir = std::path::PathBuf::from(path);
        std::fs::create_dir_all(&dir).unwrap();
        let record = Json::object()
            .set("case", Json::str(format!("{case:?}")))
            .set("required_ref", Json::str(reference.hex()))
            .set("peer_frames", Json::array(tape.clone()))
            .set("gateway_facts", Json::array(evidence));
        crate::jsonutil::save(&dir.join(format!("{case:?}.json")), &record).unwrap();
    }
    println!(
        "SSS {case:?}: independent peer frames={} orders={} Gateway={kinds:?}",
        tape.len(),
        usize::from(case == Case::Written)
    );
}

#[test]
fn exact_market_precedes_first_order_frame() {
    exercise(Case::Written);
}
#[test]
fn stopped_grant_wakes_before_market_thread_resumes() {
    exercise(Case::Stop);
}
#[test]
fn deadline_expires_while_market_thread_is_paused() {
    exercise(Case::Deadline);
}
#[test]
fn failed_market_write_after_disconnect_proves_zero_order_bytes() {
    exercise(Case::Disconnect);
}
#[test]
fn missing_foreign_symbol_and_old_connection_cannot_authorize_order() {
    exercise(Case::Missing);
}

#[test]
fn bounded_publication_pressure_preserves_wire_prefix_and_urgent_stop() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (connected, socket) = mpsc::channel();
    let (seen, wire) = mpsc::channel();
    let peer = thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        handshake_server(&mut sock, "fixture", "boot").unwrap();
        write_frame(&mut sock, &protocol::message(protocol::WELCOME)
            .set("instrument_frames_v1", Json::Bool(true))).unwrap();
        connected.send(sock.try_clone().unwrap()).unwrap();
        while let Ok(frame) = read_frame(&mut sock) {
            seen.send(frame).unwrap();
        }
    });
    let adapter = VenueAdapter::connect(
        &VenueAdapterConfig::new(&address, "fixture", "boot", "bounded-publication"),
        Box::new(|_| true),
    ).unwrap();
    let remote = socket.recv_timeout(LIMIT).unwrap();
    let transport = adapter.transport();
    let publisher = VenueMarketWriter::spawn(adapter);
    let clock = AuthorityClockHandle::new("boot");
    let (claim, claimed) = mpsc::channel();
    let mut config = GatewayWriterConfig::new("pressure-writer", Mode::Paper, "fixture-account", address)
        .with_test_barrier(Arc::new(Claimed(claim)));
    config.require_simulated_market = true;
    let (tx, facts) = mpsc::channel();
    let mut gateway = GatewayWriter::spawn(config, transport, clock.clone(), Box::new(move |event| {
        if let GatewayEvent::Fact(fact) = event { tx.send(fact).unwrap(); }
    }));
    let (arrived, paused) = mpsc::channel();
    let (resume, go) = mpsc::channel();
    publisher.tx.as_ref().unwrap().send(VenueMarketCommand::Pause(arrived, go)).unwrap();
    paused.recv_timeout(LIMIT).unwrap();
    let publish = |sequence, baseline| {
        let cut = book("BTCUSDT", 2, sequence, "100");
        publisher.publish(&cut, protocol::execution_price_ref(&cut, Product::Spot), baseline)
    };
    let cap = crate::adapter::VENUE_MARKET_CAPACITY as u64;
    let first_ticket = publish(1, false);
    for sequence in 2..=cap { publish(sequence, false); }
    let rejected = publish(cap + 1, false);
    let expected = order(1, i64::MAX);
    assert_eq!(gateway.submit_for_market(expected.clone(), Some(first_ticket), clock.now().ticks_ns),
        SubmitAttemptOutcome::PendingHandoff);
    claimed.recv_timeout(LIMIT).unwrap();
    gateway.stop_strategy(&expected.strategy_instance, "bounded publication pressure");
    let stopped = facts.recv_timeout(LIMIT).unwrap();
    assert_eq!(stopped.kind, TransportKind::ProvenNotSent);
    assert_eq!(stopped.wire_digest, NotSentReason::StopClosed.wire_digest());
    assert_eq!(gateway.resume_strategy(&expected.strategy_instance), 1);
    assert_eq!(gateway.submit_for_market(order(2, i64::MAX), Some(rejected), clock.now().ticks_ns),
        SubmitAttemptOutcome::PendingHandoff);
    claimed.recv_timeout(LIMIT).unwrap();
    let not_written = facts.recv_timeout(LIMIT).unwrap();
    assert_eq!(not_written.kind, TransportKind::ProvenNotSent);
    assert_eq!(not_written.wire_digest, NotSentReason::MarketNotWritten.wire_digest());
    assert!(wire.try_recv().is_err());
    let status = publisher.status_json();
    assert_eq!(status.int_field("queued").unwrap(), cap as i64);
    assert_eq!(status.int_field("capacity_rejections").unwrap(), 1);
    resume.send(()).unwrap();
    for sequence in 1..=cap {
        let frame = wire.recv_timeout(LIMIT).unwrap();
        assert_eq!(frame.str_field("type").unwrap(), protocol::VENUE_MARKET);
        assert_eq!(frame.int_field("seq").unwrap(), sequence as i64);
    }
    publish(cap + 2, false);
    publish(cap + 3, true);
    let baseline = wire.recv_timeout(LIMIT).unwrap();
    assert_eq!(baseline.int_field("seq").unwrap(), (cap + 3) as i64);
    assert!(baseline.bool_field("new_liquidity_baseline").unwrap());
    assert_eq!(publisher.status_json().int_field("baseline_rejections").unwrap(), 1);
    gateway.shutdown();
    let _ = remote.shutdown(Shutdown::Write);
    publisher.shutdown();
    peer.join().unwrap();
    assert!(wire.try_recv().is_err());
    println!("paused Venue writer: {cap} accepted frames drained in wire order, STOP and MarketNotWritten before resume");
}
