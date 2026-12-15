//! One simulated book of cash across rotating contracts. No external account.
use crate::{
    event::{BuyBudget, Level},
    fixed::SCALE,
    ids::{AssetId, Side, StrategyId},
    json::Json,
    ledger::DomainLedger,
    simulation::{prediction_taker_fee, FeeSchedule, MatchStatus, SimulatedBook},
    Bps, Cash, Price, Qty,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Order {
    pub id: String,
    pub instrument: String,
    pub limit: String,
    pub shares: Option<String>,
    pub total: Option<String>,
    pub tick: String,
    pub minimum: String,
    pub fee_bps: i64,
    pub tif: String,
}
impl Order {
    /// Independent fully funded counterfactual, without access to a running wallet.
    pub fn shadow_match(&self, asks: &[Level], impact: u32, at: i64) -> Result<Value> {
        let (limit, _, _, reserve, _) = self.terms()?;
        let bump = Price::parse(&self.tick)?
            .raw()
            .checked_mul(i64::from(impact))
            .ok_or("tick overflow")?;
        let mut adjusted = Vec::new();
        for level in asks {
            let raw = level
                .price
                .raw()
                .checked_add(bump)
                .ok_or("price overflow")?;
            if raw > limit.raw() {
                break;
            }
            adjusted.push(Level {
                price: Price::from_raw(raw),
                qty: level.qty,
            });
        }
        let mut wallet = Wallet::open(&reserve.to_string(), None)?;
        wallet.reserve(self)?;
        let mut result = wallet.arrive(self, &adjusted, at)?;
        if !asks.is_empty() && adjusted.is_empty() {
            result["state"] = json!("PRICE_LIMIT");
        }
        result["reserved"] = json!(reserve.to_string());
        Ok(result)
    }

    fn terms(&self) -> Result<(Price, Qty, Option<BuyBudget>, Cash, FeeSchedule)> {
        let price = Price::parse(&self.limit)?;
        let tick = Price::parse(&self.tick)?;
        let min = Qty::parse(&self.minimum)?;
        let rate = Bps::new(self.fee_bps)?;
        if !matches!(self.tif.as_str(), "FAK" | "FOK")
            || self.id.is_empty()
            || !min.is_positive()
            || !price.is_positive()
            || !tick.is_positive()
            || price.raw() as i128 >= SCALE
            || price.raw() % tick.raw() != 0
        {
            return Err("bad price grid or time in force".into());
        }
        let (qty, budget, reserve) = match (&self.shares, &self.total) {
            (Some(n), None) => {
                let q = Qty::parse(n)?;
                if q < min || q.raw() % 100 != 0 {
                    return Err("share minimum or grid".into());
                }
                (q, None, DomainLedger::buy_reservation(price, q, rate)?)
            }
            (None, Some(n)) => {
                let cash = Cash::parse(n)?;
                let b = BuyBudget::fund(cash, rate)?.on_prediction_grid(price, tick)?;
                if b.max_principal < price.mul_qty_ceil(min)? {
                    return Err("budget minimum".into());
                }
                (Qty::ZERO, Some(b), cash)
            }
            _ => return Err("ambiguous size".into()),
        };
        Ok((price, qty, budget, reserve, FeeSchedule { taker_bps: rate }))
    }
}
pub struct Wallet {
    ledger: DomainLedger,
    quote: AssetId,
    owner: StrategyId,
}
impl Wallet {
    pub fn open(cash: &str, state: Option<&Value>) -> Result<Self> {
        let quote = AssetId::new("pUSD")?;
        let owner = StrategyId::new("series")?;
        let ledger = if let Some(v) = state {
            let l = DomainLedger::from_state_json(&Json::parse(&v.to_string())?)?;
            l.strategy(&owner).ok_or("missing paper book")?;
            l
        } else {
            let mut l = DomainLedger::new();
            let n = Cash::parse(cash)?;
            if !n.is_positive() {
                return Err("positive initial cash required".into());
            }
            l.install_unallocated(&quote, n)?;
            l.allocate(&owner, &quote, n)?;
            l
        };
        Ok(Self {
            ledger,
            quote,
            owner,
        })
    }
    pub fn state(&self) -> Result<Value> {
        Ok(serde_json::from_str(
            &self.ledger.to_state_json().canonical_string(),
        )?)
    }
    pub fn balance(&self) -> Value {
        let b = self
            .ledger
            .strategy(&self.owner)
            .unwrap()
            .assets
            .balance(&self.quote);
        json!({"free":b.free.to_string(),"reserved":b.reserved.to_string()})
    }
    pub fn reserve(&mut self, o: &Order) -> Result<()> {
        let (_, _, _, amount, _) = o.terms()?;
        AssetId::new(o.instrument.as_str())?;
        self.ledger
            .strategy_mut(&self.owner)?
            .assets
            .reserve(&self.quote, amount)?;
        Ok(())
    }
    pub fn arrive(&mut self, o: &Order, asks: &[Level], at: i64) -> Result<Value> {
        let (limit, size, budget, amount, fees) = o.terms()?;
        let asset = AssetId::new(o.instrument.as_str())?;
        let mut book = SimulatedBook::default();
        book.observe(&[], asks)?;
        let mut q = if let Some(b) = budget {
            book.quote_budget_inner(limit, b, &fees, Some(prediction_taker_fee))?
        } else {
            book.quote_funded(Side::Buy, limit, size, None, &fees)?
        };
        let full = q.status == MatchStatus::Filled;
        if !full && o.tif == "FOK" {
            q.fills.clear()
        }
        let qty = q.filled_qty()?;
        let mut paid = Cash::ZERO;
        let mut cost = Cash::ZERO;
        let mut fills = vec![];
        for f in q.fills {
            let fee = prediction_taker_fee(f.qty, f.price, fees.taker_bps)?;
            let debit = f.principal.checked_add(fee)?;
            paid = paid.checked_add(debit)?;
            cost = cost.checked_add(fee)?;
            if f.principal.is_zero() || paid > amount || f.price > limit {
                return Err("fill outside reservation".into());
            }
            let n = Cash::from(f.qty);
            self.ledger.settle_buy_net(
                &self.owner,
                &asset,
                &self.quote,
                n,
                n,
                f.principal,
                fee,
                debit,
                at,
                None,
            )?;
            fills.push(json!({"shares":f.qty.to_string(),"price":f.price.to_string(),"fee":fee.to_string()}));
        }
        self.ledger
            .strategy_mut(&self.owner)?
            .assets
            .release(&self.quote, amount.checked_sub(paid)?)?;
        self.ledger.check_lots(&self.owner, &asset)?;
        Ok(
            json!({"state":if asks.is_empty(){"EXPIRED_WITHOUT_MATCH"}else if full{"FILLED"}else if qty.is_zero(){"NO_FILL"}else{"PARTIAL"},
            "shares":qty.to_string(),"paid":paid.to_string(),"fee":cost.to_string(),"fills":fills,"at_ns":at}),
        )
    }
    pub fn resolve(&mut self, instrument: &str, won: bool) -> Result<String> {
        let asset = AssetId::new(instrument)?;
        let book = self.ledger.strategy_mut(&self.owner)?;
        let held = book.lot_qty(&asset)?;
        if held.is_zero() {
            return Err("no unsettled position".into());
        }
        let payout = if won { held } else { Cash::ZERO };
        book.settle_redemption(
            &asset,
            &self.quote,
            &self.quote,
            held,
            payout,
            &self.quote,
            Cash::ZERO,
        )?;
        self.ledger.check_lots(&self.owner, &asset)?;
        Ok(payout.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn order(tif: &str) -> Order {
        Order {
            id: "i".into(),
            instrument: "token-a".into(),
            limit: "0.5".into(),
            shares: Some("10".into()),
            total: None,
            tick: "0.01".into(),
            minimum: "5".into(),
            fee_bps: 500,
            tif: tif.into(),
        }
    }
    #[test]
    fn carry_fok_and_redeem_exactly_once() -> Result<()> {
        let mut w = Wallet::open("10", None)?;
        let a = order("FAK");
        let depth = [Level {
            price: Price::parse("0.4")?,
            qty: Qty::parse("6")?,
        }];
        w.reserve(&a)?;
        let before = w.balance();
        let mut w = Wallet::open("10", Some(&w.state()?))?;
        assert_eq!(w.balance(), before);
        let result = w.arrive(&a, &depth, 1)?;
        assert_eq!(result["state"], "PARTIAL");
        assert_eq!(result["paid"], "2.472");
        let original = w.balance();
        let b = Order {
            instrument: "token-b".into(),
            ..order("FOK")
        };
        w.reserve(&b)?;
        assert_eq!(w.arrive(&b, &depth, 2)?["state"], "NO_FILL");
        assert_eq!(w.balance(), original);
        assert_eq!(w.resolve("token-a", true)?, "6");
        let mut w = Wallet::open("10", Some(&w.state()?))?;
        assert!(w.resolve("token-a", true).is_err());
        assert_eq!(w.balance(), json!({"free":"13.528","reserved":"0"}));
        Ok(())
    }
    #[test]
    fn rolling_day_preserves_old_claims_and_reservations() -> Result<()> {
        let depth = [Level {
            price: Price::parse("0.4")?,
            qty: Qty::parse("10")?,
        }];
        let mut wallet = Wallet::open("2000", None)?;
        for i in 0..288 {
            let mut o = order("FOK");
            o.instrument = format!("token-{i}");
            o.id = format!("order-{i}");
            wallet.reserve(&o)?;
            if i % 32 == 0 {
                wallet = Wallet::open("2000", Some(&wallet.state()?))?;
            }
            assert_eq!(
                wallet.arrive(&o, &depth, i * 300_000_000_000)?["paid"],
                "4.12"
            );
        }
        assert_eq!(wallet.balance(), json!({"free":"813.44","reserved":"0"}));
        let mut wallet = Wallet::open("2000", Some(&wallet.state()?))?;
        for i in (0..288).rev() {
            let token = format!("token-{i}");
            wallet.resolve(&token, i % 2 == 0)?;
            assert!(wallet.resolve(&token, true).is_err());
        }
        assert_eq!(wallet.balance(), json!({"free":"2253.44","reserved":"0"}));
        Ok(())
    }
    #[test]
    fn insufficient_or_interrupted_never_mints_cash() -> Result<()> {
        let mut w = Wallet::open("7", None)?;
        let a = order("FAK");
        w.reserve(&a)?;
        let before = w.balance();
        assert!(w.reserve(&a).is_err());
        assert_eq!(w.balance(), before);
        let mut w = Wallet::open("7", Some(&w.state()?))?;
        assert_eq!(w.arrive(&a, &[], 2)?["state"], "EXPIRED_WITHOUT_MATCH");
        assert_eq!(w.balance(), json!({"free":"7","reserved":"0"}));
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShadowExecution {
    pub arrival_delays_ms: Vec<i64>,
    pub slippage_ticks: Vec<u32>,
    pub size_shares: Option<Value>,
    pub allow_partial_fill: bool,
    pub exchange_review_ms: Option<i64>,
}
