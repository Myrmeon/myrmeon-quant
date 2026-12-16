//! Read-only research entry points sharing the exact strategy and historical adapters.
use crate::historical_adapter::{
    HistoricalFeedConfig, HistoricalFeedOptions, LoadedHistoricalAdapter,
};
use myrmeon_core::{
    component::CalculationPlan,
    error::{EconError, Result},
    ids::Product,
    json::Json,
    market::{ChannelKind, SourceBinding},
    strategy::{builtins, Program, RuleAction, StrategyManifest},
    time::TimelineId,
};
use std::io::Read;
#[path = "research_exit_schedule.rs"]
mod exit_schedule;
pub use exit_schedule::PaperStream;
#[path = "research_exit_group.rs"]
mod exit_group;
fn required<'a>(doc: &'a Json, key: &str) -> Result<&'a Json> {
    doc.get(key)
        .ok_or_else(|| EconError::InvalidInput(format!("missing {key}")))
}
fn bindings(doc: &Json) -> Result<Vec<SourceBinding>> {
    required(doc, "source_bindings")?
        .as_array()
        .ok_or_else(|| EconError::InvalidInput("bindings array required".into()))?
        .iter()
        .map(SourceBinding::from_json)
        .collect()
}
fn compose(doc: &Json) -> Result<Json> {
    let sources = bindings(doc)?;
    let scope = required(doc, "execution_scope")?;
    let product = Product::parse(scope.str_field("product")?)?;
    let template = required(doc, "component_plan")?;
    let plan = CalculationPlan::from_json(
        &template
            .clone()
            .set("schema", Json::str("myrmeon-calculation-plan/1"))
            .set("artifact_digest", Json::str("0".repeat(64))),
    )?;
    let program = Program::from_json(required(doc, "program")?)?;
    let triggers = required(doc, "decision_triggers")?
        .as_array()
        .ok_or_else(|| EconError::InvalidInput("decision_triggers array required".into()))?
        .iter()
        .map(|v| ChannelKind::parse(v.as_str().unwrap_or("")))
        .collect::<Result<Vec<_>>>()?;
    let mut caps = vec!["READ_MARKET".into()];
    if program
        .rules
        .iter()
        .any(|r| matches!(r.action, RuleAction::BuyIoc { .. } | RuleAction::SellAllIoc { .. } | RuleAction::Protect{..} | RuleAction::TargetPosition { .. } | RuleAction::BuyFakBudget { .. }))
    {
        caps.push(
            match product {Product::Spot=>"SPOT_IOC",Product::Perpetual=>"PERP_IOC",Product::PredictionClaim=>"PREDICTION_IOC"}
            .into(),
        );
    }
    if program.rules.iter().any(|r| matches!(r.action, RuleAction::BuyFakBudget { .. } | RuleAction::PlaceNative { total_pusd: Some(_), .. })) {
        caps.push("PREDICTION_BUDGET_BUY".into());
    }
    let native_orders = program.rules.iter().any(|r| matches!(r.action, RuleAction::PlaceNative { .. }));
    let project = doc.config_bool("prediction_immediate_replay")?.unwrap_or(false);
    let pinned_ioc = doc.config_bool("native_ioc")?.unwrap_or(false);
    if pinned_ioc && (project || !program.supports_native_ioc(scope.str_field("venue")?,product)) {
        return Err(EconError::Unsupported("native_ioc requires a supported IOC program and exact venue. Use a budget for prediction buys"));
    }
    let python_worker = doc.config_bool("python_worker")?.unwrap_or(false);
    let rust_worker = doc.config_bool("rust_worker")?.unwrap_or(false);
    let pinned = program.requires_external_strategy() && (pinned_ioc || native_orders && !project);
    let external_rust = program.custom().is_some_and(|spec| spec.rust_process);
    if python_worker != (pinned && !external_rust) || rust_worker != (pinned && external_rust) {
        return Err(EconError::Unsupported("pinned external program requires matching python_worker or rust_worker opt-in"));
    }
    if project {
        if !native_orders || product != Product::PredictionClaim || scope.str_field("venue")? != "polymarket" {
            return Err(EconError::Unsupported("prediction immediate replay requires Polymarket native actions"));
        }
        caps.push(myrmeon_core::native_order::NativeOrder::PREDICTION_REPLAY.into());
    } else if native_orders || pinned_ioc {
        caps.push(myrmeon_core::native_order::NativeOrder::CAPABILITY.into());
    }
    let registry = builtins::registry()?;
    let mut manifest = StrategyManifest::component_plan_manifest(
        doc.str_field("strategy_id")?,
        doc.str_field("strategy_version")?,
        plan,
        sources,
        triggers,
        product,
        caps,
        &registry,
    )?;
    if let Some(request)=doc.config_object("resource_limits")? {
        request.config_fields("strategy resource limits",&["max_state_bytes","max_memory_bytes","max_event_work","max_actions"])?;
        let limits=&mut manifest.resource_limits;
        if let Some(v)=request.config_integer_in("max_state_bytes",1,i64::MAX)? { limits.max_state_bytes=v as u64; }
        if let Some(v)=request.config_integer_in("max_memory_bytes",1,i64::MAX)? { limits.max_memory_bytes=v as u64; }
        if let Some(v)=request.config_integer_in("max_event_work",1,i64::MAX)? { limits.max_event_work=v as u64; }
        if let Some(v)=request.config_integer_in("max_actions",1,16)? { limits.max_actions=v as u32; }
    }
    manifest.order_deadline_ns = doc.config_integer_in("order_deadline_ns", 1, i64::MAX)?;
    if project {
        if manifest.order_deadline_ns.is_none() || !manifest.mode_compat.iter().any(|mode| mode == "BACKTEST") {
            return Err(EconError::Unsupported("prediction replay needs a deadline and Backtest-compatible components"));
        }
        manifest.mode_compat = vec!["BACKTEST".into()];
        manifest.native_program_digest = Some(program.digest());
    } else if native_orders || pinned_ioc {
        if manifest.order_deadline_ns.is_none() || !(manifest.mode_compat.iter().any(|mode| mode == "LIVE_CONTROLLED")
            || manifest.allow_managed_ordered_candle(&registry)) {
            return Err(EconError::Unsupported("native order composition needs an explicit dispatch deadline and live-capable components"));
        }
        manifest.mode_compat = vec!["LIVE_CONTROLLED".into(), "LIVE".into()];
        manifest.native_program_digest = Some(program.digest());
    }
    if program.requires_external_strategy() && !pinned {
        if !manifest.mode_compat.iter().any(|mode|mode=="BACKTEST") {
            return Err(EconError::Unsupported("Python callback needs Backtest-compatible components"));
        }
        let paper = !project && manifest.order_deadline_ns.is_some()
            && manifest.mode_compat.iter().any(|mode| mode == "PAPER");
        manifest.mode_compat=vec!["BACKTEST".into()];
        if paper { manifest.mode_compat.push("PAPER".into()); }
    }
    let request = Json::object()
        .set("schema", Json::str("myrmeon-manifest-validation-request/1"))
        .set("manifest", manifest.to_json())
        .set("program", program.to_json())
        .set("execution_scope", scope.clone());
    let validation = myrmeon_core::manifest_validation::validate(&request);
    Ok(Json::object()
        .set("schema", Json::str("myrmeon-composed-strategy/1"))
        .set("ok", Json::Bool(validation.bool_field("ok")?))
        .set("request", request)
        .set("validation", validation))
}
fn history(doc: &Json) -> Result<Json> {
    let feed = HistoricalFeedConfig::from_json(required(doc, "feed")?)?;
    let begin = doc.config_int("start_ns")?.unwrap_or(i64::MIN);
    let end = doc.config_int("end_ns")?.unwrap_or(i64::MAX);
    let limit = doc.int_field("limit")?;
    let offset = doc.int_field("offset")?;
    if begin > end || offset < 0 || !(0..=100).contains(&limit) {
        return Err(EconError::InvalidInput("invalid history range".into()));
    }
    let options = HistoricalFeedOptions {
        expected_interval_ns: doc.config_integer_in("expected_interval_ns", 1, i64::MAX)?,
        logical_time_origin_ns: None,
        archive_visibility_delay_ns: doc.config_integer_in("archive_visibility_delay_ns", 0, i64::MAX)?,
        archive_visibility_window: Some((begin, end)),
    };
    let loaded = LoadedHistoricalAdapter::load_with_options(
        feed,
        options,
        &TimelineId::new("mcp-research")?,
        0,
    )?;
    let events = loaded.events();
    let mut filtered = events
        .iter()
        .filter(|e| (begin..=end).contains(&e.available_at_ns))
        .skip(offset as usize);
    let rows = filtered
        .by_ref()
        .take(limit as usize)
        .map(|e| e.to_json())
        .collect();
    let more = limit > 0 && filtered.next().is_some();
    // Probe only past observations, using the same decoded events as history.
    let mut probes = Json::object();
    for key in ["signal_ns", "arrival_ns", "execution_end_ns"] {
        if let Some(at) = doc.config_int(key)? {
            let latest = events.iter()
                .filter(|e| (begin..=at.min(end)).contains(&e.available_at_ns))
                .map(|e| e.available_at_ns)
                .max();
            probes = probes.set(key, latest.map(Json::int).unwrap_or(Json::Null));
        }
    }
    let mut quality = loaded.quality().to_json();
    if let Json::Object(ref mut obj) = quality {
        obj.remove("path");
    }
    Ok(Json::object()
        .set("schema", Json::str("myrmeon-history-page/1"))
        .set("latest_visible_ns", probes)
        .set("quality", quality)
        .set("rows", Json::array(rows))
        .set(
            "next_offset",
            if more {
                Json::int(offset + limit)
            } else {
                Json::Null
            },
        )
        .set("source_digest", Json::str(loaded.source_digest().hex()))
        .set("total_events", Json::int(events.len() as i64))
        .set("visibility_clock", Json::str("available_at_ns")))
}
pub fn run() -> Result<Json> {
    let mut input = String::new();
    std::io::stdin()
        .take(2_000_001)
        .read_to_string(&mut input)
        .map_err(|e| EconError::InvalidInput(e.to_string()))?;
    if input.len() > 2_000_000 {
        return Err(EconError::InvalidInput("research request too large".into()));
    }
    let doc = Json::parse(&input)?;
    match doc.str_field("action")? {
        "compose" => compose(&doc),
        "exit_schedule" => exit_schedule::evaluate(&doc),
        "exit_group" => exit_group::evaluate(&doc),
        "rust_functions" => Ok(myrmeon_core::strategy::rust_extension::catalog()),
        "history" => history(&doc),
        #[cfg(feature = "interval")]
        "interval" => crate::backtest::interval::run(&doc),
        #[cfg(feature = "interval")]
        "interval_portfolio" => {
            use myrmeon_core::strategy::interval::portfolio;
            let spec = serde_json::from_str(&doc.canonical_string())
                .map_err(|e| EconError::InvalidInput(format!("portfolio request: {e}")))?;
            let result = portfolio::replay(&spec)
                .map_err(|e| EconError::InvalidInput(e.to_string()))?;
            Json::parse(&result.to_string())
        },
        "normalize_parquet" => crate::historical_parquet::normalize(
            &HistoricalFeedConfig::from_json(required(&doc, "feed")?)?,
            doc.config_bool("reader_archive")?.unwrap_or(false),
            std::path::Path::new(doc.str_field("output")?),
        ),
        _ => Err(EconError::Unsupported("unknown research action")),
    }
}
