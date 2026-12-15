//! Continuous strict-clock selection over an injected, recorded market feed.
use super::{
    fingerprint, normalize_event, Check, Engine, Event, Fault, Map, Plan, Series, Source, Value,
    DAY,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

const SCHEMA: &str = "interval-rollover/1";
const STATE: &str = "interval-rollover-state/1";
const MAX_TIME: i64 = i64::MAX - 4 * DAY;
const MAX_MARKETS_PER_WINDOW: usize = 64;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Calendar {
    pub schema: String,
    pub origin_ns: i64,
    pub duration_ns: i64,
    pub preload_ns: i64,
    pub family: String,
    /// Template source alias to exact outcome name in market metadata.
    pub outcomes: Map<String, String>,
    /// Template read-only alias to the verified source generation.
    pub references: Map<String, String>,
    pub template: Plan,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Market {
    pub family: String,
    pub id: String,
    pub start_ns: i64,
    pub end_ns: i64,
    /// Outcome name to exact observation binding.
    pub bindings: Map<String, String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Observation {
    ReferenceGap {
        source: String,
    },
    Metadata {
        market: Market,
        eligible: bool,
    },
    Book {
        market_id: String,
        start_ns: i64,
        binding: String,
        verified: bool,
        event: Event,
    },
    Reference {
        binding: String,
        generation: String,
        verified: bool,
        event: Event,
    },
    Receipt {
        intent_id: String,
        receipt_id: String,
        status: String,
    },
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub available_at_ns: i64,
    pub observation: Observation,
}

#[derive(Serialize, Deserialize)]
struct Candidate {
    market: Market,
    eligible: bool,
    books: Map<String, Series>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Owner {
    market_id: String,
    session: String,
    start_ns: i64,
    target: String,
    binding: String,
}

#[derive(Serialize, Deserialize)]
pub struct Rollover {
    calendar: Calendar,
    window_start: i64,
    next: i64,
    started: bool,
    sealed_through: i64,
    last_input: i64,
    prefix: String,
    candidates: Map<i64, Map<String, Candidate>>,
    references: Map<String, Series>,
    active: Option<Engine>,
    pinned: Option<String>,
    owners: Map<String, Owner>,
}

impl Calendar {
    fn plan(&self, start: i64, market: Option<&Market>) -> Plan {
        let mut plan = self.template.clone();
        plan.clock.start_ns = start;
        plan.clock.end_ns = start + self.duration_ns;
        if let Some(market) = market {
            // The interval and market identity are both part of the intent domain.
            plan.session = fingerprint(&(&self.template.session, &self.family, start, &market.id));
            for (alias, outcome) in &self.outcomes {
                plan.sources.get_mut(alias).unwrap().binding = market.bindings[outcome].clone();
            }
        }
        plan
    }

    fn validate(&self) -> Check<()> {
        if self.schema != SCHEMA
            || !(0..=MAX_TIME).contains(&self.origin_ns)
            || !(1..=DAY).contains(&self.duration_ns)
            || !(1..=self.duration_ns).contains(&self.preload_ns)
            || self.family.is_empty()
            || self.outcomes.is_empty()
            || self.template.clock.visibility != "lt"
        {
            return Err("invalid rollover calendar or non-strict clock".into());
        }
        if self.outcomes.len() + self.references.len() != self.template.sources.len()
            || !unique(self.outcomes.values())
        {
            return Err("invalid rollover source mappings".into());
        }
        for (alias, source) in &self.template.sources {
            let mapping = if source.role == "target" {
                self.outcomes.get(alias)
            } else {
                self.references.get(alias)
            };
            if mapping.is_none_or(String::is_empty) || source.synthetic_delay_ns.is_some() {
                return Err(format!("invalid rollover source {alias}"));
            }
        }
        Engine::compile(self.plan(self.origin_ns, None))?;
        Ok(())
    }

    fn accepts_window(&self, start: i64, at: i64) -> bool {
        (self.origin_ns..=MAX_TIME).contains(&start)
            && (start - self.origin_ns) % self.duration_ns == 0
            && (start - self.preload_ns..start + self.duration_ns).contains(&at)
    }
}

fn unique<'a>(values: impl Iterator<Item = &'a String>) -> bool {
    let mut seen = std::collections::BTreeSet::new();
    values
        .into_iter()
        .all(|value| !value.is_empty() && seen.insert(value))
}

fn admit_series(
    series: &mut Series,
    source: &Source,
    mut event: Event,
    at: i64,
    verified: bool,
) -> Check<()> {
    if event.available_at_ns.is_some_and(|value| value != at) {
        return Err("observation availability disagrees with rollover input".into());
    }
    event.available_at_ns = Some(at);
    if !verified {
        event.value = None;
        event.fault = Some(Fault::Gap);
        // Mark loss at reception so an event-axis book cannot mask it with a newer occurrence.
        event.occurred_at_ns = event.received_at_ns;
    }
    let (event, at) = normalize_event(event, source)?;
    if series.last.as_ref() == Some(&event) {
        return Ok(());
    }
    if series
        .last
        .as_ref()
        .is_some_and(|last| last.seq >= event.seq || last.id == event.id)
    {
        return Err("rollover observation sequence or identity conflict".into());
    }
    series.insert(source, event, at)
}

impl Rollover {
    pub fn compile(calendar: Calendar) -> Check<Self> {
        calendar.validate()?;
        Ok(Self {
            window_start: calendar.origin_ns,
            next: calendar.origin_ns,
            started: false,
            sealed_through: -1,
            last_input: -1,
            prefix: String::new(),
            candidates: Map::new(),
            references: calendar
                .references
                .keys()
                .map(|alias| (alias.clone(), Series::default()))
                .collect(),
            active: None,
            pinned: None,
            owners: Map::new(),
            calendar,
        })
    }

    /// Resolve only against already visible metadata in the preload/active range.
    pub fn book_route(&self, binding: &str, at: i64) -> Check<Option<(i64, String, String)>> {
        let mut route = None;
        for (&start, window) in &self.candidates {
            if !self.calendar.accepts_window(start, at) {
                continue;
            }
            for candidate in window.values() {
                for (alias, outcome) in &self.calendar.outcomes {
                    if candidate.market.bindings.get(outcome).map(String::as_str) == Some(binding) {
                        if route.is_some() {
                            return Err("ambiguous rollover book binding".into());
                        }
                        route = Some((start, candidate.market.id.clone(), alias.clone()));
                    }
                }
            }
        }
        Ok(route)
    }

    pub fn input_digest(&self) -> &str {
        &self.prefix
    }

    /// Start a fresh public observation inside its first calendar window.
    /// All omitted grids precede the observer and have no input or decision.
    pub fn start_observation(&mut self, at: i64) -> Check<()> {
        let origin = self.calendar.origin_ns;
        let end = origin + self.calendar.duration_ns;
        if self.last_input != -1
            || self.sealed_through != -1
            || self.next != origin
            || !(origin..end).contains(&at)
        {
            return Err("observation start requires a fresh calendar".into());
        }
        if at == origin {
            return Ok(());
        }
        let clock = &self.calendar.template.clock;
        let first = origin + clock.phase_ns;
        let elapsed = (at - first).max(0);
        let steps = elapsed / clock.period_ns + i64::from(elapsed % clock.period_ns != 0);
        self.next = (first + steps * clock.period_ns).min(end);
        self.started = self.next < end;
        if !self.started {
            self.window_start = end;
        }
        self.sealed_through = at - 1;
        Ok(())
    }

    /// Observation-only callers own all simulation receipts outside the graph.
    pub fn release_observation_owners(&mut self) {
        self.owners.clear();
    }

    pub fn next_ns(&self) -> i64 {
        self.next
    }

    pub fn checkpoint(&self) -> Value {
        let state = serde_json::to_string(self).expect("serializable rollover state");
        json!({"schema": STATE, "digest": fingerprint(&state), "state": state})
    }

    pub fn resume(calendar: Calendar, checkpoint: Value, prefix: &str) -> Check<Self> {
        calendar.validate()?;
        if checkpoint["schema"] != STATE
            || checkpoint["digest"] != fingerprint(&checkpoint["state"])
        {
            return Err("rollover checkpoint version/digest".into());
        }
        let state: Self = serde_json::from_str(
            checkpoint["state"]
                .as_str()
                .ok_or("rollover checkpoint encoding")?,
        )
        .map_err(|error| error.to_string())?;
        if fingerprint(&calendar) != fingerprint(&state.calendar) || state.prefix != prefix {
            return Err("rollover calendar/input fingerprint mismatch".into());
        }
        Ok(state)
    }

    pub fn push(&mut self, input: Input, mut emit: impl FnMut(Value)) -> Check<()> {
        self.check_input_time(input.available_at_ns)?;
        if input.available_at_ns >= self.next {
            self.advance(input.available_at_ns, None, &mut emit)?;
        }
        self.ingest(input, emit)
    }

    pub fn ingest(&mut self, input: Input, mut emit: impl FnMut(Value)) -> Check<()> {
        let at = input.available_at_ns;
        self.check_input_time(at)?;
        if at >= self.next {
            return Err("rollover clock needs a watermark before this input".into());
        }
        let prefix = fingerprint(&(&self.prefix, &input));
        match input.observation {
            Observation::ReferenceGap { source } => {
                let series = self
                    .references
                    .get_mut(&source)
                    .ok_or("unknown gap source")?;
                *series = Series::default();
                // Invalidate cached grid values only along paths from this input.
                if let Some(engine) = self.active.as_mut() {
                    let mut affected = vec![false; engine.slots.len()];
                    for (i, n) in engine.plan.nodes.iter().enumerate() {
                        let slot = &mut engine.slots[i];
                        if n.input == source || slot.args.iter().any(|&j| affected[j]) {
                            affected[i] = true;
                            slot.history.clear();
                            slot.frozen = None;
                            slot.value = Err(Fault::Gap);
                        }
                    }
                    for (i, rule) in engine.plan.actions.iter().enumerate() {
                        let depends = |f: &super::Freshness| {
                            f.max_event_age_ns.contains_key(&source)
                                || f.skew.iter().any(|s| s.left == source || s.right == source)
                        };
                        let common = affected[engine.index[&rule.condition]]
                            || affected[engine.index[&rule.limit]]
                            || engine.plan.freshness.as_ref().is_some_and(depends);
                        if common {
                            engine.runs[i] = 0;
                        }
                        for (key, state) in &mut engine.variants {
                            if common || depends(&engine.plan.freshness_variants[key]) {
                                state.runs[i] = 0;
                            }
                        }
                    }
                }
            }
            Observation::Metadata { market, eligible } => {
                self.metadata(market, eligible, at)?;
            }
            Observation::Book {
                market_id,
                start_ns,
                binding,
                verified,
                event,
            } => {
                if self.calendar.accepts_window(start_ns, at) {
                    self.book(start_ns, &market_id, &binding, verified, event, at)?;
                }
            }
            Observation::Reference {
                binding,
                generation,
                verified,
                event,
            } => {
                let alias = &event.source;
                let expected_generation = self
                    .calendar
                    .references
                    .get(alias)
                    .ok_or("reference alias")?;
                let source = &self.calendar.template.sources[alias];
                if source.binding != binding || *expected_generation != generation {
                    return Err("reference binding/generation mismatch".into());
                }
                admit_series(
                    self.references.get_mut(alias).unwrap(),
                    source,
                    event,
                    at,
                    verified,
                )?;
            }
            Observation::Receipt {
                intent_id,
                receipt_id,
                status,
            } => {
                if intent_id.is_empty() || receipt_id.is_empty() || status.is_empty() {
                    return Err("invalid rollover receipt".into());
                }
                let owner = self.owners.get(&intent_id);
                emit(
                    json!({"type":"receipt","available_at_ns":at,"prefix":prefix,"intent_id":intent_id,
                    "receipt_id":receipt_id,"status":status,"owner":owner}),
                );
            }
        }
        self.prefix = prefix;
        self.last_input = at;
        Ok(())
    }

    fn check_input_time(&self, at: i64) -> Check<()> {
        if !(0..=MAX_TIME).contains(&at) || at < self.last_input || at < self.sealed_through {
            return Err("nonmonotone or sealed rollover input".into());
        }
        Ok(())
    }

    fn metadata(&mut self, market: Market, eligible: bool, at: i64) -> Check<()> {
        if market.family != self.calendar.family
            || !self.calendar.accepts_window(market.start_ns, at)
        {
            return Ok(());
        }
        if market.id.is_empty() || market.end_ns != market.start_ns + self.calendar.duration_ns {
            return Err("invalid rollover market identity or interval".into());
        }
        let window = self.candidates.entry(market.start_ns).or_default();
        if let Some(candidate) = window.get_mut(&market.id) {
            if candidate
                .market
                .bindings
                .iter()
                .any(|(outcome, binding)| market.bindings.get(outcome) != Some(binding))
            {
                return Err("rollover market binding changed or withdrawn".into());
            }
            candidate.market = market;
            candidate.eligible = eligible;
            return Ok(());
        }
        if window.len() >= MAX_MARKETS_PER_WINDOW {
            return Err("rollover market capacity exhausted".into());
        }
        let books = self
            .calendar
            .outcomes
            .keys()
            .map(|alias| (alias.clone(), Series::default()))
            .collect();
        window.insert(
            market.id.clone(),
            Candidate {
                market,
                eligible,
                books,
            },
        );
        Ok(())
    }

    fn book(
        &mut self,
        start_ns: i64,
        market_id: &str,
        binding: &str,
        verified: bool,
        event: Event,
        at: i64,
    ) -> Check<()> {
        let candidate = self
            .candidates
            .get_mut(&start_ns)
            .and_then(|window| window.get_mut(market_id))
            .ok_or("rollover book needs prior market metadata")?;
        let alias = &event.source;
        let outcome = self.calendar.outcomes.get(alias).ok_or("book alias")?;
        if candidate
            .market
            .bindings
            .get(outcome)
            .is_none_or(|value| value != binding)
        {
            return Err("rollover book binding mismatch".into());
        }
        let source = &self.calendar.template.sources[alias];
        admit_series(
            candidate.books.get_mut(alias).unwrap(),
            source,
            event,
            at,
            verified,
        )
    }

    fn select(&mut self) -> Check<&'static str> {
        let Some(window) = self.candidates.get(&self.window_start) else {
            return Ok("MISSING_METADATA");
        };
        let mut eligible = window.values().filter(|candidate| candidate.eligible);
        let Some(candidate) = eligible.next() else {
            return Ok("MISSING_METADATA");
        };
        if eligible.next().is_some() {
            return Ok("AMBIGUOUS_METADATA");
        }
        let bindings = self
            .calendar
            .outcomes
            .values()
            .map(|outcome| candidate.market.bindings.get(outcome))
            .collect::<Option<Vec<_>>>();
        if bindings.is_none_or(|bindings| !unique(bindings.into_iter())) {
            return Ok("INCOMPLETE_BINDINGS");
        }
        if let Some(pinned) = &self.pinned {
            if *pinned != candidate.market.id {
                return Ok("MARKET_CHANGED");
            }
        } else {
            let mut engine = Engine::compile(
                self.calendar
                    .plan(self.window_start, Some(&candidate.market)),
            )?;
            // If selection was absent earlier, the existing clock owns those skipped ticks.
            engine.next = engine.next.max(self.next);
            self.active = Some(engine);
            self.pinned = Some(candidate.market.id.clone());
        }
        Ok("SELECTED")
    }

    pub fn advance(
        &mut self,
        through: i64,
        online_now: Option<i64>,
        emit: impl FnMut(Value),
    ) -> Check<()> {
        self.advance_observed(through, online_now, false, emit)
    }
    pub fn advance_observed(
        &mut self,
        through: i64,
        online_now: Option<i64>,
        measure: bool,
        mut emit: impl FnMut(Value),
    ) -> Check<()> {
        if !(0..=MAX_TIME).contains(&through)
            || through < self.sealed_through
            || through < self.last_input
            || online_now.is_some_and(|now| now < through)
        {
            return Err("invalid rollover time advance".into());
        }
        while self.next <= through {
            let at = self.next;
            let opening = !self.started;
            if opening {
                self.candidates
                    .retain(|start, _| *start >= self.window_start);
            }
            let status = self.select()?;
            if opening && self.calendar.template.clock.phase_ns != 0 {
                emit(json!({"type":"window","t":at,"start_ns":self.window_start,
                    "market_id":self.pinned,"status":status,"prefix":self.prefix}));
            } else {
                emit(self.tick(at, online_now, status, measure)?);
            }
            let end = self.window_start + self.calendar.duration_ns;
            let following = at
                + if opening && self.calendar.template.clock.phase_ns != 0 {
                    self.calendar.template.clock.phase_ns
                } else {
                    self.calendar.template.clock.period_ns
                };
            self.started = following < end;
            self.next = following.min(end);
            if !self.started {
                self.window_start = end;
                self.active = None;
                self.pinned = None;
            }
            self.sealed_through = at;
        }
        self.sealed_through = through;
        Ok(())
    }

    fn tick(
        &mut self,
        at: i64,
        online_now: Option<i64>,
        mut status: &'static str,
        measure: bool,
    ) -> Check<Value> {
        let mut tick = Value::Null;
        if let (Some(engine), Some(market_id)) = (&mut self.active, &self.pinned) {
            let candidate = self
                .candidates
                .get_mut(&self.window_start)
                .unwrap()
                .get_mut(market_id)
                .unwrap();
            if status == "SELECTED"
                && candidate.books.iter().any(|(alias, series)| {
                    series
                        .last
                        .as_ref()
                        .is_some_and(|last| last.fault.is_some())
                        || !series
                            .point(&engine.plan.sources[alias], at, true)
                            .is_ok_and(|(_, point)| point.v.is_ok_and(|ask| ask > 0))
                })
            {
                status = "BOOK_UNREADY";
            }
            for (alias, series) in candidate.books.iter_mut().chain(self.references.iter_mut()) {
                std::mem::swap(engine.data.get_mut(alias).unwrap(), series);
            }
            engine.prefix.clone_from(&self.prefix);
            let result = engine.advance_measured(
                at,
                online_now,
                false,
                status == "SELECTED",
                measure,
                |value| tick = value,
            );
            for (alias, series) in candidate.books.iter_mut().chain(self.references.iter_mut()) {
                std::mem::swap(engine.data.get_mut(alias).unwrap(), series);
            }
            result?;
            if tick["missed"] == true && status == "SELECTED" {
                status = "MISSED";
            }
            for action in tick["actions"].as_array().into_iter().flatten() {
                if let Some(intent) = action["intent_id"].as_str() {
                    let alias = action["target"].as_str().unwrap();
                    self.owners.insert(
                        intent.into(),
                        Owner {
                            market_id: market_id.clone(),
                            session: engine.plan.session.clone(),
                            start_ns: self.window_start,
                            target: alias.into(),
                            binding: engine.plan.sources[alias].binding.clone(),
                        },
                    );
                }
            }
        }
        Ok(
            json!({"type":"tick","t":at,"start_ns":self.window_start,"market_id":self.pinned,
            "status":status,"prefix":self.prefix,"decision":tick}),
        )
    }
}
