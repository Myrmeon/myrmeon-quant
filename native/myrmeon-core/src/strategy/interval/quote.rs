//! Isolated arrival-book comparison. No transmission or claim on an account.
use crate::{
    event::{BuyBudget, Level},
    fixed::SCALE,
    ids::Side,
    simulation::{prediction_taker_fee, FeeSchedule, MatchStatus, SimulatedBook},
    Bps, Cash, Price, Qty,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Buy {
    pub intent_id: String,
    pub decision_ns: i64,
    pub arrival_ns: i64,
    pub book_ns: i64,
    pub max_age_ns: i64,
    pub tick: PriceText,
    pub impact: PriceText,
    pub limit: PriceText,
    pub cash: PriceText,
    pub fee_bps: i64,
    pub fee_model: String,
    pub minimum: PriceText,
    pub shares: Option<PriceText>,
    pub total_pusd: Option<PriceText>,
    pub tif: String,
    pub asks: Vec<(PriceText, PriceText)>,
}
type PriceText = String;
pub fn quote(b: &Buy) -> Result<Value, Box<dyn std::error::Error>> {
    if b.intent_id.is_empty()
        || b.decision_ns < 0
        || b.arrival_ns < b.decision_ns
        || b.book_ns < 0
        || b.book_ns >= b.arrival_ns
        || b.arrival_ns - b.book_ns > b.max_age_ns
        || b.asks.is_empty()
    {
        return Err("missing, future or stale arrival book".into());
    }
    if !matches!(b.tif.as_str(), "FAK" | "FOK") || b.fee_model != "prediction-taker/1" {
        return Err("unsupported TIF or fee model".into());
    }
    let rate = Bps::new(b.fee_bps)?;
    let limit = b.limit.parse::<Price>()?;
    let tick = b.tick.parse::<Price>()?;
    let impact = b.impact.parse::<Price>()?;
    let cash = b.cash.parse::<Cash>()?;
    let min = b.minimum.parse::<Qty>()?;
    if !tick.is_positive()
        || limit.raw() % tick.raw() != 0
        || !(1..SCALE).contains(&i128::from(limit.raw()))
        || impact.raw() < 0
        || !cash.is_positive()
        || !min.is_positive()
    {
        return Err("invalid price, tick, minimum or funds".into());
    }
    let mut asks = vec![];
    for (px, size) in &b.asks {
        let p = px.parse::<Price>()?;
        if !p.is_positive() || p.raw() % tick.raw() != 0 || p.raw() >= SCALE as i64 {
            return Err("invalid ask".into());
        }
        asks.push(Level {
            price: p.checked_add(impact)?,
            qty: size.parse()?,
        });
    }
    let fees = FeeSchedule { taker_bps: rate };
    let mut book = SimulatedBook::default();
    book.observe(&[], &asks)?;
    let (mut outcome, full, request, reserve) = match (&b.shares, &b.total_pusd) {
        (Some(s), None) => {
            let qty = s.parse::<Qty>()?;
            if qty < min {
                return Err("below minimum shares".into());
            }
            let mut q = book.quote_funded(Side::Buy, limit, qty, None, &fees)?;
            for fill in &mut q.fills {
                fill.fee = prediction_taker_fee(fill.qty, fill.price, rate)?
            }
            let full = q.filled_qty()? == qty;
            (q, full, Some(qty), None)
        }
        (None, Some(total)) => {
            let budget = BuyBudget::fund(total.parse()?, rate)?.on_prediction_grid(limit, tick)?;
            if budget.total > cash {
                return Err("insufficient budget".into());
            }
            let q = book.quote_budget_inner(limit, budget, &fees, Some(prediction_taker_fee))?;
            let full = q.status == MatchStatus::Filled;
            (q, full, None, Some(budget))
        }
        _ => return Err("choose one of shares or total_pusd".into()),
    };
    // Minimum order size applies before matching. A valid FAK may take a smaller remainder.
    let minimum_principal = limit.mul_qty_ceil(min)?;
    let enough = reserve.is_none_or(|budget| budget.max_principal >= minimum_principal);
    let reason = if !enough {
        "MINIMUM"
    } else if !full && b.tif == "FOK" {
        "FOK_UNFILLED"
    } else if outcome.fills.is_empty() {
        "NO_FILL"
    } else if full {
        "FILLED"
    } else {
        "PARTIAL_CANCEL"
    };
    if !enough || !full && b.tif == "FOK" {
        outcome.fills.clear()
    }
    let qty = outcome.filled_qty()?;
    let mut principal = Cash::from_raw(0);
    let mut fees = Cash::from_raw(0);
    let mut fills = vec![];
    for f in outcome.fills {
        principal = principal.checked_add(f.principal)?;
        fees = fees.checked_add(f.fee)?;
        fills.push(
            json!({"qty":f.qty.to_string(),"price":f.price.to_string(),"fee":f.fee.to_string()}),
        );
    }
    let spent = principal.checked_add(fees)?;
    if spent > cash || reserve.is_some_and(|v| spent > v.total) {
        return Err("insufficient cash".into());
    }
    let funded = reserve.map(|r| BuyBudget::fund(r.total, rate)).transpose()?;
    Ok(
        json!({"request":b,"state":reason,"fills":fills,"qty":qty.to_string(),"fee":fees.to_string(),
 "principal":principal.to_string(),"spent":spent.to_string(),"cash_after":cash.checked_sub(spent)?.to_string(),
 "remaining_shares":request.map(|v|v.checked_sub(qty).map(|n|n.to_string())).transpose()?,
 "max_principal":reserve.map(|r|r.max_principal.to_string()),
 "grid_dust":funded.zip(reserve).map(|(f,r)|f.max_principal.checked_sub(r.max_principal).map(|v|v.to_string())).transpose()?,
 "fee_reserve":funded.map(|r|r.total.checked_sub(r.max_principal).map(|v|v.to_string())).transpose()?}),
    )
}
