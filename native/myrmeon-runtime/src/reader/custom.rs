use super::*;
use crate::custom_source::{FORMAT, MAX_LINE};
use myrmeon_core::{
    ids::Product,
    market::{
        custom::{schema, Fields},
        AdapterCapability,
    },
};
use std::io::{BufRead, BufReader, Read};

fn bad(message: &str) -> EconError {
    EconError::InvalidInput(format!("CUSTOM: {message}"))
}
pub(super) fn archive_only(v: Option<&Json>) -> Result<bool> {
    v.map(|v| v.bool_field("archive_only"))
        .transpose()
        .map(|x| x.unwrap_or(false))
}
pub(super) fn binding(c: &ReaderConfig) -> Result<SourceBinding> {
    let v = c
        .custom_source
        .as_ref()
        .ok_or_else(|| bad("missing schema"))?;
    v.config_fields(
        "custom_source",
        &[
            "alias",
            "product",
            "fields",
            "freshness_ns",
            "archive_only",
            "publisher_addr",
        ],
    )?;
    if c.loop_forever
        || c.source_generation == 0
        || c.start_sequence == 0
        || c.source_generation > i64::MAX as u64
        || c.start_sequence > i64::MAX as u64
        || !c.dataset.as_os_str().is_empty()
        || c.interval_ms != 0
    {
        return Err(bad(
            "use an ordered stream with explicit positive generation and zero reader delay",
        ));
    }
    declared_binding(v, &c.venue, &c.instrument, &c.authorized_scope)
}

/// Compile observation fields without creating a Reader, opening a socket or granting data access.
pub fn custom_binding(v: &Json) -> Result<SourceBinding> {
    v.config_fields(
        "custom_binding",
        &["alias", "instrument", "product", "fields", "freshness_ns", "authorized_scope"],
    )?;
    declared_binding(v, "custom", v.str_field("instrument")?, v.str_field("authorized_scope")?)
}

fn declared_binding(v: &Json, venue: &str, instrument: &str, scope: &str) -> Result<SourceBinding> {
    let types = v
        .get("fields")
        .and_then(Json::as_object)
        .ok_or_else(|| bad("missing fields"))?;
    let mut required_fields = Vec::new();
    for (name, ty) in types {
        required_fields.push(format!(
            "custom.{}.{name}",
            ty.as_str().ok_or_else(|| bad("invalid field type"))?
        ));
    }
    let b = SourceBinding {
        alias: v.str_field("alias")?.into(),
        venue: VenueId::new(venue.to_owned())?,
        product: Product::parse(v.str_field("product")?)?,
        instrument: InstrumentId::new(instrument.to_owned())?,
        channel: ChannelKind::Custom,
        schema_version: schema(&required_fields)?,
        required_fields,
        required_depth: 0,
        freshness_ns: v.int_field("freshness_ns")?,
        authorized_scope: scope.to_owned(),
    };
    b.validate()?;
    Ok(b)
}

fn decode(
    line: &str,
    b: &SourceBinding,
    generation: u64,
    expected: u64,
    timeline: &TimelineId,
    received: i64,
) -> Result<NormalizedMarketEvent> {
    let row = Json::parse(line)?;
    row.config_fields(
        "custom observation",
        &["schema", "sequence", "occurred_at_ns", "fields"],
    )?;
    if row.str_field("schema")? != FORMAT {
        return Err(bad("unsupported publisher version"));
    }
    let sequence = row.uint_field::<u64>("sequence")?;
    let occurred = match row.get("occurred_at_ns") {
        Some(Json::Null) => None,
        _ => Some(row.int_field("occurred_at_ns")?),
    };
    let fields = Fields::parse(row.get("fields").ok_or_else(|| bad("missing fields"))?)?;
    if !fields.matches(b) {
        return Err(bad("fields differ from declared schema"));
    }
    let available = jsonutil::now_ns();
    let event = NormalizedMarketEvent {
        binding: b.clone(),
        kind: ChannelKind::Custom,
        schema_version: b.schema_version.clone(),
        native_occurrence_id: format!("{generation}-{sequence}"),
        source_sequence: sequence,
        source_generation: generation,
        occurred_at_ns: occurred,
        received_at_ns: received,
        available_at_ns: available,
        logical_time: LogicalTime::new(timeline.clone(), available),
        provenance: "custom-reader/1".into(),
        rules_version: FORMAT.into(),
        continuity: if sequence == expected {
            Continuity::complete()
        } else {
            Continuity {
                status: QualityStatus::Gap,
                reason: format!("expected {expected} received {sequence}"),
            }
        },
        payload: MarketPayload::Custom(Arc::new(fields)),
    };
    event.validate()?;
    Ok(event)
}

pub(super) fn run(
    c: &ReaderConfig,
    out: &PublishOutbox,
    archive: &RawArchive,
    stats: &mut PublishStats,
    capture: &mut capture::Capture,
) -> Result<()> {
    let b = binding(c)?;
    let timeline = TimelineId::new(c.timeline.clone())?;
    let config = c.custom_source.as_ref().unwrap();
    let only = archive_only(Some(config))?;
    let input: Box<dyn Read> = if let Some(address) = config.config_str("publisher_addr")? {
        let addr = address
            .parse::<std::net::SocketAddr>()
            .map_err(|_| bad("expected numeric loopback address"))?;
        if !addr.ip().is_loopback() {
            return Err(bad("publisher must be local"));
        }
        let socket = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
            .map_err(|e| bad(&e.to_string()))?;
        Box::new(socket)
    } else {
        Box::new(std::io::stdin())
    };
    let cap = AdapterCapability {
        venue: b.venue.clone(),
        product: b.product,
        channels: vec![b.channel],
        max_depth: 0,
        supports_history: true,
        schema_version: b.schema_version.clone(),
    };
    let qualification = Json::object()
        .set("schema", Json::str("myrmeon-market-qualification/1"))
        .set("status", Json::str("EXTERNAL_OBSERVATIONS"))
        .set("live_public_qualified", Json::Bool(false));
    stats.qualification = Some(qualification.clone());
    if !only {
        out.publish(protocol::reader_capability(
            &feed_identity(c),
            &cap,
            std::slice::from_ref(&b),
            &qualification,
        ))?;
    }
    jsonutil::save(
        &c.ready_file,
        &Json::object()
            .set("status", Json::str("READY"))
            .set("mode", Json::str("custom"))
            .set("binding", b.to_json())
            .set("pid", Json::int(std::process::id() as i64)),
    )?;
    let mut reader = BufReader::new(input);
    let mut line = String::new();
    let mut expected = c.start_sequence;
    let mut previous = 0;
    loop {
        line.clear();
        let n = (&mut reader)
            .take(MAX_LINE as u64 + 1)
            .read_line(&mut line)
            .map_err(|e| bad(&e.to_string()))?;
        if n == 0 {
            break;
        }
        let received = jsonutil::now_ns();
        if n > MAX_LINE || !line.ends_with('\n') {
            return Err(bad("oversize or incomplete frame"));
        }
        let event = decode(
            &line,
            &b,
            c.source_generation,
            expected,
            &timeline,
            received,
        )?;
        if received < previous {
            return Err(bad("local clock moved backwards"));
        }
        previous = event.available_at_ns;
        stats.last_event_available_at_ns = previous;
        let gap = event.continuity.status != QualityStatus::Complete;
        if gap {
            stats.note_gap(&event, "CUSTOM_SEQUENCE_GAP");
        }
        stats.events += 1;
        *stats.channels.entry("CUSTOM".into()).or_insert(0) += 1;
        stats.last_event_source_sequence = event.source_sequence;
        capture.event(&event, stats.gaps, 0);
        enqueue_raw(archive, &raw_event_record(&event), stats);
        if stats.raw_write_errors > 0 {
            return Err(bad("archive ingress unavailable"));
        }
        if !only {
            publish_typed(out, std::slice::from_ref(&event), None, stats)?;
        }
        if gap {
            return Err(bad(
                "sequence gap or duplicate, start a new generation after reconciliation",
            ));
        }
        expected += 1;
        if c.limit > 0 && stats.events as usize >= c.limit {
            break;
        }
    }
    if stats.events == 0 || c.limit > 0 && (stats.events as usize) < c.limit {
        return Err(bad("incomplete input stream"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        custom_source::Publisher,
        historical_adapter::{HistoricalFeedConfig, HistoricalFormat, LoadedHistoricalAdapter},
    };
    use myrmeon_core::strategy::builtins::field_value;

    #[test]
    fn custom_publisher_reader_archive_replay_and_worker_carrier() {
        let root = std::env::temp_dir().join(market_adapter::new_raw_session());
        std::fs::create_dir(&root).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut c = test_config(Path::new(""), "custom", "fixture");
        c.raw_dir = root.clone();
        c.ready_file = root.join("ready.json");
        c.feed_mode = "custom".into();
        c.custom_source=Some(Json::parse(r#"{"archive_only":true,"alias":"news","product":"SPOT","freshness_ns":500000000,"fields":{"score":"decimal","flag":"boolean"}}"#).unwrap()
            .set("publisher_addr",Json::str(listener.local_addr().unwrap().to_string())));
        let publisher = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            let mut sdk = Publisher::new(socket, 1).unwrap();
            for score in ["-0.12", "0.34"] {
                sdk.publish(
                    Some(42),
                    &Json::object()
                        .set("custom.decimal.score", Json::str(score))
                        .set("custom.boolean.flag", Json::Bool(true)),
                )
                .unwrap();
            }
        });
        let b = binding(&c).unwrap();
        run_config(c, None).unwrap();
        publisher.join().unwrap();
        let path = std::fs::read_dir(&root)
            .unwrap()
            .map(|f| f.unwrap().path())
            .find(|p| p.extension().is_some_and(|s| s == "zst"))
            .unwrap();
        let feed = HistoricalFeedConfig {
            format: HistoricalFormat::NormalizedMarketEventJsonl,
            path,
            binding: b,
            provenance: "custom-reader/1".into(),
            rules_version: FORMAT.into(),
            dataset_instrument: None,
            expected_evidence_origin: None,
        };
        let replay =
            LoadedHistoricalAdapter::load(feed, &TimelineId::new("test").unwrap(), 1).unwrap();
        assert_eq!(replay.events().len(), 2);
        for (e, expected) in replay.events().iter().zip([-12000000, 34000000]) {
            let frame = protocol::market_event(std::slice::from_ref(e), None, None);
            let (events, boundary, account) = protocol::market_event_from(&frame).unwrap();
            assert!(account.is_none() && boundary.is_none());
            assert_eq!(&events[0], e);
            let cut = crate::worker::carrier_from_events(&events, None, 1000).unwrap();
            assert!(cut.bids.is_empty() && cut.asks.is_empty() && cut.last_price.is_none());
            assert_eq!(field_value(e, "custom.decimal.score"), Some(expected));
            assert_eq!(field_value(e, "custom.boolean.flag"), Some(100000000));
            assert_eq!(field_value(e, "best_bid"), None);
            assert!(e.received_at_ns >= 42 && e.available_at_ns >= e.received_at_ns);
            assert!(
                NormalizedMarketEvent::from_json(&e.to_json().set("digest", Json::str("bad")))
                    .is_err()
            );
        }
        drop(replay);
        std::fs::remove_dir_all(root).unwrap();
    }
}
