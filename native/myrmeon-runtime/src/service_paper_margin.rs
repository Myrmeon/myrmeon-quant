//! Paper-only risk checks at the time a trusted price or an economic fill becomes visible.
use super::*;
use myrmeon_core::market::MarketPayload;

pub(super) struct ReaderMark {
    session: u64,
    event: NormalizedMarketEvent,
    expires_utc_ns: i64,
}

fn active(runtime: &Runtime) -> bool {
    runtime.config.mode == Mode::Paper && runtime.config.product == Product::Perpetual
}

// A management revoke can survive a crash before the Journal receives STOP_EFFECTIVE.
// Keep its original evidence as a separately attributed witness, never a replayed fill.
pub(super) fn stop_witness(config: &ServiceConfig) -> Option<Json> {
    if config.mode != Mode::Paper || config.product != Product::Perpetual {
        return None;
    }
    let record = jsonutil::load(&config.stop_file).ok()?;
    if record.str_field("mode").ok()? != "PAPER"
        || record.str_field("risk_domain").ok()? != config.risk_domain
        || record.str_field("scope").ok()? != config.scope.as_str()
        || record.str_field("paper_maintenance_run").ok()? != config.logical_run
    {
        return None;
    }
    record.get("paper_perp_maintenance_breach").cloned()
}

fn fresh(runtime: &Runtime) -> Option<&NormalizedMarketEvent> {
    let mark = runtime.paper_mark.as_ref()?;
    let now = runtime.authority.utc_now_ns();
    (runtime.reader_sources.contains_key(&mark.session)
        && mark.expires_utc_ns >= now
        && mark.event.continuity.status == QualityStatus::Complete
        && matches!(mark.event.payload, MarketPayload::PerpMark { price } if price.is_positive()))
    .then_some(&mark.event)
}

pub(super) fn observe(
    runtime: &mut Runtime,
    session: u64,
    events: &[NormalizedMarketEvent],
    frame: &Json,
) {
    if !active(runtime)
        || runtime.core().paper_maintenance_breach().is_some()
        || runtime.paper_stop_witness.is_some()
    {
        return;
    }
    for event in events {
        if event.kind != ChannelKind::PerpMark
            || event.logical_time.timeline_id != runtime.timeline
            || event.binding.product != Product::Perpetual
            || event.binding.venue.as_str() != runtime.config.venue_name
            || event.binding.instrument.as_str() != runtime.config.instrument
            || !runtime.reader_sources.get(&session).is_some_and(|reader| {
                reader.bindings.iter().any(|b| {
                    subscription_matches_event(b, event)
                        && b.authorized_scope == event.binding.authorized_scope
                })
            })
        {
            continue;
        }
        let now = runtime.authority.utc_now_ns();
        let published = frame
            .get("published_utc_ns")
            .and_then(Json::as_i64)
            .unwrap_or(event.available_at_ns);
        if published > now
            || event.available_at_ns > now
            || event.received_at_ns > now
            || event.logical_time.ticks_ns > now
            || runtime.paper_mark.as_ref().is_some_and(|last| {
                event.available_at_ns < last.event.available_at_ns
                    || event
                        .occurred_at_ns
                        .zip(last.event.occurred_at_ns)
                        .is_some_and(|(new, old)| new < old)
                    || (session == last.session
                        && (event.source_generation, event.source_sequence)
                            <= (last.event.source_generation, last.event.source_sequence))
            })
        {
            continue;
        }
        // Never refresh the lifetime of an old observation by resending its frame.
        let observed = event.occurred_at_ns.unwrap_or(event.received_at_ns);
        let expires_utc_ns = observed
            .min(event.received_at_ns)
            .min(event.available_at_ns)
            .min(published)
            .saturating_add(runtime.config.cut_deadline_ns);
        runtime.paper_mark = Some(ReaderMark {
            session,
            event: event.clone(),
            expires_utc_ns,
        });
        let mono = runtime.authority.now();
        let logical = runtime.visible_time(&mono, Some(&event.logical_time));
        check(runtime, None, &logical, &mono);
        if runtime.core().paper_maintenance_breach().is_some() {
            return;
        }
    }
}

pub(super) fn check(
    runtime: &mut Runtime,
    report: Option<Digest>,
    logical: &LogicalTime,
    mono: &MonoTime,
) {
    if !active(runtime)
        || runtime.core().paper_maintenance_breach().is_some()
        || runtime.paper_stop_witness.is_some()
        || runtime.core().paper_margin_policy_source() == "UNVERIFIED"
    {
        return;
    }
    let Some(mark) = fresh(runtime).cloned() else {
        return;
    };
    match runtime
        .core_mut()
        .enforce_paper_perp_maintenance(&mark, report, logical, mono)
    {
        Ok(None) => {}
        Ok(Some(sequence)) => {
            runtime.stopped = true;
            runtime.gateway.stop();
            runtime.send_control = "PAPER_PERP_MAINTENANCE_BREACH";
            flush_core_events(runtime);
            let detail = runtime
                .core()
                .paper_maintenance_breach()
                .expect("installed Paper breach")
                .clone();
            let existing = if runtime.config.stop_file.exists() {
                jsonutil::load(&runtime.config.stop_file).ok().filter(|r| {
                    r.str_field("mode") == Ok("PAPER")
                        && r.str_field("risk_domain") == Ok(runtime.config.risk_domain.as_str())
                        && r.str_field("scope") == Ok(runtime.config.scope.as_str())
                })
            } else {
                Some(
                    Json::object()
                        .set("schema", Json::str("myrmeon-stop-revoke/1"))
                        .set("type", Json::str("STOP"))
                        .set("mode", Json::str("PAPER"))
                        .set("scope", Json::str(runtime.config.scope.as_str()))
                        .set("risk_domain", Json::str(&runtime.config.risk_domain))
                        .set("reason", Json::str("PAPER_PERP_MAINTENANCE_BREACH"))
                        .set("economic_stop_sequence", Json::int(sequence as i64)),
                )
            };
            if let Some(existing) = existing {
                let revoke = existing
                    .set(
                        "paper_maintenance_run",
                        Json::str(&runtime.config.logical_run),
                    )
                    .set("paper_maintenance_sequence", Json::int(sequence as i64))
                    .set("paper_perp_maintenance_breach", detail.clone());
                if let StopRevokeOutcome::MemoryOnly { failure } =
                    revoke_stop_durably(&runtime.config.stop_file, &revoke)
                {
                    write_fault(
                        runtime,
                        runtime
                            .faults
                            .observe(
                                "SERVICE",
                                "PERP_MAINTENANCE",
                                "BLOCKED",
                                "DURABLE_REVOKE_FAILED",
                            )
                            .set("detail", Json::str(failure)),
                    );
                }
            }
            write_fault(
                runtime,
                runtime
                    .faults
                    .observe(
                        "SERVICE",
                        "PERP_MAINTENANCE",
                        "BLOCKED",
                        "PAPER_PERP_MAINTENANCE_BREACH",
                    )
                    .set("evidence", detail),
            );
            write_status(runtime);
        }
        Err(err) => {
            write_fault(
                runtime,
                runtime.faults.observe(
                    "SERVICE",
                    "PERP_MAINTENANCE",
                    "BLOCKED",
                    faults::reason(&err),
                ),
            );
        }
    }
}

pub(super) fn qualify(runtime: &Runtime, data: Json) -> Json {
    if !active(runtime) {
        return data;
    }
    let installed = runtime.core().paper_maintenance_breach();
    let first = installed.or(runtime.paper_stop_witness.as_ref());
    let mut result = Json::object()
        .set(
            "margin_params",
            if runtime.core().paper_margin_policy_source() == "UNVERIFIED" {
                Json::Null
            } else {
                runtime.core().perp_params().to_json()
            },
        )
        .set(
            "configured_margin_params",
            runtime.config.perp_margin.to_json(),
        )
        .set(
            "margin_policy_source",
            Json::str(runtime.core().paper_margin_policy_source()),
        )
        .set("mark_max_age_ns", Json::int(runtime.config.cut_deadline_ns))
        .set(
            "basis",
            Json::str("INSTALLED_ACCOUNT_FACTS_AT_FRESH_AUTHORIZED_PERP_MARK"),
        )
        .set("unobserved_intervals", Json::str("NOT_ASSESSED"))
        .set(
            "before_late_fill_visibility",
            Json::str("NOT_RETROACTIVELY_RECONSTRUCTED"),
        )
        .set("liquidation_model", Json::str("UNMODELED"))
        .set(
            "first_breach_source",
            if installed.is_some() {
                Json::str("ECONOMIC_CORE")
            } else if first.is_some() {
                Json::str("DURABLE_STOP_RECORD_ONLY")
            } else {
                Json::Null
            },
        )
        .set(
            "first_confirmed_breach",
            first.cloned().unwrap_or(Json::Null),
        )
        .set(
            "performance_classification",
            Json::str(if first.is_some() {
                "POST_BREACH_ACCOUNT_FACTS_ONLY_NON_EXECUTABLE"
            } else if runtime.core().paper_margin_policy_source() == "UNVERIFIED" {
                "UNVERIFIED_MARGIN_POLICY"
            } else {
                "NO_CONFIRMED_BREACH_AT_OBSERVED_CHECKS"
            }),
        );
    result = result.set(
        "fresh_mark",
        if first.is_some() {
            Json::Null
        } else {
            fresh(runtime).map_or(Json::Null, |mark| Json::str(mark.digest().hex()))
        },
    );
    data.set("perp_maintenance", result)
}
