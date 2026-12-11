#[test]
#[ignore = "requires the disposable loopback PostgreSQL and a dedicated evidence directory"]
fn round9_task16_matched_prefix_append() {
    struct Arm {
        mode: &'static str,
        stream: String,
        rolling: bool,
        config: IdentityIndexConfig,
        identity: Option<IdentityIndexState>,
        chain: Option<prefix::Chain>,
        elapsed: Vec<u64>,
    }

    let config = live_pg_config().expect("explicit isolated PG credentials");
    assert_eq!((config.host.as_str(), config.port), ("127.0.0.1", 55436));
    let directory = std::path::PathBuf::from(std::env::var_os("MYRMEON_R9_PREFIX_WITNESS_DIR")
        .expect("dedicated benchmark evidence directory"));
    std::fs::create_dir(&directory).unwrap();
    let mut pg = PgConnection::connect(&config).unwrap();
    ensure_schema(&mut pg).unwrap();
    ensure_identity_schema(&mut pg).unwrap();
    prefix::ensure_schema(&mut pg).unwrap();

    let mut arms = [("baseline", false, false), ("rolling", true, false),
        ("identity", false, true), ("both", true, true)].map(|(mode, rolling, enabled)| {
        let stream = identity_test_stream(&format!("append-matched-{mode}"));
        let config = IdentityIndexConfig { enabled, ..IdentityIndexConfig::default() };
        let initial = load_stream(&mut pg, &stream, 1, &config).unwrap().unwrap();
        assert_eq!((initial.durable, initial.durable_digest), (0, Digest::ZERO));
        let chain = rolling.then(|| prefix::admit(&mut pg, &directory, &stream,
            prefix::Head { epoch: 1, sequence: 0, event_id: Digest::ZERO }).unwrap());
        Arm { mode, stream, rolling, config, identity: initial.identity, chain, elapsed: Vec::new() }
    });
    const WARMUP: usize = 12;
    const ROUNDS: usize = 96;
    let batches: Vec<_> = (0..WARMUP + ROUNDS).map(|round| identity_batch(1, (round * 3 + 1) as u64)).collect();
    let mut durable = 0;
    let mut digest = Digest::ZERO;
    for (round, events) in batches.iter().enumerate() {
        let last = events.last().unwrap();
        // Interleave the arms and rotate the starting arm each round. Each arm
        // receives the exact same ordered body, without concurrent writers.
        for offset in 0..arms.len() {
            let index = (round + offset) % arms.len();
            let arm = &mut arms[index];
            let started = std::time::Instant::now();
            let mut pending = arm.chain.map_or(AppendPrefix::Disabled, |chain| AppendPrefix::Contiguous {
                chain, guard: chain.guard_sql(&arm.stream, 1, durable, digest),
            });
            let next_identity = persist_journal_batch(&mut pg, &arm.stream, 1, events,
                last.sequence, &last.event_id, arm.identity.as_ref().map(|state| (&arm.config, state)),
                &mut pending).unwrap();
            let elapsed = started.elapsed().as_nanos() as u64;
            if round >= WARMUP { arm.elapsed.push(elapsed); }
            arm.chain = pending.chain();
            arm.identity = next_identity;
        }
        durable = last.sequence;
        digest = last.event_id;
    }
    let expected: Vec<_> = batches.iter().flatten().map(DomainEvent::to_json).collect();
    let body_digest = Digest::of_json(&Json::array(expected.clone())).hex();
    for arm in arms {
        let loaded = load_stream_with_prefix(&mut pg, &arm.stream, 1, &arm.config,
            arm.rolling.then_some(directory.as_path())).unwrap().unwrap();
        assert_eq!((loaded.durable, loaded.durable_digest), (durable, digest));
        assert_eq!(loaded.identity.is_some(), arm.config.enabled);
        assert_eq!(loaded.prefix.map(|chain| chain.describe_ack(Json::object())),
            arm.chain.map(|chain| chain.describe_ack(Json::object())));
        let mut expected_prefix = loaded.prefix.map(|chain| {
            let proof = chain.describe(&arm.stream, Json::object());
            let admission = proof.get("history_admission").unwrap();
            assert_eq!(admission.int_field("base_prefix"), Ok(0));
            let genesis = Digest::of_json(&Json::object()
                .set("schema", Json::str("myrmeon-journal-prefix-genesis/1"))
                .set("stream_id", Json::str(&arm.stream))
                .set("history_generation", Json::str(admission.str_field("history_generation").unwrap())));
            assert_eq!(admission.str_field("base_prefix_digest").unwrap(), genesis.hex());
            genesis
        });
        let payloads = pg.simple_query(&format!("SELECT payload::text, prefix_digest, event_id FROM myrmeon_journal.journal_events
            WHERE stream_id={} ORDER BY epoch,sequence", pg::quote_literal(&arm.stream))).unwrap();
        let observed: Vec<_> = payloads.iter().map(|row| {
            assert_eq!(row[1].is_some(), arm.rolling);
            let envelope = Json::parse(row[0].as_deref().unwrap()).unwrap();
            assert_eq!(row[2].as_deref(), Some(envelope.str_field("event_id").unwrap()));
            if let Some(previous) = expected_prefix.as_mut() {
                // Independent forward fold of the pre-change canonical wire formula.
                *previous = Digest::of_json(&Json::object()
                    .set("schema", Json::str("myrmeon-journal-prefix/1"))
                    .set("sequence", Json::int(envelope.int_field("sequence").unwrap()))
                    .set("previous", Json::str(previous.hex()))
                    .set("envelope", Json::str(Digest::of_json(&envelope).hex())));
                assert_eq!(row[1].as_deref().unwrap(), previous.hex());
            }
            envelope
        }).collect();
        assert_eq!(observed, expected);
        let mut sorted = arm.elapsed.clone();
        sorted.sort_unstable();
        let percentile = |n: usize| Json::int(sorted[(n * ROUNDS).div_ceil(100) - 1] as i64);
        let output = Json::object().set("mode", Json::str(arm.mode)).set("stream", Json::str(&arm.stream))
            .set("rounds", Json::int(ROUNDS as i64)).set("warmup", Json::int(WARMUP as i64))
            .set("body_digest", Json::str(&body_digest)).set("durable_sequence", Json::int(durable as i64))
            .set("durable_digest", Json::str(digest.hex()))
            .set("verified_rolling_head", loaded.prefix.map_or(Json::Null, |chain| chain.describe_ack(Json::object())))
            .set("independently_verified_prefix_rows", Json::int(if arm.rolling { durable as i64 } else { 0 }))
            .set("p50_ns", percentile(50)).set("p95_ns", percentile(95)).set("p99_ns", percentile(99))
            .set("commit_samples_ns", Json::array(arm.elapsed.into_iter().map(|ns| Json::int(ns as i64)).collect()));
        println!("R9_PREFIX_APPEND_MATCHED {}", output.canonical_string());
    }
}
