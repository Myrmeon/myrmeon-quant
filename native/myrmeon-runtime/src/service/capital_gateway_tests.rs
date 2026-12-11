use super::*;
use myrmeon_core::fixed::{Cash, Price, Qty};
use myrmeon_core::ids::{ClientOrderId, InstrumentId, Product, Side, VenueId};
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

struct CountWrites(AtomicUsize);

impl VenueTransport for CountWrites {
    fn send_order(&self, _message: &Json, first: &mut FirstWrite<'_>) -> std::io::Result<()> {
        first(&mut || {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(1)
        })?;
        Ok(())
    }

    fn endpoint(&self) -> String {
        "controlled-writer".into()
    }
}

struct PauseFirst {
    id: LogicalOrderId,
    paused: mpsc::Sender<()>,
    release: Mutex<mpsc::Receiver<()>>,
}

impl WriterBarrier for PauseFirst {
    fn reached(&self, point: WriterBarrierPoint, order: &ApprovedOrderRef) {
        if point == WriterBarrierPoint::BeforeFirstWrite && order.logical_order_id == self.id {
            self.paused.send(()).unwrap();
            self.release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
        }
    }
}

fn approved(strategy: &StrategyId, name: &str) -> ApprovedOrderRef {
    ApprovedOrderRef {
        buy_budget: None,
        native_order: None,
        perp_estimate: None,
        close_authority_ref: None,
        mode: Mode::LiveControlled,
        domain: RiskDomainId::new("capital-test").unwrap(),
        logical_order_id: LogicalOrderId(Digest::of(name.as_bytes())),
        client_order_id: ClientOrderId::from_encoded(name).unwrap(),
        logical_payload_digest: Digest::of(name.as_bytes()),
        economic_revision: 1,
        deadline_mono_ns: i64::MAX,
        auth_generation: 1,
        risk_contract_version: "risk/1".into(),
        strategy_instance: strategy.clone(),
        venue: VenueId::new("binance-spot").unwrap(),
        instrument: InstrumentId::new("BTCUSDT").unwrap(),
        product: Product::Spot,
        side: Side::Buy,
        price: Price::parse("101").unwrap(),
        qty: Qty::parse("1").unwrap(),
        reserved_cash: Cash::parse("101").unwrap(),
        reserved_qty: Qty::ZERO,
        perp_options: Default::default(),
        reserved_fee: Cash::ZERO,
    }
}

#[test]
fn replaced_capital_lease_is_fenced_inside_first_write() {
    let strategy = StrategyId::new("stable-book").unwrap();
    let old = approved(&strategy, "old");
    let new = approved(&strategy, "new");
    let missing = approved(&strategy, "missing");
    let expired = approved(&strategy, "expired");
    let (paused_tx, paused) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let config = GatewayWriterConfig::new(
        "gw-capital-boundary",
        Mode::LiveControlled,
        "acct",
        "controlled-writer",
    )
    .with_test_barrier(Arc::new(PauseFirst {
        id: old.logical_order_id,
        paused: paused_tx,
        release: Mutex::new(release_rx),
    }));
    let venue = Arc::new(CountWrites(AtomicUsize::new(0)));
    let (events_tx, events) = mpsc::channel();
    let clock = AuthorityClockHandle::new("capital-boundary");
    let writer = GatewayWriter::spawn(
        config,
        venue.clone(),
        clock,
        Box::new(move |event| {
            let _ = events_tx.send(event);
        }),
    );
    let lease_one = Digest::of(b"lease-one");
    let lease_two = Digest::of(b"lease-two");
    let expiry = crate::jsonutil::now_ns() + 5_000_000_000;
    writer.bind_capital_lease(&strategy, lease_one, expiry, None);
    assert_eq!(
        writer.submit_with_capital_lease(old.clone(), None, 0, Some(lease_one)),
        SubmitAttemptOutcome::PendingHandoff
    );
    paused.recv_timeout(Duration::from_secs(5)).unwrap();
    writer.close_capital_lease(&strategy);
    writer.bind_capital_lease(&strategy, lease_two, expiry, None);
    release.send(()).unwrap();
    assert_eq!(
        writer.submit_with_capital_lease(missing.clone(), None, 0, None),
        SubmitAttemptOutcome::PendingHandoff
    );
    assert_eq!(
        writer.submit_with_capital_lease(new.clone(), None, 0, Some(lease_two)),
        SubmitAttemptOutcome::PendingHandoff
    );

    let mut dispositions = Vec::new();
    for _ in 0..4 {
        let GatewayEvent::Fact(fact) = events.recv_timeout(Duration::from_secs(5)).unwrap() else {
            panic!("expected actual writer transport fact");
        };
        dispositions.push((fact.logical_order_id, fact.kind));
    }
    assert_eq!(
        dispositions,
        vec![
            (old.logical_order_id, TransportKind::ProvenNotSent),
            (missing.logical_order_id, TransportKind::ProvenNotSent),
            (new.logical_order_id, TransportKind::WriterStarted),
            (new.logical_order_id, TransportKind::HandedOff),
        ]
    );
    assert_eq!(venue.0.load(Ordering::Relaxed), 1);

    let expired_lease = Digest::of(b"expired-lease");
    writer.bind_capital_lease(&strategy, expired_lease, crate::jsonutil::now_ns() - 1, None);
    assert_eq!(
        writer.submit_with_capital_lease(expired.clone(), None, 0, Some(expired_lease)),
        SubmitAttemptOutcome::PendingHandoff
    );
    let GatewayEvent::Fact(fact) = events.recv_timeout(Duration::from_secs(5)).unwrap() else {
        panic!("expected expired placement disposition");
    };
    assert_eq!(
        (fact.logical_order_id, fact.kind),
        (expired.logical_order_id, TransportKind::ProvenNotSent)
    );
    {
        let gate = writer.lock_gate();
        let enqueue_grant = gate.grant_for(&strategy);
        let clock = writer.clock.now();
        assert_eq!(
            gate.authority_blocker(&new, &writer.lane(), 1, enqueue_grant, None, true, &clock),
            None
        );
    }
    assert_eq!(venue.0.load(Ordering::Relaxed), 1);
}
