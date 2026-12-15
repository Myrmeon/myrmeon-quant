//! Optional observation-only experiments. No feedback into the decision graph.
use super::{series::Contract, Driver, Result};
use myrmeon_core::strategy::interval::series::ShadowExecution as Config;
use myrmeon_core::{event::Level, market::QualityStatus, strategy::interval::series::Order, Qty};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

pub(super) fn annotate(row: &mut Value) {
    let Some(t) = row["t"].as_i64() else { return };
    let decision = &mut row["decision"];
    if !decision["timing"].is_object() {
        return;
    }
    let mut sources = BTreeMap::new();
    let mut skew = Vec::new();
    let mut times = Vec::new();
    for (alias, s) in decision["sources"].as_object().into_iter().flatten() {
        let point = if s["point"].is_object() {
            &s["point"]
        } else {
            &s["latest"]
        };
        if point["fault"] == "GAP" {
            continue;
        }
        if point["occurred_at_ns"].is_null() {
            if let (Some(r), Some(a)) = (
                point["received_at_ns"].as_i64(),
                point["available_at_ns"].as_i64(),
            ) {
                if a <= t {
                    sources.insert(alias,json!({"event_ns":null,"received_ns":r,"available_ns":a,"feed_latency_ns":null,"event_age_ns":null,"local_age_ns":t-r,"engine_processing_latency_ns":a-r,"error":s["error"]}));
                }
            }
            continue;
        }
        let (Some(e), Some(r), Some(a)) = (
            point["occurred_at_ns"].as_i64(),
            point["received_at_ns"].as_i64(),
            point["available_at_ns"].as_i64(),
        ) else {
            continue;
        };
        if a > t {
            continue;
        }
        for (other, stamp) in &times {
            skew.push(
                json!({"left":other,"right":alias,"cross_source_time_skew_ns":e.abs_diff(*stamp)}),
            );
        }
        times.push((alias, e));
        sources.insert(alias,json!({"event_ns":e,"received_ns":r,"available_ns":a,"feed_latency_ns":r-e,
            "event_age_ns":t-e,"local_age_ns":t-r,"engine_processing_latency_ns":a-r,"error":s["error"]}));
    }
    decision["timing"]["sources"] = json!(sources);
    decision["timing"]["pairs"] = json!(skew);
}

struct Cut {
    exchange: i64,
    recv: i64,
    available: i64,
    asks: Vec<Level>,
}
struct Trial {
    variant: String,
    order: Order,
    start: i64,
    binding: String,
    origin: i64,
    due: i64,
    max_age: i64,
    local: Option<Arc<Cut>>,
    historical: Option<Arc<Cut>>,
    crossed: bool,
    broken: bool,
    sampled: bool,
    last_exchange: Option<i64>,
    reported: bool,
}
pub(super) struct Study {
    cfg: Config,
    trials: Vec<Trial>,
}
impl Study {
    pub(super) fn open(spec: &Value, driver: &Driver) -> Result<Option<Self>> {
        let Some(v) = spec.get("shadow_execution") else {
            return Ok(None);
        };
        if spec["mode"] != "SHADOW" {
            return Err("shadow_execution requires SHADOW".into());
        }
        let cfg: Config = serde_json::from_value(v.clone())?;
        let a = &cfg.arrival_delays_ms;
        let b = &cfg.slippage_ticks;
        if a.is_empty()
            || b.is_empty()
            || a.len() > 32
            || b.len() > 16
            || a.len() * b.len() > 128
            || a.iter().any(|n| !(0..=60000).contains(n))
            || b.iter().any(|n| *n > 10000)
            || a.iter().collect::<BTreeSet<_>>().len() != a.len()
            || b.iter().collect::<BTreeSet<_>>().len() != b.len()
            || cfg
                .exchange_review_ms
                .is_some_and(|n| !(1..=60000).contains(&n))
        {
            return Err("invalid or oversized shadow execution matrix".into());
        }
        if let Some(v) = &cfg.size_shares {
            let s = v
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| v.to_string());
            let size = Qty::parse(&s)?;
            if !size.is_positive()
                || driver
                    .calendar
                    .template
                    .actions
                    .iter()
                    .any(|r| r.shares.as_deref().and_then(|q| Qty::parse(q).ok()) != Some(size))
            {
                return Err("size_shares must match the plan exactly".into());
            }
        }
        Ok(Some(Self {
            cfg,
            trials: vec![],
        }))
    }
    pub(super) fn schedule(&mut self, row: &Value, c: &Contract, driver: &Driver) -> Result<()> {
        let decision = &row["decision"];
        let variants = std::iter::once(("control", &decision["actions"])).chain(
            decision["comparisons"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(k, v)| (k.as_str(), v)),
        );
        for (name, actions) in variants {
            for a in actions.as_array().into_iter().flatten() {
                let Some(id) = a["intent_id"].as_str() else {
                    continue;
                };
                let origin = a["order_intent_ns"].as_i64().ok_or("missing intent time")?;
                let target = a["target"].as_str().ok_or("target")?;
                let binding = &c.market.bindings[&driver.calendar.outcomes[target]];
                let order = Order {
                    id: id.into(),
                    instrument: binding.split('/').nth(2).ok_or("instrument")?.into(),
                    shares: a["shares"].as_str().map(String::from),
                    total: a["total_pusd"].as_str().map(String::from),
                    limit: a["limit"].as_str().ok_or("limit")?.into(),
                    tick: c.tick.clone(),
                    minimum: c.minimum.clone(),
                    fee_bps: c.bps,
                    tif: if self.cfg.allow_partial_fill {
                        "FAK"
                    } else {
                        "FOK"
                    }
                    .into(),
                };
                let first = self.trials.len();
                for delay in &self.cfg.arrival_delays_ms {
                    if self.trials.len() >= 1024 {
                        return Err("shadow matrix capacity".into());
                    }
                    self.trials.push(Trial {
                        variant: name.into(),
                        order: order.clone(),
                        start: c.market.start_ns,
                        binding: binding.clone(),
                        origin,
                        due: origin + delay * 1_000_000,
                        max_age: driver.calendar.template.sources[target].max_age_ns,
                        local: None,
                        historical: None,
                        crossed: false,
                        broken: false,
                        sampled: driver.snapshots.contains_key(binding),
                        last_exchange: None,
                        reported: false,
                    });
                }
                let point = &decision["sources"][target]["point"];
                if let Some(stream) = driver
                    .selected(binding)
                    .filter(|s| point["seq"].as_u64() == Some(s.ordinal))
                {
                    // Use the same last committed observation as the decision.
                    let at = decision["sources"][target]["point"]["available_at_ns"]
                        .as_i64()
                        .ok_or("unverified decision")?;
                    self.observe_from(first, binding, stream, at);
                } else {
                    for r in &mut self.trials[first..] {
                        r.broken = true
                    }
                }
            }
        }
        Ok(())
    }
    pub(super) fn observe(&mut self, key: &str, stream: &super::Stream, at: i64) {
        self.observe_from(0, key, stream, at)
    }
    fn observe_from(&mut self, first: usize, key: &str, stream: &super::Stream, at: i64) {
        if self.trials.is_empty() {
            return;
        }
        let Some(e) = &stream.last else { return };
        let grace = self.cfg.exchange_review_ms.unwrap_or(0) * 1_000_000;
        let mut snapshot = None;
        for trial in self
            .trials
            .iter_mut()
            .skip(first)
            .filter(|r| r.binding == key && !r.broken && at < r.due + grace)
        {
            let Some(exchange) = e.occurred_at_ns else {
                trial.broken = true;
                continue;
            };
            let Some(asks) = stream.view.asks(e) else {
                trial.broken = true;
                continue;
            };
            if e.continuity.status != QualityStatus::Complete
                || trial.last_exchange.is_some_and(|x| exchange < x)
            {
                trial.broken = true;
                continue;
            }
            trial.last_exchange = Some(exchange);
            if exchange >= trial.due {
                trial.crossed = true;
                continue;
            }
            let cut = snapshot.get_or_insert_with(|| {
                Arc::new(Cut {
                    exchange,
                    recv: e.received_at_ns,
                    available: at,
                    asks: asks.to_vec(),
                })
            });
            if at < trial.due && !trial.reported {
                trial.local = Some(cut.clone())
            }
            if grace > 0 {
                trial.historical = Some(cut.clone())
            }
        }
    }
    // A REST image proves a local observation only. It cannot fill sequence gaps.
    pub(super) fn sampled(&mut self, key: &str) {
        for trial in self.trials.iter_mut().filter(|t| t.binding == key) {
            trial.sampled = true;
        }
    }
    pub(super) fn disconnect(&mut self, start: i64) {
        for r in &mut self.trials {
            if r.start == start {
                r.broken = true
            }
        }
    }
    pub(super) fn deadline(&self) -> Option<i64> {
        self.trials
            .iter()
            .map(|r| {
                if r.reported {
                    r.due + self.cfg.exchange_review_ms.unwrap_or(0) * 1_000_000
                } else {
                    r.due
                }
            })
            .min()
    }
    pub(super) fn advance(
        &mut self,
        now: i64,
        known: &BTreeMap<i64, Contract>,
        end: bool,
        mut emit: impl FnMut(Value),
    ) {
        let grace = self.cfg.exchange_review_ms.unwrap_or(0) * 1_000_000;
        self.trials.retain_mut(|r|{
            if !end && now<r.due{return true}
            let contract=known.get(&r.start);
            if !r.reported && !contract.is_some_and(|c| c.eligible && c.market.end_ns>r.due && c.observed<=r.due && r.due-c.observed<45_000_000_000 && c.tick==r.order.tick && c.bps==r.order.fee_bps && c.minimum==r.order.minimum){
                r.broken=true
            }
            let mut report=|cut:Option<&Cut>,basis:&str,covered:bool|{
                let usable=cut.filter(|c|covered && !r.broken && (0..=r.max_age).contains(&(r.due-c.exchange)));
                let results:Vec<_>=self.cfg.slippage_ticks.iter().map(|n|{
                    let result=match usable{
                        None=>json!({"state":"UNKNOWN"}),
                        Some(c) if c.asks.is_empty()=>json!({"state":"NO_ASK"}),
                        Some(c)=>r.order.shadow_match(&c.asks,*n,r.due).unwrap_or_else(|e|json!({"state":"REJECTED","reason":e.to_string()}))
                    };
                    json!({"slippage_ticks":n,"result":result})
                }).collect();
                emit(json!({"type":"shadow_execution","variant":r.variant,"basis":basis,"order":r.order,"start_ns":r.start,
                    "intent_ns":r.origin,"arrival_ns":r.due,"delay_ms":(r.due-r.origin)/1_000_000,
                    "cut":cut.map(|v|json!({"event_ns":v.exchange,"received_ns":v.recv,"available_ns":v.available})),
                    "covered":usable.is_some(),"cases":results}));
            };
            if !r.reported{report(r.local.as_deref(),"LOCAL_VISIBLE",now>=r.due)}
            if grace>0 && (end||now>=r.due+grace){
                report(r.historical.as_deref(),"EXCHANGE_REVIEW",!r.sampled && r.crossed && now>=r.due+grace);
                return false
            }
            r.reported=true;
            grace>0
        })
    }
}
