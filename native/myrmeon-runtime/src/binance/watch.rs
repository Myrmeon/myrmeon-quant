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

/// Build the strict recovery account witness for a closed, synthetic
/// LIVE_CONTROLLED lane. The loopback fixture is provisioned from a known
/// opening balance and has no external deposits, withdrawals, funding or other
/// settlement history. A real LIVE account cannot prove that history through
/// these read-only endpoints and deliberately gets no witness.
pub(super) fn controlled_recovery_account_witness(
    client: &Client,
    config: &ServiceConfig,
    core: &myrmeon_core::core::EconomicCore,
    clock: &myrmeon_core::time::AuthorityClockHandle,
    latest_evidence_ns: i64,
) -> Result<Option<Json>> {
    if config.mode != myrmeon_core::ids::Mode::LiveControlled || client.scope.live {
        return Ok(None);
    }
    let mut assets = crate::account_watch::account_assets(config);
    // Recovery requires a row for every settlement asset and every accounted
    // asset, including zero balances. Spot's full account response must be
    // asked for those assets (a third-asset fee, for example, may otherwise be
    // filtered out). USD-M returns its single-asset wallet rows only; missing
    // cross assets are filled as observed zero below for the closed fixture.
    let mut required_assets = BTreeSet::new();
    required_assets.extend(core.config().descriptor.settlement_assets.iter().cloned());
    required_assets.extend(core.ledger().accounted_assets());
    if client.scope.product == Product::Spot {
        assets.extend(required_assets.iter().map(|asset| asset.as_str().to_owned()));
    }
    let snap = observe(&client.scope, &assets, &config.instrument, |path| {
        client.read_query(get(path))
    })?;
    for asset in snap.balances.keys() {
        required_assets.insert(AssetId::new(asset)?);
    }
    let mut balances = Vec::with_capacity(required_assets.len());
    for asset in &required_assets {
        let total = snap.balances.get(asset.as_str()).copied().unwrap_or(Cash::ZERO);
        let locked = snap.locked.get(asset.as_str()).copied().unwrap_or(Cash::ZERO);
        let free = total.checked_sub(locked)?;
        balances.push(Json::object()
            .set("asset", Json::str(asset.as_str()))
            .set("free", Json::str(free.to_canonical()))
            .set("locked", Json::str(locked.to_canonical())));
    }
    let mut positions = Vec::new();
    if client.scope.product == Product::Perpetual {
        let sides: Vec<PositionSide> = if config.perp_hedge_mode {
            vec![PositionSide::Long, PositionSide::Short]
        } else {
            vec![PositionSide::Both]
        };
        let mut required: BTreeSet<InstrumentId> = BTreeSet::new();
        required.insert(InstrumentId::new(&config.instrument)?);
        for symbol in config.spot_instruments.keys() {
            required.insert(InstrumentId::new(symbol)?);
        }
        required.extend(core.personal_markets().keys().cloned());
        for (symbol, side) in snap.positions.keys() {
            if !required.contains(&InstrumentId::new(symbol)?)
                || !sides.contains(&PositionSide::parse(side)?)
            {
                return Ok(None);
            }
        }
        // `snapshot.margin` is the exchange's aggregate position + open-order
        // initial margin. It can only be attributed to a position when there
        // are no open orders and at most one non-zero position. Splitting it
        // across multiple positions would invent per-position evidence; a real
        // USD-M account also prices this aggregate at mark rather than showing
        // the Core's booked entry-basis margin, so it fails closed.
        if !snap.orders.is_empty() {
            return Ok(None);
        }
        let open = snap.positions.values().filter(|qty| !qty.is_zero()).count();
        let total_margin = snap.margin.unwrap_or(Cash::ZERO);
        if open == 0 && !total_margin.is_zero() {
            return Ok(None);
        }
        for instrument in &required {
            for side in &sides {
                let key = (instrument.as_str().to_owned(), side.as_str().to_owned());
                let qty = snap.positions.get(&key).copied().unwrap_or(Cash::ZERO);
                let margin = if qty.is_zero() {
                    Cash::ZERO
                } else {
                    if open != 1 || !total_margin.is_positive() {
                        return Ok(None);
                    }
                    total_margin
                };
                positions.push(Json::object()
                    .set("instrument", Json::str(instrument.as_str()))
                    .set("position_side", Json::str(side.as_str()))
                    .set("qty", Json::str(qty.to_canonical()))
                    .set("margin", Json::str(margin.to_canonical())));
            }
        }
    }
    let cutoff_ns = clock.utc_now_ns();
    if cutoff_ns < latest_evidence_ns {
        return Ok(None);
    }
    // The controlled peer is a fresh closed account with no settlement events.
    // If replayed history already knows a settlement, recovery's own complete
    // witness check still rejects this empty list and stays blocked.
    Ok(Some(Json::object()
        .set("schema", Json::str("myrmeon-account-witness/1"))
        .set("risk_domain", Json::str(config.risk_domain.as_str()))
        .set("account", Json::str(config.account.as_str()))
        .set("venue", Json::str(config.venue_name.as_str()))
        .set("product", Json::str(config.product.as_str()))
        .set("cutoff_ns", Json::int(cutoff_ns))
        .set("coverage", Json::object()
            .set("from_ns", Json::int(0))
            .set("through_ns", Json::int(cutoff_ns))
            .set("complete", Json::Bool(true)))
        .set("balances", Json::array(balances))
        .set("positions", Json::array(positions))
        .set("settlements", Json::array(Vec::new()))))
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
