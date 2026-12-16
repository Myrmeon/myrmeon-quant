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
        let symbol = cfg.instrument.clone();
        Box::new(move |_| {
            let client = client.upgrade().ok_or_else(unavailable)?;
            if let Some(lease) = &client.credential {
                lease.confirm(&client.verified_account()?)?;
            }
            client.verify_position_mode()?;
            let mut assets=assets.clone();
            if client.scope.product==Product::Spot {
                assets.extend(client.scope.extra.read().map_err(|_|unavailable())?.values().map(|(base,_)|base.clone()));
            }
            let mut snap = observe(&client.scope, &assets, &symbol, |path| {
                client.read_query(get(path))
            })?;
            // A flat wallet has no positionRisk row. Prime valuation on the
            // existing background poll, never on a placement or fill. A public
            // price cannot attest balances or resolve an account difference.
            if client.scope.product == Product::Perpetual && snap.mark.is_none() {
                if let Some((price, at)) = public_mark(&client, &symbol) {
                    snap.mark = Some(price);
                    snap.public_mark_ns = Some(at);
                }
            }
            Ok(snap)
        })
    }
}
fn parse_mark(body: &Json, symbol: &str, received: i64) -> Option<(Cash, i64)> {
    let at = body.int_field("time").ok()?.checked_mul(1_000_000)?;
    let price = decimal(body, "markPrice").ok()?;
    (body.str_field("symbol").ok()? == symbol && price.is_positive() && at > 0 && at <= received)
        .then_some((price, at))
}

fn public_mark(client: &Client, symbol: &str) -> Option<(Cash, i64)> {
    if client.paused() {
        return None;
    }
    let target = format!(
        "/fapi/v1/premiumIndex?symbol={}",
        utf8_percent_encode(symbol, NON_ALPHANUMERIC)
    );
    // No API key, signed parameters or order connection on this public GET.
    let session = client.http.connect().ok()?;
    if client.paused() {
        return None;
    }
    let response = client
        .http
        .send_application(session, Method::GET, &target, &[], &[], None)
        .ok()?
        .read()
        .ok()?;
    client.rate_response(&response);
    if response.status != 200 {
        return None;
    }
    parse_mark(&response.body, symbol, jsonutil::now_ns())
}

fn observe(
    scope: &Scope,
    assets: &BTreeSet<String>,
    requested: &str,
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
            if snap.position_marks.insert(symbol.to_owned(),price).is_some_and(|p|p!=price) {
                return Err(unavailable());
            }
            if symbol == requested && scope.instruments.iter().any(|v| v.as_str() == symbol) {
                if snap.mark.is_some_and(|p| p != price) {
                    return Err(unavailable());
                }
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
        if spot && !scope.includes(&InstrumentId::new(instrument)?) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_wallet_mark_is_symbol_bound_positive_and_not_future() {
        let row = Json::object()
            .set("symbol", Json::str("BTCUSDT"))
            .set("markPrice", Json::str("103.01"))
            .set("time", Json::int(10));
        let parse = |r: &Json| parse_mark(r, "BTCUSDT", 10_000_000);
        assert_eq!(
            parse(&row),
            Some((Cash::parse("103.01").unwrap(), 10_000_000))
        );
        assert_eq!(parse(&row.clone().set("time", Json::int(11))), None);
        assert_eq!(parse(&row.clone().set("time", Json::int(i64::MAX))), None);
        assert_eq!(parse(&row.clone().set("markPrice", Json::str("0"))), None);
        assert_eq!(parse(&row.set("symbol", Json::str("ETHUSDT"))), None);
    }
}
