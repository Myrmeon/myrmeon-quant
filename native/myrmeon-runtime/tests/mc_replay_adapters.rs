//! MC-W4 historical adapter tests (acceptance mapping MC03/MC05/MC08 REP01-REP04).
//!
//! These tests only use the production historical adapter/driver and the shared
//! `myrmeon_core::market`/`myrmeon_core::component` types. No indicator, strategy or
//! financial logic is reimplemented here.

use myrmeon_core::component::{
    CalculationPlan, ComponentLimits, ComponentRegistry, CompiledPlan,
};
use myrmeon_core::error::EconError;
use myrmeon_core::ids::Product;
use myrmeon_core::market::{ChannelKind, MarketPayload, NormalizedMarketEvent, SourceBinding};
use myrmeon_core::time::TimelineId;
use myrmeon_runtime::backtest::historical_adapter::{
    drive, HistoricalEventStream, HistoricalFeedConfig, HistoricalFormat, HistoricalSource,
    LoadedHistoricalAdapter, ReplayDriver,
};
use std::path::{Path, PathBuf};

fn candidate_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .expect("candidate root")
}

fn timeline() -> TimelineId {
    TimelineId::new("mc-replay-timeline/1").unwrap()
}

fn binding(
    alias: &str,
    venue: &str,
    product: Product,
    instrument: &str,
    channel: ChannelKind,
    schema: &str,
    fields: &[&str],
    depth: u32,
    freshness_ns: i64,
    scope: &str,
) -> SourceBinding {
    SourceBinding {
        alias: alias.to_string(),
        venue: myrmeon_core::ids::VenueId::new(venue).unwrap(),
        product,
        instrument: myrmeon_core::ids::InstrumentId::new(instrument).unwrap(),
        channel,
        schema_version: schema.to_string(),
        required_fields: fields.iter().map(|f| f.to_string()).collect(),
        required_depth: depth,
        freshness_ns,
        authorized_scope: scope.to_string(),
    }
}

fn feed(
    format: HistoricalFormat,
    path: PathBuf,
    binding: SourceBinding,
    provenance: &str,
    rules_version: &str,
) -> HistoricalFeedConfig {
    HistoricalFeedConfig {
        format,
        path,
        binding,
        provenance: provenance.to_string(),
        rules_version: rules_version.to_string(),
        dataset_instrument: None,
        expected_evidence_origin: None,
    }
}

fn synthetic_book_feed() -> HistoricalFeedConfig {
    feed(
        HistoricalFormat::SyntheticSpotBookJsonl,
        candidate_root().join("datasets/synthetic-spot-600.jsonl"),
        binding(
            "spot-book",
            "sim-spot",
            Product::Spot,
            "BTCUSDT",
            ChannelKind::BookSnapshot,
            "synthetic-spot-book/1",
            &["bids", "asks", "best_bid", "best_ask"],
            5,
            150_000_000,
            "data:spot:read",
        ),
        "synthetic-spot-600/1",
        "synthetic-rules/1",
    )
}

fn synthetic_observation_feed() -> HistoricalFeedConfig {
    feed(
        HistoricalFormat::SyntheticSpotObservationJsonl,
        candidate_root().join("datasets/synthetic-spot-600.jsonl"),
        binding(
            "spot-last",
            "sim-spot",
            Product::Spot,
            "BTCUSDT",
            ChannelKind::Observation,
            "synthetic-spot-observation/1",
            &["close"],
            0,
            150_000_000,
            "data:spot:read",
        ),
        "synthetic-spot-600/1",
        "synthetic-rules/1",
    )
}

fn b13_book_feed() -> HistoricalFeedConfig {
    let mut feed = feed(
        HistoricalFormat::B13BinanceBookDataset,
        candidate_root().join("datasets/b13-binance-books.json"),
        binding(
            "b13-spot-book",
            "binance-spot",
            Product::Spot,
            "BTCUSDT",
            ChannelKind::BookSnapshot,
            "binance-spot-book/2.5",
            &["bids", "asks", "best_bid", "best_ask"],
            2,
            6_000_000_000,
            "data:spot:read",
        ),
        "b13:engineering:binance:BTCUSDT:SYNTHETIC_FIXTURE",
        "synthetic-engineering-rules/1",
    );
    feed.dataset_instrument = Some("engineering:binance:BTCUSDT".into());
    feed.expected_evidence_origin = Some("SYNTHETIC_FIXTURE".into());
    feed
}

fn b13_funding_feed() -> HistoricalFeedConfig {
    feed(
        HistoricalFormat::B13FundingObservationJsonl,
        candidate_root().join("datasets/b13-funding-observations.jsonl"),
        binding(
            "perp-funding",
            "binance-perp",
            Product::Perpetual,
            "BTCUSDT",
            ChannelKind::PerpFunding,
            "usdm-funding-observation/2",
            &["rate"],
            0,
            6_000_000_000,
            "data:perp:read",
        ),
        "b13:usdm-funding-observation/2:SYNTHETIC_FIXTURE",
        "funding-observation/2",
    )
}

fn load_synthetic_pair() -> HistoricalEventStream {
    // Deterministic tie order: the last-price observation is dispatched before the book
    // snapshot recorded at the same availability time (source rank 0 vs 1).
    HistoricalEventStream::load(
        &[
            HistoricalSource {
                feed: synthetic_observation_feed(),
                source_rank: 0,
            },
            HistoricalSource {
                feed: synthetic_book_feed(),
                source_rank: 1,
            },
        ],
        &timeline(),
    )
    .expect("synthetic stream")
}

fn load_b13_cross_market() -> HistoricalEventStream {
    HistoricalEventStream::load(
        &[
            HistoricalSource {
                feed: b13_book_feed(),
                source_rank: 0,
            },
            HistoricalSource {
                feed: b13_funding_feed(),
                source_rank: 1,
            },
        ],
        &timeline(),
    )
    .expect("b13 stream")
}

#[test]
fn recorded_reader_clock_projects_to_visibility_only_after_authenticating_input() {
    use myrmeon_core::json::Json;
    use myrmeon_core::time::LogicalTime;

    let template = load_b13_cross_market();
    let mut event = template.events().iter().find(|e| e.kind == ChannelKind::PerpFunding).unwrap().clone();
    event.occurred_at_ns = Some(10);
    event.received_at_ns = 20;
    event.available_at_ns = 30;
    event.logical_time = LogicalTime::new(TimelineId::new("producer").unwrap(), 10);
    let path = std::env::temp_dir().join(format!("myrmeon-replay-reader-clock-{}.jsonl", std::process::id()));
    let mut feed = b13_funding_feed();
    feed.format = HistoricalFormat::NormalizedMarketEventJsonl;
    feed.path = path.clone();
    let sources = [HistoricalSource { feed, source_rank: 0 }];
    let load = |row: Json| {
        std::fs::write(&path, row.canonical_bytes()).unwrap();
        HistoricalEventStream::load(&sources, &timeline())
    };
    let observed = load(event.to_json()).unwrap();
    let replay = &observed.events()[0];
    assert_eq!((replay.occurred_at_ns, replay.received_at_ns, replay.available_at_ns), (Some(10), 20, 30));
    assert_eq!(replay.logical_time, LogicalTime::new(timeline(), 30));
    event.occurred_at_ns = None;
    let missing_time = load(event.to_json()).unwrap();
    assert_eq!(missing_time.events()[0].occurred_at_ns, None);
    assert_eq!(missing_time.events()[0].logical_time.ticks_ns, 30);
    assert!(load(event.to_json().set("digest", Json::str("00".repeat(32)))).is_err());
    event.available_at_ns = 19;
    assert!(load(event.to_json()).is_err());
    std::fs::remove_file(path).unwrap();
}

#[test]
fn synthetic_dataset_adapter_emits_real_pit_fields_and_is_deterministic() {
    let stream = load_synthetic_pair();
    // 600 book rows + 600 last-price observations.
    assert_eq!(stream.len(), 1200);
    for event in stream.events() {
        event.validate().unwrap();
        assert_eq!(Some(event.available_at_ns), event.occurred_at_ns);
        assert_eq!(event.available_at_ns, event.received_at_ns);
        assert_eq!(event.logical_time.ticks_ns, event.available_at_ns);
        assert!(event.source_sequence >= 1);
    }
    // Same visible input must produce the same canonical stream digest.
    let second = load_synthetic_pair();
    assert_eq!(stream.digest(), second.digest());
    assert_eq!(stream.bindings().len(), 2);
}

#[test]
fn b13_binds_recorded_instrument_assets_and_order_filters() {
    use myrmeon_core::fixed::{Price, Qty};
    let mut wrong = b13_book_feed();
    wrong.binding.instrument = myrmeon_core::ids::InstrumentId::new("ETHUSDT").unwrap();
    let error = LoadedHistoricalAdapter::load(wrong, &timeline(), 0).unwrap_err();
    assert!(error.to_string().contains("b13 instrument/units"), "{error}");
    let mut funding = b13_funding_feed();
    funding.binding.instrument = myrmeon_core::ids::InstrumentId::new("ETHUSDT").unwrap();
    assert!(LoadedHistoricalAdapter::load(funding, &timeline(), 1).unwrap_err().to_string().contains("b13 funding instrument"));

    let stream = load_b13_cross_market();
    let rules = |base, quote| stream.execution_rules("binance-spot", Product::Spot, "BTCUSDT", base, quote);
    assert!(rules("ETH", "USDT").is_err());
    let rules = rules("BTC", "USDT").unwrap().unwrap();
    let order = |p, q| rules.order_violation(Price::parse(p).unwrap(), Qty::parse(q).unwrap()).unwrap();
    assert_eq!(order("101.0505", "0.4948021"), Some("PRICE_TICK"));
    assert_eq!(order("101", "0.4948021"), Some("QUANTITY_STEP"));
    assert_eq!(order("101", "0"), Some("MINIMUM_QUANTITY"));
    assert_eq!(order("101", "1"), None);
    let mut minimum = rules.clone();
    minimum.min_notional = Some("102".into());
    assert_eq!(minimum.order_violation(Price::parse("101").unwrap(), Qty::parse("1").unwrap()).unwrap(),
        Some("MINIMUM_NOTIONAL"));
}

#[test]
fn b13_derived_fixture_preserves_recorded_event_receipt_availability() {
    let stream = load_b13_cross_market();
    let books: Vec<&NormalizedMarketEvent> = stream
        .events()
        .iter()
        .filter(|e| e.binding.alias == "b13-spot-book")
        .collect();
    assert_eq!(books.len(), 4);
    // Exact b13 timing columns: event_time 1s/6s/10s/14s, received +1s, available +4s.
    let expected_available = [
        1_767_225_605_000_000_000i64,
        1_767_225_609_000_000_000,
        1_767_225_613_000_000_000,
        1_767_225_617_000_000_000,
    ];
    for (index, event) in books.iter().enumerate() {
        assert_eq!(event.available_at_ns, expected_available[index]);
        assert!(event.received_at_ns < event.available_at_ns);
        assert!(event.occurred_at_ns.is_some_and(|t| t < event.received_at_ns));
        // b13 bounded reconstruction is never reported as COMPLETE continuity.
        assert_eq!(
            event.continuity.status,
            myrmeon_core::market::QualityStatus::Partial
        );
        assert_eq!(event.continuity.reason, "bounded_reconstruction");
    }
    let funding: Vec<&NormalizedMarketEvent> = stream
        .events()
        .iter()
        .filter(|e| e.binding.alias == "perp-funding")
        .collect();
    assert_eq!(funding.len(), 3);
    assert_eq!(funding[0].available_at_ns, 1_767_225_603_000_000_000);
    assert_eq!(funding[1].available_at_ns, 1_767_225_614_000_000_000);
    assert_eq!(funding[2].available_at_ns, 1_767_225_622_000_000_000);
}

#[test]
fn merged_stream_dispatch_order_is_frozen_pit_order() {
    let stream = load_b13_cross_market();
    let expected: Vec<(&str, i64)> = vec![
        ("perp-funding", 1_767_225_603_000_000_000),
        ("b13-spot-book", 1_767_225_605_000_000_000),
        ("b13-spot-book", 1_767_225_609_000_000_000),
        ("b13-spot-book", 1_767_225_613_000_000_000),
        ("perp-funding", 1_767_225_614_000_000_000),
        ("b13-spot-book", 1_767_225_617_000_000_000),
        ("perp-funding", 1_767_225_622_000_000_000),
    ];
    let observed: Vec<(&str, i64)> = stream
        .events()
        .iter()
        .map(|e| (e.binding.alias.as_str(), e.available_at_ns))
        .collect();
    assert_eq!(observed, expected, "PIT merge order must be deterministic");
    // Repeated loads produce the same order and digest.
    assert_eq!(load_b13_cross_market().digest(), stream.digest());
}

#[test]
fn future_funding_is_not_visible_at_an_earlier_decision_time() {
    // EXAMPLES C: funding occurs t=10s but is only available t=14s. A step at t=13s
    // must never read -0.0002; only the already visible +0.00015 is allowed.
    let stream = load_b13_cross_market();
    let at_13s = 1_767_225_613_000_000_000i64;
    let visible: Vec<&NormalizedMarketEvent> = stream.visible_through(at_13s).collect();
    let last_funding = visible
        .iter()
        .filter(|e| e.binding.alias == "perp-funding")
        .last()
        .expect("earlier funding visible");
    match &last_funding.payload {
        MarketPayload::PerpFunding { rate, .. } => {
            assert_eq!(rate.raw(), 15_000, "only the t=3s funding row is visible");
        }
        other => panic!("unexpected payload {other:?}"),
    }
    assert_eq!(
        last_funding.available_at_ns,
        1_767_225_603_000_000_000,
        "t=10s occurrence must not be visible before t=14s availability"
    );
    // At availability time the newer value becomes visible.
    let at_14s = stream.visible_through(1_767_225_614_000_000_000i64);
    let last_funding = at_14s
        .filter(|e| e.binding.alias == "perp-funding")
        .last()
        .expect("new funding visible once available");
    match &last_funding.payload {
        MarketPayload::PerpFunding { rate, .. } => assert_eq!(rate.raw(), -20_000),
        other => panic!("unexpected payload {other:?}"),
    }
}

#[test]
fn replay_driver_advances_virtual_clock_to_exact_visibility_and_never_leaks() {
    let stream = load_b13_cross_market();
    let mut driver = ReplayDriver::new(&stream, timeline(), 64).unwrap();
    let mut observed = Vec::new();
    let mut last_logical = i64::MIN;
    drive(&mut driver, &stream, |step| {
        assert!(step.logical_time.ticks_ns >= last_logical);
        last_logical = step.logical_time.ticks_ns;
        assert_eq!(step.logical_time.ticks_ns, step.event.available_at_ns);
        assert!(step.event.available_at_ns <= step.logical_time.ticks_ns);
        observed.push((step.event.binding.alias.clone(), step.logical_time.ticks_ns));
        Ok(())
    })
    .unwrap();
    assert_eq!(observed.len(), 7);
    assert_eq!(driver.steps(), 7);
    assert_eq!(
        observed[1],
        ("b13-spot-book".to_string(), 1_767_225_605_000_000_000)
    );
    // The cut handed to the strategy at the t=5s book step contains only the recorded
    // book; no future state (occurred t=6s etc.) can be observed.
    assert_eq!(last_logical, 1_767_225_622_000_000_000);
}

#[test]
fn replay_cut_view_is_built_only_from_visible_events() {
    let stream = load_b13_cross_market();
    let mut driver = ReplayDriver::new(&stream, timeline(), 64).unwrap();
    let mut cuts = Vec::new();
    drive(&mut driver, &stream, |step| {
        cuts.push((step.logical_time.ticks_ns, step.cut.clone()));
        Ok(())
    })
    .unwrap();
    // Step 0 is the funding event; no spot book is visible yet -> empty cut, no fake price.
    assert!(cuts[0].1.bids.is_empty());
    assert!(cuts[0].1.asks.is_empty());
    assert!(cuts[0].1.last_price.is_none());
    // Step 1 is the first visible book snapshot.
    assert_eq!(cuts[1].1.bids[0].price.to_canonical(), "100");
    assert_eq!(cuts[1].1.asks[0].price.to_canonical(), "101");
    // Step 2 sees book 2 with a deeper bid: no future book 3 price (102) may appear.
    assert_eq!(cuts[2].1.bids[0].price.to_canonical(), "100");
    assert_eq!(cuts[3].1.bids[0].price.to_canonical(), "102");
}

#[test]
fn duplicate_source_occurrence_is_never_applied_twice_and_conflict_fails_closed() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "mc-replay-dedupe-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let first_path = dir.join("recorded-1.jsonl");
    let second_path = dir.join("recorded-2.jsonl");
    let line = r#"{"asks":[{"price":"1.00012000","qty":"1.00000000"}],"bids":[{"price":"1.00010000","qty":"1.00000000"}],"last_price":"1.00011000","ts_ns":1700000000000000000}"#;
    std::fs::write(&first_path, format!("{line}\n")).unwrap();
    std::fs::write(&second_path, format!("{line}\n")).unwrap();
    let mut book_binding = synthetic_book_feed().binding;
    book_binding.required_depth = 1;
    book_binding.required_fields = vec!["bids".into(), "asks".into()];
    let mut first = feed(
        HistoricalFormat::SyntheticSpotBookJsonl,
        first_path.clone(),
        book_binding.clone(),
        "dedupe-test",
        "rules/1",
    );
    first.binding.required_fields = vec!["bids".into(), "asks".into()];
    let mut second = first.clone();
    second.path = second_path.clone();
    let adapter_a = LoadedHistoricalAdapter::load(first.clone(), &timeline(), 0).unwrap();
    let adapter_b = LoadedHistoricalAdapter::load(second.clone(), &timeline(), 1).unwrap();
    // The same recorded occurrence delivered twice (reconnect/replay) must be applied once:
    // identity is the source occurrence, never the delivery or the wall time.
    let stream = HistoricalEventStream::from_adapters(vec![adapter_a, adapter_b]).unwrap();
    assert_eq!(stream.len(), 1);
    assert_eq!(stream.duplicates_dropped(), 1);

    // Same occurrence identity with different content is a hard conflict, not a silent pick.
    let conflicting = r#"{"asks":[{"price":"2.00012000","qty":"1.00000000"}],"bids":[{"price":"2.00010000","qty":"1.00000000"}],"last_price":"2.00011000","ts_ns":1700000000000000000}"#;
    std::fs::write(&second_path, format!("{conflicting}\n")).unwrap();
    let adapter_a = LoadedHistoricalAdapter::load(first, &timeline(), 0).unwrap();
    let adapter_b = LoadedHistoricalAdapter::load(second, &timeline(), 1).unwrap();
    let error = HistoricalEventStream::from_adapters(vec![adapter_a, adapter_b]).unwrap_err();
    assert!(matches!(error, EconError::DuplicateConflict { .. }));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn declared_required_field_must_be_present_in_the_recorded_payload() {
    // A binding that declares `volume` cannot be fed by an observation without volume:
    // the adapter fails closed instead of defaulting a missing value to zero.
    let mut observation = synthetic_observation_feed();
    observation.binding.required_fields = vec!["close".into(), "volume".into()];
    let config = HistoricalFeedConfig {
        format: HistoricalFormat::SyntheticSpotObservationJsonl,
        path: candidate_root().join("datasets/synthetic-spot-600.jsonl"),
        binding: observation.binding,
        provenance: "negative-test".into(),
        rules_version: "rules/1".into(),
        dataset_instrument: None,
        expected_evidence_origin: None,
    };
    let error = LoadedHistoricalAdapter::load(config, &timeline(), 0).unwrap_err();
    match error {
        EconError::InvalidInput(message) => assert!(message.contains("volume")),
        other => panic!("expected missing-field failure, got {other:?}"),
    }
    // Unknown declared fields are rejected outright.
    let mut unknown = synthetic_observation_feed();
    unknown.binding.required_fields = vec!["made_up_field".into()];
    let error = LoadedHistoricalAdapter::load(unknown, &timeline(), 0).unwrap_err();
    assert!(matches!(error, EconError::Unsupported(_)));
}

#[test]
fn b13_fixture_mismatches_fail_closed() {
    let mut wrong_instrument = b13_book_feed();
    wrong_instrument.dataset_instrument = Some("engineering:binance:ETHUSDT".into());
    assert!(LoadedHistoricalAdapter::load(wrong_instrument, &timeline(), 0).is_err());
    let mut wrong_origin = b13_book_feed();
    wrong_origin.expected_evidence_origin = Some("CALLER_DECLARED_CAPTURE".into());
    assert!(LoadedHistoricalAdapter::load(wrong_origin, &timeline(), 0).is_err());
}

#[test]
fn zero_component_plan_compiles_and_updates_nothing() {
    // MC03: an empty plan installs and is executed without touching any component.
    let registry = ComponentRegistry::new();
    let mut compiled =
        CompiledPlan::compile(&CalculationPlan::empty(), &registry, ComponentLimits::default())
            .unwrap();
    let stream = load_synthetic_pair();
    for event in stream.events().iter().take(20) {
        let produced = compiled.update(event).unwrap();
        assert!(produced.is_empty());
    }
    assert_eq!(compiled.total_calls(), 0);
}

#[test]
fn recorded_feed_over_200000_preserves_last_source_row() {
    use std::io::Write;
    let path=std::env::temp_dir().join(format!("myrmeon-m07-{}-{}.jsonl",std::process::id(),myrmeon_runtime::jsonutil::now_ns()));
    let mut file=std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
    for no in 1..=200_001 {writeln!(file,r#"{{"ts_ns":{no},"last_price":"10"}}"#).unwrap();}
    file.flush().unwrap();drop(file);
    let mut feed=synthetic_observation_feed();feed.path=path.clone();
    let adapter=LoadedHistoricalAdapter::load(feed,&timeline(),0).unwrap();
    assert_eq!(adapter.quality().input_rows_total,200_001);
    assert_eq!(adapter.events().len(),200_001);
    assert_eq!(adapter.events()[200_000].source_sequence,200_001);
    assert_eq!(adapter.events()[200_000].available_at_ns,200_001);
    std::fs::remove_file(path).unwrap();
}
