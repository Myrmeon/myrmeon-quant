use super::*;
use crate::account_watch::{unavailable, Read, Snapshot};
fn get(path: &'static str) -> RequestSpec {
    RequestSpec {
        method: Method::GET,
        path,
        fields: vec![],
    }
}
fn decimal(v: &Json, k: &str) -> Result<Cash> {
    Cash::parse(v.str_field(k)?)
}
fn rows(v: &Json) -> Result<&Vec<Json>> {
    v.as_array()
        .filter(|r| r.len() < 4096)
        .ok_or_else(unavailable)
}
impl BinanceTransport {
    pub(crate) fn watch(self: &Arc<Self>, cfg: &ServiceConfig) -> Read {
        let client = Arc::downgrade(&self.client);
        let assets = crate::account_watch::account_assets(cfg);
        Box::new(move || {
            let client = client.upgrade().ok_or_else(unavailable)?;
            if let Some(lease) = &client.credential {
                lease.confirm(&client.verified_account()?)?;
            }
            client.verify_position_mode()?;
            observe(&client.scope, &assets, |path| client.read_query(get(path)))
        })
    }
}
fn observe(
    scope: &Scope,
    assets: &BTreeSet<String>,
    mut query: impl FnMut(&'static str) -> Result<Json>,
) -> Result<Snapshot> {
    let mut snap = Snapshot::default();
    let spot = scope.product == Product::Spot;
    let account = query(if spot {
        "/api/v3/account"
    } else {
        "/fapi/v3/account"
    })?;
    if spot && (!account.bool_field("canTrade")? || account.str_field("accountType")? != "SPOT") {
        return Err(unavailable());
    }
    let data = rows(
        account
            .get(if spot { "balances" } else { "assets" })
            .ok_or_else(unavailable)?,
    )?;
    for row in data {
        let name = row.str_field("asset")?;
        if !assets.contains(name) {
            continue;
        }
        if spot {
            let locked = decimal(row, "locked")?;
            let free = decimal(row, "free")?;
            if free.is_negative() {
                return Err(unavailable());
            }
            snap.balance(name, free.checked_add(locked)?, locked)?;
        } else {
            let locked = decimal(row, "openOrderInitialMargin")?;
            if name == scope.quote.as_str() {
                snap.margin = Some(decimal(row, "positionInitialMargin")?.checked_add(locked)?);
            }
            snap.balance(name, decimal(row, "walletBalance")?, locked)?;
        }
    }
    if assets.iter().any(|name| !snap.balances.contains_key(name)) {
        return Err(unavailable());
    }
    if !spot {
        let positions = query("/fapi/v3/positionRisk")?;
        for row in rows(&positions)? {
            let symbol = row.str_field("symbol")?;
            let side = row.str_field("positionSide")?;
            if !matches!(side, "BOTH" | "LONG" | "SHORT") {
                return Err(unavailable());
            }
            let qty = decimal(row, "positionAmt")?;
            if qty.is_zero() {
                continue;
            }
            let price = decimal(row, "markPrice")?;
            if !price.is_positive()
                || snap
                    .positions
                    .insert((symbol.to_owned(), side.to_owned()), qty)
                    .is_some()
            {
                return Err(unavailable());
            }
            if scope.instruments.iter().any(|v| v.as_str() == symbol) {
                snap.mark = Some(price);
            }
        }
    }
    let orders = query(if spot {
        "/api/v3/openOrders"
    } else {
        "/fapi/v1/openOrders"
    })?;
    for row in rows(&orders)? {
        let instrument = row.str_field("symbol")?;
        if spot && !scope.instruments.iter().any(|s| s.as_str() == instrument) {
            continue;
        }
        snap.order(instrument, &row.int_field("orderId")?.to_string())?;
    }
    if !spot {
        let conditional = query("/fapi/v1/openAlgoOrders")?;
        for row in rows(&conditional)? {
            snap.order(
                row.str_field("symbol")?,
                &format!("algo:{}", row.int_field("algoId")?),
            )?;
        }
    }
    Ok(snap)
}
