//! Task 16 A02/C1. Two real managed Worker processes, replayed ordered inputs,
//! and actual EconomicCore admission on a controlled, loopback-only IPC peer.
#![cfg(feature = "candle")]

mod mc_support;

use mc_support::*;
use myrmeon_core::{
    core::{descriptor_for, EconomicCore, EconomicCoreConfig},
    event::{DecisionProposal, DecisionReceipt, Disposition},
    fixed::{Bps, Cash, Price},
    ids::{AssetId, Digest, LogicalRunId, Mode, Product, StrategyId},
    json::{Json, MAX_DOCUMENT_BYTES, MAX_PERSISTED_WORKER_STATE_BYTES},
    market::ChannelKind,
    risk::{CapitalAuthorization, RiskLimits},
    strategy::{builtins, Program, StrategyEngine, StrategyManifest},
    time::MonoTime,
};
use myrmeon_platform::ipc::{handshake_server, read_frame, set_timeouts, write_frame};
use myrmeon_runtime::protocol;
use std::{
    fs,
    io::{ErrorKind, Write},
    net::{Shutdown, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const BOOT: &str = "a02-candle-loopback-boot";
const TOKEN: &str = "a02-candle-loopback-token";
const SCOPE: &str = "a02-candle-loopback-scope";
const STRATEGY: &str = "a02-candle-worker";
const RUN: &str = "a02-candle-run";
const WIDTH: usize = 1280;
const SEED: u64 = 37;
const READY: &str = "MANAGED_WORKER_READY";
const COMMITTED: &str = "WORKER_CHECKPOINT_COMMITTED";
const CHECKPOINT: &str = "private-state.json";

fn write_json(path: &Path, document: &Json) {
    fs::write(path, document.canonical_bytes()).unwrap();
}

fn config(dir: &Path, listener: &TcpListener, c6_window: bool) -> (PathBuf, Digest, Digest) {
    let binding = binding(
        "spot-obs",
        SPOT,
        Product::Spot,
        ChannelKind::Observation,
        &["close"],
        0,
        "data:spot:read",
    );
    let layer = Json::object()
        .set("width", Json::int(WIDTH as i64))
        .set("activation", Json::str("tanh"));
    let params = Json::object()
        .set("training", Json::str("window"))
        .set("backend", Json::str("cpu"))
        .set("optimizer", Json::str("adamw"))
        .set("layers", Json::array(vec![layer.clone(), layer]))
        .set("output", Json::str("sigmoid"))
        .set("horizon_events", Json::int(1))
        .set("batch_size", Json::int(2))
        .set("window_size", Json::int(16))
        .set("train_every_events", Json::int(8))
        .set("seed", Json::int(SEED as i64));
    let params = if c6_window {
        params.set("epochs", Json::int(4))
            .set("train_every_events", Json::int(C6_TRAIN_EVERY as i64))
            .set("deterministic_worker_recovery", Json::Bool(true))
    } else { params };
    let node = instance(
        "learner",
        "online.candle",
        params,
        vec![
            ("sample".into(), "spot-obs", "close"),
            ("label".into(), "spot-obs", "close"),
            ("f1".into(), "spot-obs", "close"),
        ],
    )
    .set("semantic_version", Json::str("2"));
    let plan = plan(vec![node], vec![]);
    let manifest = StrategyManifest::component_plan_manifest(
        STRATEGY,
        "1.0.0",
        plan.clone(),
        vec![binding.clone()],
        vec![ChannelKind::Observation],
        Product::Spot,
        vec!["READ_MARKET".into(), "SPOT_IOC".into()],
        &builtins::registry().unwrap(),
    )
    .unwrap();
    let declared_bytes = manifest.resource_limits.max_state_bytes as i64;
    let buy = buy_rule("learned-buy", compare(component_operand("learner"), "GT", constant("-1")));
    let buy = if c6_window {
        let action = buy.get("action").unwrap().clone().set("cash_bps", Json::int(100));
        buy.set("action", action)
    } else { buy };
    let program = program(vec![
        buy,
        no_order_rule("warming", Json::object().set("kind", Json::str("ALWAYS"))),
    ])
    .to_json();
    let program_digest = Digest::of_json(&program);
    let composition = Json::object()
        .set("action", Json::str("compose"))
        .set("strategy_id", Json::str(STRATEGY))
        .set("strategy_version", Json::str("1.0.0"))
        .set(
            "resource_limits",
            Json::object().set("max_memory_bytes", Json::int(declared_bytes)),
        )
        .set(
            "execution_scope",
            Json::object()
                .set("venue", Json::str(SPOT))
                .set("instrument", Json::str(INSTRUMENT))
                .set("product", Json::str("SPOT")),
        )
        .set("source_bindings", Json::array(vec![binding.to_json()]))
        .set(
            "decision_triggers",
            Json::array(vec![Json::str("OBSERVATION")]),
        )
        .set("component_plan", plan.to_json())
        .set("program", program.clone());
    write_json(&dir.join("compose-request.json"), &composition);
    let mut composer = Command::new(env!("CARGO_BIN_EXE_myrmeon-replay"))
        .arg("--research")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    composer
        .stdin
        .take()
        .unwrap()
        .write_all(&composition.canonical_bytes())
        .unwrap();
    let output = composer.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let composed = Json::parse(std::str::from_utf8(&output.stdout).unwrap()).unwrap();
    write_json(&dir.join("compose-result.json"), &composed);
    assert_eq!(
        composed.bool_field("ok"),
        Ok(true),
        "{}",
        composed.canonical_string()
    );
    let manifest =
        StrategyManifest::from_json(composed.get("request").unwrap().get("manifest").unwrap())
            .unwrap();
    assert_eq!(
        manifest.resource_limits.max_state_bytes,
        declared_bytes as u64
    );
    assert_eq!(
        manifest.resource_limits.max_memory_bytes,
        declared_bytes as u64
    );
    let manifest_digest = manifest.digest();
    let path_value = |name: &str| Json::str(dir.join(name).display().to_string());
    let path = dir.join("worker.json");
    fs::write(dir.join("boot.txt"), format!("{BOOT}\n")).unwrap();
    write_json(
        &path,
        &Json::object()
            .set("engine", Json::str("component-plan"))
            .set(
                "service_addr",
                Json::str(listener.local_addr().unwrap().to_string()),
            )
            .set("token", Json::str(TOKEN))
            .set("boot_file", path_value("boot.txt"))
            .set("strategy_id", Json::str(STRATEGY))
            .set("venue", Json::str(SPOT))
            .set("instrument", Json::str(INSTRUMENT))
            .set("mode", Json::str("PAPER"))
            .set("logical_run", Json::str(RUN))
            .set("product", Json::str("SPOT"))
            .set("manifest", manifest.to_json())
            .set(
                "component_plan",
                manifest.calculation_plan.as_ref().unwrap().to_json(),
            )
            .set("program", program)
            .set("source_bindings", Json::array(vec![binding.to_json()]))
            .set(
                "decision_triggers",
                Json::array(vec![Json::str("OBSERVATION")]),
            )
            .set("state_path", path_value(CHECKPOINT))
            .set("log_path", path_value("worker-decisions.jsonl"))
            .set("ready_file", path_value("worker-ready.json"))
            .set("report_path", path_value("worker-report.json")),
    );
    (path, manifest_digest, program_digest)
}

struct Peer {
    child: Child,
    socket: TcpStream,
    dir: PathBuf,
    install: Json,
    manifest: Digest,
    program: Digest,
    pending_candidate: Option<Json>,
    c6_window: bool,
}

impl Peer {
    fn start(dir: PathBuf, checkpoint: Option<&[u8]>) -> Self {
        Self::start_window(dir, checkpoint, false)
    }

    fn start_window(dir: PathBuf, checkpoint: Option<&[u8]>, c6_window: bool) -> Self {
        fs::create_dir(&dir).unwrap();
        if let Some(bytes) = checkpoint {
            fs::write(dir.join(CHECKPOINT), bytes).unwrap();
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let (config, manifest, program) = config(&dir, &listener, c6_window);
        let error_path = dir.join("worker.stderr");
        let mut child = Command::new(env!("CARGO_BIN_EXE_myrmeon-strategy-worker"))
            .arg("--config")
            .arg(config)
            .env("MYRMEON_MANAGED_WORKER_TICKET", "a02-candle-loopback")
            .env("MYRMEON_TRACE_DIR", dir.join("trace"))
            .env_remove("MYRMEON_MANAGED_WORKER_TICKET")
            .env_remove("MYRMEON_TRACE_DIR")
            .stdout(Stdio::null())
            .stderr(fs::File::create(&error_path).unwrap())
            .spawn()
            .unwrap();
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline || child.try_wait().unwrap().is_some() {
                        let _ = child.kill();
                        let _ = child.wait();
                        panic!(
                            "Worker did not connect: {}",
                            fs::read_to_string(&error_path).unwrap()
                        );
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("Worker listener: {error}"),
            }
        };
        socket.set_nonblocking(false).unwrap();
        set_timeouts(&socket, if c6_window { 20_000 } else { 120_000 }, 15_000).unwrap();
        handshake_server(&mut socket, TOKEN, BOOT).unwrap();
        write_frame(&mut socket, &protocol::message("WELCOME")).unwrap();
        let install = read_frame(&mut socket).unwrap();
        assert_eq!(install.str_field("type"), Ok(protocol::WORKER_INSTALL));
        assert_eq!(
            install.str_field("paper_recovery_policy"),
            Ok("CANDLE_CPU_ASYNC_ADOPTION")
        );
        Self {
            child,
            socket,
            dir,
            install,
            manifest,
            program,
            pending_candidate: None,
            c6_window,
        }
    }

    fn installed(
        &mut self,
        session: i64,
        accepted: u64,
        head: i64,
        replay: &[Json],
        receipts: Vec<Json>,
    ) {
        let recovering = self.install.get("resume_checkpoint") != Some(&Json::Null);
        let installed = protocol::message(protocol::WORKER_INSTALLED)
                .set("auth_generation", Json::int(1))
                .set("session", Json::int(session))
                .set("program_digest", Json::str(self.program.hex()))
                .set("accepted_cursor", Json::int(accepted as i64))
                .set("checkpoint_watermark", Json::Bool(true))
                .set("durable_watermark_required", Json::Bool(true))
                .set("managed_ready_required", Json::Bool(true))
                .set(
                    "worker_recovery",
                    Json::object()
                        .set("scope", Json::str(SCOPE))
                        .set("service_epoch", Json::int(1))
                        .set("first_start", Json::Bool(!recovering))
                        .set("anchor_valid", Json::Bool(recovering))
                        .set("same_epoch", Json::Bool(recovering))
                        .set("receipts_complete", Json::Bool(true))
                        .set("input_coverage", Json::Bool(recovering))
                        .set("input_head", Json::int(head))
                        .set("replay_frames", Json::int(replay.len() as i64))
                        .set("original_receipts", Json::array(receipts)),
                );
        let installed = if self.c6_window {
            installed.set("model_adoption_protocol", Json::str("ORDERED_AD_V3"))
        } else { installed };
        self.send(&installed);
        for frame in replay {
            self.send(frame);
        }
    }

    fn send(&mut self, frame: &Json) {
        write_frame(&mut self.socket, frame).unwrap();
    }

    fn receive(&mut self) -> Json {
        read_frame(&mut self.socket).unwrap_or_else(|error| {
            panic!(
                "{}: {error}\n{}",
                self.dir.display(),
                fs::read_to_string(self.dir.join("worker.stderr")).unwrap()
            )
        })
    }

    fn proposal(&mut self) -> (Json, DecisionProposal) {
        loop {
            let frame = self.receive();
            match frame.str_field("type").unwrap() {
                COMMITTED => {
                    if frame.get("model_candidates").is_some() {
                        self.pending_candidate = Some(frame);
                    }
                }
                protocol::DECISION_PROPOSAL => {
                    let proposal = protocol::proposal_from(&frame).unwrap();
                    return (frame, proposal);
                }
                other => panic!(
                    "expected proposal; received {other}: {}",
                    frame.canonical_string()
                ),
            }
        }
    }

    fn commit(&mut self, cursor: i64, key: &str) -> (Json, Vec<u8>, Json) {
        loop {
            let frame = self
                .pending_candidate
                .take()
                .unwrap_or_else(|| self.receive());
            assert_eq!(frame.str_field("type"), Ok(COMMITTED));
            if frame.int_field("input_cursor") != Ok(cursor) || frame.get(key).is_none() {
                continue;
            }
            assert_eq!(frame.str_field("scope"), Ok(SCOPE));
            assert_eq!(frame.str_field("strategy"), Ok(STRATEGY));
            assert_eq!(frame.str_field("file_name"), Ok(CHECKPOINT));
            assert_eq!(
                frame.str_field("manifest_digest"),
                Ok(self.manifest.hex().as_str())
            );
            assert_eq!(
                frame.str_field("program_digest"),
                Ok(self.program.hex().as_str())
            );
            assert_eq!(frame.int_field("service_epoch"), Ok(1));
            let bytes = fs::read(self.dir.join(CHECKPOINT)).unwrap();
            assert_eq!(frame.int_field("file_size"), Ok(bytes.len() as i64));
            assert_eq!(
                frame.str_field("file_digest"),
                Ok(Digest::of(&bytes).hex().as_str())
            );
            let (header, _) = checkpoint(&bytes);
            assert_eq!(
                header.int_field("checkpoint_generation"),
                frame.int_field("checkpoint_generation")
            );
            assert_eq!(
                header.str_field("checkpoint_digest"),
                frame.str_field("payload_seal")
            );
            assert_eq!(
                header.str_field("manifest_digest"),
                frame.str_field("manifest_digest")
            );
            return (frame, bytes, header);
        }
    }

    fn finish(&mut self) -> Json {
        self.socket.shutdown(Shutdown::Both).unwrap();
        let status = self.child.wait().unwrap();
        assert!(
            status.success(),
            "{}",
            fs::read_to_string(self.dir.join("worker.stderr")).unwrap()
        );
        Json::parse(&fs::read_to_string(self.dir.join("worker-report.json")).unwrap()).unwrap()
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn checkpoint(bytes: &[u8]) -> (Json, &[u8]) {
    let body = bytes.strip_prefix(b"MYRMEON-WORKER-STATE/2\n").unwrap();
    let len = u64::from_le_bytes(body[..8].try_into().unwrap()) as usize;
    let header = Json::parse(std::str::from_utf8(&body[8..8 + len]).unwrap()).unwrap();
    let raw = &body[8 + len..];
    assert_eq!(header.str_field("schema"), Ok("myrmeon-worker-private-state/2"));
    assert_eq!(header.int_field("raw_state_bytes"), Ok(raw.len() as i64));
    assert!(raw.len() > MAX_DOCUMENT_BYTES && raw.len() <= MAX_PERSISTED_WORKER_STATE_BYTES);
    assert_eq!(
        header.str_field("state_digest"),
        Ok(Digest::of(raw).hex().as_str())
    );
    let mut fields = header.as_object().unwrap().clone();
    let seal = fields.remove("checkpoint_digest").unwrap();
    assert_eq!(
        seal,
        Json::str(Digest::of_json(&Json::Object(fields)).hex())
    );
    (header, raw)
}

fn learned_state(raw: &[u8]) -> (Json, u64, String) {
    let plan = Json::parse_persisted_worker_state(std::str::from_utf8(raw).unwrap()).unwrap();
    let state = plan
        .get("plan")
        .unwrap()
        .get("instances")
        .unwrap()
        .as_array()
        .unwrap()[0]
        .get("state")
        .unwrap();
    // The typed Candle checkpoint keeps ModelState's exact serde serialization
    // between these adjacent fields. Preserve those bytes for the digest oracle.
    let stored = state.str_field("checkpoint").unwrap();
    let (prefix, model_and_metadata) = stored.split_once(",\"model\":").unwrap();
    let (model, _) = model_and_metadata.split_once(",\"model_digest\":").unwrap();
    let metadata: serde_json::Value = serde_json::from_str(&format!("{prefix}}}")).unwrap();
    (
        state.get("value").unwrap().clone(),
        metadata["rng"].as_u64().unwrap(),
        model.to_owned(),
    )
}

fn compare_eager_snapshot(config: &Path, header: &Json, raw: &[u8]) {
    let config = Json::parse(&fs::read_to_string(config).unwrap()).unwrap();
    let manifest = StrategyManifest::from_json(config.get("manifest").unwrap()).unwrap();
    let program = Program::from_json(config.get("program").unwrap()).unwrap();
    let mut plan = engine(
        program,
        &manifest,
        manifest.calculation_plan.as_ref().unwrap(),
    );
    let state = plan
        .restore(raw, header.uint_field("accepted_cursor").unwrap())
        .unwrap();
    assert!(
        plan.snapshot(&state) == raw,
        "eager plan snapshot diverged from the frozen checkpoint"
    );
}

fn economic_core() -> EconomicCore {
    economic_core_with_open_limit(16)
}

fn economic_core_with_open_limit(max_open_orders: usize) -> EconomicCore {
    let base = AssetId::new("BTC").unwrap();
    let quote = AssetId::new("USDT").unwrap();
    let capital = Cash::parse("10000").unwrap();
    let mut core = EconomicCore::new(
        EconomicCoreConfig {
            descriptor: descriptor_for(
                "a02-candle-domain",
                "a02-candle-risk",
                Mode::Paper,
                SPOT,
                "a02-candle-account",
                INSTRUMENT,
                Product::Spot,
                &["BTC", "USDT"],
            )
            .unwrap(),
            base,
            quote: quote.clone(),
            fee_bps: Bps(10),
            limits: RiskLimits {
                max_order_notional: capital,
                min_order_notional: Cash::parse("1").unwrap(),
                max_in_flight_notional: capital,
                max_open_orders,
                max_position_notional: Cash::ZERO,
                max_account_position_notional: Cash::ZERO,
                price_band_bps: Some(Bps::ONE_HUNDRED_PERCENT),
            },
            capital: CapitalAuthorization::fixed(capital),
            client_namespace: "a02.candle".into(),
            logical_run: LogicalRunId::new(RUN).unwrap(),
            next_client_ordinal: 1,
            order_deadline_ns: 5_000_000_000,
            risk_contract_version: "risk/1".into(),
        },
        timeline(),
    )
    .unwrap();
    core.set_auth_generation(1);
    core.install_balance(&quote, capital).unwrap();
    core.allocate(&StrategyId::new(STRATEGY).unwrap(), &quote, capital)
        .unwrap();
    core
}

fn numbered(frame: Json, cursor: i64) -> Json {
    frame.set("worker_input_cursor", Json::int(cursor))
}

fn market(sequence: u64, cursor: i64, core: &EconomicCore) -> Json {
    let close = (100 + 2 * sequence).to_string();
    let cut = cut(
        sequence as i64 * 1_000_000_000,
        "100",
        "101",
        Some(&close),
        sequence,
    );
    let book = core
        .ledger()
        .strategy(&StrategyId::new(STRATEGY).unwrap())
        .unwrap();
    let account = protocol::account_view(
        book.assets.balance(&core.config().quote).free,
        book.assets.balance(&core.config().base).free,
        Cash::ZERO,
        core.financial_revision(),
        1,
    );
    numbered(protocol::market_cut(&cut, Some(account)), cursor)
}

fn admit(core: &mut EconomicCore, proposal: &DecisionProposal, orders: usize) -> DecisionReceipt {
    let logical = &proposal.cut_ref.logical_time;
    let receipt = core
        .admit(
            proposal,
            logical,
            &MonoTime::new(BOOT, logical.ticks_ns),
            Some(Price::parse("101").unwrap()),
        )
        .unwrap();
    assert_eq!(receipt.disposition, Disposition::Accepted);
    assert_eq!(receipt.order_refs.len(), orders, "{receipt:?}");
    receipt
}

#[test]
#[ignore = "trains a large model and runs two managed Worker processes"]
fn task16_a02_large_candle_worker_process_restores_model_and_economic_receipt() {
    let root = std::env::var_os("MYRMEON_A02_EVIDENCE")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::temp_dir().join(format!(
                "myrmeon-a02-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ))
        });
    fs::create_dir(&root).unwrap();
    let mut reference = Peer::start(root.join("reference"), None);
    let reference_pid = reference.child.id();
    let mut core = economic_core();
    reference.installed(1, 0, 0, &[], vec![]);
    let ready = reference.receive();
    assert_eq!(ready.str_field("type"), Ok(READY));
    let mut candidate = None;
    for sequence in 1..=9 {
        let input = 2 * sequence as i64 - 1;
        reference.send(&market(sequence, input, &core));
        let (_, proposal) = reference.proposal();
        if sequence == 9 {
            let (ack, _, _) = reference.commit(input, "model_candidates");
            candidate = Some(ack);
        }
        let receipt = admit(&mut core, &proposal, 0);
        reference.send(&numbered(protocol::receipt_message(&receipt), input + 1));
    }
    let candidate = candidate.unwrap();
    let candidates = candidate
        .get("model_candidates")
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(candidates.len(), 1);
    let a = 19;
    reference.send(&market(10, a, &core));
    let gated = market(11, a + 1, &core);
    reference.send(&gated);
    let (publication, anchor, header) = reference.commit(a, "model_adoptions_digest");
    let resume = header.get("resume").unwrap();
    let facts = resume.get("model_adoptions").unwrap();
    let fact = &facts.as_array().unwrap()[0];
    assert_eq!(fact.int_field("adoption_cursor"), Ok(a));
    assert_eq!(
        fact.int_field("payload_generation"),
        candidate.int_field("checkpoint_generation")
    );
    assert_eq!(
        fact.str_field("candidate_id"),
        candidates[0].str_field("candidate_id")
    );
    assert_eq!(
        publication.str_field("model_adoptions_digest"),
        Ok(Digest::of_json(facts).hex().as_str())
    );
    fs::write(root.join("checkpoint-at-adoption.bin"), &anchor).unwrap();
    let (_, raw) = checkpoint(&anchor);
    compare_eager_snapshot(&reference.dir.join("worker.json"), &header, raw);
    let (_, rng, model) = learned_state(raw);
    let model_digest = Digest::of(model.as_bytes());
    assert_eq!(
        fact.str_field("model_digest"),
        Ok(model_digest.hex().as_str())
    );
    assert!(model.len() > MAX_DOCUMENT_BYTES);
    assert_ne!(rng, SEED);
    let parsed: serde_json::Value = serde_json::from_str(&model).unwrap();
    let expected = [WIDTH, WIDTH, WIDTH * WIDTH, WIDTH, WIDTH, 1];
    let params = parsed["params"].as_array().unwrap();
    assert_eq!(params.len(), expected.len());
    for (param, len) in params.iter().zip(expected) {
        for field in ["values", "first_moment", "second_moment"] {
            assert_eq!(param[field].as_array().unwrap().len(), len, "{field}");
        }
    }
    for field in ["first_moment", "second_moment"] {
        assert!(params[2][field]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_f64().unwrap() != 0.0));
    }
    let optimizer_step = parsed["optimizer_step"].as_u64().unwrap();
    assert!(optimizer_step > 0);
    drop(parsed);
    let f32_bytes = expected.iter().sum::<usize>() * 3 * size_of::<f32>();
    assert!(f32_bytes > MAX_DOCUMENT_BYTES);
    eprintln!("A02 anchor A={a}, model={} B, F32 weights+moments={f32_bytes} B, file={} B, digest={model_digest}, AdamW step={optimizer_step}, RNG={rng}",
        model.len(), anchor.len());

    let d = a + 2;
    let verified = numbered(
        publication
            .clone()
            .set("type", Json::str("WORKER_CHECKPOINT_VERIFIED"))
            .set("schema", Json::str("myrmeon-worker-checkpoint-verified/2"))
            .set(
                "verified_by",
                Json::str("SERVICE_TRUSTED_ROOT_REAL_FILE_READBACK"),
            )
            .set("model_adoptions", facts.clone()),
        d,
    );
    let first_market = market(12, d + 1, &core);
    for frame in [&verified, &first_market] {
        reference.send(frame);
    }
    let (wire, first) = reference.proposal();
    assert_eq!(wire.int_field("model_input_cursor"), Ok(d + 1));
    let identity = &wire.get("model_adoptions").unwrap().as_array().unwrap()[0];
    assert_eq!(
        identity.str_field("adoption_id"),
        fact.str_field("adoption_id")
    );
    assert_eq!(
        identity.str_field("model_digest"),
        fact.str_field("model_digest")
    );
    assert_eq!(identity.int_field("confirmed_input_cursor"), Ok(d));
    let first_receipt = admit(&mut core, &first, 1);
    let accepted = numbered(protocol::receipt_message(&first_receipt), d + 2);
    reference.send(&accepted);
    let mut recovered_core = core.clone();
    let live = market(13, d + 3, &core);
    reference.send(&live);
    let (expected_wire, expected_proposal) = reference.proposal();
    let expected_receipt = admit(&mut core, &expected_proposal, 1);
    reference.send(&numbered(
        protocol::receipt_message(&expected_receipt),
        d + 4,
    ));
    let expected_report = reference.finish();
    assert_eq!(expected_report.int_field("adoption_gated_decisions"), Ok(2));

    let mut restored = Peer::start(root.join("restored"), Some(&anchor));
    let restored_pid = restored.child.id();
    assert_ne!(reference_pid, restored_pid);
    assert_eq!(restored.install.get("resume_checkpoint"), Some(resume));
    let suffix = [gated, verified, first_market, accepted];
    restored.installed(
        2,
        first_receipt.accepted_cursor,
        d + 2,
        &suffix,
        vec![Json::object()
            .set("receipt", first_receipt.to_json())
            .set("payload_digest", Json::str(first.payload_digest().hex()))],
    );
    let ready = restored.receive();
    assert_eq!(ready.str_field("type"), Ok(READY));
    assert_eq!(ready.str_field("outcome"), Ok("EQUIVALENT_RESTORE"));
    assert_eq!(ready.int_field("input_cursor"), Ok(d + 2));
    assert_eq!(
        ready.int_field("accepted_cursor"),
        Ok(first_receipt.accepted_cursor as i64)
    );
    restored.send(&live);
    let (restored_wire, actual) = restored.proposal();
    assert_eq!(actual.payload_digest(), expected_proposal.payload_digest());
    assert_eq!(
        restored_wire.get("model_adoptions"),
        expected_wire.get("model_adoptions")
    );
    let actual_receipt = admit(&mut recovered_core, &actual, 1);
    assert_eq!(actual_receipt, expected_receipt);
    assert_eq!(
        recovered_core.durable_state_digest(),
        core.durable_state_digest()
    );
    restored.send(&numbered(protocol::receipt_message(&actual_receipt), d + 4));
    let restored_report = restored.finish();
    let restore = restored_report.get("restore").unwrap();
    assert_eq!(restore.int_field("original_receipts_applied"), Ok(1));
    assert_eq!(
        restore.int_field("replayed_inputs"),
        Ok(suffix.len() as i64)
    );
    for report in [&expected_report, &restored_report] {
        let diagnostics = report
            .get("component_diagnostics")
            .unwrap()
            .get("learner")
            .unwrap();
        assert_eq!(
            diagnostics.str_field("model_digest"),
            Ok(model_digest.hex().as_str())
        );
        assert_eq!(
            diagnostics.int_field("optimizer_step"),
            Ok(optimizer_step as i64)
        );
    }
    let reference_final = fs::read(reference.dir.join(CHECKPOINT)).unwrap();
    let restored_final = fs::read(restored.dir.join(CHECKPOINT)).unwrap();
    let (reference_header, reference_raw) = checkpoint(&reference_final);
    let (restored_header, restored_raw) = checkpoint(&restored_final);
    assert!(
        restored_raw == reference_raw,
        "full final plan snapshot differs after restore"
    );
    assert_eq!(
        restored_header.get("accepted_cursor"),
        reference_header.get("accepted_cursor")
    );
    assert_eq!(
        restored_header
            .get("resume")
            .unwrap()
            .int_field("input_cursor"),
        Ok(d + 4)
    );
    let (expected_value, expected_rng, expected_model) = learned_state(reference_raw);
    let (actual_value, actual_rng, actual_model) = learned_state(restored_raw);
    assert_eq!(actual_value, expected_value);
    assert_eq!(actual_rng, expected_rng);
    assert_eq!(actual_rng, rng);
    assert!(
        actual_model == expected_model && actual_model == model,
        "persistent trained model or optimizer changed"
    );
    let evidence = Json::object()
        .set("reference_pid", Json::int(reference_pid.into()))
        .set("restored_pid", Json::int(restored_pid.into()))
        .set(
            "shape",
            Json::array(vec![
                Json::int(1),
                Json::int(WIDTH as i64),
                Json::int(WIDTH as i64),
                Json::int(1),
            ]),
        )
        .set(
            "f32_parameters_and_moments_bytes",
            Json::int(f32_bytes as i64),
        )
        .set("persisted_model_bytes", Json::int(model.len() as i64))
        .set("trained_model_digest", Json::str(model_digest.hex()))
        .set("optimizer_step", Json::int(optimizer_step as i64))
        .set("rng", Json::str(rng.to_string()))
        .set("next_value", actual_value)
        .set("candidate_ack", candidate)
        .set("adoption_ack", publication)
        .set("adoption_identity", identity.clone())
        .set(
            "original_replayed_proposal_digest",
            Json::str(first.payload_digest().hex()),
        )
        .set("original_replayed_receipt", first_receipt.to_json())
        .set(
            "next_proposal_digest",
            Json::str(actual.payload_digest().hex()),
        )
        .set("next_receipt", actual_receipt.to_json())
        .set(
            "next_receipt_digest",
            Json::str(Digest::of_json(&actual_receipt.to_json()).hex()),
        )
        .set(
            "reference_final_state_digest",
            reference_header.get("state_digest").unwrap().clone(),
        )
        .set(
            "restored_final_state_digest",
            restored_header.get("state_digest").unwrap().clone(),
        )
        .set(
            "economic_core_digest",
            Json::str(core.durable_state_digest().hex()),
        )
        .set("restore", restore.clone());
    write_json(&root.join("result.json"), &evidence);
    eprintln!("A02 fresh PID {restored_pid} vs reference {reference_pid}, D={d}, next proposal {}, real Core receipt {}, restored {:?}",
        actual.payload_digest().hex(), Digest::of_json(&actual_receipt.to_json()).hex(), ready.str_field("outcome"));
}

const C6_TRAIN_EVERY: u64 = 64;

fn window_trace(peer: &Peer, sequence: u64) -> Json {
    let filename = peer.dir.join("trace/worker-trace.jsonl");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(text) = fs::read_to_string(&filename) {
            if let Some(row) = text.lines().rev().filter_map(|line| Json::parse(line).ok()).find(|row| {
                row.str_field("kind") == Ok("EVENT")
                    && row.uint_field::<u64>("cut_apply_sequence") == Ok(sequence)
            }) {
                return row.get("component_diagnostics").unwrap().get("learner").unwrap().clone();
            }
        }
        assert!(Instant::now() < deadline, "Window trace missing for sequence {sequence}");
        thread::sleep(Duration::from_millis(3));
    }
}

struct WindowFlow {
    core: EconomicCore,
    cursor: i64,
    sequence: u64,
}

impl WindowFlow {
    fn next_market(&mut self) -> Json {
        self.sequence += 1;
        self.cursor += 1;
        market(self.sequence, self.cursor, &self.core)
    }

    fn receipt(&mut self, proposal: &DecisionProposal, orders: usize) -> (Json, DecisionReceipt) {
        self.cursor += 1;
        let receipt = admit(&mut self.core, proposal, orders);
        (numbered(protocol::receipt_message(&receipt), self.cursor), receipt)
    }

    fn proposal(&mut self, peer: &mut Peer, orders: usize) -> (Json, Json, Duration) {
        let began = Instant::now();
        peer.send(&self.next_market());
        let (wire, proposal) = peer.proposal();
        let response_time = began.elapsed();
        assert_eq!(wire.int_field("model_input_cursor"), Ok(self.cursor));
        let (receipt_frame, receipt) = self.receipt(&proposal, orders);
        peer.send(&receipt_frame);
        assert_eq!(receipt.order_refs.len(), orders);
        let trace = window_trace(peer, self.sequence);
        (wire, trace, response_time)
    }

    fn wait_candidate(&mut self, peer: &mut Peer, version: i64, orders: usize) -> (Json, Json) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            thread::sleep(Duration::from_millis(130));
            let (_, trace, _) = self.proposal(peer, orders);
            assert_eq!(trace.int_field("model_version"), Ok(version));
            if trace.bool_field("candidate_ready") == Ok(true) {
                let (ack, _, _) = peer.commit(self.cursor - 1, "model_candidates");
                return (ack, trace);
            }
        }
        panic!("Window candidate for base version {version} did not finish");
    }

    fn adopt(&mut self, peer: &mut Peer, candidate: &Json) -> WindowAdoption {
        peer.send(&self.next_market());
        let a = self.cursor;
        let (publication, anchor, header) = peer.commit(a, "model_adoptions_digest");
        let resume = header.get("resume").unwrap();
        assert!(resume.get("adoption_confirmations").is_none());
        let facts = resume.get("model_adoptions").unwrap();
        let fact = facts.as_array().unwrap()[0].clone();
        assert_eq!(fact.int_field("adoption_cursor"), Ok(a));
        assert_eq!(fact.int_field("payload_generation"), candidate.int_field("checkpoint_generation"));
        assert_eq!(
            fact.str_field("candidate_id"),
            candidate.get("model_candidates").unwrap().as_array().unwrap()[0].str_field("candidate_id"),
        );
        let gated = self.next_market();
        peer.send(&gated);
        self.cursor += 1;
        let confirmation = numbered(
            publication.set("type", Json::str("WORKER_CHECKPOINT_VERIFIED"))
                .set("schema", Json::str("myrmeon-worker-checkpoint-verified/2"))
                .set("verified_by", Json::str("SERVICE_TRUSTED_ROOT_REAL_FILE_READBACK"))
                .set("model_adoptions", facts.clone()),
            self.cursor,
        );
        peer.send(&confirmation);
        WindowAdoption { anchor, header, fact, gated, confirmation }
    }
}

struct WindowAdoption {
    anchor: Vec<u8>,
    header: Json,
    fact: Json,
    gated: Json,
    confirmation: Json,
}

#[test]
#[ignore = "trains two large CPU Window models and starts replacement Worker processes"]
fn round9_final_window_managed_nonblocking_preserves_economic_adoption_and_crash_replay() {
    let root = std::env::var_os("MYRMEON_C6_EVIDENCE").map(PathBuf::from).unwrap_or_else(|| {
        std::env::temp_dir().join(format!("myrmeon-c6-window-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()))
    });
    fs::create_dir(&root).unwrap();
    let mut reference = Peer::start_window(root.join("reference"), None, true);
    let mut flow = WindowFlow { core: economic_core_with_open_limit(128), cursor: 0, sequence: 0 };
    reference.installed(1, 0, 0, &[], vec![]);
    assert_eq!(reference.receive().str_field("type"), Ok(READY));
    for _ in 0..C6_TRAIN_EVERY {
        flow.proposal(&mut reference, 0);
    }
    let (first_candidate, first_fit) = flow.wait_candidate(&mut reference, 0, 0);
    let first = flow.adopt(&mut reference, &first_candidate);
    assert_eq!(first.fact.int_field("version"), Ok(1));
    let first_digest = first.fact.str_field("model_digest").unwrap();
    let first_optimizer = first.fact.int_field("optimizer_step").unwrap();
    assert!(flow.sequence < C6_TRAIN_EVERY * 2, "no input boundary remained before second fit");

    let first_d = flow.cursor;
    let mut current = Json::Null;
    while flow.sequence < C6_TRAIN_EVERY * 2 {
        let (wire, trace, _) = flow.proposal(&mut reference, 1);
        let adoptions = wire.get("model_adoptions").unwrap().as_array().unwrap();
        assert_eq!(adoptions[0].int_field("confirmed_input_cursor"), Ok(first_d));
        assert_eq!(adoptions[0].str_field("model_digest"), Ok(first_digest));
        current = trace;
    }
    assert_eq!(current.bool_field("background_pending"), Ok(true));
    assert_eq!(current.int_field("fit_count_this_process"), Ok(1));
    let began = Instant::now();
    let mut latencies = Vec::new();
    for _ in 0..8 {
        thread::sleep(Duration::from_millis(70));
        let (wire, trace, latency) = flow.proposal(&mut reference, 1);
        assert_eq!(trace.str_field("model_digest"), Ok(first_digest));
        assert_eq!(trace.int_field("optimizer_step"), Ok(first_optimizer));
        assert_eq!(trace.bool_field("background_pending"), Ok(true));
        assert_eq!(trace.int_field("fit_count_this_process"), Ok(1));
        let adoption = &wire.get("model_adoptions").unwrap().as_array().unwrap()[0];
        assert_eq!(adoption.str_field("adoption_id"), first.fact.str_field("adoption_id"));
        assert!(latency < Duration::from_millis(500), "market response waited for Window fit: {latency:?}");
        latencies.push(latency.as_nanos() as i64);
    }
    let concurrent_span = began.elapsed();
    assert!(concurrent_span >= Duration::from_millis(500));
    let (second_candidate, second_fit) = flow.wait_candidate(&mut reference, 1, 1);
    let second_fit_ns = second_fit.int_field("fit_total_wall_ns").unwrap()
        - first_fit.int_field("fit_total_wall_ns").unwrap();
    assert!(second_fit_ns >= 500_000_000, "second actual trainer fit took only {second_fit_ns}ns");
    assert_eq!(second_fit.int_field("fit_count_this_process"), Ok(2));

    let second = flow.adopt(&mut reference, &second_candidate);
    assert_eq!(second.fact.int_field("version"), Ok(2));
    assert_eq!(second.fact.str_field("base_model_digest"), Ok(first_digest));
    assert!(second.fact.int_field("optimizer_step").unwrap() > first_optimizer);
    let resumed_digest = second.fact.str_field("model_digest").unwrap();
    let d = flow.cursor;
    let post_d = flow.next_market();
    reference.send(&post_d);
    let (wire, proposal) = reference.proposal();
    assert_eq!(wire.int_field("model_input_cursor"), Ok(d + 1));
    let identities = wire.get("model_adoptions").unwrap().as_array().unwrap();
    assert_eq!(identities[0].str_field("model_digest"), Ok(resumed_digest));
    assert_eq!(identities[0].int_field("confirmed_input_cursor"), Ok(d));
    let (receipt_frame, receipt) = flow.receipt(&proposal, 1);
    reference.send(&receipt_frame);
    let mut results = vec![Json::object().set("receipt", receipt.to_json())
        .set("payload_digest", Json::str(proposal.payload_digest().hex()))];
    let next_market = flow.next_market();
    reference.send(&next_market);
    let (_, next_proposal) = reference.proposal();
    let (next_receipt_frame, next_receipt) = flow.receipt(&next_proposal, 1);
    reference.send(&next_receipt_frame);
    results.push(Json::object().set("receipt", next_receipt.to_json())
        .set("payload_digest", Json::str(next_proposal.payload_digest().hex())));

    // The Worker has already processed D and two later markets. A is still its
    // last committed image, so the replacement must recover D from the exact suffix.
    let reference_pid = reference.child.id();
    reference.child.kill().unwrap();
    assert!(!reference.child.wait().unwrap().success());
    let crash = fs::read(reference.dir.join(CHECKPOINT)).unwrap();
    assert!(crash == second.anchor, "expected D to need replay from the committed A image");
    let (_, raw_at_a) = checkpoint(&crash);
    let (_, rng, model) = learned_state(raw_at_a);
    assert_eq!(second.fact.str_field("rng"), Ok(rng.to_string().as_str()));
    assert_eq!(resumed_digest, Digest::of(model.as_bytes()).hex());
    assert!(model.len() > MAX_DOCUMENT_BYTES);
    let suffix = [second.gated, second.confirmation, post_d, receipt_frame, next_market, next_receipt_frame];
    let mut restored = Peer::start_window(root.join("restored"), Some(&crash), true);
    let restored_pid = restored.child.id();
    assert_ne!(restored_pid, reference_pid);
    assert_eq!(restored.install.get("resume_checkpoint"), second.header.get("resume"));
    restored.installed(2, next_receipt.accepted_cursor, flow.cursor, &suffix, results);
    let ready = restored.receive();
    assert_eq!(ready.str_field("type"), Ok(READY));
    assert_eq!(ready.str_field("outcome"), Ok("EQUIVALENT_RESTORE"));
    assert_eq!(ready.int_field("input_cursor"), Ok(flow.cursor));
    let recovered_report = restored.finish();
    let recovery = recovered_report.get("restore").unwrap();
    assert_eq!(recovery.int_field("original_receipts_applied"), Ok(2));
    assert_eq!(recovery.int_field("replayed_inputs"), Ok(suffix.len() as i64));
    assert_eq!(recovered_report.int_field("adoption_gated_decisions"), Ok(1));
    let recovered = recovered_report.get("component_diagnostics").unwrap().get("learner").unwrap();
    assert_eq!(recovered.int_field("fit_count_this_process"), Ok(0));
    assert_eq!(recovered.str_field("model_digest"), Ok(resumed_digest));
    assert_eq!(recovered.int_field("optimizer_step"), second.fact.int_field("optimizer_step"));
    let trained_samples = first.fact.int_field("samples_consumed").unwrap()
        + second.fact.int_field("samples_consumed").unwrap();
    assert_eq!(recovered.int_field("label_rows_trained"), Ok(trained_samples));
    assert_eq!(recovered.int_field("consumed_through"), second.fact.int_field("consumed_through"));
    assert_eq!(recovered.get("adoption").unwrap().str_field("batch_digest"),
        second.fact.str_field("batch_digest"));
    let final_bytes = fs::read(restored.dir.join(CHECKPOINT)).unwrap();
    let (final_header, final_raw) = checkpoint(&final_bytes);
    let (_, final_rng, final_model) = learned_state(final_raw);
    assert_eq!(final_rng, rng);
    assert!(final_model == model);
    assert_eq!(final_header.get("resume").unwrap().get("adoption_confirmations").unwrap()
        .as_array().unwrap()[0].int_field("confirmed_input_cursor"), Ok(d));

    write_json(&root.join("result.json"), &Json::object()
        .set("reference_pid", Json::int(reference_pid.into()))
        .set("restored_pid", Json::int(restored_pid.into()))
        .set("first_model", first.fact)
        .set("second_model", second.fact)
        .set("confirmed_cursor", Json::int(d))
        .set("fit_wall_ns", Json::int(second_fit_ns))
        .set("trained_samples", Json::int(trained_samples))
        .set("candidate_file_bytes", Json::int(second_candidate.int_field("file_size").unwrap()))
        .set("adoption_file_bytes", Json::int(crash.len() as i64))
        .set("concurrent_span_ns", Json::int(concurrent_span.as_nanos() as i64))
        .set("market_response_ns", Json::array(latencies.into_iter().map(Json::int).collect()))
        .set("first_replayed_receipt", receipt.to_json())
        .set("second_replayed_receipt", next_receipt.to_json())
        .set("restore", recovery.clone()));
    eprintln!("Window second fit {second_fit_ns}ns, 8 of 8 economic decisions during {concurrent_span:?}, D={d}, 2 deterministic receipts after crash, pids {reference_pid}/{restored_pid}");
}
