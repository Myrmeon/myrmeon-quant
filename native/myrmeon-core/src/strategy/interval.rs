//! Interval plans are research-only. There is deliberately no Action or send capability.
use crate::{
    fixed::SCALE as S,
    sha256::{hex, sha256},
    Cash,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap as Map, VecDeque};
const NS: i64 = 1_000_000_000;
const DAY: i64 = 86400 * NS;
pub const VERSION: &str = "myrmeon-interval/1";
type Check<T> = Result<T, String>;
pub fn fingerprint<T: Serialize>(x: &T) -> String {
    hex(&sha256(&serde_json::to_vec(x).expect("serializable plan")))
}
pub fn decimal(x: &str) -> Check<i64> {
    x.parse::<Cash>()
        .ok()
        .and_then(|x| i64::try_from(x.raw()).ok())
        .ok_or_else(|| format!("invalid fixed decimal {x}"))
}
fn display(x: i64) -> String {
    Cash::from_raw(x.into()).to_string()
}
#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Fault {
    Warmup,
    Missing,
    NoAsk,
    Stale,
    Gap,
    ClockSkew,
    Domain,
    Overflow,
    Capacity,
    Late,
}
use Fault::*;
type V = Result<i64, Fault>;
fn narrow(x: i128) -> V {
    i64::try_from(x).map_err(|_| Overflow)
}
fn math(x: f64) -> V {
    if x.is_nan() {
        return Err(Domain);
    }
    let n = (x * S as f64).round_ties_even();
    if !n.is_finite() || n >= 9223372036854775808. || n < -9223372036854775808. {
        return Err(Overflow);
    }
    Ok(n as i64)
}
fn render(x: V) -> Value {
    match x {
        Ok(v) => json!(display(v)),
        Err(e) => json!({"error":e}),
    }
}
#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub binding: String,
    pub unit: String,
    pub axis: String,
    pub role: String,
    pub max_age_ns: i64,
    pub retention_ns: i64,
    pub capacity: usize,
    pub late_ns: i64,
    pub skew_ns: i64,
    #[serde(default)]
    pub synthetic_delay_ns: Option<i64>,
}
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Event {
    pub source: String,
    pub seq: u64,
    pub id: String,
    pub occurred_at_ns: i64,
    pub received_at_ns: i64,
    pub available_at_ns: Option<i64>,
    pub value: Option<String>,
    pub fault: Option<Fault>,
}
#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Clock {
    pub start_ns: i64,
    pub end_ns: i64,
    pub period_ns: i64,
    pub phase_ns: i64,
    pub visibility: String,
    pub late_budget_ns: i64,
}
#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default, deny_unknown_fields)]
pub struct Node {
    pub id: String,
    pub op: String,
    pub args: Vec<String>,
    pub unit: String,
    pub value: String,
    pub input: String,
    pub max_age_ns: Option<i64>,
    pub lag_ns: i64,
    pub bound: String,
    pub start_offset_ns: Option<i64>,
    pub width_ns: i64,
    pub step_ns: i64,
    pub anchor: String,
    pub exact: bool,
    pub count: usize,
}
#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub group: String,
    pub target: String,
    pub condition: String,
    pub limit: String,
    pub confirm: u32,
    pub cooldown_ns: i64,
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shares: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_pusd: Option<String>,
}
#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub schema: String,
    pub session: String,
    pub clock: Clock,
    pub sources: Map<String, Source>,
    pub nodes: Vec<Node>,
    pub outputs: Vec<String>,
    pub actions: Vec<Rule>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub first_match: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freshness: Option<Freshness>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub freshness_variants: Map<String, Freshness>,
}
#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Freshness {
    #[serde(default)]
    pub max_event_age_ns: Map<String, i64>,
    #[serde(default)]
    pub skew: Vec<Skew>,
}
#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Skew {
    pub left: String,
    pub right: String,
    pub max_ns: i64,
}
impl Source {
    pub fn local_quote(&self) -> bool {
        self.binding.contains("/QUOTE_LOCAL/")
    }
}
impl Freshness {
    fn check(&self, plan: &Plan, data: &Map<String, Series>, t: i64) -> Option<&'static str> {
        let timestamp = |alias: &str| {
            if plan.sources[alias].local_quote() {
                return None;
            }
            let series = &data[alias];
            let (_, point) = series.point(&plan.sources[alias], t, true).ok()?;
            if series.last.as_ref()?.fault.is_some() || point.event.occurred_at_ns > t {
                return None;
            }
            Some(point.event.occurred_at_ns)
        };
        for (key, max) in &self.max_event_age_ns {
            if timestamp(key).is_none_or(|stamp| t - stamp > *max) {
                return Some("EVENT_AGE");
            }
        }
        for pair in &self.skew {
            if timestamp(&pair.left)
                .zip(timestamp(&pair.right))
                .is_none_or(|(a, b)| a.abs_diff(b) > pair.max_ns as u64)
            {
                return Some("SOURCE_SKEW");
            }
        }
        None
    }
}
#[derive(Serialize, Deserialize, Clone)]
struct Variant {
    runs: Vec<u32>,
    groups: Map<String, Group>,
}
#[derive(Serialize, Deserialize, Clone)]
struct Slot {
    args: Vec<usize>,
    unit: String,
    rate: Option<(i64, i64)>,
    constant: Option<i64>,
    lookback: i64,
    value: V,
    history: VecDeque<V>,
    #[serde(default,skip_serializing_if="Option::is_none")]
    prefix: Option<Box<VecDeque<i128>>>,
    last_grid: Option<i64>,
    frozen: Option<(i64, Event)>,
}
#[derive(Serialize, Deserialize, Clone)]
struct Point {
    event: Event,
    v: V,
    area: i128,
    breaks: u64,
}
#[derive(Serialize, Deserialize, Default, Clone)]
struct Series {
    points: Map<i64, Point>,
    last: Option<Event>,
    blocked: Option<Fault>,
}
impl Series {
    fn insert(&mut self, s: &Source, e: Event, now: i64) -> Check<()> {
        let at = if s.axis == "event" {
            e.occurred_at_ns
        } else {
            now
        };
        let v = if e.occurred_at_ns > e.received_at_ns + s.skew_ns {
            Err(ClockSkew)
        } else if now - e.occurred_at_ns > s.late_ns {
            Err(Late)
        } else if let Some(f) = e.fault {
            Err(f)
        } else {
            Ok(decimal(e.value.as_deref().ok_or("event.value")?)?)
        };
        while self
            .points
            .keys()
            .nth(1)
            .is_some_and(|k| *k < now - s.retention_ns)
        {
            self.points.pop_first();
        }
        self.last = Some(e.clone());
        if self.points.len() >= s.capacity && !self.points.contains_key(&at) {
            self.blocked = Some(Capacity);
            return Ok(());
        }
        self.points.insert(
            at,
            Point {
                event: e,
                v,
                area: 0,
                breaks: 0,
            },
        );
        // Late corrections update the bounded suffix. Sealed grid samples stay immutable.
        let mut prev = self
            .points
            .range(..at)
            .next_back()
            .map(|(&k, p)| (k, p.area, p.breaks, p.v));
        for (&k, p) in self.points.range_mut(at..) {
            if let Some((t, sum, n, value)) = prev {
                p.area = sum
                    .checked_add((k - t) as i128 * i128::from(value.unwrap_or(0)))
                    .ok_or("integral overflow")?;
                p.breaks = n
                    .checked_add(u64::from(value.is_err() || k - t > s.max_age_ns))
                    .ok_or("coverage overflow")?;
            }
            prev = Some((k, p.area, p.breaks, p.v));
        }
        Ok(())
    }
    fn point(&self, s: &Source, t: i64, incl: bool) -> Result<(i64, &Point), Fault> {
        if let Some(f) = self.blocked {
            return Err(f);
        }
        let (&k, p) = self
            .points
            .range(..=t - i64::from(!incl))
            .next_back()
            .ok_or(if self.last.is_some() { Warmup } else { Missing })?;
        p.v?;
        if t - k > s.max_age_ns
            || s.axis == "available"
                && (t - p.event.occurred_at_ns > s.max_age_ns || p.event.occurred_at_ns > t)
        {
            return Err(Stale);
        }
        Ok((k, p))
    }
    fn read(&self, s: &Source, n: &Node, t: i64, start: i64) -> V {
        let u = if n.anchor == "start" { start } else { t } - n.lag_ns;
        if matches!(n.op.as_str(), "integral" | "twap") {
            let a = n.start_offset_ns.map_or(u - n.width_ns, |d| start + d);
            if a >= u {
                return Err(Domain);
            }
            let (ka, p) = self.point(s, a, true)?;
            let (kb, q) = self.point(s, u, false)?;
            if p.breaks != q.breaks {
                return Err(Gap);
            }
            let area = q.area - p.area + (u - kb) as i128 * i128::from(q.v?)
                - (a - ka) as i128 * i128::from(p.v?);
            return narrow(area / i128::from(if n.op == "twap" { u - a } else { NS }));
        }
        let (k, p) = self.point(s, u, n.bound == "le")?;
        if n.max_age_ns.is_some_and(|max| u - k > max) {
            return Err(Stale);
        }
        if n.exact && k != u {
            return Err(Gap);
        }
        p.v
    }
}
#[derive(Serialize, Deserialize, Default, Clone)]
struct Group {
    attempts: u32,
    last: Option<i64>,
}
#[derive(Serialize, Deserialize, Clone)]
pub struct Engine {
    plan: Plan,
    hash: String,
    slots: Vec<Slot>,
    index: Map<String, usize>,
    data: Map<String, Series>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    variants: Map<String, Variant>,
    groups: Map<String, Group>,
    runs: Vec<u32>,
    next: i64,
    watermark: i64,
    last_key: Option<(i64, String, u64, String)>,
    prefix: String,
}
pub fn catalog() -> Value {
    json!({"schema":VERSION,"state":"interval-state/1","modes":["replay","shadow"],"send":false,
 "public_series":{"book_sources":{"venues":["polymarket","binance-spot","binance-usdm"],"modes":["stream_only","snapshot_only","freshest"],"default":"stream_only","interval_ms":[250,60000],"timeout_ms":[100,10000],"scope":"Opt in per venue for snapshot-compatible quotes only. Trades never use snapshots. See docs/interval-series.md."},"modes":["SHADOW","PAPER"],"execution_authority":false,"max_references":32,
 "spot_routes":["primary","first_arrival"],"bindings":["binance-spot/SPOT/{symbol}/INDIVIDUAL_TRADE","binance-spot/SPOT/{symbol}/QUOTE_LOCAL/{field}","binance-usdm/PERP/{symbol}/TRADE","binance-usdm/PERP/{symbol}/MARK","binance-usdm/PERP/{symbol}/INDEX","binance-usdm/PERP/{symbol}/QUOTE/{field}","okx-spot/SPOT/{symbol}/TRADE","okx-spot/SPOT/{symbol}/QUOTE/{field}","okx-swap/PERP/{symbol}/QUOTE/{field}","bybit-spot/SPOT/{symbol}/TRADE","bybit-spot/SPOT/{symbol}/QUOTE/{field}","bybit-linear/PERP/{symbol}/QUOTE/{field}"],
 "quote_fields":["BID","ASK","MID","MICROPRICE"],"QUOTE_LOCAL":"axis=available, receipt clock only","example":"examples/interval/public-prices.json"},
 "freshness":["max_event_age_ns","skew","freshness_variants"],"buy_size":["shares","total_pusd"],"fixed_decimals":8,"time":"UTC ns","ops":{
 "source":["source_age","local_age","asof","twap","integral","resample"],"grid":["adaptive_ema","adaptive_mean","diff","rolling_mean","rolling_sum","rolling_median","hold"],
 "clock":["elapsed","remaining","progress","open"],"unary":["abs","sqrt","exp","ln","asinh","sigmoid","not","number","valid"],
 "aggregate":["median","weighted_mean","valid_source_count"],"binary":["basis","time_aligned_diff","add","sub","mul","div","min","max","floor","ceil","lt","le","gt","ge","eq","and","or"],
 "ternary":["clamp","if"],"literal":["const"]},
 "limits":{"nodes":1024,"window_points":10000,"history_ns":DAY},"guide":"docs/interval.md"})
}
fn median(mut v: Vec<i64>) -> V {
    if v.is_empty() {
        return Err(Fault::Missing);
    }
    let n = v.len();
    let (lower, middle, _) = v.select_nth_unstable(n / 2);
    if n % 2 == 1 {
        Ok(*middle)
    } else {
        narrow((*middle as i128 + *lower.iter().max().unwrap() as i128) / 2)
    }
}

fn units(op: &str, u: &[&str]) -> Option<String> {
    let a = u.first().copied().unwrap_or("");
    let b = u.get(1).copied().unwrap_or("");
    let num = a != "bool";
    let same = a == b && num;
    let unit = match op {
        "median" if num && u.iter().all(|v| *v == a) => a,
        "valid_source_count" if num && u.iter().all(|v| *v == a) => "1",
        "weighted_mean" if num && u.chunks_exact(2).all(|v| v[0] == a && v[1] == "1") => a,
        "valid" => "bool",
        "number" if a == "bool" => "1",
        "not" if a == "bool" => "bool",
        "and" | "or" if a == "bool" && b == a => "bool",
        "lt" | "le" | "gt" | "ge" | "eq" if same => "bool",
        "if" if a == "bool" && b == u[2] => b,
        "clamp" if same && a == u[2] => a,
        "basis" | "time_aligned_diff" | "add" | "sub" | "min" | "max" | "floor" | "ceil"
            if same =>
        {
            a
        }
        "mul" if num && b == "1" => a,
        "mul" if a == "1" && b != "bool" => b,
        "mul" if num && b != "bool" => return Some(format!("{a}*{b}")),
        "div" if same => "1",
        "div" if num && b == "1" => a,
        "sqrt" if a == "1" => "1",
        "sqrt" if a.split_once('*').is_some_and(|(x, y)| x == y) => a.split_once('*')?.0,
        "exp" | "sigmoid" | "ln" | "asinh" if a == "1" => "1",
        "adaptive_ema" | "adaptive_mean" if num && b == "1" => a,
        "abs" | "diff" | "rolling_mean" | "rolling_sum" | "rolling_median" | "hold" if num => a,
        "elapsed" | "remaining" => "s",
        "progress" => "1",
        "open" => "bool",
        _ => return None,
    };
    Some(unit.into())
}
impl Engine {
    pub fn input_digest(&self) -> &str {
        &self.prefix
    }
    pub fn eligible_for_timer(&self) -> bool {
        self.plan
            .sources
            .values()
            .all(|s| s.synthetic_delay_ns.is_none())
    }
    pub fn strict(&self) -> bool {
        self.plan.clock.visibility == "lt"
    }

    pub fn compile(plan: Plan) -> Check<Self> {
        let c = &plan.clock;
        if plan.schema != VERSION || plan.session.is_empty() {
            return Err("schema/session: expected myrmeon-interval/1".into());
        }
        if !(0..=i64::MAX - 3 * DAY).contains(&c.start_ns)
            || c.end_ns <= c.start_ns
            || c.end_ns - c.start_ns > DAY
            || !(1..=DAY).contains(&c.period_ns)
            || !(0..c.period_ns).contains(&c.phase_ns)
            || c.phase_ns >= c.end_ns - c.start_ns
            || !(0..=DAY).contains(&c.late_budget_ns)
            || !matches!(c.visibility.as_str(), "lt" | "le")
        {
            return Err("clock: invalid interval or visibility".into());
        }
        if plan.sources.is_empty()
            || plan.sources.len() > 64
            || plan.nodes.is_empty()
            || plan.nodes.len() > 1024
            || plan.actions.len() > 64
        {
            return Err("plan size".into());
        }
        let mut data = Map::new();
        for (name, s) in &plan.sources {
            if s.binding.is_empty()
                || name.is_empty()
                || s.unit.is_empty()
                || s.unit == "bool"
                || !matches!(s.role.as_str(), "read_only" | "target")
                || s.local_quote() && s.axis != "available"
                || !matches!(s.axis.as_str(), "event" | "available")
                || !(1..=1000000).contains(&s.capacity)
                || !(1..=DAY).contains(&s.retention_ns)
                || [
                    s.max_age_ns,
                    s.late_ns,
                    s.skew_ns,
                    s.synthetic_delay_ns.unwrap_or(0),
                ]
                .iter()
                .any(|d| !(0..=s.retention_ns).contains(d))
            {
                return Err(format!("sources.{name}: binding/units/time/capacity"));
            }
            data.insert(name.clone(), Series::default());
        }
        let mut index = Map::new();
        let mut slots: Vec<Slot> = vec![];
        for (i, n) in plan.nodes.iter().enumerate() {
            let path = format!("nodes[{i}]({})", n.id);
            if n.count > 10000
                || n.count > 0
                    && !matches!(
                        n.op.as_str(),
                        "median"
                            | "weighted_mean"
                            | "diff"
                            | "rolling_sum"
                            | "rolling_median"
                            | "adaptive_mean" | "adaptive_ema" | "rolling_mean"
                    )
            {
                return Err(format!("{path}.count"));
            }
            if !matches!(n.op.as_str(), "asof" | "resample")
                && (n.exact || n.max_age_ns.is_some() || !n.bound.is_empty())
            {
                return Err(format!("{path}.bound/max_age_ns/exact"));
            }
            if n.exact && n.bound != "le" {
                return Err(format!("{path}.exact requires le"));
            }
            if n.step_ns != 0 && n.op != "resample"
                || (!matches!(n.op.as_str(), "twap" | "integral")
                    && (n.width_ns != 0 || n.start_offset_ns.is_some()))
            {
                return Err(format!("{path}.step_ns/window"));
            }
            if n.id.is_empty() || index.contains_key(&n.id) {
                return Err(format!("{path}.id"));
            }
            let op = n.op.as_str();
            let arity = match op {
                "source_age" | "local_age" | "asof" | "twap" | "integral" | "resample"
                | "const" | "elapsed" | "remaining" | "progress" | "open" => 0,
                "abs" | "sqrt" | "exp" | "sigmoid" | "ln" | "asinh" | "not" | "number"
                | "valid" | "hold" | "diff" | "rolling_mean" | "rolling_sum" | "rolling_median" => {
                    1
                }
                "adaptive_mean" | "adaptive_ema" | "basis" | "time_aligned_diff" | "add" | "sub" | "mul" | "div" | "floor"
                | "ceil" | "min" | "max" | "lt" | "le" | "gt" | "ge" | "eq" | "and" | "or" => 2,
                "median" | "valid_source_count" if (1..=64).contains(&n.args.len()) => n.args.len(),
                "weighted_mean" if (2..=128).contains(&n.args.len()) && n.args.len() % 2 == 0 => {
                    n.args.len()
                }
                "if" | "clamp" => 3,
                _ => return Err(format!("{path}.op unsupported")),
            };
            if matches!(op, "median" | "weighted_mean")
                && n.count > arity / if op == "weighted_mean" { 2 } else { 1 }
            {
                return Err(format!("{path}.count exceeds inputs"));
            }
            if matches!(op, "median" | "weighted_mean" | "valid_source_count")
                && n.args
                    .iter()
                    .step_by(if op == "weighted_mean" { 2 } else { 1 })
                    .collect::<std::collections::BTreeSet<_>>()
                    .len()
                    != arity / if op == "weighted_mean" { 2 } else { 1 }
            {
                return Err(format!("{path}.args repeated input"));
            }
            if n.args.len() != arity
                || !(0..=DAY).contains(&n.lag_ns)
                || !(0..=DAY).contains(&n.width_ns)
                || !(-DAY..=DAY).contains(&n.start_offset_ns.unwrap_or(0))
            {
                return Err(format!("{path}.args/time"));
            }
            let args: Vec<usize> =
                n.args
                    .iter()
                    .map(|a| {
                        index.get(a).copied().ok_or_else(|| {
                            format!("{path}.args unbound, cycle or forward edge {a}")
                        })
                    })
                    .collect::<Check<_>>()?;
            if !matches!(
                op,
                "source_age" | "local_age" | "asof" | "resample" | "integral" | "twap"
            ) && (!n.input.is_empty() || !n.anchor.is_empty() || n.lag_ns != 0)
                || op != "const" && (!n.value.is_empty() || !n.unit.is_empty())
            {
                return Err(format!("{path}.input/time/value not applicable"));
            }
            let mut rate = None;
            let mut constant = None;
            let mut lookback = args.iter().map(|&j| slots[j].lookback).max().unwrap_or(0);
            let unit = match op {
                "const" => {
                    if n.unit.is_empty() || n.unit == "bool" {
                        return Err(format!("{path}.unit"));
                    }
                    constant = Some(decimal(&n.value).map_err(|e| format!("{path}.value {e}"))?);
                    n.unit.clone()
                }
                "source_age" | "local_age" => {
                    let src = plan
                        .sources
                        .get(&n.input)
                        .ok_or_else(|| format!("{path}.input"))?;
                    if n.lag_ns != 0
                        || !n.anchor.is_empty()
                        || (op == "source_age" && src.local_quote())
                    {
                        return Err(format!("{path}.input invalid age clock"));
                    }
                    "s".into()
                }
                "asof" | "resample" | "twap" | "integral" => {
                    let s = plan
                        .sources
                        .get(&n.input)
                        .ok_or_else(|| format!("{path}.input"))?;
                    if matches!(op, "asof" | "resample") && !matches!(n.bound.as_str(), "lt" | "le")
                    {
                        return Err(format!("{path}.bound"));
                    }
                    if matches!(op, "twap" | "integral")
                        && (s.axis != "event" || (n.width_ns > 0) == n.start_offset_ns.is_some())
                    {
                        return Err(format!("{path}.width_ns/start_offset_ns"));
                    }
                    if op == "resample" {
                        if !(1..=DAY).contains(&n.step_ns)
                            || !matches!(n.anchor.as_str(), "utc" | "session")
                        {
                            return Err(format!("{path}.step_ns/anchor"));
                        }
                        rate = Some((
                            n.step_ns,
                            (if n.anchor == "utc" { 0 } else { c.start_ns }) + n.lag_ns % n.step_ns,
                        ));
                    } else if !matches!(n.anchor.as_str(), "" | "now" | "start") {
                        return Err(format!("{path}.anchor"));
                    }
                    lookback = n.lag_ns
                        + n.width_ns
                        + s.late_ns
                        + if n.anchor == "start" {
                            c.end_ns - c.start_ns
                        } else {
                            n.start_offset_ns
                                .map_or(0, |a| (c.end_ns - c.start_ns - a).max(0))
                        };
                    if n.max_age_ns.is_some_and(|a| a < 0 || a > s.max_age_ns) {
                        return Err(format!("{path}.max_age_ns"));
                    }
                    if lookback > s.retention_ns {
                        return Err(format!(
                            "{path}.input insufficient retention_ns for {lookback}"
                        ));
                    }
                    if op == "integral" {
                        format!("{}*s", s.unit)
                    } else {
                        s.unit.clone()
                    }
                }
                _ => {
                    for &j in &args {
                        if slots[j].constant.is_none() {
                            if let Some(r) = slots[j].rate {
                                if rate.is_some_and(|v| v != r) {
                                    return Err(format!("{path}.args mixed grid"));
                                }
                                rate = Some(r)
                            }
                        }
                    }
                    if rate.is_some()
                        && args
                            .iter()
                            .any(|&j| slots[j].rate.is_none() && slots[j].constant.is_none())
                    {
                        return Err(format!("{path}.args use hold"));
                    }
                    if op == "hold" {
                        if rate.is_none() {
                            return Err(format!("{path}.args expected grid"));
                        }
                        rate = None
                    }
                    if matches!(
                        op,
                        "adaptive_ema" | "adaptive_mean" | "diff" | "rolling_mean" | "rolling_sum" | "rolling_median"
                    ) {
                        let (step, _) = rate.ok_or_else(|| format!("{path}.args requires grid"))?;
                        if !(1..=10000).contains(&n.count) {
                            return Err(format!("{path}.count"));
                        }
                        lookback = lookback
                            .checked_add(step * (n.count as i64 - i64::from(op != "diff")))
                            .ok_or_else(|| format!("{path}.count overflow"))?;
                        if lookback > DAY {
                            return Err(format!("{path}.count lookback exceeds day"));
                        }
                    }
                    if matches!(op, "floor" | "ceil")
                        && slots[args[1]].constant.is_some_and(|v| v <= 0)
                    {
                        return Err(format!("{path}.args[1] nonpositive step"));
                    }
                    units(
                        op,
                        &args
                            .iter()
                            .map(|&j| slots[j].unit.as_str())
                            .collect::<Vec<_>>(),
                    )
                    .ok_or_else(|| format!("{path}.args incompatible units"))?
                }
            };
            if unit.len() > 128 {
                return Err(format!("{path}.unit"));
            }
            index.insert(n.id.clone(), i);
            slots.push(Slot {
                args,
                unit,
                rate,
                constant,
                lookback,
                value: constant.ok_or(Warmup),
                history: VecDeque::new(),
                prefix: (op=="adaptive_mean").then(||Box::new(VecDeque::from([0]))),
                last_grid: None,
                frozen: None,
            })
        }
        // Bound prewarm work per grid and include nested windows and predecessor lag.
        for (i, n) in plan.nodes.iter().enumerate() {
            if n.op == "resample" {
                let rate = slots[i].rate;
                let mut needed = vec![0i64; slots.len()];
                for j in (0..slots.len()).rev() {
                    let mut delta = needed[j];
                    let node = &plan.nodes[j];
                    if slots[j].rate != rate {
                        continue;
                    }
                    if node.op == "diff" || node.op.starts_with("rolling_") {
                        delta += n.step_ns * (node.count as i64 - i64::from(node.op != "diff"));
                    }
                    for &a in &slots[j].args {
                        needed[a] = needed[a].max(delta)
                    }
                }
                let longest = needed[i] + slots[i].lookback + n.step_ns - 1;
                if longest > plan.sources[&n.input].retention_ns || c.period_ns / n.step_ns > 99999
                {
                    return Err(format!(
                        "nodes[{i}]({}).input inadequate grid retention or work budget",
                        n.id
                    ));
                }
            }
        }
        for name in &plan.outputs {
            if !index.contains_key(name) {
                return Err(format!("outputs.{name}"));
            }
        }
        let mut groups: Map<String, Group> = Map::new();
        for (i, a) in plan.actions.iter().enumerate() {
            if a.group.is_empty()
                || a.confirm == 0
                || a.attempts == 0
                || !(0..=DAY).contains(&a.cooldown_ns)
                || match (&a.shares, &a.total_pusd) {
                    (Some(q), None) => decimal(q)? <= 0,
                    (None, Some(cash)) => decimal(cash)? <= 0 || decimal(cash)? % 100 != 0,
                    _ => {
                        return Err(format!(
                            "actions[{i}]: supply exactly one of shares or total_pusd"
                        ))
                    }
                }
                || !plan
                    .sources
                    .get(&a.target)
                    .is_some_and(|s| s.role == "target")
                || !index
                    .get(&a.condition)
                    .is_some_and(|&j| slots[j].unit == "bool" && slots[j].rate.is_none())
                || !index.get(&a.limit).is_some_and(|&j| {
                    slots[j].unit == plan.sources[&a.target].unit && slots[j].rate.is_none()
                })
                || plan.actions[..i].iter().any(|b| {
                    b.group == a.group
                        && (b.attempts != a.attempts
                            || b.cooldown_ns != a.cooldown_ns
                            || b.target == a.target)
                })
            {
                return Err(format!(
                    "actions[{i}].target/condition/limit or group policy"
                ));
            }
            groups.insert(a.group.clone(), Group::default());
        }
        if !plan.first_match.is_empty()
            && (plan.first_match.len() != groups.len()
                || plan
                    .first_match
                    .iter()
                    .enumerate()
                    .any(|(i, g)| !groups.contains_key(g) || plan.first_match[..i].contains(g))
                || plan.actions.iter().any(|a| a.attempts != 1))
        {
            return Err("first_match needs each one-attempt group exactly once".into());
        }
        if plan.freshness_variants.len() > 16
            || plan
                .freshness_variants
                .keys()
                .any(|id| id.is_empty() || id.len() > 64 || id == "control")
        {
            return Err("freshness_variants: expected up to 16 named comparisons".into());
        }
        for f in plan
            .freshness
            .iter()
            .chain(plan.freshness_variants.values())
        {
            if f.max_event_age_ns.len() > plan.sources.len()
                || f.skew.len() > 32
                || f.max_event_age_ns
                    .iter()
                    .any(|(name, n)| !plan.sources.contains_key(name) || !(0..=DAY).contains(n))
                || f.skew.iter().any(|p| {
                    p.left == p.right
                        || !plan.sources.contains_key(&p.left)
                        || !plan.sources.contains_key(&p.right)
                        || !(0..=DAY).contains(&p.max_ns)
                })
            {
                return Err("freshness: invalid source, pair or nanosecond limit".into());
            }
        }
        let variants = plan
            .freshness_variants
            .keys()
            .map(|k| {
                (
                    k.clone(),
                    Variant {
                        groups: groups.clone(),
                        runs: vec![0; plan.actions.len()],
                    },
                )
            })
            .collect();
        Ok(Self {
            variants,
            next: c.start_ns + c.phase_ns,
            watermark: -1,
            hash: fingerprint(&plan),
            runs: vec![0; plan.actions.len()],
            plan,
            slots,
            index,
            data,
            groups,
            last_key: None,
            prefix: String::new(),
        })
    }
    pub fn describe(&self) -> Value {
        json!({"schema":VERSION,"plan_id":self.hash,"clock":self.plan.clock,"sources":self.plan.sources,"actions":self.plan.actions,
 "freshness":self.plan.freshness,"freshness_variants":self.plan.freshness_variants,"topology":self.slots.iter().zip(&self.plan.nodes).map(|(s,n)|json!({"id":n.id,"op":n.op,"unit":s.unit,"args":n.args,"period_ns":s.rate.map_or(self.plan.clock.period_ns,|r|r.0),"history_ns":s.lookback})).collect::<Vec<_>>(),"send":false})
    }
    pub fn checkpoint(&self) -> Value {
        let state = serde_json::to_string(self).unwrap();
        json!({"schema":"interval-state/1","digest":fingerprint(&state),"state":state})
    }
    pub fn resume(plan: Plan, cp: Value, prefix: &str) -> Check<Self> {
        if cp["schema"] != "interval-state/1" || cp["digest"] != fingerprint(&cp["state"]) {
            return Err("checkpoint version/digest".into());
        }
        let e: Self = serde_json::from_str(cp["state"].as_str().ok_or("checkpoint encoding")?)
            .map_err(|x| x.to_string())?;
        if e.slots.len()!=plan.nodes.len() || e.slots.iter().zip(&plan.nodes).any(|(s,n)|match &s.prefix {
            Some(p)=>n.op!="adaptive_mean" || p.is_empty() || p.len()>n.count,
            None=>n.op=="adaptive_mean"
        }) || Self::compile(plan.clone())?.hash != e.hash
            || e.variants.keys().ne(plan.freshness_variants.keys())
            || e.variants
                .values()
                .any(|v| v.runs.len() != plan.actions.len() || v.groups.keys().ne(e.groups.keys()))
            || fingerprint(&e.plan) != e.hash
            || prefix != e.prefix
        {
            return Err("plan/input fingerprint mismatch".into());
        }
        Ok(e)
    }
    /// Retire an expired, superseded window, preserving the decision cursor.
    pub fn release_expired_history(&mut self,now:i64)->Check<()> {
        if now<self.plan.clock.end_ns{return Err("active window".into());}
        self.next=self.plan.clock.end_ns;
        for series in self.data.values_mut(){*series=Series::default();}
        Ok(())
    }
    /// Copy only the bounded observations for identical read-only sources.
    /// A newly installed window never inherits its predecessor's target,
    /// decisions, confirmations, or attempt counter.
    pub fn warm_from_prior_window(&mut self,prior:&Self)->Check<()> {
        if !self.prefix.is_empty() || self.watermark!=-1 || self.plan.clock.start_ns<prior.plan.clock.end_ns{
            return Err("invalid reference handoff".into());
        }
        for (key,source) in &self.plan.sources{
            if source.role!="read_only" { continue }
            let old=prior.plan.sources.get(key).ok_or("missing prior reference")?;
            if fingerprint(source)!=fingerprint(old){return Err("reference binding changed".into());}
            self.data.insert(key.clone(),prior.data[key].clone());
            self.prefix=fingerprint(&(&self.prefix,key,&prior.prefix));
        }
        Ok(())
    }
    pub fn next_ns(&self) -> Option<i64> {
        (self.next < self.plan.clock.end_ns).then_some(self.next)
    }
    pub fn push(&mut self, e: Event, compact: bool, emit: impl FnMut(Value)) -> Check<()> {
        let src = self.plan.sources.get(&e.source).ok_or("event.source")?;
        let at = e
            .available_at_ns
            .or_else(|| e.received_at_ns.checked_add(src.synthetic_delay_ns?))
            .ok_or("event.available_at_ns")?;
        if self.next_ns_unchecked(at) {
            self.advance(
                at - i64::from(self.plan.clock.visibility == "le"),
                None,
                compact,
                emit,
            )?
        }
        self.ingest(e)
    }
    pub fn ingest(&mut self, e: Event) -> Check<()> {
        let s = self.plan.sources.get(&e.source).ok_or("event.source")?;
        let (e, at) = normalize_event(e, s)?;
        let unsealed = self.next_ns_unchecked(at);
        let series = self.data.get_mut(&e.source).unwrap();
        if series.last.as_ref() == Some(&e) {
            return Ok(());
        }
        if at <= self.watermark
            || unsealed
            || self
                .last_key
                .as_ref()
                .is_some_and(|k| (at, &e.source, e.seq, &e.id) < (k.0, &k.1, k.2, &k.3))
            || series
                .last
                .as_ref()
                .is_some_and(|p| p.seq >= e.seq || p.id == e.id)
        {
            return Err("nonmonotone event, identity conflict or unsealed earlier clock".into());
        }
        series.insert(s, e.clone(), at)?;
        self.prefix = fingerprint(&(&self.prefix, &e));
        self.last_key = Some((at, e.source, e.seq, e.id));
        Ok(())
    }
    fn next_ns_unchecked(&self, at: i64) -> bool {
        self.next < self.plan.clock.end_ns
            && (at > self.next || at == self.next && self.plan.clock.visibility == "lt")
    }

    fn eval(&self, i: usize, t: i64) -> V {
        let n = &self.plan.nodes[i];
        let s = &self.slots[i];
        let c = &self.plan.clock;
        let arg = |j: usize| self.slots[s.args[j]].value;
        let boolean = |b: bool| i64::from(b) * S as i64;
        let op = n.op.as_str();
        match op {
            "valid_source_count" => {
                return narrow(
                    s.args
                        .iter()
                        .filter(|&&j| self.slots[j].value.is_ok())
                        .count() as i128
                        * S,
                )
            }
            "median" | "weighted_mean" => {
                let stride = if op == "median" { 1 } else { 2 };
                let mut prices = Vec::new();
                let (mut sum, mut weight, mut valid) = (0i128, 0i128, 0usize);
                let mut missing = Warmup;
                for j in (0..s.args.len()).step_by(stride) {
                    let w = if stride == 2 { arg(j + 1)? } else { 1 };
                    if w <= 0 {
                        return Err(Domain);
                    }
                    let price = match arg(j) {
                        Ok(p) => p,
                        Err(reason) => {
                            missing = reason;
                            continue;
                        }
                    };
                    valid += 1;
                    if stride == 1 {
                        prices.push(price)
                    } else {
                        sum = sum.checked_add(price as i128 * w as i128).ok_or(Overflow)?;
                        weight += w as i128;
                    }
                }
                if valid
                    < (if n.count == 0 {
                        s.args.len() / stride
                    } else {
                        n.count
                    })
                {
                    return Err(missing);
                }
                return if stride == 1 {
                    median(prices)
                } else {
                    narrow(sum / weight)
                };
            }
            "source_age" | "local_age" => {
                let (_, p) = self.data[&n.input].point(&self.plan.sources[&n.input], t, true)?;
                let at = if op == "local_age" {
                    p.event.received_at_ns
                } else {
                    p.event.occurred_at_ns
                };
                if at > t {
                    return Err(ClockSkew);
                }
                return narrow((t - at) as i128 * S / 1_000_000_000);
            }
            "const" => return s.constant.ok_or(Domain),
            "asof" | "twap" | "integral" | "resample" => {
                return self.data[&n.input].read(&self.plan.sources[&n.input], n, t, c.start_ns)
            }
            "elapsed" => return narrow((t - c.start_ns) as i128 * S / NS as i128),
            "remaining" => return narrow((c.end_ns - t) as i128 * S / NS as i128),
            "progress" => {
                return narrow((t - c.start_ns) as i128 * S / i128::from(c.end_ns - c.start_ns))
            }
            "open" => return Ok(boolean(t >= c.start_ns && t < c.end_ns)),
            "valid" => return Ok(boolean(arg(0).is_ok())),
            "if" => return arg(if arg(0)? != 0 { 1 } else { 2 }),
            _ => (),
        }
        let a = arg(0)?;
        let x = a as f64 / S as f64;
        match op {
            "hold" | "number" => return Ok(a),
            "not" => return Ok(boolean(a == 0)),
            "abs" => return a.checked_abs().ok_or(Overflow),
            "sqrt" => return if a < 0 { Err(Domain) } else { math(x.sqrt()) },
            "ln" => return if a <= 0 { Err(Domain) } else { math(x.ln()) },
            "exp" => return math(x.exp()),
            "asinh" => return math(x.asinh()),
            "sigmoid" => {
                return math(if x >= 0. {
                    1. / (1. + (-x).exp())
                } else {
                    x.exp() / (1. + x.exp())
                })
            }
            "diff" => {
                return if s.history.len() < n.count {
                    Err(Warmup)
                } else {
                    a.checked_sub(s.history[0]?).ok_or(Overflow)
                }
            }
            "adaptive_mean" | "adaptive_ema" => {
                let raw = i128::from(arg(1)?);
                if raw < S || raw % S != 0 || raw > S * n.count as i128 {
                    return Err(Domain);
                }
                let period = (raw / S) as usize;
                if op == "adaptive_ema" {
                    // Seed on the first complete pair after startup or a discontinuity.
                    return narrow(super::economic::ema_step(s.value.ok().map(i128::from), i128::from(a), raw, n.count as i64).ok_or(Overflow)?);
                }
                let sums=s.prefix.as_ref().ok_or(Capacity)?;
                if sums.len()<period {return Err(Warmup)}
                let prior=sums.back().ok_or(Warmup)?.checked_sub(sums[sums.len()-period]).ok_or(Overflow)?;
                return narrow(prior.checked_add(i128::from(a)).ok_or(Overflow)? / period as i128);
            }
            "rolling_sum" | "rolling_median" | "rolling_mean" => {
                if s.history.len() + 1 < n.count {
                    return Err(Warmup);
                }
                if op == "rolling_median" {
                    let mut v = s.history.iter().copied().collect::<Result<Vec<_>, _>>()?;
                    v.push(a);
                    return median(v);
                }
                let sum = s
                    .history
                    .iter()
                    .try_fold(a as i128, |x, v| Ok::<_, Fault>(x + i128::from((*v)?)))?;
                return narrow(if op == "rolling_mean" {
                    sum / n.count as i128
                } else {
                    sum
                });
            }
            _ => (),
        }
        let b = arg(1)?;
        match op {
            "add" => a.checked_add(b).ok_or(Overflow),
            "basis" | "time_aligned_diff" | "sub" => a.checked_sub(b).ok_or(Overflow),
            "mul" => narrow(a as i128 * b as i128 / S),
            "div" if b != 0 => narrow(a as i128 * S / b as i128),
            "min" => Ok(a.min(b)),
            "max" => Ok(a.max(b)),
            "floor" | "ceil" if b > 0 => {
                let r = a.rem_euclid(b);
                narrow(a as i128 - r as i128 + if op == "ceil" && r != 0 { b as i128 } else { 0 })
            }
            "clamp" => {
                let hi = arg(2)?;
                if b > hi {
                    Err(Domain)
                } else {
                    Ok(a.clamp(b, hi))
                }
            }
            "and" => Ok(boolean(a != 0 && b != 0)),
            "or" => Ok(boolean(a != 0 || b != 0)),
            "lt" => Ok(boolean(a < b)),
            "le" => Ok(boolean(a <= b)),
            "gt" => Ok(boolean(a > b)),
            "ge" => Ok(boolean(a >= b)),
            "eq" => Ok(boolean(a == b)),
            _ => Err(Domain),
        }
    }
    fn step(&mut self, i: usize, t: i64) {
        let n = &self.plan.nodes[i];
        let value = self.eval(i, t);
        if n.op=="adaptive_mean" {
            let point=self.slots[self.slots[i].args[0]].value;
            let sums=self.slots[i].prefix.as_mut().expect("compiled adaptive window");
            // Prefix differences make resizing constant time. Never bridge a gap.
            if let Some(next)=point.ok().and_then(|v| sums.back()?.checked_add(i128::from(v))) {
                if sums.len()>=n.count {sums.pop_front();}
                sums.push_back(next);
            }else{
                sums.clear();
                sums.push_back(0);
            }
        }
        if matches!(
            n.op.as_str(),
            "diff" | "rolling_mean" | "rolling_sum" | "rolling_median"
        ) {
            let v = self.slots[self.slots[i].args[0]].value;
            let h = &mut self.slots[i].history;
            h.push_back(v);
            if h.len() > n.count - usize::from(n.op != "diff") {
                h.pop_front();
            }
        }
        if n.op == "resample" {
            self.slots[i].frozen = self.data[&n.input]
                .points
                .range(..=t - n.lag_ns - i64::from(n.bound == "lt"))
                .next_back()
                .map(|(&k, p)| (k, p.event.clone()));
        }
        self.slots[i].value = value;
        if self.slots[i].rate.is_some() {
            self.slots[i].last_grid = Some(t)
        }
    }
    /// Resolve one tick across two exclusive one-attempt plans. No candidate
    /// leaves this method before both sides have advanced their features.
    pub fn advance_exclusive_pair(
        pair: &mut [Self],
        online_now: Option<i64>,
        books_ready: bool,
    ) -> Check<[Value; 2]> {
        let [left, right] = pair else {
            return Err("expected an outcome pair".into());
        };
        let t = left.next_ns().ok_or("pair ended")?;
        if right.next_ns() != Some(t)
            || left.plan.session != right.plan.session
            || [&*left, &*right].iter().any(|e| {
                e.plan.actions.len() != 1
                    || e.plan.actions[0].attempts != 1
                    || !e.variants.is_empty()
            })
        {
            return Err("unaligned or non-exclusive outcome pair".into());
        }
        // A missing direction is not a negative vote. Keep both clocks moving,
        // but do not confirm or spend the shared attempt on one-sided evidence.
        let books_ready = books_ready && [&*left,&*right].iter().all(|e| {
            let target=&e.plan.actions[0].target;
            let series=&e.data[target];
            !series.last.as_ref().is_some_and(|last|last.fault.is_some())
                && series.point(&e.plan.sources[target],t,true)
                    .is_ok_and(|(_,p)|p.v.is_ok_and(|v|v>0))
        });
        let used = [&*left, &*right]
            .iter()
            .any(|e| e.groups.values().any(|g| g.attempts != 0));
        let mut ticks = [Value::Null, Value::Null];
        for (e, tick) in [&mut *left, &mut *right].into_iter().zip(&mut ticks) {
            e.advance_with_gate(t, online_now, false, !used && books_ready, |v| *tick = v)?;
            if tick["actions"][0]["reason"] == "ROLLOVER_BLOCKED" {
                tick["actions"][0]["reason"] = json!(if used {
                    "ALREADY_ATTEMPTED"
                } else {
                    "PAIR_BOOK_NOT_READY"
                });
            }
        }
        if ticks
            .iter()
            .all(|row| row["actions"][0]["intent_id"].is_string())
        {
            // Both were unused before this tick. Keep confirmation counters,
            // but a conflict spent neither a cooldown nor a window attempt.
            for (e, row) in [left, right].into_iter().zip(&mut ticks) {
                *e.groups
                    .get_mut(&e.plan.actions[0].group)
                    .ok_or("missing pair group")? = Group::default();
                row["actions"][0]["intent_id"] = Value::Null;
                row["actions"][0]["reason"] = json!("DIRECTION_CONFLICT");
            }
        }
        Ok(ticks)
    }
    pub fn advance(
        &mut self,
        through: i64,
        online_now: Option<i64>,
        compact: bool,
        emit: impl FnMut(Value),
    ) -> Check<()> {
        self.advance_with_gate(through, online_now, compact, true, emit)
    }
    /// Advance all features while optionally suppressing attempts (e.g. pending first leg).
    pub fn advance_with_gate(
        &mut self,
        through: i64,
        online_now: Option<i64>,
        compact: bool,
        admit: bool,
        emit: impl FnMut(Value),
    ) -> Check<()> {
        self.advance_measured(through, online_now, compact, admit, false, emit)
    }
    fn advance_measured(
        &mut self,
        through: i64,
        online_now: Option<i64>,
        compact: bool,
        admit: bool,
        measure: bool,
        mut emit: impl FnMut(Value),
    ) -> Check<()> {
        if through < 0
            || through < self.watermark
            || self.last_key.as_ref().is_some_and(|k| k.0 > through)
            || online_now.is_some_and(|v| v < through)
        {
            return Err("invalid time advance".into());
        }
        while self.next_ns().is_some_and(|t| t <= through) {
            let t = self.next;
            // Wall observations remain outside state, plan identity and replay.
            let timing = measure.then(|| {
                (
                    std::time::Instant::now(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .ok()
                        .map(|d| d.as_nanos() as i64),
                )
            });
            let missed = online_now.is_some_and(|now| now - t > self.plan.clock.late_budget_ns);
            let mut rates = Map::new();
            for (i, s) in self.slots.iter().enumerate() {
                if let Some(rate) = s.rate {
                    rates.entry(rate).or_insert_with(Vec::new).push(i)
                }
            }
            for ((step, phase), ids) in rates {
                let end = t - (t - phase).rem_euclid(step);
                let mut grid = self.slots[ids[0]].last_grid.map_or_else(
                    || {
                        let count = ids
                            .iter()
                            .map(|&i| self.plan.nodes[i].count as i64)
                            .sum::<i64>()
                            .min(DAY / step);
                        end - step * count
                    },
                    |v| v + step,
                );
                if (end - grid) / step > 100000 {
                    return Err("grid work capacity".into());
                }
                while grid <= end {
                    for &i in &ids {
                        self.step(i, grid)
                    }
                    grid += step
                }
            }
            for i in 0..self.slots.len() {
                if self.slots[i].rate.is_none() {
                    self.step(i, t)
                }
            }
            let get = |id: &str| self.slots[self.index[id]].value;
            let calc_ns = timing.map(|(instant, _)| instant.elapsed().as_nanos() as i64);
            let baseline = self
                .plan
                .freshness
                .as_ref()
                .and_then(|f| f.check(&self.plan, &self.data, t));
            let mut comparisons = Map::new();
            let mut main = vec![];
            for (key, runs, groups, extra) in
                std::iter::once((None, &mut self.runs, &mut self.groups, None)).chain(
                    self.variants.iter_mut().map(|(k, v)| {
                        (
                            Some(k),
                            &mut v.runs,
                            &mut v.groups,
                            Some(&self.plan.freshness_variants[k]),
                        )
                    }),
                )
            {
                let filter =
                    baseline.or_else(|| extra.and_then(|f| f.check(&self.plan, &self.data, t)));
                let mut candidates = vec![];
                let mut counts: Map<&str, u32> = Map::new();
                for (i, a) in self.plan.actions.iter().enumerate() {
                    let pre = runs[i];
                    let cond = get(&a.condition);
                    let limit = get(&a.limit);
                    let src = &self.plan.sources[&a.target];
                    let book = self.data[&a.target]
                        .point(src, t, true)
                        .and_then(|(_, p)| p.v);
                    let reason = match (cond, limit, book) {
                        _ if missed => "MISSED",
                        _ if !admit => "ROLLOVER_BLOCKED",
                        (Err(_), _, _) | (_, Err(_), _) | (_, _, Err(_)) => "INVALID",
                        _ if filter.is_some() => filter.unwrap(),
                        (Ok(0), _, _) => "FALSE",
                        (_, Ok(x), Ok(y)) if x <= 0 || y <= 0 => "PRICE",
                        _ => "",
                    };
                    runs[i] = if reason.is_empty() {
                        pre.saturating_add(1)
                    } else {
                        0
                    };
                    let why = if reason.is_empty() && runs[i] < a.confirm {
                        "CONFIRMING"
                    } else {
                        reason
                    };
                    if why.is_empty() {
                        *counts.entry(&a.group).or_default() += 1
                    }
                    candidates.push((pre, cond, limit, book, why))
                }
                // Choose only after all directions have advanced their own confirmation counters.
                let ordered = !self.plan.first_match.is_empty();
                let used = ordered && groups.values().any(|g| g.attempts > 0);
                let mut direction = None;
                let mut conflict = false;
                if ordered && !used {
                    for (i, _) in candidates
                        .iter()
                        .enumerate()
                        .filter(|(_, r)| r.4.is_empty())
                    {
                        let target = &self.plan.actions[i].target;
                        conflict |= direction.replace(target).is_some_and(|d| d != target);
                    }
                }
                let chosen = self
                    .plan
                    .first_match
                    .iter()
                    .find(|g| counts.get(g.as_str()) == Some(&1));
                let mut decisions = vec![];
                for (i, (before, cond, limit, book, mut why)) in candidates.into_iter().enumerate()
                {
                    let a = &self.plan.actions[i];
                    let g = groups.get_mut(&a.group).unwrap();
                    let mut intent = None;
                    if why.is_empty() {
                        why = if used {
                            "ATTEMPTS"
                        } else if conflict || counts[a.group.as_str()] > 1 {
                            "CONFLICT"
                        } else if ordered && chosen != Some(&a.group) {
                            "LOWER_PRIORITY"
                        } else if g.attempts >= a.attempts {
                            "ATTEMPTS"
                        } else if g.last.is_some_and(|v| t - v < a.cooldown_ns) {
                            "COOLDOWN"
                        } else {
                            g.last = Some(t);
                            g.attempts += 1;
                            intent = Some(fingerprint(&(
                                &self.hash,
                                &self.plan.session,
                                &a.target,
                                &a.group,
                                "BUY",
                                t,
                                g.attempts,
                            )));
                            if let Some(key) = key {
                                intent = Some(fingerprint(&(key, intent.as_ref().unwrap())));
                            }
                            "SHADOW_ONLY"
                        }
                    }
                    if !compact || intent.is_some() {
                        let mut decision = json!({"rule":a.group,"target":a.target,"side":"BUY","before":before,"after":runs[i],"condition":render(cond),"ask":render(book),"limit":render(limit),"reason":why,"intent_id":intent});
                        if intent.is_some() {
                            if let Some((start, Some(wall))) = timing {
                                decision["order_intent_ns"] =
                                    json!(wall + start.elapsed().as_nanos() as i64);
                            }
                        }
                        if let Some(shares) = &a.shares {
                            decision["shares"] = json!(shares);
                        } else {
                            decision["total_pusd"] = json!(a.total_pusd);
                        }
                        decisions.push(decision);
                    }
                }
                if let Some(key) = key {
                    comparisons.insert(key, decisions);
                } else {
                    main = decisions
                }
            }
            let decisions = main;
            if !compact
                || !decisions.is_empty()
                || comparisons.values().any(|v| !v.is_empty())
                || missed
            {
                let outputs: Map<_, _> = self
                    .plan
                    .outputs
                    .iter()
                    .map(|name| (name, render(get(name))))
                    .collect();
                let sources: Map<_, _> = self
                    .data
                    .iter()
                    .map(|(id, s)| {
                        let src = &self.plan.sources[id];
                        (id, {
                            let mut v = match s.point(src, t, true) {
                                Ok((at, p)) => json!({"age_ns":t-at,"point":p.event}),
                                Err(e) => json!({"error":e,"latest":s.last}),
                            };
                            if src.local_quote() {
                                for key in ["point", "latest"] {
                                    if v[key].is_object() {
                                        v[key]["occurred_at_ns"] = Value::Null;
                                    }
                                }
                            }
                            v
                        })
                    })
                    .collect();
                let observations:Map<_,_>=self.plan.nodes.iter().enumerate().filter(|(_,n)|matches!(n.op.as_str(),"asof"|"resample")).map(|(i,n)|{
 let u=if n.anchor=="start"{self.plan.clock.start_ns}else{self.slots[i].last_grid.unwrap_or(t)}-n.lag_ns;
 let src=&self.plan.sources[&n.input];let series=&self.data[&n.input];
 let candidate=if n.op=="resample"{self.slots[i].frozen.as_ref().map(|(k,e)|(k,e))}else{series.points.range(..=u-i64::from(n.bound=="lt")).next_back().map(|(k,p)|(k,&p.event))};
 let v=candidate.map(|(k,p)|json!({"id":p.id,"seq":p.seq,"at_ns":k,"age_ns":u-k,"expires_ns":k.saturating_add(n.max_age_ns.unwrap_or(src.max_age_ns)),"occurred_at_ns":(!self.plan.sources[&n.input].local_quote()).then_some(p.occurred_at_ns),"received_at_ns":p.received_at_ns,"available_at_ns":p.available_at_ns}));
 (&n.id,json!({"source":n.input,"query_ns":u,"point":v,"value":render(self.slots[i].value)}))
 }).collect();
                let mut row = json!({"observations":observations,"t":t,"plan_id":self.hash,"prefix":self.prefix,"sources":sources,"outputs":outputs,"actions":decisions,"missed":missed});
                if let Some((instant, Some(wall))) = timing {
                    row["timing"] = json!({"decision_ns":t,"calculation_started_ns":wall,"calculation_finished_ns":wall+calc_ns.unwrap(),"strategy_calculation_latency_ns":calc_ns,"decision_processing_ns":instant.elapsed().as_nanos() as i64});
                }
                if !comparisons.is_empty() {
                    row["comparisons"] = json!(comparisons);
                }
                emit(row);
            }
            self.next += self.plan.clock.period_ns;
        }
        self.watermark = through - i64::from(self.plan.clock.visibility == "lt");
        Ok(())
    }
}

fn normalize_event(mut event: Event, source: &Source) -> Check<(Event, i64)> {
    if !(0..=i64::MAX - 2 * DAY).contains(&event.received_at_ns)
        || event.occurred_at_ns < 0
        || event.id.is_empty()
    {
        return Err("event times/id".into());
    }
    let at = match (event.available_at_ns, source.synthetic_delay_ns) {
        (None, Some(delay)) => event.received_at_ns + delay,
        (Some(at), None) if at >= event.received_at_ns => at,
        _ => return Err("available_at_ns missing, before receipt or double delay".into()),
    };
    event.available_at_ns = Some(at);
    Ok((event, at))
}

pub mod portfolio;
pub mod quote;
pub mod rollover;
pub mod series;
