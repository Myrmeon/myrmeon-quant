// Local control tests. No sockets, credentials, venue clients or Journal service.
use super::*;
use crate::account_watch::Snapshot;
use gateway::{FirstWrite, GatewayWriter, GatewayWriterConfig, VenueTransport};
use myrmeon_core::cancel::CancelIntent;
use myrmeon_core::event::{ApprovedOrderRef, JournalAck, TransportKind, VenueReportKind};
use myrmeon_core::ids::SendAttemptId;
use myrmeon_core::native_order::NativeOrder;
use myrmeon_core::strategy::ExecutionAuthorization;

const CONTRACT: &str = "operator-sim";
const JOURNAL: &str = "sim-journal";
const CLAIM: &str = "synthetic-outcome";

struct Venue(mpsc::Sender<String>, bool);

impl VenueTransport for Venue {
    fn endpoint(&self) -> String {
        "memory".into()
    }

    fn send_order(&self, _: &Json, first: &mut FirstWrite<'_>) -> std::io::Result<()> {
        assert!(self.1, "operator control must never place an order");
        first(&mut || {
            self.0.send("simulated-placement".into()).unwrap();
            Ok(1)
        })?;
        Ok(())
    }

    fn send_cancel(
        &self,
        intent: &CancelIntent,
        first: &mut FirstWrite<'_>,
    ) -> std::io::Result<()> {
        first(&mut || {
            self.0
                .send(intent.native_order_id().unwrap().to_owned())
                .unwrap();
            Ok(1)
        })?;
        Ok(())
    }
}

// The real STOP path verifies an on-disk revocation. Drop the runtime (including its
// diagnostics writer) before cleaning up the fixture's private directory.
struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        for file in ["stop.json", "status.json", "status.management.log"] {
            let _ = std::fs::remove_file(self.0.join(file));
        }
        let _ = std::fs::remove_dir(&self.0);
    }
}

struct Sim {
    rt: Runtime,
    wire: mpsc::Receiver<JournalWire>,
    cancels: mpsc::Receiver<String>,
    _scratch: Scratch,
}

impl Sim {
    fn new(exit: bool) -> Self {
        Self::opening(exit, None)
    }

    fn opening(exit: bool, inventory: Option<(Cash, Cash)>) -> Self {
        Self::fixture(exit, inventory, false)
    }

    fn fixture(exit: bool, inventory: Option<(Cash, Cash)>, allow_strategy_sale: bool) -> Self {
        Self::product_fixture(
            Product::PredictionClaim,
            exit,
            inventory,
            allow_strategy_sale,
        )
    }

    fn product_fixture(
        product: Product,
        exit: bool,
        inventory: Option<(Cash, Cash)>,
        allow_strategy_sale: bool,
    ) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "myrmeon-operator-{}-{}-{}",
            std::process::id(),
            jsonutil::now_ns(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).unwrap();
        let scratch = Scratch(dir);
        let claim = product == Product::PredictionClaim;
        let mut config = service_config(
            "operator",
            "synthetic",
            if claim { CLAIM } else { "BTCUSDT" },
        );
        config.stop_file = scratch.0.join("stop.json");
        config.status_file = scratch.0.join("status.json");
        config.mode = Mode::LiveControlled;
        config.product = product;
        if claim {
            config.venue_name = "polymarket".into();
            config.polymarket = Some(Json::object());
            config.base = CLAIM.into();
            config.quote = "pUSD".into();
        } else {
            config.venue_name = "binance".into();
            config.risk_contract_version = myrmeon_core::core::POSITION_RISK_VERSION.into();
            config.limits.max_position_notional = Cash::parse("200").unwrap();
            config.limits.max_open_orders = 1;
            // Parse the controlled adapter configuration only. No client is constructed.
            config.binance = crate::binance::NativeConfig::parse(
                &Json::object()
                    .set("adapter", Json::str("BINANCE_NATIVE_LOOPBACK"))
                    .set("addr", Json::str("127.0.0.1:1"))
                    .set("ca_der", Json::str("unused"))
                    .set("fixture_credentials", Json::str("unused")),
            )
            .unwrap();
        }
        config.allocations[0].1 = config.quote.clone();
        config.balances[0].0 = config.quote.clone();
        let owner = strategy_of(&config);
        if let Some((qty, cost)) = inventory {
            config.balances.push((config.base.clone(), qty));
            config
                .inventory
                .push((owner.as_str().into(), config.base.clone(), qty, cost));
        }
        config.execution_authorizations.push(
            ExecutionAuthorization::new(
                CONTRACT,
                owner.clone(),
                "1",
                Digest::of(b"sim"),
                config.order_deadline_ns,
                1,
            )
            .unwrap(),
        );
        let mut risk = Json::object().set("manual_operator", Json::str(CONTRACT));
        if exit {
            if !claim {
                risk = risk
                    .set("refresh_ms", Json::int(5000))
                    .set("valid_ms", Json::int(10000));
            }
            risk = risk.set("account_watch", Json::Bool(true)).set(
                "manual_exit",
                Json::object()
                    .set("max_attempts", Json::int(2))
                    .set("interval_ms", Json::int(100))
                    .set("timeout_ms", Json::int(60000)),
            );
        }
        config.execution_risk = Some(risk);
        let (domains, mut lanes, timeline) = install_lanes(std::slice::from_ref(&config)).unwrap();
        let risk_domain = lanes.pop().unwrap();
        let authority = AuthorityClockHandle::new("operator-sim");
        let (tx, cancels) = mpsc::channel();
        let gateway = GatewayWriter::spawn(
            GatewayWriterConfig::new("sim", config.mode, config.account.clone(), "memory")
                .with_risk_domain(risk_domain.clone())
                .with_authorized_strategies([owner.as_str().to_owned()]),
            Arc::new(Venue(tx, allow_strategy_sale)),
            authority.clone(),
            Box::new(|_| {}),
        );
        let (journal_tx, wire) = mpsc::sync_channel(1);
        let mut journal = JournalOutbox::new(format!("domain:{}", config.risk_domain), 1);
        journal
            .session_started(
                &protocol::message(protocol::WELCOME).set("session", Json::str(JOURNAL)),
            )
            .unwrap();
        let mut rt = Runtime {
            #[cfg(feature = "interval")]
            interval_paper: None,
            #[cfg(feature = "interval")]
            series_worker: None,
            #[cfg(all(feature = "interval", feature = "polymarket-native"))]
            rolling: None,
            protection: Default::default(),
            stop_durability: None,
            faults: faults::Context::beside(&config.status_file, None, None, None),
            journal_incident: None,
            journal_wait_since: None,
            margin_read_only: false,
            lifecycle: None,
            capital_owner: None,
            diagnostics: Diagnostics::new(),
            groups: Vec::new(),
            config,
            domains,
            risk_domain,
            sessions: BTreeMap::new(),
            worker_by_strategy: BTreeMap::new(),
            worker_inputs: BTreeMap::new(),
            durable_workers: BTreeMap::new(),
            checkpoint_verify_tx: mpsc::sync_channel(1).0,
            final_stops: BTreeMap::new(),
            durable_fences: BTreeMap::new(),
            restart_grants: BTreeMap::new(),
            single_execution: None,
            idle_revisions: None,
            operator_cancel: None,
            personal: Default::default(), personal_gateway: Default::default(),
            #[cfg(feature = "interval")]
            pending_series: VecDeque::new(),
            execution_books: BTreeMap::new(),
            paper_mark: None,
            paper_stop_witness: None,
            execution_book_sources: BTreeMap::new(),
            execution_prices: Default::default(),
            last_cut_seq: 0,
            last_cut_seq_by_scope: BTreeMap::new(),
            last_cut_ref_by_scope: BTreeMap::new(),
            authorized_sources: Vec::new(),
            reader_sources: BTreeMap::new(),
            source_bindings: BTreeMap::new(),
            market_stats: Default::default(),
            reader_ingress: Default::default(),
            economic_publisher: None,
            start_mono: authority.now().ticks_ns,
            start_wall: authority.utc_now_ns(),
            authority,
            timeline,
            journal,
            journal_tx,
            journal_awaiting_ack: false,
            journal_blocked: false,
            journal_deferred: Vec::new(),
            journal_invalid_batch: false,
            journal_retry_after: None,
            journal_ack_rejections: BTreeMap::new(),
            gateway,
            venue_market: None,
            stopped: false,
            send_control: "AUTHORIZED",
            stopped_strategies: BTreeSet::new(),
            gateway_reconciled_prefix: None,
            gateway_disconnected: false,
            historical_read_pending: false,
            backpressure: false,
            next_session: 1,
            logical_horizon: 0,
            pending_events: 0,
            admission_rejects: BTreeMap::new(),
            decision_refusals: Default::default(),
            last_status_write: Instant::now(),
            economic_restore_complete: true,
            restore: RestoreState {
                epoch: 1,
                restore_complete: true,
                ..Default::default()
            },
            trace: None,
            max_book_age_ns: None,
            run_id: "operator-sim".into(),
        };
        // Mirror handle_worker_install for strategies requesting economic inputs.
        let before = rt.core().semantic_digest();
        rt.core_mut().restore_managed_lot_basis(&owner).unwrap();
        assert_eq!(rt.core().semantic_digest(), before);
        observe(
            &mut rt,
            "10000",
            inventory.map_or(Cash::ZERO, |(qty, _)| qty),
        );
        Self {
            rt,
            wire,
            cancels,
            _scratch: scratch,
        }
    }

    // Acknowledge only the batch actually handed to the mock Journal transport.
    fn ack(&mut self) {
        let JournalWire::Append(frame) = self.wire.try_recv().unwrap() else {
            panic!("missing Journal append");
        };
        let (stream_id, epoch, events) = protocol::journal_append_from(&frame).unwrap();
        let last = events.last().unwrap();
        let frame = protocol::journal_ack_message(&JournalAck {
            session_id: JOURNAL.into(),
            stream_id,
            epoch,
            received_prefix: last.sequence,
            durable_prefix: last.sequence,
            verified_digest: last.event_id,
        });
        handle_journal_ack_frame(&mut self.rt, &frame);
        assert_eq!(self.rt.journal.durable_prefix(), last.sequence);
    }

    fn status(&mut self) -> Json {
        operator::dispatch(&mut self.rt, &command(0, request("STATUS"))).unwrap()
    }
}

fn observe(rt: &mut Runtime, cash: &str, held: Cash) {
    let mut snapshot = Snapshot::default();
    snapshot
        .balance(&rt.config.quote, Cash::parse(cash).unwrap(), Cash::ZERO)
        .unwrap();
    if rt.config.product == Product::Perpetual {
        snapshot.margin = Some(Cash::ZERO);
        snapshot.mark = Some(Cash::parse("100").unwrap());
        if !held.is_zero() {
            snapshot
                .positions
                .insert((rt.config.instrument.clone(), "BOTH".into()), held);
            snapshot.margin = Some(Cash::parse("10").unwrap());
        }
    } else {
        snapshot.balance(&rt.config.base, held, Cash::ZERO).unwrap();
    }
    protection::init(rt, Some(Box::new(move |_| Ok(snapshot.clone())))).unwrap();
}

fn await_match(rt: &mut Runtime) {
    let until = Instant::now() + Duration::from_secs(5);
    while !rt.protection.restart_matched(rt) {
        assert!(
            Instant::now() < until,
            "simulated snapshot did not reconcile"
        );
        protection::tick(rt);
        thread::yield_now();
    }
}

fn request(op: &str) -> Json {
    Json::object()
        .set("contract", Json::str(CONTRACT))
        .set("operation", Json::str(op))
}

fn command(id: u32, req: Json) -> Json {
    Json::object()
        .set("principal", Json::str("private-operator"))
        .set("command_id", Json::str(format!("{id:032x}")))
        .set("request", req)
}

fn revised(op: &str, view: &Json) -> Json {
    request(op).set("revision", view.get("revision").unwrap().clone())
}

#[test]
fn operator_reduction_rejects_wrong_scope_stale_revision_and_conflicting_replay() {
    let mut sim = Sim::new(false);
    let initial = sim.status();
    assert_eq!(initial.str_field("contract"), Ok(CONTRACT));
    assert_eq!(initial.bool_field("reducing"), Ok(false));
    assert_eq!(initial.bool_field("exit_supported"), Ok(false));
    let req = revised("REDUCE_ONLY", &initial);
    let reduce = command(1, req.clone());
    let rt = &mut sim.rt;
    let buy = resting_claim(rt, 0, Side::Buy);
    assert!(!rt.protection.deny(rt.core(), &buy, &rt.authority.now()));
    for wrong in [
        reduce.clone().set("principal", Json::str("other")),
        command(1, req.clone().set("contract", Json::str("operator-other"))),
        reduce.clone().set("command_id", Json::str("invalid")),
    ] {
        assert!(matches!(
            operator::dispatch(rt, &wrong),
            Err(EconError::Unsupported("MANUAL_CONTRACT_SCOPE_MISMATCH"))
        ));
    }
    let close = command(2, revised("CLOSE_AND_STOP", &initial));
    assert!(matches!(
        operator::dispatch(rt, &close),
        Err(EconError::Unsupported(
            "APPROVED_EXIT_RULE_AND_AUTHORITY_REQUIRED"
        ))
    ));
    assert_eq!(rt.core().seq(), 0);

    let pending = operator::dispatch(rt, &reduce).unwrap();
    assert_eq!(pending.bool_field("reducing"), Ok(true));
    assert_eq!(pending.bool_field("reduction_durable"), Ok(false));
    assert_ne!(pending.str_field("revision"), initial.str_field("revision"));
    assert!(rt.protection.reducing(&strategy_of(&rt.config)));
    assert!(rt.protection.deny(rt.core(), &buy, &rt.authority.now()));
    assert!(matches!(
        operator::dispatch(rt, &command(3, req)),
        Err(EconError::Unsupported("STALE_CONTRACT_REFRESH_REQUIRED"))
    ));
    assert!(matches!(
        operator::dispatch(rt, &command(1, revised("CLOSE_AND_STOP", &pending))),
        Err(EconError::Unsupported("OPERATOR_COMMAND_CONFLICT"))
    ));
    assert_eq!(
        operator::dispatch(rt, &reduce)
            .unwrap()
            .bool_field("replayed"),
        Ok(true)
    );
    assert_eq!(rt.core().seq(), 1);
    sim.ack();
    let durable = sim.status();
    assert_eq!(durable.bool_field("reduction_durable"), Ok(true));
    assert_eq!(durable.bool_field("draining"), Ok(false));
    assert_eq!(sim.rt.gateway.attempted_count(), 0);
}

#[test]
fn operator_reviewed_stop_cannot_override_a_later_personal_decision() {
    let mut sim = Sim::new(false);
    let initial = sim.status();
    let draft = command(2, revised("EMERGENCY_STOP", &initial));
    let change = command(1, revised("REDUCE_ONLY", &initial));
    operator::dispatch(&mut sim.rt, &change).unwrap();
    sim.ack();
    assert!(matches!(
        operator::dispatch(&mut sim.rt, &draft),
        Err(EconError::Unsupported("STALE_CONTRACT_REFRESH_REQUIRED"))
    ));
    assert!(!sim.rt.gateway.is_stopped());
    let approved = command(3, revised("EMERGENCY_STOP", &sim.status()));
    let reply = operator::dispatch(&mut sim.rt, &approved).unwrap();
    assert_eq!(reply.bool_field("stopped"), Ok(true));
}

#[test]
fn operator_emergency_stop_during_restore_is_durable_and_idempotent() {
    let mut sim = Sim::new(false);
    sim.rt.economic_restore_complete = false;
    sim.rt.journal_blocked = true;
    let incomplete = sim.status();
    assert_eq!(incomplete.get("orders"), Some(&Json::Null));
    assert_eq!(incomplete.get("balances"), Some(&Json::Null));
    let stop = command(1, request("EMERGENCY_STOP"));
    let rt = &mut sim.rt;
    let reply = operator::dispatch(rt, &stop).unwrap();
    assert_eq!(reply.bool_field("stopped"), Ok(true));
    assert_eq!(reply.bool_field("stop_durable"), Ok(true));
    assert_eq!(reply.str_field("send_control"), Ok("PARENT_STOP"));
    assert_eq!(reply.bool_field("retirement_verified"), Ok(false));
    assert!(rt.gateway.is_stopped() && rt.core().is_stopped());
    let seq = rt.core().seq();
    assert!(seq > rt.journal.durable_prefix());
    let saved = jsonutil::load(&rt.config.stop_file).unwrap();
    assert_eq!(saved.uint_field::<u64>("economic_stop_sequence"), Ok(seq));
    assert_eq!(
        operator::dispatch(rt, &stop)
            .unwrap()
            .bool_field("stop_durable"),
        Ok(true)
    );
    assert_eq!(rt.core().seq(), seq);
}

#[test]
fn operator_group_guard_requires_durable_restriction_and_current_authority() {
    let mut sim = Sim::new(true);
    let guarded = |status: &Json| {
        command(
            2,
            revised("CLOSE_AND_STOP", status).set("group_guard", Json::str("durable_reduction")),
        )
    };
    let reject = |rt: &mut Runtime, req: &Json| {
        let seq = rt.core().seq();
        assert!(matches!(
            operator::dispatch(rt, req),
            Err(EconError::Unsupported("GROUP_EXIT_REFRESH_REQUIRED"))
        ));
        assert_eq!(rt.core().seq(), seq);
    };
    await_match(&mut sim.rt);
    let initial = sim.status();
    assert_eq!(initial.bool_field("group_exit_ready"), Ok(true));
    reject(&mut sim.rt, &guarded(&initial));
    let reduce = command(1, revised("REDUCE_ONLY", &initial));
    let pending = operator::dispatch(&mut sim.rt, &reduce).unwrap();
    let close = guarded(&pending);
    reject(&mut sim.rt, &close);
    sim.ack();
    observe(&mut sim.rt, "10000", Cash::ZERO);
    reject(&mut sim.rt, &close);
    await_match(&mut sim.rt);
    sim.rt.gateway_disconnected = true;
    reject(&mut sim.rt, &close);
    sim.rt.gateway_disconnected = false;
    let result = operator::dispatch(&mut sim.rt, &close).unwrap();
    assert_eq!(result.bool_field("draining"), Ok(true));
    assert_eq!(sim.rt.gateway.attempted_count(), 0);
}

#[test]
fn operator_close_and_stop_requires_durable_request_and_matched_flat_snapshot() {
    let mut sim = Sim::new(true);
    let initial = sim.status();
    let reduce = command(1, revised("REDUCE_ONLY", &initial));
    let pending = operator::dispatch(&mut sim.rt, &reduce).unwrap();
    sim.ack();
    let close = command(2, revised("CLOSE_AND_STOP", &pending));
    let rt = &mut sim.rt;
    rt.gateway_disconnected = true;
    assert!(matches!(
        operator::dispatch(rt, &close),
        Err(EconError::Unsupported(
            "APPROVED_EXIT_RULE_AND_AUTHORITY_REQUIRED"
        ))
    ));
    rt.gateway_disconnected = false;
    let draining = operator::dispatch(rt, &close).unwrap();
    assert_eq!(draining.bool_field("draining"), Ok(true));
    assert_eq!(draining.str_field("exit_phase"), Ok("WAITING_JOURNAL"));
    assert!(!operator::exit_requested(rt, &strategy_of(&rt.config)));
    operator::finish_if_clear(rt);
    assert!(!rt.stopped);
    sim.ack();
    assert_eq!(sim.status().str_field("exit_phase"), Ok("RECONCILING"));
    let rt = &mut sim.rt;
    operator::finish_if_clear(rt);
    assert!(!rt.stopped);
    await_match(rt);
    operator::finish_if_clear(rt);
    assert!(rt.stopped && rt.gateway.is_stopped());
    let final_view = sim.status();
    assert_eq!(final_view.str_field("exit_phase"), Ok("STOPPED"));
    assert_eq!(final_view.bool_field("stop_durable"), Ok(true));
    assert_eq!(final_view.int_field("attempts"), Ok(0));
    assert_eq!(sim.rt.gateway.attempted_count(), 0);
    assert_eq!(final_view.bool_field("retirement_verified"), Ok(false));
    sim.ack();
    // The stop advanced the evidence cut. Start a new synthetic observer
    // instead of waiting through its normal 30-second polling interval.
    observe(&mut sim.rt, "10000", Cash::ZERO);
    assert_eq!(sim.status().bool_field("retirement_verified"), Ok(false));
    await_match(&mut sim.rt);
    assert_eq!(sim.status().bool_field("retirement_verified"), Ok(true));
    sim.rt.journal_blocked = true;
    assert_eq!(sim.status().bool_field("retirement_verified"), Ok(false));
    sim.rt.journal_blocked = false;
    sim.rt.gateway_disconnected = true;
    assert_eq!(sim.status().bool_field("retirement_verified"), Ok(false));
    sim.rt.gateway_disconnected = false;
    sim.rt.stop_durability = None;
    assert_eq!(sim.status().bool_field("retirement_verified"), Ok(false));
    let restored = EconomicCore::from_state_json(&sim.rt.core().to_state_json()).unwrap();
    let prefix = sim.rt.journal.durable_prefix();
    assert_eq!(
        operator::restored_exit_stop(&sim.rt.config, &restored, prefix - 1),
        None
    );
    sim.rt.stop_durability = operator::restored_exit_stop(&sim.rt.config, &restored, prefix);
    assert_eq!(sim.status().bool_field("retirement_verified"), Ok(true));
    let path = &sim.rt.config.stop_file;
    let saved = jsonutil::load(path).unwrap();
    for (field, invalid) in [
        ("command_id", Json::str("flat-operator-different")),
        ("risk_domain", Json::str("another")),
        ("auth_generation", Json::int(0)),
        ("economic_stop_sequence", Json::int(0)),
        ("writer_state", Json::str("LANE_GATE_OPEN")),
    ] {
        jsonutil::save_durable(path, &saved.clone().set(field, invalid)).unwrap();
        assert_eq!(
            operator::restored_exit_stop(&sim.rt.config, &restored, prefix),
            None,
            "{field}"
        );
    }
    std::fs::remove_file(path).unwrap();
    assert_eq!(operator::restored_exit_stop(&sim.rt.config, &restored, prefix), None);
    assert!(restored.is_stopped() && sim.rt.gateway.is_stopped());
}

fn resting_claim(rt: &Runtime, slot: u32, side: Side) -> DecisionProposal {
    let mut proposal = proposal_for_lane(&rt.config, slot, "0.5", "10");
    proposal.trigger_key.mode = rt.config.mode;
    proposal.decision_key.trigger_digest = proposal.trigger_key.digest();
    let price = Price::parse("0.5").unwrap();
    proposal.actions = vec![Action::PlaceNative {
        venue: VenueId::new(&rt.config.venue_name).unwrap(),
        instrument: InstrumentId::new(CLAIM).unwrap(),
        product: Product::PredictionClaim,
        side,
        price,
        qty: Qty::parse("10").unwrap(),
        total_pusd: None,
        reduce_only: false,
        native_order: NativeOrder {
            order_type: "GTC".into(),
            ..Default::default()
        },
    }];
    proposal
}

// Seed a resting claim through the real admission, transport and venue-report paths.
// Only the subsequent operator cancellation can enter our in-memory writer.
fn resting_order(sim: &mut Sim) -> Json {
    let rt = &mut sim.rt;
    let proposal = resting_claim(rt, 0, Side::Buy);
    let price = Price::parse("0.5").unwrap();
    let mono = rt.authority.now();
    let logical = rt.visible_time(&mono, None);
    let deadline = mono.ticks_ns + rt.config.order_deadline_ns;
    let receipt = rt
        .core_mut()
        .admit_at_trigger_deadline(&proposal, &logical, &mono, Some(price), deadline)
        .unwrap();
    assert_eq!(receipt.disposition, Disposition::Accepted, "{receipt:?}");
    accept_order(rt, &receipt.order_refs[0]);
    flush_core_events(rt);
    sim.ack();
    let view = sim.status();
    let row = &view.get("orders").unwrap().as_array().unwrap()[0];
    assert_eq!(row.bool_field("cancelable"), Ok(true));
    revised("CANCEL", &view)
        .set("order", row.get("id").unwrap().clone())
        .set("order_revision", row.get("revision").unwrap().clone())
}

fn accept_order(rt: &mut Runtime, order: &ApprovedOrderRef) -> VenueReport {
    accept_identified(rt, order, "sim-gtc")
}

fn accept_identified(rt: &mut Runtime, order: &ApprovedOrderRef, claim_id: &str) -> VenueReport {
    let mono = rt.authority.now();
    let logical = rt.visible_time(&mono, None);
    let fact = TransportFact {
        writer_id: "synthetic-placement".into(),
        writer_sequence: order.economic_revision,
        logical_order_id: order.logical_order_id,
        attempt_id: SendAttemptId::derive(order.logical_order_id, 1, 0),
        kind: TransportKind::WriterStarted,
        wire_digest: Digest::of(b"sim"),
        clock: mono.clone(),
        causal_ref: None,
    };
    rt.core_mut()
        .install_transport_fact(&fact, &logical, &mono)
        .unwrap();
    let report = VenueReport {
        kind: VenueReportKind::Accepted,
        venue: order.venue.clone(),
        account: AccountId::new(&rt.config.account).unwrap(),
        instrument: order.instrument.clone(),
        venue_order_id: if claim_id.starts_with("algo:") {
            claim_id.into()
        } else if rt.config.binance.is_some() {
            (100 + order.economic_revision).to_string()
        } else {
            claim_id.into()
        },
        client_order_id: order.client_order_id.as_str().into(),
        native_trade_id: None,
        qty: Qty::ZERO,
        price: order.price,
        gross_quote: None,
        fee: Cash::ZERO,
        fee_asset: AssetId::new(&rt.config.quote).unwrap(),
        time: logical.clone(),
        provenance: "sim".into(),
    };
    rt.core_mut()
        .apply_report(&report, &logical, &mono)
        .unwrap();
    report
}

#[test]
fn operator_retirement_cancels_opening_only_after_both_acks() {
    let mut sim = Sim::new(true);
    let risk = sim.rt.config.execution_risk.take().unwrap();
    let exit = risk
        .get("manual_exit")
        .unwrap()
        .clone()
        .set("cancel_opening", Json::Bool(true));
    sim.rt.config.execution_risk = Some(risk.set("manual_exit", exit));
    resting_order(&mut sim);
    let close = command(1, revised("CLOSE_AND_STOP", &sim.status()));
    operator::dispatch(&mut sim.rt, &close).unwrap();
    operator::finish_if_clear(&mut sim.rt);
    assert!(sim.rt.operator_cancel.is_none());
    sim.ack();
    operator::finish_if_clear(&mut sim.rt);
    assert!(sim.rt.operator_cancel.is_some());
    assert_eq!(sim.rt.gateway.attempted_count(), 0);
    sim.ack();
    assert_eq!(
        sim.cancels.recv_timeout(Duration::from_secs(5)).unwrap(),
        "sim-gtc"
    );
    operator::finish_if_clear(&mut sim.rt);
    assert!(sim.rt.operator_cancel.is_none());
    assert!(sim.rt.core().active_orders().next().is_some());
    sim.rt.gateway.shutdown();
}

#[test]
fn personal_cancel_after_entry_expiry_only_targets_existing_order() {
    let mut sim = Sim::new(false);
    let request = resting_order(&mut sim);
    let owner = sim.rt.config.execution_authorizations[0].strategy_id.clone();
    sim.rt.gateway.bind_strategy_lease(&owner, Digest::ZERO, 1);
    assert!(!sim.rt.gateway.strategy_lease_active(&owner));
    operator::dispatch(&mut sim.rt, &command(71, request)).unwrap();
    assert_eq!(sim.rt.gateway.attempted_count(), 0);
    sim.ack();
    assert_eq!(sim.cancels.recv_timeout(Duration::from_secs(5)).unwrap(), "sim-gtc");
    assert!(!sim.rt.gateway.strategy_lease_active(&owner));
}

#[test]
fn operator_cancel_checks_revision_then_dispatches_once_after_ack() {
    let mut sim = Sim::new(false);
    let request = resting_order(&mut sim);
    let stale = command(
        1,
        request
            .clone()
            .set("order_revision", Json::str(Digest::ZERO.hex())),
    );
    let cancel = command(2, request);
    let rt = &mut sim.rt;
    let before = rt.core().ledger().to_state_json();
    assert!(matches!(
        operator::dispatch(rt, &stale),
        Err(EconError::Unsupported("CANCEL_TARGET_UNAVAILABLE"))
    ));
    assert!(rt.operator_cancel.is_none());
    let pending = operator::dispatch(rt, &cancel).unwrap();
    let row = &pending.get("orders").unwrap().as_array().unwrap()[0];
    assert_eq!(row.bool_field("cancelable"), Ok(false));
    assert_eq!(row.str_field("cancel_state"), Ok("PENDING"));
    assert!(rt.operator_cancel.is_some());
    operator::release_confirmed(rt);
    assert!(rt.operator_cancel.is_some());
    assert_eq!(rt.gateway.attempted_count(), 0);
    assert_eq!(
        operator::dispatch(rt, &cancel)
            .unwrap()
            .bool_field("replayed"),
        Ok(true)
    );
    sim.ack();
    assert!(sim.rt.operator_cancel.is_none());
    assert_eq!(
        sim.cancels.recv_timeout(Duration::from_secs(5)).unwrap(),
        "sim-gtc"
    );
    assert_eq!(
        operator::dispatch(&mut sim.rt, &cancel)
            .unwrap()
            .bool_field("replayed"),
        Ok(true)
    );
    sim.rt.gateway.shutdown();
    assert!(sim.cancels.try_recv().is_err());
    assert_eq!(sim.rt.core().ledger().to_state_json(), before);
    assert!(sim.rt.core().active_orders().next().unwrap().is_open());
}

#[test]
fn operator_stop_invalidates_cancel_before_ack() {
    let mut sim = Sim::new(false);
    let cancel = command(1, resting_order(&mut sim));
    operator::dispatch(&mut sim.rt, &cancel).unwrap();
    operator::dispatch(&mut sim.rt, &command(2, request("EMERGENCY_STOP"))).unwrap();
    sim.ack();
    assert!(sim.rt.operator_cancel.is_none());
    let order = sim.rt.core().active_orders().next().unwrap();
    assert_eq!(
        order.cancel_transport,
        Some(TransportKind::CancelProvenNotSent)
    );
    assert!(order.is_open());
    assert_eq!(sim.rt.gateway.attempted_count(), 0);
    assert!(sim.cancels.try_recv().is_err());
}

fn admit_exit(
    rt: &mut Runtime,
    proposal: &DecisionProposal,
) -> myrmeon_core::core::DecisionAdmission {
    let session = authenticated_session(&rt.config, 1, &proposal.strategy_instance, 1).unwrap();
    let mono = rt.authority.now();
    let logical = rt.visible_time(&mono, None);
    let prices = BTreeMap::from([(
        InstrumentId::new(&rt.config.instrument).unwrap(),
        Price::parse(if rt.config.binance.is_some() {
            "100"
        } else {
            "0.5"
        })
        .unwrap(),
    )]);
    if rt.config.product == Product::Spot {
        for (symbol, price) in &prices {
            rt.core_mut().set_spot_position_mark(symbol, *price);
        }
    }
    let deadline = mono.ticks_ns + rt.config.order_deadline_ns;
    rt.admit_scoped(
        &session,
        proposal,
        &logical,
        &mono,
        &prices,
        &BTreeMap::new(),
        Some(deadline),
    )
    .unwrap()
    .admission
}

#[test]
fn operator_exit_waits_for_journal_then_releases_exactly_once() {
    let mut sim = Sim::fixture(
        true,
        Some((Cash::parse("10").unwrap(), Cash::parse("4").unwrap())),
        true,
    );
    let close = command(1, revised("CLOSE_AND_STOP", &sim.status()));
    operator::dispatch(&mut sim.rt, &close).unwrap();
    sim.ack();
    await_match(&mut sim.rt);
    let mono = sim.rt.authority.now();
    let capped = operator::limit_deadline(&sim.rt, &strategy_of(&sim.rt.config), &mono, Some(i64::MAX))
        .unwrap()
        .unwrap();
    assert!(capped > mono.ticks_ns && capped <= mono.ticks_ns + 60_000_000_000);
    let sell = resting_claim(&sim.rt, 0, Side::Sell);
    let first = admit_exit(&mut sim.rt, &sell);
    let [order] = first.submission_refs() else {
        panic!("expected one sale")
    };
    assert!(operator::defer_exit(
        &mut sim.rt,
        order,
        &None,
        first.receipt.accepted_cursor
    ));
    flush_core_events(&mut sim.rt);
    operator::release_confirmed(&mut sim.rt);
    assert_eq!(sim.status().str_field("exit_phase"), Ok("WAITING_JOURNAL"));
    assert_eq!(sim.rt.gateway.attempted_count(), 0);
    sim.ack();
    assert!(sim.rt.protection.pending_exit.is_none());
    assert_eq!(
        sim.cancels.recv_timeout(Duration::from_secs(3)).unwrap(),
        "simulated-placement"
    );
    operator::release_confirmed(&mut sim.rt);
    assert_eq!(sim.rt.gateway.attempted_count(), 1);
}

fn apply_sale_report(rt: &mut Runtime, mut report: VenueReport) {
    let mono = rt.authority.now();
    let logical = rt.visible_time(&mono, None);
    report.time = logical.clone();
    rt.core_mut()
        .apply_report(&report, &logical, &mono)
        .unwrap();
}

#[test]
fn operator_partial_exit_keeps_residual_and_does_not_charge_duplicate_decisions() {
    let mut sim = Sim::opening(
        true,
        Some((Cash::parse("10").unwrap(), Cash::parse("4").unwrap())),
    );
    let owner = strategy_of(&sim.rt.config);
    let instrument = InstrumentId::new(CLAIM).unwrap();
    let account = |rt: &Runtime| account_view_for(rt, None, true, &owner, Some(&instrument));
    let close = command(1, revised("CLOSE_AND_STOP", &sim.status()));
    let pending = operator::dispatch(&mut sim.rt, &close).unwrap();
    assert_eq!(pending.bool_field("draining"), Ok(true));
    assert!(account(&sim.rt)
        .get("economic")
        .unwrap()
        .get("EXIT_REQUESTED")
        .is_none());
    sim.ack();
    await_match(&mut sim.rt);
    let view = account(&sim.rt);
    assert_eq!(view.str_field("position"), Ok("10"));
    assert_eq!(
        view.get("economic").unwrap().str_field("EXIT_REQUESTED"),
        Ok("1")
    );
    assert_eq!(sim.status().str_field("exit_phase"), Ok("READY"));
    operator::finish_if_clear(&mut sim.rt);
    assert!(!sim.rt.stopped);

    let sell = resting_claim(&sim.rt, 0, Side::Sell);
    let first = admit_exit(&mut sim.rt, &sell);
    assert_eq!(
        first.receipt.disposition,
        Disposition::Accepted,
        "{:?}",
        first.receipt
    );
    let accepted = accept_order(&mut sim.rt, &first.receipt.order_refs[0]);
    assert_eq!(sim.status().str_field("exit_phase"), Ok("WAITING_ORDERS"));
    operator::finish_if_clear(&mut sim.rt);
    assert!(!sim.rt.stopped);

    let four = Qty::parse("4").unwrap();
    apply_sale_report(
        &mut sim.rt,
        VenueReport {
            kind: VenueReportKind::PartiallyFilled,
            qty: four,
            native_trade_id: Some("sim-fill".into()),
            gross_quote: Some(Cash::parse("2").unwrap()),
            ..accepted.clone()
        },
    );
    assert_eq!(account(&sim.rt).str_field("position"), Ok("6"));
    assert_eq!(account(&sim.rt).str_field("base_free"), Ok("0"));
    apply_sale_report(
        &mut sim.rt,
        VenueReport {
            kind: VenueReportKind::Unknown,
            ..accepted.clone()
        },
    );
    let unknown = sim.status();
    assert_eq!(unknown.int_field("unknown_count"), Ok(1));
    assert_eq!(unknown.str_field("exit_phase"), Ok("WAITING_ORDERS"));
    let another = resting_claim(&sim.rt, 1, Side::Sell);
    assert_eq!(
        admit_exit(&mut sim.rt, &another).receipt.disposition,
        Disposition::Rejected {
            code: "RISK_RESTRICTED".into()
        }
    );
    assert_eq!(sim.status().int_field("attempts"), Ok(1));
    operator::finish_if_clear(&mut sim.rt);
    assert!(!sim.rt.stopped);

    apply_sale_report(
        &mut sim.rt,
        VenueReport {
            kind: VenueReportKind::Canceled,
            qty: four,
            ..accepted
        },
    );
    flush_core_events(&mut sim.rt);
    sim.ack();
    // Restore protection with independently specified totals after the remaining six are released.
    observe(&mut sim.rt, "10002", Cash::parse("6").unwrap());
    await_match(&mut sim.rt);
    let residual = sim.status();
    assert_eq!(residual.str_field("orders_state"), Ok("CLEAR"));
    assert_eq!(residual.str_field("economic_state"), Ok("PENDING"));
    assert_eq!(account(&sim.rt).str_field("base_free"), Ok("6"));
    operator::finish_if_clear(&mut sim.rt);
    assert!(!sim.rt.stopped && !sim.rt.gateway.is_stopped());

    // A replay after the interval must reach Core deduplication without consuming the last attempt.
    let until = Instant::now() + Duration::from_secs(5);
    while sim.status().str_field("exit_phase") == Ok("WAITING_INTERVAL") {
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(sim.status().str_field("exit_phase"), Ok("READY"));
    let seq = sim.rt.core().seq();
    let repeat = admit_exit(&mut sim.rt, &sell);
    assert_eq!(repeat.receipt.disposition, Disposition::Duplicate);
    assert!(!repeat.installed && !repeat.should_submit);
    assert_eq!(sim.rt.core().seq(), seq);
    assert_eq!(sim.status().int_field("attempts"), Ok(1));

    let mut same_origin = sell;
    same_origin.predecessor_revision = 1;
    same_origin.decision_key.predecessor_revision = 1;
    let repeated_trigger = admit_exit(&mut sim.rt, &same_origin);
    assert!(repeated_trigger.is_duplicate() && !repeated_trigger.should_submit);
    assert_eq!(sim.status().int_field("attempts"), Ok(1));
    assert_eq!(sim.rt.gateway.attempted_count(), 0);
}

fn binance_limit(
    rt: &Runtime,
    slot: u32,
    side: Side,
    qty: &str,
    reduce_only: bool,
) -> DecisionProposal {
    let mut p = proposal_for_lane(&rt.config, slot, "100", qty);
    p.trigger_key.mode = rt.config.mode;
    p.decision_key.trigger_digest = p.trigger_key.digest();
    p.actions = vec![Action::PlaceNative {
        venue: VenueId::new(&rt.config.venue_name).unwrap(),
        instrument: InstrumentId::new(&rt.config.instrument).unwrap(),
        product: rt.config.product,
        side,
        price: Price::parse("100").unwrap(),
        qty: Qty::parse(qty).unwrap(),
        total_pusd: None,
        reduce_only,
        native_order: NativeOrder {
            order_type: "LIMIT".into(),
            time_in_force: Some("GTC".into()),
            ..Default::default()
        },
    }];
    p
}

#[test]
fn operator_handoff_cancels_only_pinned_venue_exit_and_reconciles_residual() {
    for enabled in [false, true] {
        let mut sim = Sim::fixture(
            true,
            Some((Cash::parse("10").unwrap(), Cash::parse("4").unwrap())),
            true,
        );
        let risk = sim.rt.config.execution_risk.take().unwrap();
        let policy = risk
            .get("manual_exit")
            .unwrap()
            .clone()
            .set("handoff_protection", Json::Bool(enabled));
        sim.rt.config.execution_risk = Some(risk.set("manual_exit", policy));
        await_match(&mut sim.rt);
        let sell = resting_claim(&sim.rt, 0, Side::Sell);
        let first = admit_exit(&mut sim.rt, &sell);
        assert_eq!(first.receipt.disposition, Disposition::Accepted);
        let accepted = accept_order(&mut sim.rt, &first.receipt.order_refs[0]);
        flush_core_events(&mut sim.rt);
        sim.ack();
        let close = command(1, revised("CLOSE_AND_STOP", &sim.status()));
        operator::dispatch(&mut sim.rt, &close).unwrap();
        operator::finish_if_clear(&mut sim.rt);
        assert!(sim.rt.operator_cancel.is_none());
        sim.ack();
        operator::finish_if_clear(&mut sim.rt);
        assert_eq!(sim.rt.operator_cancel.is_some(), enabled);
        if !enabled {
            assert_eq!(sim.status().str_field("exit_phase"), Ok("WAITING_ORDERS"));
            continue;
        }
        sim.ack();
        assert_eq!(
            sim.cancels.recv_timeout(Duration::from_secs(5)).unwrap(),
            "sim-gtc"
        );
        let qty = Qty::parse("4").unwrap();
        apply_sale_report(
            &mut sim.rt,
            VenueReport {
                kind: VenueReportKind::PartiallyFilled,
                qty,
                native_trade_id: Some("race".into()),
                gross_quote: Some(Cash::parse("2").unwrap()),
                ..accepted.clone()
            },
        );
        assert_eq!(
            sim.status().str_field("exit_phase"),
            Ok("WAITING_PROTECTION_TERMINAL")
        );
        operator::finish_if_clear(&mut sim.rt);
        assert!(sim.rt.operator_cancel.is_none());
        apply_sale_report(
            &mut sim.rt,
            VenueReport {
                kind: VenueReportKind::Canceled,
                qty,
                ..accepted
            },
        );
        flush_core_events(&mut sim.rt);
        sim.ack();
        assert_eq!(sim.status().str_field("exit_phase"), Ok("RECONCILING"));
        observe(&mut sim.rt, "10002", Cash::parse("6").unwrap());
        await_match(&mut sim.rt);
        assert_eq!(sim.status().str_field("exit_phase"), Ok("READY"));
        let mut next = resting_claim(&sim.rt, 1, Side::Sell);
        next.predecessor_revision = 1;
        next.decision_key.predecessor_revision = 1;
        if let Action::PlaceNative { qty, .. } = &mut next.actions[0] {
            *qty = Qty::parse("6").unwrap();
        }
        let res = admit_exit(&mut sim.rt, &next);
        assert_eq!(res.receipt.disposition, Disposition::Accepted);
        accept_identified(&mut sim.rt, &res.receipt.order_refs[0], "local-exit");
        flush_core_events(&mut sim.rt);
        sim.ack();
        operator::finish_if_clear(&mut sim.rt);
        assert!(sim.rt.operator_cancel.is_none());
        assert_eq!(sim.status().str_field("exit_phase"), Ok("WAITING_ORDERS"));
    }
}

#[test]
fn operator_handoff_spot_trigger_and_unconfirmed_cancel_keep_inventory_locked() {
    let mut sim = Sim::product_fixture(
        Product::Spot,
        true,
        Some((Cash::parse("1").unwrap(), Cash::parse("100").unwrap())),
        true,
    );
    let risk = sim.rt.config.execution_risk.take().unwrap();
    let policy = risk
        .get("manual_exit")
        .unwrap()
        .clone()
        .set("handoff_protection", Json::Bool(true));
    sim.rt.config.execution_risk = Some(risk.set("manual_exit", policy));
    await_match(&mut sim.rt);
    let mut order = binance_limit(&sim.rt, 0, Side::Sell, "1", false);
    if let Action::PlaceNative { native_order, .. } = &mut order.actions[0] {
        native_order.order_type = "STOP_LOSS_LIMIT".into();
        native_order.trigger_price = Some(Price::parse("101").unwrap());
    }
    let admission = admit_exit(&mut sim.rt, &order);
    assert_eq!(admission.receipt.disposition, Disposition::Accepted);
    let accepted = accept_order(&mut sim.rt, &admission.receipt.order_refs[0]);
    flush_core_events(&mut sim.rt);
    sim.ack();
    let close = command(1, revised("CLOSE_AND_STOP", &sim.status()));
    operator::dispatch(&mut sim.rt, &close).unwrap();
    sim.ack();
    operator::finish_if_clear(&mut sim.rt);
    assert!(sim.rt.operator_cancel.is_some());
    sim.ack();
    assert_eq!(
        sim.cancels.recv_timeout(Duration::from_secs(5)).unwrap(),
        accepted.venue_order_id
    );
    apply_sale_report(
        &mut sim.rt,
        VenueReport {
            kind: VenueReportKind::Unknown,
            ..accepted
        },
    );
    assert_eq!(sim.status().int_field("unknown_count"), Ok(1));
    operator::finish_if_clear(&mut sim.rt);
    assert!(sim.rt.operator_cancel.is_none());
    assert_ne!(sim.status().str_field("exit_phase"), Ok("READY"));
}

#[test]
fn operator_perpetual_handoff_checks_signed_inventory_and_unknown_before_dispatch() {
    for interrupted in [true, false] {
        let mut sim = Sim::product_fixture(Product::Perpetual, true, None, true);
        let risk = sim.rt.config.execution_risk.take().unwrap();
        let policy = risk
            .get("manual_exit")
            .unwrap()
            .clone()
            .set("handoff_protection", Json::Bool(true));
        sim.rt.config.execution_risk = Some(risk.set("manual_exit", policy));
        await_match(&mut sim.rt);
        let entry = binance_limit(&sim.rt, 0, Side::Sell, "1", false);
        let first = admit_exit(&mut sim.rt, &entry);
        binance_fill(&mut sim, &first.submission_refs()[0], "short");
        observe(&mut sim.rt, "10000", Cash::parse("-1").unwrap());
        await_match(&mut sim.rt);
        let mut stop = binance_limit(&sim.rt, 1, Side::Buy, "1", true);
        if let Action::PlaceNative { native_order, .. } = &mut stop.actions[0] {
            native_order.order_type = "STOP".into();
            native_order.trigger_price = Some(Price::parse("99").unwrap());
        }
        let second = admit_exit(&mut sim.rt, &stop);
        assert_eq!(second.receipt.disposition, Disposition::Accepted);
        let accepted = accept_identified(&mut sim.rt, &second.submission_refs()[0], "algo:218");
        flush_core_events(&mut sim.rt);
        sim.ack();
        let close = command(1, revised("CLOSE_AND_STOP", &sim.status()));
        operator::dispatch(&mut sim.rt, &close).unwrap();
        sim.ack();
        operator::finish_if_clear(&mut sim.rt);
        assert!(sim.rt.operator_cancel.is_none());
        let mut snapshot = Snapshot::default();
        snapshot
            .balance(
                &sim.rt.config.quote,
                Cash::parse("10000").unwrap(),
                Cash::ZERO,
            )
            .unwrap();
        snapshot.positions.insert(
            (sim.rt.config.instrument.clone(), "BOTH".into()),
            Cash::parse("-1").unwrap(),
        );
        snapshot.orders.insert((
            sim.rt.config.instrument.clone(),
            accepted.venue_order_id.clone(),
        ));
        snapshot.mark = Some(Cash::parse("100").unwrap());
        snapshot.margin = Some(Cash::parse("10").unwrap());
        protection::init(&mut sim.rt, Some(Box::new(move |_| Ok(snapshot.clone())))).unwrap();
        await_match(&mut sim.rt);
        operator::finish_if_clear(&mut sim.rt);
        assert!(sim.rt.operator_cancel.is_some());
        if interrupted {
            apply_sale_report(
                &mut sim.rt,
                VenueReport {
                    kind: VenueReportKind::Unknown,
                    ..accepted
                },
            );
        }
        sim.ack();
        if interrupted {
            assert_eq!(sim.rt.gateway.attempted_count(), 0);
            assert_eq!(sim.status().int_field("unknown_count"), Ok(1));
        } else {
            assert_eq!(
                sim.cancels.recv_timeout(Duration::from_secs(5)).unwrap(),
                "algo:218"
            );
        }
        assert_ne!(sim.status().str_field("exit_phase"), Ok("READY"));
    }
}

#[test]
fn operator_binance_scopes_and_cancels_only_the_selected_resting_order() {
    for product in [Product::Spot, Product::Perpetual] {
        let inventory = (product == Product::Spot)
            .then(|| (Cash::parse("1").unwrap(), Cash::parse("100").unwrap()));
        let mut sim = Sim::product_fixture(product, false, inventory, false);
        let rt = &mut sim.rt;
        let before = rt.config.clone();
        rt.config.venue_name = "foreign".into();
        assert!(operator::dispatch(rt, &command(0, request("STATUS"))).is_err());
        rt.config = before;
        if product == Product::Spot {
            // One unit is already held. At 100 per unit, buying two exceeds
            // the position cap of 200 while a single unit reaches it exactly.
            let oversized = binance_limit(rt, 9, Side::Buy, "2", false);
            assert_eq!(
                admit_exit(rt, &oversized).receipt.disposition,
                Disposition::Rejected {
                    code: "POSITION_LIMIT".into()
                }
            );
        }
        let order = binance_limit(rt, 0, Side::Buy, "1", false);
        let admission = admit_exit(rt, &order);
        assert_eq!(admission.receipt.disposition, Disposition::Accepted);
        let report = accept_order(rt, &admission.submission_refs()[0]);
        flush_core_events(rt);
        sim.ack();
        let status = sim.status();
        assert_eq!(status.str_field("product"), Ok(product.as_str()));
        let row = &status.get("orders").unwrap().as_array().unwrap()[0];
        assert_eq!(row.bool_field("cancelable"), Ok(true));
        assert_eq!(row.str_field("time_in_force"), Ok("GTC"));
        let cancel = command(
            2,
            revised("CANCEL", &status)
                .set("order", row.get("id").unwrap().clone())
                .set("order_revision", row.get("revision").unwrap().clone()),
        );
        let before = sim.rt.core().ledger().to_state_json();
        operator::dispatch(&mut sim.rt, &cancel).unwrap();
        assert_eq!(sim.rt.gateway.attempted_count(), 0);
        sim.ack();
        assert_eq!(
            sim.cancels.recv_timeout(Duration::from_secs(3)).unwrap(),
            report.venue_order_id
        );
        assert_eq!(
            operator::dispatch(&mut sim.rt, &cancel)
                .unwrap()
                .bool_field("replayed"),
            Ok(true)
        );
        assert_eq!(sim.rt.core().ledger().to_state_json(), before);
        assert_eq!(sim.status().str_field("orders_state"), Ok("PENDING"));
    }
}

fn binance_fill(sim: &mut Sim, order: &ApprovedOrderRef, trade: &str) {
    let report = accept_order(&mut sim.rt, order);
    apply_sale_report(
        &mut sim.rt,
        VenueReport {
            kind: VenueReportKind::Filled,
            qty: Qty::parse("1").unwrap(),
            native_trade_id: Some(trade.into()),
            gross_quote: order
                .mode
                .requires_native_consideration(order.product)
                .then(|| Cash::parse("100").unwrap()),
            ..report
        },
    );
    flush_core_events(&mut sim.rt);
    sim.ack();
}

#[test]
fn operator_binance_spot_and_one_way_perp_require_a_matched_bounded_reduction() {
    for (product, opening, closing, holding) in [
        (Product::Spot, Side::Buy, Side::Sell, "1"),
        (Product::Perpetual, Side::Buy, Side::Sell, "1"),
        (Product::Perpetual, Side::Sell, Side::Buy, "-1"),
    ] {
        let perp = product == Product::Perpetual;
        let mut sim = Sim::product_fixture(product, true, None, true);
        await_match(&mut sim.rt);
        let opening_order = binance_limit(&sim.rt, 0, opening, "1", false);
        let admission = admit_exit(&mut sim.rt, &opening_order);
        assert_eq!(admission.receipt.disposition, Disposition::Accepted);
        binance_fill(&mut sim, &admission.submission_refs()[0], "entry");
        let status = sim.status();
        let position = &status.get("positions").unwrap().as_array().unwrap()[0];
        assert_eq!(position.str_field("quantity"), Ok(holding));
        let reduce = command(1, revised("REDUCE_ONLY", &status));
        operator::dispatch(&mut sim.rt, &reduce).unwrap();
        sim.ack();
        let increase = binance_limit(&sim.rt, 1, opening, "1", false);
        assert!(sim
            .rt
            .protection
            .deny(sim.rt.core(), &increase, &sim.rt.authority.now()));
        let mut wrong = sim.rt.config.clone();
        wrong.instrument = "ETHUSDT".into();
        assert!(operator::restore(&wrong, sim.rt.core()).is_err());
        let close = command(2, revised("CLOSE_AND_STOP", &sim.status()));
        operator::dispatch(&mut sim.rt, &close).unwrap();
        sim.ack();
        assert_eq!(sim.status().str_field("exit_phase"), Ok("RECONCILING"));
        observe(
            &mut sim.rt,
            if perp { "10000" } else { "9900" },
            Cash::parse(holding).unwrap(),
        );
        await_match(&mut sim.rt);
        assert_eq!(sim.status().str_field("exit_phase"), Ok("READY"));
        for (slot, side, amount, reduce_only) in [
            (2, opening, "1", perp),
            (3, closing, "2", perp),
            (4, closing, "1", !perp),
        ] {
            let invalid = binance_limit(&sim.rt, slot, side, amount, reduce_only);
            assert_eq!(
                admit_exit(&mut sim.rt, &invalid).receipt.disposition,
                Disposition::Rejected {
                    code: "RISK_RESTRICTED".into()
                }
            );
        }
        assert_eq!(sim.status().int_field("attempts"), Ok(0));
        let exit = binance_limit(&sim.rt, 5, closing, "1", perp);
        let admitted = admit_exit(&mut sim.rt, &exit);
        assert_eq!(
            admitted.receipt.disposition,
            Disposition::Accepted,
            "{:?}",
            admitted.receipt
        );
        let order = &admitted.submission_refs()[0];
        assert_eq!(order.perp_options.reduce_only, perp);
        assert_eq!(order.side, closing);
        assert!(operator::defer_exit(
            &mut sim.rt,
            order,
            &None,
            admitted.receipt.accepted_cursor
        ));
        flush_core_events(&mut sim.rt);
        assert_eq!(sim.rt.gateway.attempted_count(), 0);
        sim.ack();
        assert_eq!(
            sim.cancels.recv_timeout(Duration::from_secs(3)).unwrap(),
            "simulated-placement"
        );
        assert_eq!(sim.status().int_field("attempts"), Ok(1));
        binance_fill(&mut sim, order, "exit");
        operator::finish_if_clear(&mut sim.rt);
        assert!(!sim.rt.stopped);
        observe(&mut sim.rt, "10000", Cash::ZERO);
        await_match(&mut sim.rt);
        operator::finish_if_clear(&mut sim.rt);
        assert!(sim.rt.stopped && sim.rt.gateway.is_stopped());
        assert_eq!(sim.status().int_field("position_count"), Ok(0));
    }
}

#[test]
fn operator_binance_revocation_between_admission_and_ack_seals_the_exit() {
    let inventory = Some((Cash::parse("1").unwrap(), Cash::parse("100").unwrap()));
    let mut sim = Sim::product_fixture(Product::Spot, true, inventory, true);
    await_match(&mut sim.rt);
    let close = command(1, revised("CLOSE_AND_STOP", &sim.status()));
    operator::dispatch(&mut sim.rt, &close).unwrap();
    sim.ack();
    let exit = binance_limit(&sim.rt, 0, Side::Sell, "1", false);
    let admitted = admit_exit(&mut sim.rt, &exit);
    let order = &admitted.submission_refs()[0];
    assert!(order.deadline_mono_ns < sim.rt.protection.observation_expiry().unwrap());
    assert!(operator::defer_exit(
        &mut sim.rt,
        order,
        &None,
        admitted.receipt.accepted_cursor
    ));
    flush_core_events(&mut sim.rt);
    sim.rt.send_control = "AWAITING_SEND_GRANT";
    sim.ack();
    assert!(sim.rt.gateway.is_sealed(&order.logical_order_id));
    assert!(sim.rt.core().active_orders().next().is_none());
    assert_eq!(sim.rt.gateway.attempted_count(), 0);
    assert_eq!(sim.status().str_field("economic_state"), Ok("PENDING"));
    sim.rt.send_control = "AUTHORIZED";
    operator::release_confirmed(&mut sim.rt);
    assert_eq!(sim.rt.gateway.attempted_count(), 0);
    assert_eq!(sim.status().int_field("attempts"), Ok(1));
}
#[test]
fn w3_cancel_partial_then_fill_in_flight() {
    let mut sim = Sim::product_fixture(Product::Spot, false, None, false);
    let proposal = binance_limit(&sim.rt, 0, Side::Buy, "1", false);
    let admission = admit_exit(&mut sim.rt, &proposal);
    let order = admission.submission_refs()[0].clone();
    let report = accept_order(&mut sim.rt, &order);
    let fill = |kind, qty, gross, id: &str| VenueReport {
        kind,
        qty: Qty::parse(qty).unwrap(),
        gross_quote: order
            .mode
            .requires_native_consideration(order.product)
            .then(|| Cash::parse(gross).unwrap()),
        native_trade_id: Some(id.into()),
        ..report.clone()
    };
    apply_sale_report(
        &mut sim.rt,
        fill(VenueReportKind::PartiallyFilled, "0.4", "40", "partial"),
    );
    flush_core_events(&mut sim.rt);
    sim.ack();
    let status = sim.status();
    let row = &status.get("orders").unwrap().as_array().unwrap()[0];
    let cancel = command(
        2,
        revised("CANCEL", &status)
            .set("order", row.get("id").unwrap().clone())
            .set("order_revision", row.get("revision").unwrap().clone()),
    );
    let held = sim.rt.core().ledger().to_state_json();
    operator::dispatch(&mut sim.rt, &cancel).unwrap();
    operator::release_confirmed(&mut sim.rt);
    assert_eq!(sim.rt.gateway.attempted_count(), 0);
    sim.ack();
    assert_eq!(
        sim.cancels.recv_timeout(Duration::from_secs(3)).unwrap(),
        report.venue_order_id
    );
    assert_eq!(sim.rt.core().ledger().to_state_json(), held);
    assert_eq!(sim.status().str_field("orders_state"), Ok("PENDING"));
    let last = fill(VenueReportKind::Filled, "0.6", "60", "last");
    apply_sale_report(&mut sim.rt, last.clone());
    let settled = sim.rt.core().ledger().to_state_json();
    assert_ne!(settled, held);
    apply_sale_report(&mut sim.rt, last);
    assert_eq!(sim.rt.core().ledger().to_state_json(), settled);
    let entry = sim.rt.core().order(&order.logical_order_id).unwrap();
    assert_eq!(entry.filled_qty, Cash::parse("1").unwrap());
    assert_eq!(entry.state.as_str(), "FILLED");
    assert!(operator::dispatch(&mut sim.rt, &cancel)
        .unwrap()
        .bool_field("replayed")
        .unwrap());
    sim.rt.gateway.shutdown();
    assert!(sim.cancels.try_recv().is_err());
}

#[test]
fn w3_cancel_journal_session_lost_keeps_reserve_and_blocks_dispatch() {
    let mut sim = Sim::new(false);
    let cancel = command(1, resting_order(&mut sim));
    let held = sim.rt.core().ledger().to_state_json();
    let durable = sim.rt.journal.durable_prefix();
    operator::dispatch(&mut sim.rt, &cancel).unwrap();
    assert!(matches!(sim.wire.try_recv(), Ok(JournalWire::Append(_))));
    handle_journal_session_lost(&mut sim.rt);
    operator::release_confirmed(&mut sim.rt);
    sim.rt.gateway.shutdown();
    assert!(sim.rt.journal_blocked);
    assert_eq!(sim.rt.journal.durable_prefix(), durable);
    assert_eq!(sim.rt.gateway.attempted_count(), 0);
    assert!(sim.cancels.try_recv().is_err());
    assert!(sim.rt.operator_cancel.is_some());
    assert_eq!(sim.rt.core().ledger().to_state_json(), held);
}
#[cfg(feature = "capital-controlled-fixtures")]
#[test]
fn w3_personal_placement_and_bound_cancel() {
    let mut sim = Sim::fixture(false, None, true);
    let rt = &mut sim.rt;
    rt.config.allocations[0].0 = "desk-tickets".into();
    rt.config.execution_authorizations.clear();
    rt.config.execution_risk = Some(
        Json::object()
            .set("manual_operator", Json::str("personal-order-v1"))
            .set("account_watch", Json::Bool(true)),
    );
    rt.config.recovery = Some(Json::object());
    rt.config.capital_fixture = Some((Digest::of(b"w3"), sim._scratch.0.clone()));
    let (domains, mut lanes, _) = install_lanes(std::slice::from_ref(&rt.config)).unwrap();
    rt.domains = domains;
    rt.risk_domain = lanes.pop().unwrap();
    assert!(rt.config.personal_order_owner());
    assert!(operator::restore(&rt.config, rt.core()).unwrap().is_none());
    rt.gateway.authorize_strategy("desk-tickets");
    observe(rt, "10000", Cash::ZERO);
    await_match(rt);
    let mono = rt.authority.now();
    let logical = rt.visible_time(&mono, None);
    let id = "w3-request";
    let r=Json::parse(r#"{"schema":"myrmeon-order-request/1","request_id":"w3-request","account_scope":"synthetic","book":"personal","origin":"PERSONAL","authorization_generation":1,"policy_version":1,"wait_policy":"UNTIL_DEADLINE","order":{"venue":"polymarket","product":"PREDICTION_CLAIM","instrument":"synthetic-outcome","side":"BUY","order_type":"GTC","quantity_kind":"SHARES","quantity":"10","price":"0.5","fee_upper_bps":1000}}"#).unwrap().set("deadline_ns",Json::str((logical.ticks_ns+30_000_000_000).to_string()));
    let c = Json::object()
        .set("request_id", Json::str(id))
        .set("terms_sha256", Json::str(Digest::of_json(&r).hex()));
    rt.core_mut()
        .submit_personal_request(&r, &c, &logical, &mono)
        .unwrap();
    let owner = strategy_of(&rt.config);
    let order = rt
        .core_mut()
        .admit_personal_request(
            id,
            &owner,
            1,
            Price::parse("0.5").unwrap(),
            &BTreeMap::new(),
            &logical,
            &mono,
        )
        .unwrap()
        .unwrap();
    personal_gateway::enqueue(rt, id, order.clone(), None).unwrap();
    flush_core_events(rt);
    personal_gateway::release_confirmed(rt);
    assert_eq!(rt.gateway.attempted_count(), 0);
    sim.ack();
    assert_eq!(
        sim.cancels.recv_timeout(Duration::from_secs(3)).unwrap(),
        "simulated-placement"
    );
    let rt = &mut sim.rt;
    assert_eq!(
        personal_gateway::status(rt, id).unwrap().str_field("state"),
        Ok("UNKNOWN")
    );
    assert!(personal_gateway::enqueue(rt, id, order.clone(), None).is_err());
    let accepted = accept_order(rt, &order);
    apply_sale_report(
        rt,
        VenueReport {
            kind: VenueReportKind::PartiallyFilled,
            qty: Qty::parse("4").unwrap(),
            native_trade_id: Some("w3-part".into()),
            gross_quote: Some(Cash::parse("2").unwrap()),
            ..accepted.clone()
        },
    );
    flush_core_events(rt);
    sim.ack();
    let rt = &mut sim.rt;
    let status = personal_gateway::status(rt, id).unwrap();
    assert_eq!(status.str_field("state"), Ok("PARTIALLY_FILLED"));
    let row = &status.get("orders").unwrap().as_array().unwrap()[0];
    let req = Json::object()
        .set("operation", Json::str("CANCEL"))
        .set("request_id", Json::str(id))
        .set("order", row.get("id").unwrap().clone())
        .set("order_revision", row.get("revision").unwrap().clone());
    assert!(personal_gateway::cancel(
        rt,
        &command(1, req.clone().set("order", Json::str(Digest::ZERO.hex())))
    )
    .is_err());
    let cmd = command(2, req);
    let held = rt.core().ledger().to_state_json();
    personal_gateway::cancel(rt, &cmd).unwrap();
    assert!(sim.cancels.try_recv().is_err());
    sim.ack();
    assert_eq!(
        sim.cancels.recv_timeout(Duration::from_secs(3)).unwrap(),
        "sim-gtc"
    );
    let rt = &mut sim.rt;
    assert_eq!(held, rt.core().ledger().to_state_json());
    let last = VenueReport {
        kind: VenueReportKind::Filled,
        qty: Qty::parse("6").unwrap(),
        native_trade_id: Some("w3-last".into()),
        gross_quote: Some(Cash::parse("3").unwrap()),
        ..accepted
    };
    apply_sale_report(rt, last.clone());
    let final_ledger = rt.core().ledger().to_state_json();
    apply_sale_report(rt, last);
    assert_eq!(final_ledger, rt.core().ledger().to_state_json());
    assert_eq!(
        personal_gateway::status(rt, id).unwrap().str_field("state"),
        Ok("FILLED")
    );
    assert_eq!(
        personal_gateway::cancel(rt, &cmd)
            .unwrap()
            .bool_field("replayed"),
        Ok(true)
    );
    rt.gateway.shutdown();
    assert!(sim.cancels.try_recv().is_err());
}
