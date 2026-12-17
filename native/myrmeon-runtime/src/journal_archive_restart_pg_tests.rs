const ARCHIVE_RESTORE_TEST: &str =
    "journal::archive::pg_tests::round9_final_pg_multi_order_archive_recovers_in_new_process";
const ARCHIVE_RESTORE_FIXTURE: &str = "MYRMEON_R9_ARCHIVE_RESTORE_FIXTURE";

fn restart_archive_pg_config() -> PgConfig {
    let get = |name| std::env::var(name).expect("configure the isolated PostgreSQL fixture");
    PgConfig {
        host: get("MYRMEON_TEST_PG_HOST"),
        port: get("MYRMEON_TEST_PG_PORT").parse().unwrap(),
        user: get("MYRMEON_TEST_PG_USER"),
        password: get("MYRMEON_TEST_PG_PASSWORD"),
        database: get("MYRMEON_TEST_PG_DATABASE"),
        application_name: "r9-archive-process-restore".into(),
        connect_timeout_ms: 5_000,
    }
}

fn restart_store(
    pg: PgConfig,
    stream: &str,
    pin: prefix::replay::Pin,
    witness: &Path,
    opening: &EconomicCore,
) -> crate::economic_checkpoint::Store {
    let selected = Json::object().set(
        "economic_checkpoint",
        Json::object()
            .set("enabled", Json::Bool(true))
            .set("require_identity_index", Json::Bool(true))
            .set("interval_ms", Json::int(3_600_000))
            .set("eviction", Json::object().set("enabled", Json::Bool(true))
                .set("min_terminal_age_ns", Json::int(0)).set("min_checkpoint_generations", Json::int(1))
                .set("max_orders_per_batch", Json::int(12)).set("max_bytes_per_batch", Json::int(1 << 20))
                .set("max_work_ns", Json::int(1_000_000))),
    );
    crate::economic_checkpoint::Store::new(
        crate::recovery::RecoveryConfig {
            pg,
            stream_id: stream.into(),
            replay_through_epoch: None,
            venue_tape: None,
            timeline: "archive-restore-timeline".into(),
            boot_file: witness.join("boot"),
            max_events: 512,
        },
        pin,
        crate::economic_checkpoint::Options::parse(Some(&selected))
            .unwrap()
            .unwrap(),
        witness.join("service.status"),
        opening,
    )
    .unwrap()
}

fn restart_archive_child(witness: &Path) {
    let fixture = crate::jsonutil::load(&witness.join("fixture.json")).unwrap();
    let stream = fixture.str_field("stream_id").unwrap();
    let opening = EconomicCore::from_state_json(fixture.get("opening").unwrap()).unwrap();
    let pin = prefix::replay::Pin::from_journal(stream, fixture.get("pin").unwrap()).unwrap();
    let expected = fixture.get("expected").unwrap();
    let store = restart_store(restart_archive_pg_config(), stream, pin, witness, &opening);
    let mut recovered = store.recover(&opening).unwrap();
    let first_generation = expected.uint_field::<u64>("checkpoint_sequence").unwrap();
    let publication = fixture.get("publication_boundary").and_then(Json::as_str);
    let installed = publication == Some("pointer-after-rename");
    assert_eq!(recovered.base_sequence, if installed { pin.anchor.position.sequence } else { first_generation });
    if let Some(stage) = publication {
        let n = if installed { 0 } else { 24 };
        assert_eq!(recovered.range.events, n);
        assert_eq!(recovered.generation, if installed { 2 } else { 1 });
        assert_eq!(recovered.core.semantic_digest().hex(), expected.str_field("state_digest").unwrap());
        assert_eq!(recovered.core.archived_order_count(), 24);
        assert_eq!(recovered.core.orders().count(), 2);
        eprintln!("restored stage={stage} generation={} base={} tail={n} epoch={} pid={}", recovered.generation, recovered.base_sequence, recovered.range.anchor.position.epoch, std::process::id());
        return;
    }
    if let Some(stage) = fixture.get("crash_stage").and_then(Json::as_str) {
        let n = match stage { "before-commit" => 0, "after-commit" => 12, _ => panic!("unknown crash stage") };
        assert_eq!(recovered.core.semantic_digest().hex(), expected.str_field("state_digest").unwrap());
        assert_eq!(recovered.core.archived_order_count(), n);
        assert_eq!(recovered.range.events, n as usize);
        assert_eq!(recovered.core.orders().count(), 26 - n as usize);
        let first = LogicalOrderId(Digest::parse_hex(expected.str_field("first_retired").unwrap()).unwrap());
        assert_eq!(recovered.core.order(&first).is_none(), n != 0);
        assert!(recovered.core.historical_order(first).unwrap().is_some());
        for (key, state) in [("active", myrmeon_core::oms::OrderState::Installed), ("unknown", myrmeon_core::oms::OrderState::Unknown)] {
            let id = LogicalOrderId(Digest::parse_hex(expected.str_field(key).unwrap()).unwrap());
            let order = recovered.core.order(&id).unwrap();
            assert_eq!(order.state, state);
            assert!(order.reserved_cash.is_positive());
        }
        eprintln!("restored stage={stage} base={} tail={} archived={n} seq={} pid={}", recovered.base_sequence, recovered.range.events, recovered.core.seq(), std::process::id());
        return;
    }
    assert_eq!(recovered.range.events, 24);
    assert_eq!(recovered.range.anchor.position.epoch, 2);
    assert_eq!(
        recovered.core.semantic_digest().hex(),
        expected.str_field("state_digest").unwrap()
    );
    assert_eq!(recovered.core.archived_order_count(), 24);
    assert_eq!(
        recovered
            .core
            .to_state_json()
            .get("orders")
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let id = |field| LogicalOrderId(Digest::parse_hex(expected.str_field(field).unwrap()).unwrap());
    let active = recovered.core.order(&id("active")).unwrap();
    let unknown = recovered.core.order(&id("unknown")).unwrap();
    assert_eq!(active.state, myrmeon_core::oms::OrderState::Installed);
    assert_eq!(unknown.state, myrmeon_core::oms::OrderState::Unknown);
    assert!(active.reserved_cash.is_positive() && unknown.reserved_cash.is_positive());
    let old = id("archive_in_epoch_one");
    let recent = id("archive_in_epoch_two");
    assert!(recovered.core.order(&old).is_none() && recovered.core.order(&recent).is_none());
    let logical = LogicalTime::new(TimelineId::new("archive-restore-timeline").unwrap(), 99_000);
    let mono = MonoTime::new("archive-restore-boot", 99_000);
    recovered
        .core
        .ensure_historical_order(old, &logical, &mono)
        .unwrap();
    recovered
        .core
        .ensure_historical_client(
            expected.str_field("archive_epoch_two_client").unwrap(),
            &logical,
            &mono,
        )
        .unwrap();
    assert_eq!(
        recovered.core.order(&old).unwrap().state,
        myrmeon_core::oms::OrderState::ProvenNotSent
    );
    assert_eq!(
        recovered.core.order(&recent).unwrap().state,
        myrmeon_core::oms::OrderState::ProvenNotSent
    );
    assert_eq!(recovered.core.archived_order_count(), 22);
    assert_eq!(
        recovered
            .core
            .to_state_json()
            .get("orders")
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        4
    );
    assert_eq!(recovered.core.drain_events().len(), 2);
    eprintln!("archive_child_pid={} base={} tail={} epoch={} archived_before=24 resident_before=2 archived_after=22 resident_after=4 active=1 unknown=1", std::process::id(), recovered.base_sequence, recovered.range.events, recovered.range.anchor.position.epoch);
}

#[test]
#[ignore = "requires an explicitly configured disposable PostgreSQL database"]
fn round9_final_pg_multi_order_archive_recovers_in_new_process() {
    use myrmeon_core::event::{TransportFact, TransportKind};
    use myrmeon_core::ids::SendAttemptId;

    if let Some(path) = std::env::var_os(ARCHIVE_RESTORE_FIXTURE) {
        restart_archive_child(Path::new(&path));
        return;
    }
    let config = restart_archive_pg_config();
    let mut pg = PgConnection::connect(&config).unwrap();
    ensure_schema(&mut pg).unwrap();
    ensure_identity_schema(&mut pg).unwrap();
    prefix::ensure_schema(&mut pg).unwrap();
    let domain = format!(
        "r9-archive-restore-{}-{}",
        std::process::id(),
        crate::jsonutil::now_ns()
    );
    let stream = format!("domain:{domain}");
    let timeline = TimelineId::new("archive-restore-timeline").unwrap();
    let run = LogicalRunId::new("archive-restore-run").unwrap();
    let strategy = StrategyId::new("restore-strategy").unwrap();
    let logical = LogicalTime::new(timeline.clone(), 1000);
    let mono = MonoTime::new("archive-restore-boot", 1000);
    let quote = AssetId::new("USDT").unwrap();
    let cash = Cash::parse("10000").unwrap();
    let product = match std::env::var("MYRMEON_R9_ARCHIVE_PRODUCT").as_deref() {
        Ok("PERPETUAL") => Product::Perpetual, Err(_) | Ok("SPOT") => Product::Spot, _ => panic!("invalid fixture product"),
    };
    let mut core = EconomicCore::new(
        EconomicCoreConfig {
            descriptor: descriptor_for(
                "restore-domain",
                &domain,
                Mode::Paper,
                "sim",
                "restore-account",
                "BTCUSDT",
                product,
                &["BTC", "USDT"],
            )
            .unwrap(),
            base: AssetId::new("BTC").unwrap(),
            quote: quote.clone(),
            fee_bps: Bps(10),
            limits: RiskLimits {
                max_order_notional: cash,
                min_order_notional: Cash::parse("1").unwrap(),
                max_in_flight_notional: cash,
                max_open_orders: 16,
                max_position_notional: Cash::ZERO,
                max_account_position_notional: Cash::ZERO,
                price_band_bps: Some(Bps::ONE_HUNDRED_PERCENT),
            },
            capital: CapitalAuthorization::fixed(cash),
            client_namespace: "restore.run".into(),
            logical_run: run.clone(),
            next_client_ordinal: 1,
            order_deadline_ns: 5_000_000_000,
            risk_contract_version: "risk/1".into(),
        },
        timeline.clone(),
    )
    .unwrap();
    core.install_balance(&quote, cash).unwrap();
    core.allocate(&strategy, &quote, cash).unwrap();
    let opening = core.clone();
    let identity = IdentityIndexConfig {
        enabled: true,
        required_version: IDENTITY_INDEX_VERSION,
    };
    let mut identity_state = load_stream(&mut pg, &stream, 1, &identity)
        .unwrap()
        .unwrap()
        .identity
        .unwrap();
    let price = Price::parse("100").unwrap();
    let mut orders = Vec::new();
    let mut old_epoch_end = 0;
    let mut expected = Json::object();
    for epoch in 1..=2 {
        core.set_stream_epoch(epoch);
        for slot in (epoch - 1) * 13..epoch * 13 {
            let trigger = TriggerKey {
                mode: Mode::Paper,
                logical_run: run.clone(),
                scope: ScopeId::new("sim-BTCUSDT").unwrap(),
                schedule_digest: Digest::of(b"restore schedule"),
                channel: ChannelId::new("trade").unwrap(),
                canonical_occurrence_key: format!("trade:{slot}"),
            };
            let proposal = proposal_for(
                DecisionKey {
                    strategy_id: strategy.clone(),
                    strategy_version: "1".into(),
                    trigger_digest: trigger.digest(),
                    predecessor_revision: 0,
                    decision_slot: DecisionSlot(slot as u32),
                },
                trigger,
                cut_ref("sim-BTCUSDT", slot + 1, &timeline).unwrap(),
                strategy.clone(),
                run.clone(),
                1,
                0,
                vec![Action::PlaceIoc {
                    venue: VenueId::new("sim").unwrap(),
                    instrument: InstrumentId::new("BTCUSDT").unwrap(),
                    product,
                    side: Side::Buy,
                    price,
                    qty: Qty::parse("1").unwrap(),
                }],
            );
            let receipt = core.admit(&proposal, &logical, &mono, Some(price)).unwrap();
            let order = &receipt.order_refs[0];
            let id = order.logical_order_id;
            if slot == 12 {
                expected = expected.set("active", Json::str(id.hex()));
            } else if slot == 25 {
                let mut fact = TransportFact {
                    writer_id: "restore-fault-writer".into(),
                    writer_sequence: 1,
                    attempt_id: SendAttemptId::derive(id, order.auth_generation, 0),
                    logical_order_id: id,
                    kind: TransportKind::WriterStarted,
                    wire_digest: Digest::of(b"writer attempt"),
                    clock: mono.clone(),
                    causal_ref: None,
                };
                core.install_transport_fact(&fact, &logical, &mono).unwrap();
                fact.writer_sequence = 2;
                fact.kind = TransportKind::PossiblySent;
                core.install_transport_fact(&fact, &logical, &mono).unwrap();
                expected = expected.set("unknown", Json::str(id.hex()));
            } else {
                core.install_local_not_sent(
                    &id,
                    LocalNotSentReason::WriterQueueFull,
                    &Json::object(),
                    &logical,
                    &mono,
                )
                .unwrap();
                orders.push(id);
                if slot == 0 {
                    expected = expected.set("archive_in_epoch_one", Json::str(id.hex()));
                }
                if slot == 13 {
                    expected = expected
                        .set("archive_in_epoch_two", Json::str(id.hex()))
                        .set(
                            "archive_epoch_two_client",
                            Json::str(order.client_order_id.as_str()),
                        );
                }
            }
        }
        let events = core.drain_events();
        let last = events.last().unwrap();
        if epoch == 1 {
            old_epoch_end = last.sequence;
        }
        identity_state = persist_batch(
            &mut pg,
            &stream,
            epoch,
            &events,
            last.sequence,
            &last.event_id,
            Some((&identity, &identity_state)),
        )
        .unwrap()
        .unwrap();
    }
    assert_eq!(orders.len(), 24);
    assert_eq!(
        core.to_state_json()
            .get("orders")
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        26
    );
    let ledger_before = core.to_state_json().get("ledger").unwrap().clone();
    let witness_root = std::env::var_os("MYRMEON_R9_ARCHIVE_EVIDENCE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let witness = witness_root.join(&domain);
    std::fs::create_dir_all(&witness).unwrap();
    let mut head = prefix::Head {
        epoch: 2,
        sequence: core.seq(),
        event_id: core.last_event_id().unwrap(),
    };
    let mut chain = prefix::admit(&mut pg, &witness, &stream, head).unwrap();
    let describe = |chain: prefix::Chain, head: prefix::Head| {
        chain.describe(
            &stream,
            Json::object()
                .set("stream_id", Json::str(&stream))
                .set("durable_prefix", Json::int(head.sequence as i64))
                .set("durable_digest", Json::str(head.event_id.hex())),
        )
    };
    let pin = prefix::replay::Pin::from_journal(&stream, &describe(chain, head)).unwrap();
    let store = restart_store(config.clone(), &stream, pin, &witness, &opening);
    store.recover(&opening).unwrap();
    let slot = std::fs::read(witness.join("service.economic-checkpoint.0.json")).unwrap();
    let slot_digest = Digest::of(&slot).hex();
    let checkpoint_sequence = head.sequence;
    let first_state = core.semantic_digest().hex();
    core.set_historical_order_reader(store.archive_reader());
    let publisher = store.spawn(opening.clone()).unwrap();
    let pause_for_kill = |stage: &str, chain: prefix::Chain, head: prefix::Head, expected: &Json, state: &str| {
        if std::env::var("MYRMEON_R9_ARCHIVE_INTERRUPT").ok().as_deref() != Some(stage) { return; }
        let evidence = Json::object().set("stream_id", Json::str(&stream))
            .set("opening", opening.to_state_json()).set("pin", describe(chain, head))
            .set("expected", expected.clone().set("state_digest", Json::str(state))
                .set("checkpoint_sequence", Json::int(checkpoint_sequence as i64)))
            .set("crash_stage", Json::str(stage));
        crate::jsonutil::save(&witness.join("fixture.json"), &evidence).unwrap();
        std::fs::write(witness.join("ready-to-kill"), std::process::id().to_string()).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(30));
        panic!("fixture owner did not terminate the process");
    };
    while let Some((_, group)) = publisher.take_retirement_batch() {
        assert_eq!(group.len(), 12);
        if core.archived_order_count() == 0 {
            expected = expected.set("first_retired", group[0].get("order_id").unwrap().clone());
        }
        for proof in group {
            assert_eq!(proof.str_field("slot_digest").unwrap(),slot_digest);
            assert!(core.archive_local_unsent(&proof, &logical, &mono).unwrap());
        }
        if core.archived_order_count() == 12 {
            pause_for_kill("before-commit", chain, head, &expected, &first_state);
        }
        let events = core.drain_events();
        let last = events.last().unwrap();
        let next = chain.extend(&stream, 2, head.sequence, head.event_id, &events);
        identity_state = persist_batch_with_prefix(
            &mut pg,
            &stream,
            2,
            &events,
            last.sequence,
            &last.event_id,
            Some((&identity, &identity_state)),
            Some(&next),
        )
        .unwrap()
        .unwrap();
        core.release_durable_archives(last.sequence);
        chain = next.0;
        head = prefix::Head {
            epoch: 2,
            sequence: last.sequence,
            event_id: last.event_id,
        };
        if core.archived_order_count() == 12 {
            pause_for_kill("after-commit", chain, head, &expected, &core.semantic_digest().hex());
        }
    }
    assert_eq!(core.archived_order_count(), 24);
    assert_eq!(
        core.to_state_json()
            .get("orders")
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(core.to_state_json().get("ledger"), Some(&ledger_before));
    expected = expected
        .set("checkpoint_sequence", Json::int(checkpoint_sequence as i64))
        .set("state_digest", Json::str(core.semantic_digest().hex()));
    crate::jsonutil::save(
        &witness.join("fixture.json"),
        &Json::object()
            .set("stream_id", Json::str(&stream))
            .set("opening", opening.to_state_json())
            .set("pin", describe(chain, head))
            .set("expected", expected),
    )
    .unwrap();
    if let Ok(stage) = std::env::var("MYRMEON_R9_CHECKPOINT_INTERRUPT") {
        let fixture_path = witness.join("fixture.json");
        let meta = crate::jsonutil::load(&fixture_path).unwrap().set("publication_boundary", Json::str(&stage));
        crate::jsonutil::save(&fixture_path, &meta).unwrap();
        std::fs::write(witness.join("checkpoint-crash-armed"), &stage).unwrap();
        let ack = myrmeon_core::event::JournalAck { session_id: "isolated-publisher".into(), stream_id: stream.clone(),
            epoch: head.epoch, received_prefix: head.sequence, durable_prefix: head.sequence, verified_digest: head.event_id };
        publisher.note_durable(&chain.describe_ack(crate::protocol::journal_ack_message(&ack)), &ack, head.sequence);
        publisher.wake();
        std::thread::sleep(std::time::Duration::from_secs(30));
        panic!("checkpoint boundary did not interrupt publication: {:?}", publisher.status());
    }
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            ARCHIVE_RESTORE_TEST,
            "--nocapture",
            "--test-threads=1",
        ])
        .env(ARCHIVE_RESTORE_FIXTURE, &witness)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let child_pid = child.id();
    let result = child.wait_with_output().unwrap();
    std::fs::write(witness.join("child.stdout"), &result.stdout).unwrap();
    std::fs::write(witness.join("child.stderr"), &result.stderr).unwrap();
    assert!(
        result.status.success(),
        "{}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert_ne!(child_pid, std::process::id());
    let raw = pg.simple_query(&format!("SELECT epoch, count(*) FROM myrmeon_journal.journal_events WHERE stream_id={} GROUP BY epoch ORDER BY epoch", pg::quote_literal(&stream))).unwrap();
    assert_eq!(
        raw[0][1].as_deref(),
        Some(old_epoch_end.to_string().as_str())
    );
    assert_eq!(
        raw[1][1].as_deref(),
        Some((head.sequence - old_epoch_end).to_string().as_str())
    );
    eprintln!("archive_restore_witness={} parent_pid={} child_pid={} child_exit={} physical_rows={} epoch_one={} checkpoint={} resident_before=26 resident_after=2", witness.display(), std::process::id(), child_pid, result.status, head.sequence, old_epoch_end, checkpoint_sequence);
}
