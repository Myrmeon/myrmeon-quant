//! Exclusive local simulated wallet. A reservation and its once-per-window key
//! commit together. A process restart never matches against a future book.
use super::series::*;
use super::Result;
use super::{emit, Driver};
use myrmeon_core::{
    market::QualityStatus,
    strategy::interval::{
        fingerprint,
        series::{Order, Wallet},
    },
};
use myrmeon_core::{Cash, Price};
use serde_json::{json, Value};
use std::{
    io::Write,
    path::{Path, PathBuf},
};

/// Explicitly simulated series scope. This document cannot mint an execution lease.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PaperScope {
    series_slug: String,
    resolution_source: String,
    first_ns: i64,
    expires_at_ns: i64,
    max_spend_pusd: String,
    per_window_pusd: String,
    max_price: String,
    max_fee_bps: i64,
}
impl PaperScope {
    pub(super) fn load(spec: &Value, d: i64) -> Result<Option<Self>> {
        let Some(scope) = spec.get("paper_scope") else {
            return Ok(None);
        };
        let p: Self = serde_json::from_value(scope.clone())?;
        let total = Cash::parse(&p.max_spend_pusd)?;
        let per = Cash::parse(&p.per_window_pusd)?;
        let price = Price::parse(&p.max_price)?;
        if spec["mode"] != "PAPER"
            || p.series_slug.trim().is_empty()
            || p.resolution_source.trim().is_empty()
            || p.first_ns <= 0
            || p.first_ns % d != 0
            || p.expires_at_ns <= p.first_ns
            || p.expires_at_ns % d != 0
            || !per.is_positive()
            || per > total
            || total > Cash::parse(spec["paper"]["capital_pusd"].as_str().ok_or("capital")?)?
            || !price.is_positive()
            || price >= Price::parse("1")?
            || !(0..=10000).contains(&p.max_fee_bps)
        {
            return Err("invalid bounded paper scope".into());
        }
        Ok(Some(p))
    }
    pub(super) fn admits(&self, c: &Contract) -> bool {
        c.market.start_ns >= self.first_ns
            && c.market.end_ns <= self.expires_at_ns
            && c.family_id.as_ref() == Some(&self.series_slug)
            && c.oracle.as_ref() == Some(&self.resolution_source)
            && (0..=self.max_fee_bps).contains(&c.bps)
    }
    fn check(&self, o: &Order, spent: Cash) -> Result<bool> {
        let budget = Cash::parse(o.total.as_deref().ok_or("scope requires budget")?)?;
        Ok(budget.is_positive()
            && budget <= Cash::parse(&self.per_window_pusd)?
            && spent.checked_add(budget)? <= Cash::parse(&self.max_spend_pusd)?
            && Price::parse(&o.limit)? <= Price::parse(&self.max_price)?)
    }
}
pub(super) struct Paper {
    pub(super) scope: Option<PaperScope>,
    path: PathBuf,
    wallet: Wallet,
    state: Value,
    delay: i64,
    tif: String,
}
impl Paper {
    pub(super) fn open(spec: &Value, dir: &Path, driver: &Driver) -> Result<Self> {
        let config = &spec["paper"];
        let cash = config["capital_pusd"].as_str().ok_or("capital_pusd")?;
        let delay = config["delay_ns"].as_i64().ok_or("delay_ns")?;
        let tif = config["tif"].as_str().ok_or("tif")?.to_string();
        let plan = &driver.calendar.template;
        if plan.actions.is_empty()
            || (plan.actions.len() > 1 && plan.first_match.is_empty())
            || plan
                .actions
                .iter()
                .any(|r| !driver.calendar.outcomes.contains_key(&r.target))
        {
            return Err("multiple entries require first_match and bound outcomes".into());
        }
        if !(1..driver.calendar.duration_ns).contains(&delay)
            || !matches!(tif.as_str(), "FAK" | "FOK")
            || plan.actions.iter().any(|r| r.attempts != 1)
        {
            return Err("expected positive sub-period delay, FAK/FOK and one attempt".into());
        }
        let scope = PaperScope::load(spec, driver.calendar.duration_ns)?;
        if scope.is_some() && plan.actions.iter().any(|r| r.total_pusd.is_none()) {
            return Err("paper_scope requires budget intents".into());
        }
        let path = dir.join("paper-state.json");
        let identity = fingerprint(spec);
        let (state, wallet) = if path.try_exists()? {
            let v: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
            let s = &v["state"];
            if v["digest"] != fingerprint(s)
                || s["identity"] != identity
                || s["schema"] != "series-paper/1"
            {
                return Err("paper state digest or plan changed".into());
            }
            (s.clone(), Wallet::open(cash, Some(&s["ledger"]))?)
        } else {
            if dir.join("paper-state.tmp").try_exists()? {
                return Err("uncommitted initialization".into());
            }
            (
                json!({"schema":"series-paper/1","identity":identity,"positions":{},"pending":null,"seq":0,"last_start":-1,"spent":"0","pins":{}}),
                Wallet::open(cash, None)?,
            )
        };
        let mut p = Self {
            scope,
            path,
            state,
            wallet,
            delay,
            tif,
        };
        if p.state["last_start"].as_i64().ok_or("invalid window")? > driver.calendar.origin_ns {
            return Err("paper clock rollback".into());
        }
        if p.state["pending"].is_object() {
            p.finish(&[], "RESTART_BEFORE_LOCAL_MATCH")?;
        } else {
            p.commit(json!({"type":"paper_open"}))?;
        }
        Ok(p)
    }
    pub(super) fn register(&mut self, c: &Contract, now: i64) -> Result<bool> {
        if self.scope.as_ref().is_some_and(|s| !s.admits(c)) {
            return Ok(false);
        }
        let key = c.market.start_ns.to_string();
        let identity = json!({"condition":c.market.id,"tokens":c.assets,"end":c.market.end_ns});
        // The wallet resolves by instrument. Never allow a token to belong to
        // another active window or another outstanding settlement.
        let conflicts = |id: &Value, tokens: &Value| {
            id == &c.market.id
                || tokens
                    .as_object()
                    .is_none_or(|map| map.values().any(|v| c.assets.values().any(|a| v == a)))
        };
        for (k, p) in self.state["positions"]
            .as_object()
            .ok_or("missing positions")?
        {
            if k == &key {
                if p["id"] != c.market.id || p["assets"] != identity["tokens"] {
                    return Ok(false);
                }
            } else if conflicts(&p["id"], &p["assets"]) {
                return Ok(false);
            }
        }
        let pending = &self.state["pending"];
        if !pending.is_null()
            && pending["start"] != c.market.start_ns
            && conflicts(&pending["id"], &pending["assets"])
        {
            return Ok(false);
        }
        let pins = self.state["pins"].as_object_mut().ok_or("pins missing")?;
        if let Some(old) = pins.get(&key) {
            return Ok(*old == identity);
        }
        pins.retain(|_, p| p["end"].as_i64().is_none_or(|end| end > now));
        if pins.len() >= 2
            || pins
                .values()
                .any(|p| conflicts(&p["condition"], &p["tokens"]))
        {
            return Ok(false);
        }
        pins.insert(key, identity.clone());
        self.commit(json!({"type":"paper_market_registered","start_ns":c.market.start_ns,"identity":identity}))?;
        Ok(true)
    }
    pub(super) fn close(&mut self) -> Result<Value> {
        if self.due().is_some() {
            self.finish(&[], "END_BEFORE_LOCAL_MATCH")?;
        }
        let balance = self.wallet.balance();
        if balance["reserved"] != "0" {
            return Err("unreconciled paper reserve".into());
        }
        Ok(
            json!({"balance":balance,"spent":self.state["spent"],"unsettled":self.state["positions"].as_object().ok_or("positions")?.len(),"rejected":self.state["rejected"],"last_start":self.state["last_start"],"seq":self.state["seq"]}),
        )
    }
    fn commit(&mut self, mut event: Value) -> Result<()> {
        self.state["ledger"] = self.wallet.state()?;
        let seq = self.state["seq"]
            .as_u64()
            .ok_or("bad sequence")?
            .checked_add(1)
            .ok_or("sequence")?;
        if event["type"] == "paper_rejected" {
            self.state["rejected"] = json!(self.state["rejected"]
                .as_u64()
                .unwrap_or(0)
                .checked_add(1)
                .ok_or("rejections")?);
        }
        event["seq"] = json!(seq);
        event["balance"] = self.wallet.balance();
        self.state["seq"] = json!(seq);
        self.state["last_event"] = event.clone();
        let tmp = self.path.with_extension("tmp");
        let mut out = std::fs::File::create(&tmp)?;
        out.write_all(&serde_json::to_vec(
            &json!({"state":self.state,"digest":fingerprint(&self.state)}),
        )?)?;
        out.sync_all()?;
        drop(out);
        std::fs::rename(tmp, &self.path)?;
        emit(event);
        Ok(())
    }
    pub(super) fn submit(
        &mut self,
        tick: &Value,
        c: &Contract,
        driver: &Driver,
        now: i64,
    ) -> Result<()> {
        let start = c.market.start_ns;
        let t = tick["t"].as_i64().ok_or("tick time")?;
        let mut selected = tick["decision"]["actions"]
            .as_array()
            .ok_or("actions")?
            .iter()
            .filter(|a| a["intent_id"].is_string());
        let a = selected.next().ok_or("no intent")?;
        if selected.next().is_some()
            || tick["status"] != "SELECTED"
            || tick["market_id"] != c.market.id
            || tick["start_ns"] != start
            || !(start..c.market.end_ns).contains(&t)
            || a["side"] != "BUY"
            || !driver.calendar.template.actions.iter().any(|r| {
                a["target"] == r.target
                    && a["rule"] == r.group
                    && a["shares"] == json!(r.shares)
                    && a["total_pusd"] == json!(r.total_pusd)
            })
        {
            return Err("unbound or ambiguous series intent".into());
        }
        let alias = a["target"].as_str().ok_or("target")?;
        if !self.state["pending"].is_null() || start <= self.state["last_start"].as_i64().unwrap() {
            emit(
                json!({"type":"suppressed","reason":"ALREADY_ATTEMPTED_OR_PENDING","start_ns":start}),
            );
            return Ok(());
        }
        let name = &driver.calendar.outcomes[alias];
        let key = &c.market.bindings[name];
        let o = Order {
            id: a["intent_id"].as_str().ok_or("intent")?.into(),
            instrument: key.split('/').nth(2).unwrap().into(),
            tick: c.tick.clone(),
            minimum: c.minimum.clone(),
            fee_bps: c.bps,
            tif: self.tif.clone(),
            limit: a["limit"].as_str().ok_or("limit")?.into(),
            shares: a["shares"].as_str().map(String::from),
            total: a["total_pusd"].as_str().map(String::from),
        };
        // Delay is transport time after the actual intent, never after a scheduled tick.
        let intent = a["order_intent_ns"]
            .as_i64()
            .ok_or("missing Paper intent time")?;
        let due = intent
            .checked_add(self.delay)
            .ok_or("Paper arrival overflow")?;
        self.state["last_start"] = json!(start);
        let permitted = match &self.scope {
            None => true,
            Some(scope) => {
                scope.admits(c)
                    && self.state["pins"][start.to_string()]
                        == json!({"condition":c.market.id,"tokens":c.assets,"end":c.market.end_ns})
                    && scope.check(
                        &o,
                        Cash::parse(self.state["spent"].as_str().ok_or("series spend missing")?)?,
                    )?
            }
        };
        let why = if !permitted {
            Some("SERIES_SCOPE_OR_BUDGET".into())
        } else if !c.eligible
            || intent < t
            || now < intent
            || now >= c.market.end_ns
            || now - c.observed >= 45 * S
            || now - t > driver.calendar.template.clock.late_budget_ns
            || due >= c.market.end_ns
        {
            Some("EXPIRED_OR_INELIGIBLE".to_string())
        } else if self.state["positions"].as_object().unwrap().len() >= 512 {
            Some("PENDING_SETTLEMENT_CAPACITY".to_string())
        } else {
            self.wallet.reserve(&o).err().map(|e| e.to_string())
        };
        if let Some(reason) = why {
            return self.commit(
                json!({"type":"paper_rejected","start_ns":start,"reason":reason,"id":o.id}),
            );
        }
        self.state["pending"] = json!({"order":o,"start":start,"due":due,"order_intent_ns":intent,"id":c.market.id,"assets":c.assets,"binding":key,"label":name,"rule":a["rule"],"target":alias});
        self.commit(json!({"type":"paper_reserved","rule":a["rule"],"target":alias,"start_ns":start,"at_ns":t,"order_intent_ns":intent,"submitted_ns":now,"due":due,"condition":c.market.id,"order":o}))
    }
    pub(super) fn due(&self) -> Option<i64> {
        self.state["pending"]["due"].as_i64()
    }
    pub(super) fn arrive(
        &mut self,
        driver: &Driver,
        known: &std::collections::BTreeMap<i64, Contract>,
        blocked: &std::collections::BTreeSet<String>,
    ) -> Result<()> {
        let p = &self.state["pending"];
        let due = self.due().unwrap();
        let key = p["binding"].as_str().unwrap();
        // Old single-rule states store only the outcome label.
        let (alias, _) = driver
            .calendar
            .outcomes
            .iter()
            .find(|(_, label)| p["label"] == **label)
            .ok_or("unbound pending outcome")?;
        let max_age = driver.calendar.template.sources[alias].max_age_ns;
        let asks = (|| {
            let c = known.get(&p["start"].as_i64()?)?;
            if c.market
                .bindings
                .get(&driver.calendar.outcomes[alias])
                .map(String::as_str)
                != Some(key)
                || blocked.contains(key)
                || !c.eligible
                || due < c.observed
                || due >= c.market.end_ns
                || due - c.observed >= 45 * S
                || p["id"] != c.market.id
                || p["order"]["tick"] != c.tick
                || p["order"]["fee_bps"] != c.bps
                || p["order"]["minimum"] != c.minimum
            {
                return None;
            }
            let stream = driver.selected(key)?;
            let e = stream.last.as_ref()?;
            if e.continuity.status != QualityStatus::Complete
                || e.available_at_ns >= due
                || !(0..=max_age).contains(&(due - e.occurred_at_ns?))
                || !(0..=max_age).contains(&(due - e.received_at_ns))
            {
                return None;
            }
            stream.view.asks(e)
        })()
        .unwrap_or_default();
        self.finish(
            asks,
            if asks.is_empty() {
                "NO_VERIFIED_DEPTH"
            } else {
                "MATCH"
            },
        )
    }
    fn finish(&mut self, asks: &[myrmeon_core::event::Level], reason: &str) -> Result<()> {
        let p = self.state["pending"].take();
        let o: Order = serde_json::from_value(p["order"].clone())?;
        let result = self
            .wallet
            .arrive(&o, asks, p["due"].as_i64().ok_or("arrival")?)?;
        if let Some(spent) = self.state["spent"].as_str() {
            self.state["spent"] = json!(Cash::parse(spent)?
                .checked_add(Cash::parse(result["paid"].as_str().ok_or("cost missing")?)?)?
                .to_string());
        }
        if result["fills"].as_array().is_some_and(|f| !f.is_empty()) {
            self.state["positions"][p["start"].to_string()] = p.clone();
        }
        self.commit(json!({"type":"paper_result","rule":p["rule"],"target":p["target"],"id":o.id,"start_ns":p["start"],"condition":p["id"],"reason":reason,"result":result}))
    }
    pub(super) fn claims(&self, now: i64, d: i64) -> Result<Claims> {
        let mut due = Claims::new();
        for (k, p) in self.state["positions"].as_object().ok_or("positions")? {
            let start = k.parse::<i64>()?;
            if start + d <= now {
                due.insert(
                    start,
                    (
                        p["id"].as_str().ok_or("id")?.into(),
                        serde_json::from_value(p["assets"].clone())?,
                    ),
                );
            }
        }
        Ok(due)
    }
    pub(super) fn settle(
        &mut self,
        start: i64,
        id: String,
        label: String,
        evidence: String,
    ) -> Result<()> {
        let positions = self.state["positions"]
            .as_object()
            .ok_or("missing positions")?;
        let key = start.to_string();
        let Some(p) = positions.get(&key) else {
            return Ok(());
        };
        if p["id"] != id
            || !p["assets"][&label].is_string()
            || evidence.is_empty()
            || positions.iter().any(|(k, other)| {
                k != &key
                    && (other["id"] == id
                        || other["order"]["instrument"] == p["order"]["instrument"])
            })
        {
            return Err("unknown settlement".into());
        }
        let credit = self.wallet.resolve(
            p["order"]["instrument"].as_str().ok_or("instrument")?,
            p["label"] == label,
        )?;
        self.state["positions"]
            .as_object_mut()
            .unwrap()
            .remove(&key);
        self.commit(json!({"type":"paper_settled","condition":id,"start_ns":start,"winner":label,"credit":credit,"proof":evidence}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interval_rollover::series::{self, S};
    use myrmeon_core::{
        json::Json,
        market::MarketDataAdapter,
        strategy::interval::{
            rollover::{Input, Observation},
            Event,
        },
    };
    use std::collections::{BTreeMap, BTreeSet};

    #[test]
    fn selected_outcome_reserves_once_restarts_and_settles() -> Result<()> {
        let mut spec: Value = serde_json::from_str(include_str!(
            "../../../../examples/interval/series-paper.json"
        ))?;
        let plan = &mut spec["calendar"]["template"];
        plan["sources"]["z"] = plan["sources"]["y"].clone();
        plan["sources"]["z"]["binding"] = json!("fixture/second");
        plan["actions"][0]
            .as_object_mut()
            .unwrap()
            .remove("total_pusd");
        plan["actions"][0]["shares"] = json!("10");
        let mut second = plan["actions"][0].clone();
        second["group"] = json!("primary");
        second["target"] = json!("z");
        plan["nodes"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":"inactive","op":"lt","args":["cap","y"]}));
        plan["actions"][0]["condition"] = json!("inactive");
        plan["actions"].as_array_mut().unwrap().push(second);
        plan["first_match"] = json!(["primary", "entry"]);
        spec["calendar"]["outcomes"]["z"] = json!("Down");
        spec["paper"]["tif"] = json!("FOK");
        spec["paper"]["delay_ns"] = json!(S);
        let start = 300 * S;
        spec["calendar"]["origin_ns"] = json!(start);
        let mut driver = Driver::start(&spec, true)?;
        let id = format!("0x{:064x}", 256);
        let token = json!({"id":"10","version":"v2","conditionId":id,"slug":"btc-updown-5m-300",
            "eventStartTime":"1970-01-01T00:05:00Z","endDate":"1970-01-01T00:10:00Z","negRisk":false,
            "outcomes":["Up","Down"],"positionIds":["256","257"],"clobTokenIds":["256","257"],
            "feesEnabled":true,"feeSchedule":{"rate":0.05,"exponent":1},"active":true,"closed":false,
            "enableOrderBook":true,"acceptingOrders":true,"resolutionStatus":"active"});
        let terms = json!({"v":"v2","c":id,"ao":true,"mos":5,"mts":0.01,"fd":{"e":1,"to":true,"r":0.05},
            "t":[{"t":"256","o":"Up"},{"t":"257","o":"Down"}]});
        let mut c = series::contract(&token, &terms, "btc-updown-5m-", start, 300 * S)?;
        c.observed = start;
        assert!(c.eligible);
        let scope=PaperScope::load(&json!({"mode":"PAPER","paper":{"capital_pusd":"20"},"paper_scope":{
            "series_slug":"sample","resolution_source":"oracle","first_ns":start,"expires_at_ns":start+288*300*S,
            "per_window_pusd":"5","max_spend_pusd":"12","max_price":"0.55","max_fee_bps":500
        }}),300*S)?.unwrap();
        assert!(!scope.admits(&c));
        c.family_id = Some("sample".into());
        c.oracle = Some("oracle".into());
        assert!(scope.admits(&c));
        let o = Order {
            id: "test".into(),
            instrument: "test".into(),
            limit: "0.55".into(),
            shares: None,
            total: Some("5".into()),
            tick: c.tick.clone(),
            minimum: c.minimum.clone(),
            fee_bps: c.bps,
            tif: "FAK".into(),
        };
        assert!(scope.check(&o, Cash::parse("7")?)?);
        assert!(!scope.check(&o, Cash::parse("7.00000001")?)?);
        c.oracle = None;
        let mut fired = vec![];
        let mut capture = |v: Value| {
            if v["decision"]["actions"]
                .as_array()
                .is_some_and(|a| a.iter().any(|r| r["intent_id"].is_string()))
            {
                fired.push(v)
            }
        };
        let mut push = |at, observation| {
            driver.core.push(
                Input {
                    available_at_ns: at,
                    observation,
                },
                &mut capture,
            )
        };
        push(
            start - 80 * S,
            Observation::Metadata {
                market: c.market.clone(),
                eligible: true,
            },
        )?;
        for i in 0..=5 {
            let at = start - S / 10 + i * S / 10;
            let event = |name: &str, px: &str| Event {
                source: name.into(),
                seq: i as u64,
                id: format!("{name}-{i}"),
                occurred_at_ns: at,
                received_at_ns: at,
                available_at_ns: Some(at),
                value: Some(px.into()),
                fault: None,
            };
            if at >= start - S {
                for (alias, label, px) in [("y", "Up", "0.40"), ("z", "Down", "0.44")] {
                    push(
                        at,
                        Observation::Book {
                            market_id: id.clone(),
                            start_ns: start,
                            binding: c.market.bindings[label].clone(),
                            verified: true,
                            event: event(alias, px),
                        },
                    )?;
                }
            }
        }
        assert_eq!(fired.len(), 1);
        let t = fired[0]["t"].as_i64().unwrap();
        fired[0]["decision"]["actions"][1]["order_intent_ns"] = json!(t);
        let tick = &fired[0];
        assert!(tick["decision"]["actions"][1]["intent_id"].is_string());
        let dir =
            std::env::temp_dir().join(format!("selection-test-{}", crate::jsonutil::now_ns()));
        std::fs::create_dir(&dir)?;
        let mut paper = Paper::open(&spec, &dir, &driver)?;
        let mut late = tick.clone();
        late["decision"]["actions"][1]["order_intent_ns"] = json!(t + 20_000_000);
        paper.submit(&late, &c, &driver, t + 21_000_000)?;
        assert_eq!(paper.due(), Some(t + 20_000_000 + S));
        assert_eq!(paper.state["pending"]["label"], "Down");
        assert_eq!(paper.state["pending"]["rule"], "primary");
        let mut duplicate = tick.clone();
        duplicate["decision"]["actions"][0]["intent_id"] = json!("extra");
        assert!(paper.submit(&duplicate, &c, &driver, t).is_err());
        // Reconstruct a real Feed snapshot for the selected outcome, after
        // the signal but before the scheduled FOK arrival.
        use crate::{market_adapter::RawArchive, polymarket::feed::Feed, reader::ReaderConfig};
        let tape = dir.join("book.jsonl");
        let ins = c.market.bindings["Down"].split('/').nth(2).unwrap();
        let at = t + S / 2;
        let row = json!({"event_type":"book","asset_id":"257","market":id,"timestamp":at/1_000_000,
            "asks":[{"price":"0.50","size":"10"}],"bids":[],"seq":1,"epoch":"one"});
        let frame = json!({"text":row.to_string(),"received_at_ns":at,"available_at_ns":at});
        std::fs::write(&tape, frame.to_string())?;
        let cfg=ReaderConfig::from_settings(Json::parse(&json!({
            "venue":"polymarket","timeline":"paper","service_addr":"127.0.0.1:1","token":"fixture",
            "dataset":tape,"boot_file":dir.join("boot"),"interval_ms":0,"raw_dir":dir,"ready_file":dir.join("ready"),
            "instrument":ins,"wire_protocol":"polymarket","authorized_scope":"data:public:polymarket",
            "polymarket_market":c.wire,"publish_depth":20
        }).to_string())?)?;
        let raw = RawArchive::spawn(dir.join("raw.jsonl"), 16)?;
        let mut feed = Feed::new(&cfg, &raw)?;
        let event = feed.next_event()?.unwrap();
        {
            use myrmeon_core::market::MarketPayload;
            let mut crossed = event.clone();
            if let MarketPayload::Book { bids, asks, .. } = &mut crossed.payload {
                *bids = asks.clone();
            }
            let mut view = crate::historical_adapter::IntervalView::default();
            assert_eq!(view.update(&crossed)?, None);
            assert!(view.asks(&crossed).is_none());
            let mut update = event.clone();
            update.source_sequence += 1;
            if let MarketPayload::Book { is_snapshot, .. } = &mut update.payload {
                *is_snapshot = false;
            }
            assert_eq!(view.update(&update)?, None);
            let mut snapshot = event.clone();
            snapshot.source_sequence += 2;
            assert!(view.update(&snapshot)?.is_some());
        }
        drop(feed);
        raw.finish();
        let mut stream = crate::interval_rollover::Stream::default();
        stream.apply(String::new(), event.clone(), None)?;
        driver
            .streams
            .insert(c.market.bindings["Down"].clone(), stream);
        let known = BTreeMap::from([(start, c.clone())]);
        // Reuse the same bound market and native ladder for latency comparisons.
        {
            use crate::interval_rollover::shadow::Study;
            let mut experiment = spec.clone();
            experiment["mode"] = json!("SHADOW");
            experiment["shadow_execution"] = json!({"arrival_delays_ms":[100,300],"slippage_ticks":[0,1,2],
                "size_shares":10,"allow_partial_fill":false,"exchange_review_ms":500});
            let mut study = Study::open(&experiment, &driver)?.unwrap();
            let mut signal = tick.clone();
            signal["decision"]["actions"][1]["order_intent_ns"] = json!(at);
            signal["decision"]["sources"]["z"]["point"]["seq"] = json!(1);
            signal["decision"]["sources"]["z"]["point"]["available_at_ns"] = json!(at);
            signal["decision"]["actions"][1]["limit"] = json!("0.51");
            study.schedule(&signal, &c, &driver)?;
            let key = &c.market.bindings["Down"];
            let mut sampled = Study::open(&experiment, &driver)?.unwrap();
            sampled.schedule(&signal, &c, &driver)?;
            sampled.sampled(key);
            let mut reports = Vec::new();
            study.advance(at + 100_000_000, &known, false, |v| reports.push(v));
            assert_eq!(reports[0]["cases"][0]["result"]["paid"], "5.125");
            assert_eq!(reports[0]["cases"][1]["result"]["state"], "FILLED");
            assert_eq!(reports[0]["cases"][2]["result"]["state"], "PRICE_LIMIT");
            let stream = driver.streams.get_mut(key).unwrap();
            let original = std::mem::take(stream);
            let mut update = event.clone();
            if let myrmeon_core::market::MarketPayload::Book { asks, .. } = &mut update.payload {
                asks[0].qty = myrmeon_core::Qty::parse("6")?
            }
            for (seq, market_ms, local_ms) in [(2, 50, 150), (3, 320, 350)] {
                update.source_sequence = seq;
                update.occurred_at_ns = Some(at + market_ms * 1_000_000);
                update.received_at_ns = at + local_ms * 1_000_000;
                update.available_at_ns = update.received_at_ns;
                stream.apply(String::new(), update.clone(), None)?;
                study.observe(key, stream, update.available_at_ns);
                sampled.observe(key, stream, update.available_at_ns);
            }
            study.advance(at + 900_000_000, &known, false, |v| reports.push(v));
            let mut sampled_reports = vec![];
            sampled.advance(at + 900_000_000, &known, false, |v| sampled_reports.push(v));
            assert_eq!(sampled_reports.len(), 4);
            assert_eq!(sampled_reports[0]["covered"], true);
            assert_eq!(sampled_reports[1]["basis"], "EXCHANGE_REVIEW");
            assert_eq!(sampled_reports[1]["cases"][0]["result"]["state"], "UNKNOWN");
            assert_eq!(reports.len(), 4);
            assert_eq!(reports[1]["basis"], "EXCHANGE_REVIEW");
            assert_eq!(reports[1]["cases"][0]["result"]["state"], "NO_FILL");
            assert_eq!(reports[2]["basis"], "LOCAL_VISIBLE");
            assert_eq!(reports[2]["cases"][0]["result"]["state"], "NO_FILL");
            assert!(study.deadline().is_none());
            *stream = original;
            signal["decision"]["sources"]["z"]["point"]["seq"] = json!(999);
            study.schedule(&signal, &c, &driver)?;
            study.advance(at + 900_000_000, &known, false, |v| reports.push(v));
            assert_eq!(reports.len(), 8);
            assert!(reports[4..]
                .iter()
                .all(|r| r["cases"][0]["result"]["state"] == "UNKNOWN"));
            experiment["shadow_execution"]["size_shares"] = json!(11);
            assert!(Study::open(&experiment, &driver).is_err());
        }
        paper.arrive(&driver, &known, &BTreeSet::new())?;
        std::fs::remove_file(tape)?;
        std::fs::remove_file(dir.join("raw.jsonl"))?;
        assert_eq!(
            paper.wallet.balance(),
            json!({"free":"44.875","reserved":"0"})
        );
        drop(paper);
        let mut paper = Paper::open(&spec, &dir, &driver)?;
        paper.submit(tick, &c, &driver, t)?;
        assert!(paper.due().is_none());
        let mut alias = c.clone();
        alias.market.start_ns += 300 * S;
        alias.market.end_ns += 300 * S;
        assert!(!paper.register(&alias, alias.market.start_ns)?);
        alias.market.id = "different".into();
        assert!(!paper.register(&alias, alias.market.start_ns)?);
        assert!(paper
            .settle(start, "incorrect".into(), "Down".into(), "proof".into())
            .is_err());
        assert_eq!(paper.claims(start + 300 * S, 300 * S)?.len(), 1);
        for _ in 0..2 {
            paper.settle(start, id.clone(), "Down".into(), "fixture".into())?;
        }
        assert_eq!(
            paper.wallet.balance(),
            json!({"free":"54.875","reserved":"0"})
        );
        std::fs::remove_file(dir.join("paper-state.json"))?;
        let mut p = Paper::open(&spec, &dir, &driver)?;
        p.submit(tick, &c, &driver, t)?;
        let end = p.close()?;
        assert_eq!(end["balance"], json!({"free":"50","reserved":"0"}));
        assert!(p.due().is_none());
        p.submit(tick, &c, &driver, t)?;
        assert!(p.due().is_none());
        std::fs::remove_file(dir.join("paper-state.json"))?;
        let mut p = Paper::open(&spec, &dir, &driver)?;
        p.submit(tick, &c, &driver, t)?;
        p.arrive(&driver, &BTreeMap::new(), &BTreeSet::new())?;
        assert_eq!(p.wallet.balance(), json!({"free":"50","reserved":"0"}));
        std::fs::remove_file(dir.join("paper-state.json"))?;
        let mut near_end = Paper::open(&spec, &dir, &driver)?;
        let closing = c.market.end_ns - S - 1;
        late["t"] = json!(closing);
        late["decision"]["actions"][1]["order_intent_ns"] = json!(closing + 1);
        near_end.submit(&late, &c, &driver, closing + 1)?;
        assert!(near_end.due().is_none());
        assert_eq!(
            near_end.wallet.balance(),
            json!({"free":"50","reserved":"0"})
        );
        drop(near_end);
        std::fs::remove_file(dir.join("paper-state.json"))?;
        // Crash between reservation and arrival releases only the local hold.
        let mut p = Paper::open(&spec, &dir, &driver)?;
        p.submit(tick, &c, &driver, t)?;
        drop(p);
        let mut p = Paper::open(&spec, &dir, &driver)?;
        assert_eq!(p.wallet.balance(), json!({"free":"50","reserved":"0"}));
        p.submit(tick, &c, &driver, t)?;
        assert!(p.due().is_none());
        std::fs::remove_file(dir.join("paper-state.json"))?;
        // A shared snapshot and two mirrored changes. Removing the last ask
        // must not fabricate a sequence break, or clear the other ladder.
        let mut other = cfg.clone();
        other.instrument = c.market.bindings["Up"].split('/').nth(2).unwrap().into();
        let snap = |asset: &str| {
            json!({"event_type":"book","asset_id":asset,"market":id,"timestamp":at/1_000_000,
            "asks":[{"price":"0.50","size":"10"}],"bids":[],"seq":1,"epoch":"one"})
        };
        let packet = |seq, size: &str| {
            json!({"event_type":"price_change","market":id,"timestamp":at/1_000_000+seq,
            "price_changes":[{"asset_id":"257","price":"0.50","size":size,"side":"SELL","epoch":"one","seq":seq},
             {"asset_id":"256","price":"0.50","size":"12","side":"SELL","epoch":"one","seq":seq}]})
        };
        let mut lines = String::new();
        for (i, doc) in [
            json!([snap("256"), snap("257")]),
            packet(2, "0"),
            packet(3, "4"),
            packet(5, "9"),
        ]
        .iter()
        .enumerate()
        {
            let time = at + i as i64 * 10_000_000;
            lines.push_str(
                &json!({"text":doc.to_string(),"received_at_ns":time,"available_at_ns":time})
                    .to_string(),
            );
            lines.push('\n');
        }
        let path = dir.join("book.jsonl");
        std::fs::write(&path, lines)?;
        let a = RawArchive::spawn(dir.join("a.jsonl"), 16)?;
        let b = RawArchive::spawn(dir.join("b.jsonl"), 16)?;
        let mut pair = [Feed::new(&cfg, &a)?, Feed::new(&other, &b)?];
        driver.streams.clear();
        let ids = ["257".to_owned(), "256".to_owned()];
        for i in 0..4 {
            assert!(Feed::read_group(&mut pair, &ids)?);
            for (j, f) in pair.iter_mut().enumerate() {
                let e = f.drain_frame().next().unwrap();
                assert_eq!(e.received_at_ns, at + i * 10_000_000);
                let obs = driver
                    .normalized(String::new(), e, None, None)?
                    .unwrap()
                    .observation;
                let Observation::Book {
                    event, verified, ..
                } = obs
                else {
                    panic!()
                };
                assert_eq!(verified, i != 3);
                let expected = if i == 3 {
                    json!("GAP")
                } else if i == 1 && j == 0 {
                    json!("NO_ASK")
                } else {
                    Value::Null
                };
                assert_eq!(json!(event.fault), expected);
                assert_eq!(event.value.is_some(), expected.is_null());
            }
        }
        drop(pair);
        a.finish();
        b.finish();
        for file in [path, dir.join("a.jsonl"), dir.join("b.jsonl")] {
            std::fs::remove_file(file)?;
        }
        std::fs::remove_dir(dir)?;
        Ok(())
    }
}
