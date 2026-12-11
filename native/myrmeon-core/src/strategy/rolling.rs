//! Bounded, point-in-time rolling statistics on a single declared source field.
use super::builtins::{div_round_half_even, field_channels, field_unit, field_value_with_depth};
use crate::component::{
    CalculationComponent, ComponentDescriptor, ComponentFactory, ComponentInput, ComponentInstance,
    ComponentUnit, ComponentValue, FrozenJson, InputPortSpec, InputSource, ValueState,
};
use crate::error::{EconError, Result};
use crate::event::MAX_CUT_DEPTH;
use crate::fixed::SCALE;
use crate::ids::{Digest, Side};
use crate::json::Json;
use crate::market::{ChannelKind, NormalizedMarketEvent, QualityStatus, SourceBinding};
use std::collections::{BTreeMap, BTreeSet};

#[cfg(test)]
mod tests;

const MAX_SAMPLES: i64 = 32_768;
const MAX_TIME_NS: i64 = 86_400_000_000_000;
const CHANNELS: &[ChannelKind] = &[
    ChannelKind::BookSnapshot,
    ChannelKind::BookDelta,
    ChannelKind::Quote,
    ChannelKind::Trade,
    ChannelKind::IndividualTrade,
    ChannelKind::Observation,
    ChannelKind::PerpMark,
    ChannelKind::PerpIndex,
    ChannelKind::PerpFunding,
    ChannelKind::PerpOpenInterest,
];
const PARAMETERS: &[&str] = &[
    "operation",
    "window_ns",
    "window_events",
    "capacity",
    "time_basis",
    "warmup",
    "aggressor",
    "depth",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Sum,
    Count,
    Mean,
    Min,
    Max,
    Std,
    Last,
    First,
}

#[derive(Clone, Copy)]
enum Window {
    Time { width: i64, occurrence: bool },
    Count,
}

#[derive(Clone, Copy)]
enum Sample {
    Value(i128),
    Skip,
    Unknown,
}

struct Row {
    identity: Digest,
    sample: Sample,
}

struct Rolling {
    descriptor: ComponentDescriptor,
    id: String,
    alias: String,
    field: String,
    depth: u32,
    operation: Operation,
    window: Window,
    capacity: usize,
    full_warmup: bool,
    aggressor: Option<Side>,
    freshness_ns: i64,
    rows: BTreeMap<(i64, i64), Row>,
    identities: BTreeSet<Digest>,
    ordinal: i64,
    known: usize,
    unknown: usize,
    sum: i128,
    first_at: Option<i64>,
    overflowed_through: Option<i64>,
    last: Option<ComponentValue>,
    output: Option<ComponentValue>,
    chain: Digest,
}

pub(super) struct Factory;

impl ComponentFactory for Factory {
    fn supports_live(&self) -> bool {
        false
    }

    fn descriptor(&self) -> ComponentDescriptor {
        ComponentDescriptor {
            component_id: "rolling".into(),
            semantic_version: "1".into(),
            implementation_digest: Digest::of(b"myrmeon-core/strategy/rolling@1"),
            parameters_schema: Json::object()
                .set(
                    "operation",
                    Json::str("SUM | COUNT | MEAN | MIN | MAX | STD | LAST | FIRST"),
                )
                .set(
                    "window_ns",
                    Json::str("integer 1..86400000000000; exactly one of window_ns/window_events"),
                )
                .set(
                    "window_events",
                    Json::str("integer 1..32768; last N source observations before filtering"),
                )
                .set(
                    "capacity",
                    Json::str("time window row limit, integer 1..32768; default 4096"),
                )
                .set(
                    "time_basis",
                    Json::str("time window only; EVENT (default) | AVAILABLE"),
                )
                .set("warmup", Json::str("PARTIAL (default) | FULL"))
                .set(
                    "aggressor",
                    Json::str(
                        "ANY (default) | BUY | SELL; BUY/SELL require Binance aggressor data",
                    ),
                )
                .set(
                    "depth",
                    Json::str("top-N for bid_depth, ask_depth and imbalance, default 1"),
                ),
            input_ports: vec![InputPortSpec {
                name: "in".into(),
                accepted_units: vec![],
                required: true,
                accepted_channels: CHANNELS.to_vec(),
            }],
            output_unit: ComponentUnit::InstanceDependent,
            output_precision_digits: 8,
            update_channels: CHANNELS.to_vec(),
            warmup_samples: 0,
            state_schema_version: "rolling/1".into(),
            restore_policy: "EXACT".into(),
            max_state_bytes: state_budget(MAX_SAMPLES as usize),
            max_work_per_event: work_budget(MAX_SAMPLES as usize, Operation::Std),
        }
    }

    fn create(&self, instance: &ComponentInstance) -> Result<Box<dyn CalculationComponent>> {
        let [input] = instance.inputs.as_slice() else {
            return Err(invalid("exactly one source field is required"));
        };
        let InputSource::SourceField { alias, field } = &input.source else {
            return Err(invalid("a direct SOURCE_FIELD is required"));
        };
        if input.port != "in" || alias.is_empty() {
            return Err(invalid("the in port requires a nonempty source alias"));
        }
        let fields = instance
            .parameters
            .as_object()
            .ok_or_else(|| invalid("parameters must be an object"))?;
        if fields.keys().any(|key| !PARAMETERS.contains(&key.as_str())) {
            return Err(invalid("unrecognized parameter"));
        }
        let option = |name, default| match instance.parameters.get(name) {
            Some(Json::Str(value)) => Ok(value.as_str()),
            None => Ok(default),
            _ => Err(invalid("invalid text parameter")),
        };
        let int = |name| match instance.parameters.get(name) {
            Some(Json::Int(value)) => Ok(Some(*value)),
            None => Ok(None),
            _ => Err(invalid("invalid integer parameter")),
        };
        let operation = match option("operation", "")? {
            "SUM" => Operation::Sum,
            "COUNT" => Operation::Count,
            "MEAN" => Operation::Mean,
            "MIN" => Operation::Min,
            "MAX" => Operation::Max,
            "STD" => Operation::Std,
            "LAST" => Operation::Last,
            "FIRST" => Operation::First,
            _ => return Err(invalid("invalid operation")),
        };
        let (window, capacity) = match (int("window_ns")?, int("window_events")?) {
            (Some(width), None) if (1..=MAX_TIME_NS).contains(&width) => {
                let capacity = int("capacity")?.unwrap_or(4096);
                if !(1..=MAX_SAMPLES).contains(&capacity) {
                    return Err(invalid("invalid time window capacity"));
                }
                let occurrence = match option("time_basis", "EVENT")? {
                    "EVENT" => true,
                    "AVAILABLE" => false,
                    _ => return Err(invalid("invalid time_basis")),
                };
                (Window::Time { width, occurrence }, capacity)
            }
            (None, Some(count))
                if (1..=MAX_SAMPLES).contains(&count)
                    && instance.parameters.get("capacity").is_none()
                    && instance.parameters.get("time_basis").is_none() =>
            {
                (Window::Count, count)
            }
            _ => return Err(invalid("invalid window; choose window_ns or window_events")),
        };
        let aggressor = match option("aggressor", "ANY")? {
            "ANY" => None,
            "BUY" => Some(Side::Buy),
            "SELL" => Some(Side::Sell),
            _ => return Err(invalid("invalid aggressor filter")),
        };
        if aggressor.is_some()
            && !field_channels(field)
                .iter()
                .any(|c| matches!(c, ChannelKind::Trade | ChannelKind::IndividualTrade))
        {
            return Err(invalid("aggressor filter requires a trade field"));
        }
        let full_warmup = match option("warmup", "PARTIAL")? {
            "PARTIAL" => false,
            "FULL" => true,
            _ => return Err(invalid("invalid warmup")),
        };
        let depth = int("depth")?.unwrap_or(1);
        if !(1..=MAX_CUT_DEPTH as i64).contains(&depth)
            || (depth != 1 && !matches!(field.as_str(), "bid_depth" | "ask_depth" | "imbalance"))
        {
            return Err(invalid("invalid depth for the input field"));
        }
        let unit = field_unit(field).ok_or_else(|| invalid("unrecognized source field"))?;
        let capacity = capacity as usize;
        let mut descriptor = self.descriptor();
        descriptor.output_unit = if operation == Operation::Count {
            ComponentUnit::Count
        } else {
            unit
        };
        descriptor.update_channels = field_channels(field).to_vec();
        descriptor.max_state_bytes = state_budget(capacity);
        descriptor.max_work_per_event = work_budget(capacity, operation);
        Ok(Box::new(Rolling {
            descriptor,
            id: instance.instance_id.clone(),
            alias: alias.clone(),
            field: field.clone(),
            depth: depth as u32,
            operation,
            window,
            capacity,
            aggressor,
            full_warmup,
            freshness_ns: 0,
            rows: BTreeMap::new(),
            identities: BTreeSet::new(),
            ordinal: 0,
            known: 0,
            unknown: 0,
            sum: 0,
            first_at: None,
            overflowed_through: None,
            last: None,
            output: None,
            chain: Digest::ZERO,
        }))
    }
}

fn invalid(reason: &str) -> EconError {
    EconError::InvalidInput(format!("rolling/1: {reason}"))
}
fn state_budget(capacity: usize) -> u64 {
    4096 + 512 * capacity as u64
}
fn work_budget(capacity: usize, operation: Operation) -> u64 {
    let per_row = if operation == Operation::Std { 24 } else { 16 };
    128 + per_row * capacity as u64
}

pub(super) fn validate_source(instance: &ComponentInstance, binding: &SourceBinding) -> Result<()> {
    if matches!(
        instance.parameters.get("aggressor").and_then(Json::as_str),
        Some("BUY" | "SELL")
    ) && !matches!(
        binding.venue.as_str(),
        "binance-spot" | "binance-usdm" | "binance-perp"
    ) {
        return Err(invalid("aggressor is unverified for this source"));
    }
    if instance
        .parameters
        .get("depth")
        .and_then(Json::as_i64)
        .is_some_and(|depth| depth > i64::from(binding.required_depth))
    {
        return Err(invalid("depth exceeds the declared source depth"));
    }
    Ok(())
}

impl Rolling {
    fn remove_first(&mut self) -> Option<i64> {
        let ((at, _), row) = self.rows.pop_first()?;
        self.identities.remove(&row.identity);
        match row.sample {
            Sample::Value(value) => {
                self.known -= 1;
                self.sum -= value;
            }
            Sample::Unknown => self.unknown -= 1,
            Sample::Skip => {}
        }
        Some(at)
    }

    fn insert(&mut self, key: (i64, i64), row: Row) -> Result<()> {
        if self.rows.contains_key(&key) || !self.identities.insert(row.identity) {
            return Err(invalid("duplicate rolling state identity"));
        }
        match row.sample {
            // Raw market numerics are bounded by i64 squared divided by SCALE;
            // this bound also prevents arithmetic overflow on checkpoint restore.
            Sample::Value(value)
                if value.unsigned_abs() <= (i64::MAX as u128 + 1).pow(2) / SCALE as u128 =>
            {
                self.known += 1;
                self.sum += value;
            }
            Sample::Value(_) => {
                return Err(invalid("sample exceeds fixed-point source range"));
            }
            Sample::Unknown => self.unknown += 1,
            Sample::Skip => {}
        }
        self.rows.insert(key, row);
        Ok(())
    }

    fn expire(&mut self, now: i64) {
        if let Window::Time { width, .. } = self.window {
            let lower = now.saturating_sub(width);
            while self
                .rows
                .first_key_value()
                .is_some_and(|((at, _), _)| *at <= lower)
            {
                self.remove_first();
            }
            if self.overflowed_through.is_some_and(|at| at <= lower) {
                self.overflowed_through = None;
            }
        }
    }

    fn sample(&self, event: &NormalizedMarketEvent, known_time: bool) -> Sample {
        if !known_time || event.continuity.status != QualityStatus::Complete {
            return Sample::Unknown;
        }
        if let Some(required) = self.aggressor {
            match event.aggressor_side() {
                Some(actual) if actual != required => return Sample::Skip,
                None => return Sample::Unknown,
                _ => {}
            }
        }
        field_value_with_depth(event, &self.field, self.depth)
            .map_or(Sample::Unknown, Sample::Value)
    }

    fn values(&self) -> impl DoubleEndedIterator<Item = i128> + '_ {
        self.rows.values().filter_map(|row| match row.sample {
            Sample::Value(value) => Some(value),
            _ => None,
        })
    }

    fn statistic(&self) -> Option<i128> {
        match self.operation {
            Operation::Sum => Some(self.sum),
            Operation::Count => Some(self.known as i128 * SCALE),
            Operation::Mean => div_round_half_even(self.sum, self.known as i128),
            Operation::Min => self.values().min(),
            Operation::Max => self.values().max(),
            Operation::First => self.values().next(),
            Operation::Last => self.values().next_back(),
            Operation::Std => {
                let count = self.known as i128;
                let anchor = self.values().next()?;
                let (sum, squares) =
                    self.values()
                        .try_fold((0i128, 0i128), |(sum, squares), x| {
                            let d = x.checked_sub(anchor)?;
                            Some((sum.checked_add(d)?, squares.checked_add(d.checked_mul(d)?)?))
                        })?;
                let numerator = squares
                    .checked_mul(count)?
                    .checked_sub(sum.checked_mul(sum)?)?;
                let denominator = count * count;
                let floor = (numerator / denominator).isqrt();
                let residual = numerator - floor * floor * denominator;
                let midpoint = (4 * floor + 1).checked_mul(denominator)?;
                let rounded = residual.checked_mul(4)?;
                Some(
                    floor
                        + i128::from(rounded > midpoint || (rounded == midpoint && floor % 2 == 1)),
                )
            }
        }
    }

    fn current(&self, now: i64) -> Option<ComponentValue> {
        let mut value = self.last.as_ref()?.clone();
        let warm = !self.full_warmup
            || match self.window {
                Window::Time { width, .. } => self
                    .first_at
                    .is_some_and(|first| now.saturating_sub(first) >= width),
                Window::Count => self.rows.len() == self.capacity,
            };
        let (state, numeric, reason) = if self.freshness_ns > 0
            && now.saturating_sub(value.available_at_ns) > self.freshness_ns
        {
            (
                ValueState::Unknown,
                None,
                "source exceeds its declared freshness",
            )
        } else if self.overflowed_through.is_some() {
            (ValueState::Invalid, None, "window exceeded sample capacity")
        } else if self.unknown > 0 {
            (
                ValueState::Unknown,
                None,
                "window contains an unavailable observation",
            )
        } else if !warm
            || (self.known == 0 && !matches!(self.operation, Operation::Count | Operation::Sum))
        {
            (ValueState::NotReady, None, "window is empty or warming up")
        } else if let Some(result) = self.statistic() {
            (ValueState::Ready, Some(result), "")
        } else {
            (ValueState::Invalid, None, "fixed-point statistic overflow")
        };
        value.available_at_ns = now;
        value.state = state;
        value.numeric = numeric;
        value.reason = reason.into();
        Some(value)
    }
}

impl Rolling {
    fn checkpoint_header(&self) -> Json {
        Json::object()
            .set("chain", Json::str(self.chain.hex()))
            .set("ordinal", Json::int(self.ordinal))
            .set(
                "first_at",
                self.first_at.map(Json::int).unwrap_or(Json::Null),
            )
            .set(
                "overflowed_through",
                self.overflowed_through.map(Json::int).unwrap_or(Json::Null),
            )
            .set(
                "last",
                self.last
                    .as_ref()
                    .map(ComponentValue::checkpoint_json)
                    .unwrap_or(Json::Null),
            )
            .set(
                "now",
                self.output
                    .as_ref()
                    .map(|value| Json::int(value.available_at_ns))
                    .unwrap_or(Json::Null),
            )
    }

    fn checkpoint_row(at: i64, ordinal: i64, identity: Digest, sample: Sample) -> Json {
        let value = match sample {
            Sample::Value(value) => Json::str(value.to_string()),
            Sample::Unknown => Json::Null,
            Sample::Skip => Json::Bool(false),
        };
        Json::array(vec![Json::int(at), Json::int(ordinal), Json::str(identity.hex()), value])
    }
}

impl CalculationComponent for Rolling {
    fn instance_id(&self) -> &str {
        &self.id
    }
    fn descriptor(&self) -> &ComponentDescriptor {
        &self.descriptor
    }
    fn uses_decision_clock(&self) -> bool {
        true
    }
    fn asynchronous_checkpoint(&self) -> bool {
        true
    }

    fn bind_sources(&mut self, sources: &BTreeMap<String, SourceBinding>) {
        self.freshness_ns = sources
            .get(&self.alias)
            .map_or(0, |source| source.freshness_ns);
    }

    fn update(&mut self, input: &ComponentInput<'_>) -> Result<ComponentValue> {
        let event = input.event;
        let now = event.available_at_ns;
        let clock = self
            .output
            .as_ref()
            .map_or(now, |current| now.max(current.available_at_ns));
        let identity = Digest::of(event.native_occurrence_id.as_bytes());
        let duplicate = self.identities.contains(&identity);
        self.expire(clock);
        if !duplicate {
            self.first_at.get_or_insert(now);
            let sample_digest = event.digest();
            self.chain = Digest::of_json(&Json::array(vec![
                Json::str(self.chain.hex()),
                Json::str(sample_digest.hex()),
            ]));
            if self
                .last
                .as_ref()
                .is_none_or(|prior| prior.available_at_ns <= now)
            {
                self.last = Some(ComponentValue::ready(0, self.descriptor.output_unit, event));
            }
            let (at, known_time, within) = match self.window {
                Window::Time { width, occurrence } => {
                    let time = if occurrence {
                        event.occurred_at_ns
                    } else {
                        Some(now)
                    };
                    let at = time.unwrap_or(now);
                    (at, time.is_some(), at > clock.saturating_sub(width))
                }
                Window::Count => (now, true, true),
            };
            if within {
                self.ordinal = self
                    .ordinal
                    .checked_add(1)
                    .ok_or_else(|| invalid("observation sequence overflow"))?;
                let key_time = if matches!(self.window, Window::Count) {
                    0
                } else {
                    at
                };
                self.insert(
                    (key_time, self.ordinal),
                    Row {
                        identity,
                        sample: self.sample(event, known_time),
                    },
                )?;
                if self.rows.len() > self.capacity {
                    if let (Some(at), Window::Time { .. }) = (self.remove_first(), self.window) {
                        self.overflowed_through =
                            Some(self.overflowed_through.map_or(at, |prior| prior.max(at)));
                    }
                }
            }
        }
        self.output = self.current(clock);
        self.output
            .clone()
            .ok_or_else(|| invalid("missing source observation"))
    }

    fn advance_time(&mut self, now_ns: i64) -> Option<ComponentValue> {
        if self.last.is_none()
            || self
                .output
                .as_ref()
                .is_some_and(|value| value.available_at_ns >= now_ns)
        {
            return None;
        }
        self.expire(now_ns);
        self.output = self.current(now_ns);
        self.output.clone()
    }

    fn snapshot(&self) -> Json {
        self.checkpoint_header().set("rows", Json::array(self.rows.iter()
            .map(|((at, ordinal), row)| Self::checkpoint_row(*at, *ordinal, row.identity, row.sample)).collect()))
    }

    fn freeze_snapshot(&self) -> FrozenJson {
        let header = self.checkpoint_header();
        // Copy only compact numeric rows, not a tree of per-row JSON strings.
        let rows: Vec<_> = self.rows.iter().map(|((at, ordinal), row)|
            (*at, *ordinal, row.identity, row.sample)).collect();
        FrozenJson::new(move || header.clone().set("rows", Json::array(rows.iter()
            .map(|(at, ordinal, identity, sample)| Self::checkpoint_row(*at, *ordinal, *identity, *sample)).collect())))
    }

    fn restore(&mut self, state: &Json) -> Result<()> {
        let read_time = |key| match state.get(key) {
            Some(Json::Int(value)) => Ok(Some(*value)),
            Some(Json::Null) => Ok(None),
            _ => Err(invalid("invalid time in checkpoint")),
        };
        let ordinal = state.int_field("ordinal")?;
        let chain = Digest::parse_hex(state.str_field("chain")?)?;
        let first_at = read_time("first_at")?;
        let overflowed_through = read_time("overflowed_through")?;
        let now = read_time("now")?;
        let last = match state.get("last") {
            Some(Json::Null) => None,
            Some(last) => Some(ComponentValue::from_json(last)?),
            _ => return Err(invalid("missing source in checkpoint")),
        };
        let rows = state
            .get("rows")
            .and_then(Json::as_array)
            .filter(|rows| rows.len() <= self.capacity)
            .ok_or_else(|| invalid("invalid checkpoint row count"))?;
        match (&last, first_at, now) {
            (None, None, None)
                if rows.is_empty() && ordinal == 0 && overflowed_through.is_none() => {}
            (Some(last), Some(first), Some(now))
                if first <= last.available_at_ns
                    && last.available_at_ns <= now
                    && last.unit == self.descriptor.output_unit
                    && last.numeric == Some(0)
                    && last.source_versions.len() == 1
                    && last.source_versions[0].alias == self.alias
                    && ordinal >= rows.len() as i64 => {}
            _ => return Err(invalid("inconsistent clock or provenance in checkpoint")),
        }
        self.rows.clear();
        self.identities.clear();
        self.known = 0;
        self.unknown = 0;
        self.sum = 0;
        self.ordinal = ordinal;
        self.chain = chain;
        self.first_at = first_at;
        self.overflowed_through = overflowed_through;
        self.last = last;
        for row in rows {
            let Some([Json::Int(at), Json::Int(id), Json::Str(identity), value]) =
                row.as_array().map(Vec::as_slice)
            else {
                return Err(invalid("invalid checkpoint row"));
            };
            let Some(now) = now else {
                return Err(invalid("checkpoint row without a clock"));
            };
            let valid_time = match self.window {
                Window::Time { width, .. } => {
                    (now.saturating_sub(width)..now).contains(at) || *at == now
                }
                Window::Count => *at == 0 && overflowed_through.is_none(),
            };
            if !valid_time || !(1..=self.ordinal).contains(id) {
                return Err(invalid("checkpoint sample lies outside its window"));
            }
            let sample = match value {
                Json::Null => Sample::Unknown,
                Json::Bool(false) => Sample::Skip,
                Json::Str(value) => Sample::Value(
                    value
                        .parse()
                        .map_err(|_| invalid("invalid fixed-point sample"))?,
                ),
                _ => return Err(invalid("invalid checkpoint sample")),
            };
            self.insert(
                (*at, *id),
                Row {
                    identity: Digest::parse_hex(identity)?,
                    sample,
                },
            )?;
        }
        self.output = now.and_then(|now| self.current(now));
        Ok(())
    }

    fn restored_output(&self) -> Option<&Option<ComponentValue>> {
        Some(&self.output)
    }

    fn decision_state(&self) -> Json {
        Json::object()
            .set("chain", Json::str(self.chain.hex()))
            .set("rows", Json::int(self.rows.len() as i64))
            .set(
                "value",
                self.output
                    .as_ref()
                    .map_or(Json::Null, ComponentValue::to_json),
            )
    }
}
