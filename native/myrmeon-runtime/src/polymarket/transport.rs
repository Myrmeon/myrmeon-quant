//! Native CLOB orders. The scope and funds come from Service.
//! CLOB status and finalized on-chain fills are independent witnesses.
use super::{
    clob::Clob,
    invalid, market_outcomes, receipt,
    signing::{eoa_address, signed_order_for_intent, wire_amounts, OrderKind, OrderTarget, OrderTerms},
    wallet::{Kind, Polygon, Wallet},
    OutcomeAsset,
};
use crate::{
    adapter::VenueAdapterEvent,
    credentials::{Lease, Reference},
    gateway::{FirstWrite, VenueTransport},
    jsonutil,
    native_http::Pending,
    protocol,
    service::ServiceConfig,
};
use alloy_primitives::{Address, B256};
use myrmeon_core::{
    error::Result,
    event::{BuyBudget, VenueReport, VenueReportKind as K},
    fixed::{Bps, Cash, Price, Qty, SCALE},
    ids::{AccountId, AssetId, Digest, InstrumentId, Mode, Product, Side, VenueId},
    json::Json,
    native_order::NativeOrder,
    oms::OrderState,
    time::{LogicalTime, TimelineId},
};
use k256::ecdsa::SigningKey;
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

#[cfg(test)]
use std::{sync::mpsc, thread};

const OWNER: &str = "00000000-0000-0000-0000-000000000000";
type Sink = Arc<dyn Fn(VenueAdapterEvent) -> bool + Send + Sync>;
fn now_ms() -> Result<u64> {
    u64::try_from(jsonutil::now_ns() / 1_000_000)
        .map_err(|_| invalid("wall clock before Unix epoch"))
}
fn field<'a>(j: &'a Json, k: &str) -> Result<&'a Json> {
    j.get(k).ok_or_else(|| invalid(k))
}
fn array<'a>(j: &'a Json, k: &str) -> Result<&'a [Json]> {
    field(j, k)?
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| invalid(k))
}
fn endpoint(j: &Json, k: &str) -> Result<SocketAddr> {
    let addr: SocketAddr = j
        .str_field(k)?
        .parse()
        .map_err(|_| invalid("numeric local address required"))?;
    if !addr.ip().is_loopback() || addr.port() == 0 {
        return Err(invalid("controlled endpoint requires loopback"));
    }
    Ok(addr)
}

struct Client {
    live: bool,
    credential: Option<Lease>,
    clob: Clob,
    rpc_url: String,
    rpc: ureq::Agent,
    key: SigningKey,
    wallet: Wallet,
    venue: VenueId,
    account: AccountId,
    timeline: TimelineId,
    claims: BTreeMap<InstrumentId, (OutcomeAsset, Price)>,
    rolling_claims: std::sync::RwLock<BTreeMap<InstrumentId,(OutcomeAsset,Price)>>,
    ticket_fees: std::sync::RwLock<BTreeMap<InstrumentId, Bps>>,
    claim_fees: BTreeMap<InstrumentId, Bps>,
    fee_bps: Bps,
    order_identities: PathBuf,
    sink: Sink,
    stopping: AtomicBool,
    active: AtomicUsize,
    capacity: usize,
    poll: Duration,
}
struct Permit(Arc<Client>);
impl Drop for Permit {
    fn drop(&mut self) { self.0.active.fetch_sub(1, Ordering::AcqRel); }
}

pub(crate) struct Transport {
    scheduler: crate::reconciliation::Scheduler,
    client: Arc<Client>,
    addr: String,
    capability: String,
}
#[derive(Default)]
struct Pages {
    cursor: Option<String>,
    seen: BTreeSet<String>,
}
#[derive(Default)]
struct RecoveryScan {
    pages: Pages,
    pending: std::collections::VecDeque<B256>,
    inspected: BTreeSet<B256>,
    last_page: bool,
    found: Option<(B256, B256)>,
}

struct Tracked {
    client_id: String,
    order: B256,
    metadata: B256,
    claim: OutcomeAsset,
    side: Side,
    price: Price,
    requested: Qty,
    maker_units: u128,
    terms: OrderTerms,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum OrderStatus {
    Open,
    Matched,
    Canceled,
    Expired,
}

fn terminal_kind(kind: OrderKind, status: OrderStatus, full: bool, qty: Qty) -> Result<K> {
    match (kind, status, full) {
        (_, OrderStatus::Matched, true) => Ok(K::FilledCumulative),
        (OrderKind::Fak, OrderStatus::Matched, false) => Ok(K::Canceled),
        (OrderKind::Fok, OrderStatus::Canceled, false) if !qty.is_zero() => {
            Err(invalid("FOK transaction contradicts all-or-none execution"))
        }
        (_, OrderStatus::Canceled, _) => Ok(K::Canceled),
        (_, OrderStatus::Expired, _) => Ok(K::Expired),
        _ => Err(invalid("CLOB reports a full match without fully settled size")),
    }
}

fn placement_result(order: B256, terms: OrderTerms, status: u16, body: &Json, reused: bool) -> (K, Option<String>) {
    let id = body.get("orderID").and_then(Json::as_str).unwrap_or_default();
    let verified_id = id.parse::<B256>().ok() == Some(order);
    let success = body.get("success").and_then(Json::as_bool);
    if status == 200
        && success == Some(true)
        && verified_id
        && matches!(body.get("status").and_then(Json::as_str), Some("live" | "matched" | "delayed" | "unmatched"))
    {
        return (K::Accepted, None);
    }
    let reason = if status == 200 && success == Some(false) {
        body.get("errorMsg").and_then(Json::as_str)
    } else if status == 400 && success != Some(true) {
        body.get("error").and_then(Json::as_str)
    } else {
        None
    };
    // Only emit fixed tags. A free-form response may contain private details.
    let tag = match reason {
        Some("not enough balance / allowance") => "BALANCE_OR_ALLOWANCE",
        Some("invalid expiration") if terms.kind == OrderKind::Gtd => "INVALID_EXPIRATION",
        Some("invalid post-only order: order crosses book") if terms.post_only => "POST_ONLY_WOULD_CROSS",
        Some("order couldn't be fully filled. FOK orders are fully filled or killed.") if terms.kind == OrderKind::Fok => "FOK_NOT_FILLED",
        Some("no orders found to match with FAK order. FAK orders are partially filled or killed if no match is found.") if terms.kind == OrderKind::Fak => "FAK_NO_MATCH",
        _ => return (K::Unknown, None),
    };
    if rejection_bound(verified_id, id, reused) {
        (K::Rejected, Some(format!("polymarket:reject:{status}:{tag}")))
    } else {
        (K::Unknown, None)
    }
}

fn rejection_bound(verified_id: bool, id: &str, reused: bool) -> bool {
    verified_id || (!reused && id.is_empty())
}

#[test]
fn rejection_provenance_requires_exact_terms_identity_and_whitelisted_text() {
    let order = B256::repeat_byte(7);
    let body = Json::object().set("error", Json::str("not enough balance / allowance"));
    assert_eq!(placement_result(order, OrderTerms::FAK, 400, &body, false),
        (K::Rejected, Some("polymarket:reject:400:BALANCE_OR_ALLOWANCE".into())));
    for (status, row, reused) in [
        (400, body.clone(), true),
        (400, body.clone().set("orderID", Json::str("other")), false),
        (403, body.clone(), false),
        (400, body.clone().set("success", Json::Bool(true)), false),
        (400, body.set("error", Json::str("not enough balance / allowance: private")), false),
    ] {
        assert_eq!(placement_result(order, OrderTerms::FAK, status, &row, reused), (K::Unknown, None));
    }
    for (terms, text, tag) in [
        (OrderTerms::new(OrderKind::Fok, None, false).unwrap(), "order couldn't be fully filled. FOK orders are fully filled or killed.", "FOK_NOT_FILLED"),
        (OrderTerms::FAK, "no orders found to match with FAK order. FAK orders are partially filled or killed if no match is found.", "FAK_NO_MATCH"),
        (OrderTerms::new(OrderKind::Gtd, Some(1), false).unwrap(), "invalid expiration", "INVALID_EXPIRATION"),
        (OrderTerms::new(OrderKind::Gtc, None, true).unwrap(), "invalid post-only order: order crosses book", "POST_ONLY_WOULD_CROSS"),
    ] {
        let row = Json::object().set("success", Json::Bool(false))
            .set("orderID", Json::str(format!("{order:#x}"))).set("errorMsg", Json::str(text));
        assert_eq!(placement_result(order, terms, 200, &row, true),
            (K::Rejected, Some(format!("polymarket:reject:200:{tag}"))));
        let wrong = OrderTerms::new(OrderKind::Gtc, None, false).unwrap();
        assert_eq!(placement_result(order, wrong, 200, &row, true), (K::Unknown, None));
    }
}

#[test]
fn late_unbound_rejection_cannot_retire_a_reused_order() {
    assert!(!rejection_bound(false, "", true));
    assert!(!rejection_bound(false, "other", true));
    assert!(!rejection_bound(false, "other", false));
    assert!(rejection_bound(true, "current", true));
    assert!(rejection_bound(false, "", false));
}

fn order_terms(native: Option<&NativeOrder>) -> Result<OrderTerms> {
    match native {
        Some(order) => OrderTerms::new(
            OrderKind::parse(&order.order_type)?,
            order.expiration,
            order.post_only.unwrap_or(false),
        ),
        None => Ok(OrderTerms::FAK),
    }
}

fn order_target(
    terms: OrderTerms,
    side: Side,
    quantity: Qty,
    budget: Option<BuyBudget>,
) -> Result<OrderTarget> {
    match (terms.kind.rests(), side, budget) {
        (true, _, None) | (false, Side::Sell, None) if quantity.is_positive() => {
            Ok(OrderTarget::Shares(side, quantity))
        }
        (false, Side::Buy, Some(b)) if quantity.is_zero() => {
            Ok(OrderTarget::BuyCollateral(b.max_principal))
        }
        _ => Err(invalid("CLOB order unit does not match financial approval")),
    }
}

impl Transport {
    #[cfg(feature="interval")]
    pub(crate) fn verify_rolling_opening(&self, pair:&myrmeon_core::core::IntervalPair, rows:&Json)->Result<()> {
        let client=&self.client;
        if !client.live {return Ok(())}
        let claims=rows.as_array().filter(|v|v.len()==2).ok_or_else(||invalid("rolling pair claims"))?;
        let polygon=Polygon{agent:&client.rpc,url:&client.rpc_url};
        polygon.check_chain()?;
        for (i,row) in claims.iter().enumerate(){
            let claim=market_outcomes(field(row,"market")?)?.into_iter()
                .find(|c|c.asset_id==pair.assets[i] && c.instrument==pair.instruments[i])
                .ok_or_else(||invalid("rolling claim identity"))?;
            self.verify_claim_terms(&claim,Price::parse(row.str_field("tick_size")?)?)?;
            let path=client.wallet.balance_path(claim.route()?.allowance_asset,Some(&claim.asset_id));
            if client.clob_get(&path)?.str_field("balance")?!="0"
                || polygon.position(client.wallet,&claim)?.to_string()!="0" {
                return Err(invalid("new outcome requires clean opening inventory"));
            }
        }
        let page=client.clob_get("/data/orders")?;
        if !matches!(page.str_field("next_cursor")?,"LTE="|""){return Err(invalid("incomplete order coverage"));}
        for row in array(&page,"data")?{
            if pair.assets.iter().any(|a|row.str_field("asset_id")==Ok(a.as_str())) || row.str_field("asset_id").is_err(){
                return Err(invalid("new outcome opening orders not reconciled"));
            }
        }
        Ok(())
    }
    #[cfg(feature="interval")]
    pub(crate) fn extend_rolling(&self,pair:&myrmeon_core::core::IntervalPair,rows:&Json)->Result<()> {
        let claims=rows.as_array().filter(|v|v.len()==2).ok_or_else(||invalid("controlled pair claims"))?;
        let mut extra=self.client.rolling_claims.write().map_err(|_|invalid("rolling claim lock"))?;
        let mut additions=BTreeMap::new();
        for (i,row) in claims.iter().enumerate(){
            let claim=market_outcomes(field(row,"market")?)?.into_iter().find(|c|c.asset_id==pair.assets[i] && c.instrument==pair.instruments[i])
                .ok_or_else(||invalid("rolling market binding"))?;
            claim.route()?;
            if claim.version==super::MarketVersion::PositionManager { super::positions::v2_condition(&claim)?; }
            let tick=Price::parse(row.str_field("tick_size")?)?;
            if !tick.is_positive() || tick.raw()>=SCALE as i64 || row.int_field("fee_upper_bps")?!=self.client.fee_bps.0
                || row.str_field("asset_id")?!=claim.asset_id || self.client.claims.contains_key(&claim.instrument) || extra.contains_key(&claim.instrument) {
                return Err(invalid("invalid rolling claim terms"))
            }
            additions.insert(claim.instrument.clone(),(claim,tick));
        }
        extra.extend(additions);
        Ok(())
    }
    fn ticket_terms(&self, id: &InstrumentId, row: &Json) -> Result<(OutcomeAsset, Price, Bps)> {
        let asset = row.str_field("asset_id")?;
        let claim = market_outcomes(field(row, "market")?)?.into_iter()
            .find(|c| c.instrument == *id && c.asset_id == asset)
            .ok_or_else(|| invalid("ticket outcome binding"))?;
        claim.route()?;
        if claim.version == super::MarketVersion::PositionManager {
            super::positions::v2_condition(&claim)?;
        }
        let tick = Price::parse(row.str_field("tick_size")?)?;
        let fee = Bps::new(row.int_field("fee_upper_bps")?)?;
        if !tick.is_positive() || tick.raw() >= SCALE as i64
            || self.client.claims.values().any(|(other,_)| other.asset_id == asset || other.instrument == *id) {
            return Err(invalid("ticket conflicts with static market"));
        }
        let extras = self.client.rolling_claims.read().map_err(|_| invalid("claim lock"))?;
        if !extras.contains_key(id) && self.client.claims.len() + extras.len() >= 576 {
            return Err(invalid("account observation capacity exceeded"));
        }
        if extras.iter().any(|(key, (c, t))| {
            if key == id { c != &claim || *t != tick } else { c.asset_id == asset }
        }) {
            return Err(invalid("conflicting ticket asset or price grid"));
        }
        Ok((claim, tick, fee))
    }

    // Called by the authenticated contract verifier, never on the writer or
    // economic event loop. No network access during Journal application.
    pub(crate) fn verify_ticket_market(&self, id: &InstrumentId, row: &Json) -> Result<()> {
        let (claim, tick, fee) = self.ticket_terms(id, row)?;
        let client = &self.client;
        if client.live { self.verify_terms_with_ceiling(&claim, tick, fee)?; }
        if let Some(old) = client.ticket_fees.read().map_err(|_| invalid("ticket fee lock"))?.get(id) {
            if *old != fee { return Err(invalid("ticket fee binding changed")); }
            return Ok(());
        }
        let polygon = Polygon { agent: &client.rpc, url: &client.rpc_url };
        polygon.check_chain()?;
        let path = client.wallet.balance_path(claim.route()?.allowance_asset, Some(&claim.asset_id));
        if client.clob_get(&path)?.str_field("balance")? != "0"
            || polygon.position(client.wallet, &claim)?.to_string() != "0" {
            return Err(invalid("new ticket outcome already has inventory to reconcile"));
        }
        let page = client.clob_get("/data/orders")?;
        if !matches!(page.str_field("next_cursor")?, "LTE=" | "") {
            return Err(invalid("incomplete opening order coverage"));
        }
        for order in array(&page, "data")? {
            if order.str_field("asset_id")? == claim.asset_id {
                return Err(invalid("unreconciled orders on the new ticket outcome"));
            }
        }
        Ok(())
    }

    // On recovery inventory can be nonzero. The normal recovery witness and
    // account watcher reconcile it, never reset balances to the opening value.
    pub(crate) fn install_ticket_market(&self, id: &InstrumentId, row: &Json) -> Result<()> {
        let (claim, tick, fee) = self.ticket_terms(id, row)?;
        let mut claims = self.client.rolling_claims.write().map_err(|_| invalid("claim lock"))?;
        let mut fees = self.client.ticket_fees.write().map_err(|_| invalid("ticket fee lock"))?;
        if fees.get(id).is_some_and(|old| *old != fee) {
            return Err(invalid("conflicting ticket fee evidence"));
        }
        fees.insert(id.clone(), fee);
        claims.insert(id.clone(), (claim, tick));
        Ok(())
    }

    fn rolling_claim(&self,id:&InstrumentId)->Result<(OutcomeAsset,Price)>{
        self.client.rolling_claims.read().ok().and_then(|extra|extra.get(id).cloned()).ok_or_else(||invalid("unregistered claim"))
    }

    pub(crate) fn redemption_wallet(&self) -> Address {
        self.client.wallet.funder
    }

    pub(crate) fn redemption_outcome(&self, instrument: &InstrumentId) -> Result<&OutcomeAsset> {
        self.client.claims.get(instrument).map(|(claim, _)| claim)
            .ok_or_else(|| invalid("redemption outcome outside the lane"))
    }

    pub(crate) fn redemption_resolution(&self, outcomes: &[OutcomeAsset]) -> Result<Json> {
        super::positions::observe_resolution(outcomes, self.redemption_wallet(),
            |method, params| self.client.read_rpc(method, params))
    }

    pub(crate) fn redemption_receipt(
        &self, outcomes: &[OutcomeAsset], asset: &OutcomeAsset, transaction: B256,
    ) -> Result<Json> {
        super::positions::observe_redemption_transaction(outcomes, &asset.asset_id, self.redemption_wallet(),
            transaction, |method, params| self.client.read_rpc(method, params))
    }

    pub(crate) fn controlled_redemption_sender(
        &self, config: &Json, identity_root: &Path,
    ) -> Result<super::redemption_tx::Sender> {
        if self.client.live {
            return Err(invalid("production Polygon redemption sender unavailable"));
        }
        let endpoint = endpoint(config, "tls_addr")?;
        let ca = std::fs::read(config.str_field("ca_der")?)
            .map_err(|_| invalid("cannot read Polygon redemption peer certificate"))?;
        super::redemption_tx::Sender::controlled(endpoint, ca, Duration::from_secs(5),
            identity_root, self.client.wallet, self.client.key.clone())
    }

    pub(crate) fn new(service: &ServiceConfig, cfg: &Json, sink: Sink) -> Result<Arc<Self>> {
        if service.product != Product::PredictionClaim
            || !service.mode.uses_native_venue()
            || service.quote != "pUSD"
            || service.venue_name != "polymarket"
            || service.base != service.instrument
        {
            return Err(invalid("controlled product/financial scope"));
        }
        let live = service.mode == Mode::Live;
        let rpc_url = if live {
            let uri = cfg.str_field("polygon_rpc_url")?.parse::<ureq_proto::http::Uri>().map_err(|_|invalid("invalid Polygon RPC URL"))?;
            if uri.scheme_str() != Some("https") || uri.authority().is_none_or(|host| host.as_str().contains('@')) { return Err(invalid("HTTPS Polygon RPC required")); }
            uri.to_string()
        } else { format!("http://{}/", endpoint(cfg, "polygon_rpc_addr")?) };

        let millis = |k: &str, default: u64| -> Result<Duration> {
            let n = match cfg.get(k) {
                Some(_) => u64::try_from(cfg.int_field(k)?).map_err(|_| invalid(k))?,
                None => default,
            };
            if n == 0 {
                return Err(invalid(k));
            }
            Ok(Duration::from_millis(n))
        };
        let timeout = millis("timeout_ms", 5000)?;
        let poll = millis("reconciliation_poll_ms", 1000)?;
        let want = std::iter::once(service.instrument.as_str())
            .chain(service.spot_instruments.keys().map(String::as_str))
            .collect::<BTreeSet<_>>();
        let mut claims = BTreeMap::new();
        let mut claim_fees = BTreeMap::new();
        for row in array(cfg, "claims")? {
            let aid = row.str_field("asset_id")?;
            let claim = market_outcomes(field(row, "market")?)?
                .into_iter()
                .find(|a| a.asset_id == aid)
                .ok_or_else(|| invalid("unbound execution asset"))?;
            claim.route()?;
            if claim.version == super::MarketVersion::PositionManager {
                super::positions::v2_condition(&claim)?;
            }
            let tick = Price::parse(row.str_field("tick_size")?)?;
            let fee = Bps::new(row.int_field("fee_upper_bps")?)?;
            claim_fees.insert(claim.instrument.clone(), fee);
            // The peer's explicit maximum is part of the trusted, local financial fixture.
            if !tick.is_positive()
                || tick.raw() >= SCALE as i64
                || fee.0 > service.fee_bps.0
                || (fee != service.fee_bps && !service.personal_books())
                || !want.contains(claim.instrument.as_str())
                || claims
                    .insert(claim.instrument.clone(), (claim, tick))
                    .is_some()
            {
                return Err(invalid(
                    "market rule, bound instrument or fee authorization mismatch",
                ));
            }
        }
        if claims.len() != want.len() {
            return Err(invalid("missing approved native outcome binding"));
        }
        let rpc = ureq::Agent::new_with_config(
            ureq::config::Config::builder()
                .proxy(if live {crate::exchange_network::http_proxy().map_err(|_| invalid("invalid exchange proxy"))?} else {None})
                .max_redirects(0)
                .timeout_global(Some(timeout))
                .build(),
        );
        let reference = Reference::parse(cfg)?;
        let mut credential = reference.as_ref().map(|r| r.load(service)).transpose()?;
        let (key, wallet, clob, addr) = if live {
            let credential = credential.as_mut().ok_or_else(||invalid("LIVE Polymarket credential required"))?;
            let key = super::clob::live_key(credential.secret("private_key")?)?;
            let wallet = credential.wallet.ok_or_else(|| invalid("LIVE wallet binding required"))?;
            let clob = Clob::official(format!("{:#x}", wallet.signer), credential.secret("api_key")?.to_owned(), super::clob::live_secret(credential.secret("api_secret")?)?,
                credential.secret("passphrase")?.to_owned(), timeout).map_err(|_|invalid("CLOB TLS configuration"))?;
            credential.clear_material();
            (key, wallet, clob, "clob.polymarket.com".to_owned())
        } else {
            let (mut key_seed, owner, secret, phrase) = if let Some(credential) = credential.as_mut() {
                let data = (
                    *Digest::of(credential.secret("wallet_seed")?.as_bytes()).as_bytes(),
                    credential.secret("api_key")?.to_owned(),
                    credential.secret("api_secret")?.as_bytes().to_vec(),
                    credential.secret("passphrase")?.to_owned(),
                );
                credential.clear_material();
                data
            } else {
                (
                    *Digest::of(b"Myrmeon public Polymarket EOA vector 2026").as_bytes(),
                    OWNER.into(),
                    b"public-fixture-only".to_vec(),
                    "local-verification".into(),
                )
            };
            let parsed_key = SigningKey::from_slice(&key_seed).map_err(|_| invalid("invalid controlled EOA seed"));
            zeroize::Zeroize::zeroize(&mut key_seed);
            let key = parsed_key?;
            let wallet = credential.as_ref().and_then(|credential| credential.wallet)
                .unwrap_or_else(|| Wallet::eoa(eoa_address(&key)));
            let addr = endpoint(cfg, "addr")?;
            let cert = std::fs::read(cfg.str_field("ca_der")?)
                .map_err(|_| invalid("cannot read local CLOB peer CA"))?;
            let clob = Clob::controlled(
                addr,
                cert,
                wallet.signer.to_checksum(None),
                owner,
                secret,
                phrase,
                timeout,
            )
            .map_err(|e| invalid(&e.to_string()))?;
            (key, wallet, clob, addr.to_string())
        };
        if let Some(credential) = &credential {
            let observed = format!("{:#x}", wallet.funder);
            credential.require_scope(&observed)?;
            if live || wallet.kind != Kind::Eoa {
                super::clob::verify_wallet(wallet, &key, &clob, Some(&Polygon { agent: &rpc, url: &rpc_url }))?;
            } else {
                if eoa_address(&key) != wallet.signer { return Err(invalid("controlled wallet signer mismatch")); }
                clob.verify_eoa(&key, now_ms()? / 1000).map_err(|_| invalid("EOA account verification failed"))?;
            }
            credential.confirm(&observed)?;
        }
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).map_err(|_| invalid("writer randomness"))?;
        let capability = format!("polymarket-local-{}", myrmeon_core::sha256::hex(&nonce));
        Ok(Arc::new(Self {
            scheduler: crate::reconciliation::Scheduler::new().map_err(|_| invalid("reconciliation pool"))?,
            client: Arc::new(Client {
                live,
            credential,
                clob,
                rpc_url,
                rpc,
                key,
                wallet,
                venue: VenueId::new(&service.venue_name)?,
                account: AccountId::new(&service.account)?,
                timeline: TimelineId::new(&service.timeline)?,
                claims,
                rolling_claims:Default::default(),
                ticket_fees:Default::default(),
            claim_fees,
            fee_bps: service.fee_bps,
            order_identities: service.status_file.with_extension("polymarket-orders"),
                sink,
                stopping: AtomicBool::new(false),
                active: AtomicUsize::new(0),
                capacity: crate::reconciliation::capacity(),
                poll,
            }),
            addr,
            capability,
        }))
    }

    pub(crate) fn watch(self:&Arc<Self>)->crate::account_watch::Read {
        let owner=Arc::downgrade(&self.client);
        Box::new(move|retired|{
            use crate::account_watch::{Snapshot,unavailable};
            let client=owner.upgrade().ok_or_else(unavailable)?;
            // Snapshot the registered asset set under its local lock, then release
            // it before remote reads. Incomplete coverage cannot refresh trust.
            let mut claims=client.claims.clone();
            {
                let extra=client.rolling_claims.read().map_err(|_|unavailable())?;
                if (extra.is_empty() && claims.len()>32) || claims.len()+extra.len()>576 || retired.iter().any(|id| InstrumentId::new(id).map_or(true,|key|!extra.contains_key(&key))) {return Err(unavailable());}
                claims.extend(extra.clone());
            }
            let polygon=Polygon{agent:&client.rpc,url:&client.rpc_url};
            polygon.check_chain()?;
            let block=polygon.request("eth_getBlockByNumber",vec![Json::str("finalized"),Json::Bool(false)])?;
            let number=block.str_field("number")?;
            if !number.starts_with("0x") || block.str_field("hash")?.len()!=66 {return Err(unavailable());}
            let mut snapshot=Snapshot::default();
            let mut balance=|name:&str,asset:Option<&OutcomeAsset>|->Result<()>{
                let (kind,token)=if let Some(claim)=asset{(claim.route()?.allowance_asset,Some(&claim.asset_id))}else{("COLLATERAL",None)};
                let path=client.wallet.balance_path(kind,token.map(|id|id.as_str()));
                let row=client.clob_get(&path)?;
                let units=polygon.finalized_units(client.wallet,asset,number)?;
                if units.to_string()!=row.str_field("balance")?{return Err(unavailable());}
                let amount=units.to_string().parse::<i128>().ok().and_then(|v|v.checked_mul(100)).ok_or_else(unavailable)?;
                snapshot.balance(name,Cash::from_raw(amount),Cash::ZERO)
            };
            balance("pUSD",None)?;
            // Keep the full order identity map. Missing or disputed claims fail the entire cut.
            let covered:Vec<_>=claims.iter().filter(|(id,_)| !retired.contains(id.as_str())).collect();
            for batch in covered.chunks(32){
                for (symbol,(claim,_)) in batch {balance(symbol.as_str(),Some(claim))?;}
            }
            snapshot.retired=retired;
            let page=client.clob_get("/data/orders")?;
            if !matches!(page.str_field("next_cursor")?,"LTE="|""){return Err(unavailable());}
            for row in array(&page,"data")?{
                let asset=row.str_field("asset_id")?;
                if let Some((symbol,_))=claims.iter().find(|(_, (claim,_))|claim.asset_id==asset){
                    snapshot.order(symbol.as_str(),row.str_field("id")?)?;
                }
            }
            let check=polygon.request("eth_getBlockByNumber",vec![Json::str(number),Json::Bool(false)])?;
            if check.str_field("hash")?!=block.str_field("hash")?{return Err(unavailable());}
            if client.claims.len()+client.rolling_claims.read().map_err(|_|unavailable())?.len()!=claims.len(){return Err(unavailable());}
            Ok(snapshot)
        })
    }

    pub(crate) fn verify_live_opening(&self, service: &ServiceConfig) -> Result<()> {
        let client = &self.client;
        if client.read_rpc("eth_chainId", vec![])?.as_str() != Some("0x89") { return Err(invalid("Polygon mainnet RPC required")); }
        let orders = client.clob_get("/data/orders")?;
        let no_orders = if let Some(rows) = orders.as_array() { rows.is_empty() } else {
            array(&orders, "data")?.is_empty() && matches!(orders.str_field("next_cursor")?, "LTE=" | "")
        };
        if !no_orders { return Err(invalid("existing or unverified CLOB orders require reconciliation")); }
        let mut opening: BTreeMap<_,_> = service.balances.iter().cloned().collect();
        let amount = |balance: &Json| -> Result<Cash> {
            let units: i128 = balance.str_field("balance")?.parse::<u128>().ok()
                .and_then(|v|i128::try_from(v).ok()).and_then(|v|v.checked_mul(100)).ok_or_else(||invalid("invalid CLOB balance"))?;
            Ok(Cash::from_raw(units))
        };
        let cash = client.clob_get(&client.wallet.balance_path("COLLATERAL", None))?;
        if opening.remove("pUSD").unwrap_or(Cash::ZERO) != amount(&cash)? { return Err(invalid("opening collateral differs from CLOB")); }
        let polygon = Polygon { agent: &client.rpc, url: &client.rpc_url };
        if (service.capital_management || client.wallet.kind != Kind::Eoa)
            && polygon.collateral(client.wallet)?.to_string() != cash.str_field("balance")? {
            return Err(invalid("opening collateral differs from the Polygon funding wallet"));
        }
        for (symbol, (claim,tick)) in &client.claims {
            if client.live { self.verify_claim_terms(claim, *tick)?; }
            let route = claim.route()?;
            let position = client.clob_get(&client.wallet.balance_path(route.allowance_asset, Some(&claim.asset_id)))?;
            if amount(&position)? != opening.remove(symbol.as_str()).unwrap_or(Cash::ZERO) { return Err(invalid("opening outcome balance differs from CLOB")); }
            if (service.capital_management || client.wallet.kind != Kind::Eoa)
                && polygon.position(client.wallet, claim)?.to_string() != position.str_field("balance")? {
                return Err(invalid("opening outcome balance differs from the Polygon funding wallet"));
            }

        }
        if opening.values().any(|q| *q != Cash::ZERO) { return Err(invalid("opening asset outside observed claim set")); }
        Ok(())
    }

    fn verify_claim_terms(&self, claim: &OutcomeAsset, tick: Price) -> Result<()> {
        self.verify_terms_with_ceiling(claim, tick,
            *self.client.claim_fees.get(&claim.instrument).unwrap_or(&self.client.fee_bps))
    }

    fn verify_terms_with_ceiling(&self, claim: &OutcomeAsset, tick: Price, ceiling: Bps) -> Result<()> {
        let client = &self.client;
        let raw = crate::native_http::public_document(&client.rpc,
            &format!("https://gamma-api.polymarket.com/markets/{}", claim.market_id))
            .map_err(|_| invalid("authoritative Gamma market unavailable"))?;
        if !market_outcomes(&raw)?.contains(claim) || !raw.bool_field("acceptingOrders")? || raw.bool_field("closed")? {
            return Err(invalid("approved claim differs from active Gamma market"));
        }
        let tick_doc = crate::native_http::public_document(&client.rpc,
            &format!("https://clob.polymarket.com/tick-size?token_id={}", claim.asset_id))
            .map_err(|_| invalid("CLOB price grid unavailable"))?;
        if Price::parse(tick_doc.str_field("minimum_tick_size")?)? != tick {
            return Err(invalid("CLOB price grid changed"));
        }
        if raw.bool_field("feesEnabled")? {
            let schedule = field(&raw, "feeSchedule")?;
            let rate = field(schedule, "rate")?;
            let rate = Cash::parse(&rate.as_str().map(str::to_owned).unwrap_or_else(|| rate.canonical_string()))?;
            if schedule.int_field("exponent")? < 1 || rate.is_negative()
                || rate.raw() > i128::from(ceiling.0) * (SCALE / 10_000) {
                return Err(invalid("CLOB fees exceed authorized reserve model"));
            }
        }
        Ok(())
    }

    pub(crate) fn verify_capital_claim_funding(&self, _service: &ServiceConfig) -> Result<()> {
        let client = &self.client;
        if client.read_rpc("eth_chainId", vec![])?.as_str() != Some("0x89") {
            return Err(invalid("Polygon mainnet RPC required"));
        }
        let polygon = Polygon { agent: &client.rpc, url: &client.rpc_url };
        let cash = client.clob_get(&client.wallet.balance_path("COLLATERAL", None))?;
        if polygon.collateral(client.wallet)?.to_string() != cash.str_field("balance")? {
            return Err(invalid("CLOB collateral differs from the Polygon funding wallet"));
        }
        for (claim, tick) in client.claims.values() {
            if client.live { self.verify_claim_terms(claim, *tick)?; }
            let route = claim.route()?;
            let position = client.clob_get(&client.wallet.balance_path(route.allowance_asset, Some(&claim.asset_id)))?;
            if polygon.position(client.wallet, claim)?.to_string() != position.str_field("balance")? {
                return Err(invalid("CLOB outcome differs from the Polygon funding wallet"));
            }
        }
        Ok(())
    }

    pub(crate) fn bind_live_origin(&self, fresh: bool, opening: myrmeon_core::ids::Digest) -> Result<()> {
        self.client.credential.as_ref().ok_or_else(||invalid("missing LIVE account"))?.bind_live_origin(fresh, opening)
    }

    pub(crate) fn credentials_allow_writes(&self) -> bool {
        self.client.credential.as_ref().is_none_or(|key| key.can_write)
    }

    pub(crate) fn resume_observations(&self, core: &myrmeon_core::core::EconomicCore) -> Result<()> {
        for (_, entry) in core
            .orders()
            .filter(|(_, o)| o.is_open() || !o.terminal_fills_complete())
        {
            let extra;
            let (claim,tick)=match self.client.claims.get(&entry.instrument){
                Some(row)=>row,
                None=>{ extra=self.rolling_claim(&entry.instrument)?; &extra }
            };
            let qty = myrmeon_core::ledger::cash_to_qty(entry.qty)?;
            let terms = order_terms(entry.native_order.as_ref())?;
            let target = order_target(terms, entry.side, qty, entry.buy_budget)?;
            let (_, maker_units, _) = wire_amounts(target, entry.price, *tick)?;
            let client_id = entry.client_order_id.as_str().to_owned();
            let metadata = entry
                .id
                .hex()
                .parse::<B256>()
                .map_err(|_| invalid("economic intent"))?;
            let recorded = entry
                .venue_order_id
                .as_deref()
                .and_then(|id| id.parse::<B256>().ok())
                .filter(|id| *id != B256::ZERO);
            let prepared = if entry.native_order.is_some() {
                self.client.prepared_identity(metadata, &client_id, &entry.instrument)?
            } else {
                None
            };
            if recorded.zip(prepared).is_some_and(|(a, b)| a != b) {
                return Err(invalid("durable CLOB identity disagrees with the economic journal"));
            }
            let native = recorded.or(prepared);
            let accepted = recorded.is_some()
                && !matches!(entry.state, OrderState::Unknown | OrderState::Sent | OrderState::Installed);
            let side = entry.side;
            let price = entry.price;
            let claim = claim.clone();
            crate::reconciliation::reserve(&self.client.active, self.client.capacity, true)
                .map_err(|_| invalid("CLOB recovery counter overflow"))?;
            let permit = Permit(self.client.clone());
            Client::schedule(&self.scheduler, permit, Tracked {
                client_id, order: native.unwrap_or(B256::ZERO), metadata, claim, side, price,
                requested: qty, maker_units, terms,
            }, None, None, accepted);
        }
        Ok(())
    }
}

impl Client {
    fn reserve(self: &Arc<Self>) -> io::Result<Permit> {
        crate::reconciliation::reserve(&self.active, self.capacity, false)?;
        Ok(Permit(self.clone()))
    }

    fn identity_path(&self, metadata: B256) -> PathBuf {
        self.order_identities.join(format!("{metadata:x}.json"))
    }

    fn identity_scope(&self, client_id: &str, instrument: &InstrumentId) -> Json {
        Json::object()
            .set("account", Json::str(self.account.as_str()))
            .set("funder", Json::str(format!("{:#x}", self.wallet.funder)))
            .set("client_order_id", Json::str(client_id))
            .set("instrument", Json::str(instrument.as_str()))
    }

    fn prepared_identity(&self, metadata: B256, client_id: &str, instrument: &InstrumentId) -> Result<Option<B256>> {
        let raw = match std::fs::read_to_string(self.identity_path(metadata)) {
            Ok(raw) => raw,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(invalid(&format!("read prepared CLOB identity: {e}"))),
        };
        let row = Json::parse(&raw)?;
        if row.get("scope") != Some(&self.identity_scope(client_id, instrument))
            || row.str_field("metadata")? != format!("{metadata:#x}")
        {
            return Err(invalid("prepared CLOB identity is outside the requested economic scope"));
        }
        row.str_field("order_hash")?.parse::<B256>().ok().filter(|h| *h != B256::ZERO)
            .map(Some).ok_or_else(|| invalid("invalid prepared CLOB order hash"))
    }

    fn save_identity(&self, t: &Tracked) -> Result<()> {
        if self.prepared_identity(t.metadata, &t.client_id, &t.claim.instrument)?.is_some() {
            return Err(invalid("CLOB submission for this economic order was already prepared"));
        }
        let row = Json::object()
            .set("scope", self.identity_scope(&t.client_id, &t.claim.instrument))
            .set("metadata", Json::str(format!("{:#x}", t.metadata)))
            .set("order_hash", Json::str(format!("{:#x}", t.order)));
        jsonutil::save_durable(&self.identity_path(t.metadata), &row)
    }

    fn report(&self, t: &Tracked, kind: K, when: i64) -> Result<VenueReport> {
        Ok(VenueReport {
            gross_quote: None,
            venue: self.venue.clone(),
            account: self.account.clone(),
            instrument: t.claim.instrument.clone(),
            venue_order_id: format!("{:#x}", t.order),
            client_order_id: t.client_id.clone(),
            native_trade_id: None,
            kind,
            qty: Qty::ZERO,
            price: Price::ZERO,
            fee: Cash::ZERO,
            fee_asset: AssetId::new("pUSD")?,
            time: LogicalTime::new(self.timeline.clone(), when),
            provenance: "polymarket:clob-observed".into(),
        })
    }
    fn verify_order_allowance(&self, claim: &OutcomeAsset, side: Side, amount: u128) -> Result<()> {
        use alloy_primitives::U256;
        let route = claim.route()?;
        let path = match side {
            Side::Buy => self.wallet.balance_path("COLLATERAL", None),
            Side::Sell => self.wallet.balance_path(route.allowance_asset, Some(&claim.asset_id)),
        };
        let snapshot = self.clob_get(&path)?;
        let allowances = field(&snapshot, "allowances")?.as_object().ok_or_else(|| invalid("invalid CLOB allowances"))?;
        let value = allowances.iter().find(|(address, _)| address.eq_ignore_ascii_case(route.exchange))
            .and_then(|(_, value)| value.as_str()).ok_or_else(|| invalid("exchange allowance missing"))?;
        let allowance = U256::from_str_radix(value, 10).map_err(|_| invalid("invalid CLOB allowance"))?;
        if allowance < U256::from(amount) { return Err(invalid("existing allowance does not cover approved order")); }
        Ok(())
    }

    fn read_rpc(&self, method: &str, params: Vec<Json>) -> Result<Json> {
        Polygon { agent: &self.rpc, url: &self.rpc_url }.request(method, params)
    }
    fn witness(&self, tx: B256, snapshot: &mut Option<(Json, Json)>) -> Result<Option<Json>> {
        // Coalesce only within one scan for one RPC binding. A newer receipt
        // beyond this finalized head remains pending until the next scan.
        let chain = match snapshot.as_ref() {
            Some((chain, _)) => chain.clone(),
            None => self.read_rpc("eth_chainId", vec![])?,
        };
        let r = self.read_rpc(
            "eth_getTransactionReceipt",
            vec![Json::str(format!("{tx:#x}"))],
        )?;
        if r == Json::Null {
            return Ok(None);
        }
        let head = match snapshot.as_ref() {
            Some((_, head)) => head.clone(),
            None => {
                let head = self.read_rpc("eth_getBlockByNumber", vec![Json::str("finalized"), Json::Bool(false)])?;
                *snapshot = Some((chain.clone(), head.clone()));
                head
            }
        };
        let block = self.read_rpc(
            "eth_getBlockByNumber",
            vec![Json::str(r.str_field("blockNumber")?), Json::Bool(false)],
        )?;
        let w = Json::object()
            .set("chain_id", chain)
            .set("receipt", r)
            .set("block", block)
            .set("finalized", head);
        Ok(Some(w))
    }
    fn finalized(&self, t: &Tracked, tx: B256, snapshot: &mut Option<(Json, Json)>) -> Result<(bool, Vec<VenueReport>)> {
        let Some(w) = self.witness(tx, snapshot)? else {
            return Ok((false, Vec::new()));
        };
        let obs = receipt::observe(&t.claim, self.wallet.funder, t.order, tx, &w)?;
        match obs.str_field("status")? {
            "FINALIZED_ORDER_FILL" => {}
            "TRANSACTION_REVERTED" | "NO_MATCHING_ORDER_LOG" => return Ok((true, Vec::new())),
            _ => return Ok((false, Vec::new())),
        }
        let when = obs
            .str_field("block_time_s")?
            .parse::<i64>()
            .ok()
            .and_then(|v| v.checked_mul(1_000_000_000))
            .ok_or_else(|| invalid("block time"))?;
        let mut out = Vec::new();
        for fill in array(&obs, "fills")? {
            if fill.str_field("metadata")? != format!("{:#x}", t.metadata)
                || Side::parse(fill.str_field("side")?)? != t.side
            {
                return Err(invalid(
                    "signed economic intent disagrees with finalized order",
                ));
            }
            let amount = |k: &str| -> Result<Cash> {
                let n = fill
                    .str_field(k)?
                    .parse::<i128>()
                    .ok()
                    .filter(|n| *n >= 0)
                    .and_then(|n| n.checked_mul(100))
                    .ok_or_else(|| invalid("chain amount outside economic range"))?;
                Ok(Cash::from_raw(n))
            };
            let gross = amount("gross_pusd_1e6")?;
            let shares = amount("shares_1e6")?;
            let mut report = self.report(t, K::PartiallyFilled, when)?;
            report.qty = myrmeon_core::ledger::cash_to_qty(shares)?;
            let px = myrmeon_core::fixed::scale_ratio(gross, SCALE, shares.raw(), false)?;
            report.price = Price::from_raw(
                i64::try_from(px.raw()).map_err(|_| invalid("execution price range"))?,
            );
            report.gross_quote = Some(gross);
            report.fee = amount("fee_pusd_1e6")?;
            report.native_trade_id = Some(fill.str_field("native_trade_id")?.into());
            report.provenance = "polymarket:finalized-polygon-order:header-time".into();
            out.push(report);
        }
        Ok((true, out))
    }
    fn clob_get(&self, path: &str) -> Result<Json> {
        let r = self
            .clob
            .get(path, now_ms()? / 1000)
            .map_err(|e| invalid(&e.to_string()))?;
        if r.status != 200 {
            return Err(invalid(&format!("read-only CLOB status {}", r.status)));
        }
        Ok(r.body)
    }
    fn visit_trades(
        &self,
        claim: &OutcomeAsset,
        pages: &mut Pages,
        mut visit: impl FnMut(&Json) -> Result<()>,
    ) -> Result<bool> {
        {
            let mut url = format!(
                "/data/trades?maker_address={:#x}&market={}",
                self.wallet.funder, claim.condition
            );
            if let Some(c) = &pages.cursor {
                use std::fmt::Write;
                url.push_str("&next_cursor=");
                for b in c.as_bytes() {
                    if b.is_ascii_alphanumeric() || b"-._~".contains(b) {
                        url.push(char::from(*b))
                    } else {
                        write!(&mut url, "%{b:02X}").expect("string write");
                    }
                }
            }
            let page = self.clob_get(&url)?;
            for trade in array(&page, "data")? {
                visit(trade)?;
            }
            match page.get("next_cursor").and_then(Json::as_str) {
                Some("LTE=" | "") => { *pages = Pages::default(); return Ok(true); }
                Some(c) if pages.seen.insert(c.to_owned()) => pages.cursor = Some(c.to_owned()),
                _ => return Err(invalid("incomplete or repeated trade cursor")),
            }
            if self.stopping.load(Ordering::Acquire) {
                return Err(invalid("shutdown during reconciliation"));
            }
        }
        Ok(false)
    }
    fn trade_tx(row: &Json) -> Result<Option<B256>> {
        row.get("transaction_hash")
            .and_then(Json::as_str)
            .filter(|hash| !hash.is_empty())
            .map(|hash| {
                hash.parse()
                    .map_err(|_| invalid("invalid trade transaction hash"))
            })
            .transpose()
    }
    fn find_signed_order(
        &self, claim: &OutcomeAsset, metadata: B256, state: &mut RecoveryScan,
    ) -> Result<Option<(B256, B256)>> {
        if state.pending.is_empty() && !state.last_page {
            state.last_page = self.visit_trades(claim, &mut state.pages, |trade| {
                if let Some(tx) = Self::trade_tx(trade)? {
                    if state.inspected.insert(tx) { state.pending.push_back(tx); }
                }
                Ok(())
            })?;
        }
        let mut snapshot = None;
        // Yield after one page or two witnesses. A candidate hash is not
        // actionable until the complete scan has ruled out conflicting hashes.
        for _ in 0..2 {
            let Some(&tx) = state.pending.front() else { break };
            if let Some(w) = self.witness(tx, &mut snapshot)? {
                if let Some(order) = receipt::finalized_intent_order(claim, self.wallet.funder, metadata, tx, &w)? {
                    if state.found.is_some_and(|(previous, _)| previous != order) {
                        return Err(invalid("conflicting signed orders for recovered liability"));
                    }
                    state.found = Some((order, tx));
                }
            }
            state.pending.pop_front();
        }
        if !state.last_page || !state.pending.is_empty() { return Ok(None); }
        Ok(std::mem::take(state).found)
    }
    fn reconcile(
        &self,
        t: &Tracked,
        txs: &mut BTreeSet<B256>,
        confirmed: &mut BTreeSet<B256>,
        seen: &mut BTreeMap<String, VenueReport>,
        scan: bool,
        pages: &mut Pages,
        last_tx: &mut Option<B256>,
        accepted: &mut bool,
    ) -> Result<bool> {
        // Read order status even when the POST response was lost. A failed order query
        // does not invalidate independent settlement facts in known transactions.
        let terminal = self
            .clob_get(&format!("/data/order/{:#x}", t.order))
            .and_then(|r| {
                if r.str_field("id")? != format!("{:#x}", t.order)
                    || r.str_field("owner")? != self.clob.owner()
                    || r.str_field("maker_address")?.parse::<Address>().ok() != Some(self.wallet.funder)
                    || r.str_field("market")? != t.claim.condition
                    || r.str_field("asset_id")? != t.claim.asset_id
                    || Side::parse(r.str_field("side")?)? != t.side
                    || r.str_field("order_type")? != t.terms.kind.as_str()
                {
                    return Err(invalid("CLOB returned another order or market"));
                }
                if t.terms.kind.rests()
                    && (Qty::parse(r.str_field("original_size")?)? != t.requested
                        || Price::parse(r.str_field("price")?)? != t.price
                        || r.str_field("expiration")?.parse::<u64>().ok() != Some(t.terms.expiration_s))
                {
                    return Err(invalid("CLOB resting quantity or expiration disagrees with approval"));
                }
                let qty = Qty::parse(r.str_field("size_matched")?)?;
                if t.requested.is_positive() && qty > t.requested {
                    return Err(invalid("CLOB cumulative outside approved order quantity"));
                }
                let status = match r.str_field("status")? {
                    "LIVE" | "DELAYED" | "UNMATCHED" => OrderStatus::Open,
                    "MATCHED" => OrderStatus::Matched,
                    "CANCELED" | "CANCELED_MARKET_RESOLVED" | "INVALID" => OrderStatus::Canceled,
                    "EXPIRED" if t.terms.kind == OrderKind::Gtd => OrderStatus::Expired,
                    _ => return Err(invalid("unrecognized CLOB order status")),
                };
                Ok((qty, status))
            });
        if terminal.is_ok() && !*accepted {
            if !(self.sink)(VenueAdapterEvent::Reports(vec![self.report(t, K::Accepted, jsonutil::now_ns())?])) {
                return Ok(true);
            }
            *accepted = true;
        }
        let already = seen
            .values()
            .try_fold(Qty::ZERO, |a, r| a.checked_add(r.qty))?;
        let should_discover = match &terminal {
            Ok((qty, _)) => *qty > already && (scan || txs.is_empty()),
            Err(_) => scan,
        };
        let discover = if should_discover || pages.cursor.is_some() {
            let expected = format!("{:#x}", t.order);
            self.visit_trades(&t.claim, pages, |row| {
                let belongs = row.get("taker_order_id").and_then(Json::as_str)
                    == Some(expected.as_str())
                    || row
                        .get("maker_orders")
                        .and_then(Json::as_array)
                        .is_some_and(|rows| {
                            rows.iter().any(|m| {
                                m.get("order_id").and_then(Json::as_str) == Some(expected.as_str())
                            })
                        });
                if belongs {
                    if let Some(hash) = Self::trade_tx(row)? {
                        txs.insert(hash);
                    }
                }
                Ok(())
            })
        } else {
            Ok(true)
        };
        let mut snapshot = None;
        // Rotate across pending hashes. A single nonfinal or unavailable
        // witness cannot monopolize this worker or starve newer trades.
        let start = *last_tx;
        let pending: Vec<_> = txs.iter().copied().filter(|tx| !confirmed.contains(tx)).collect();
        let pivot = pending.partition_point(|tx| start.is_some_and(|at| *tx <= at));
        for tx in pending[pivot..].iter().chain(&pending[..pivot]).copied().take(2) {
            *last_tx = Some(tx);
            let (is_final, reports) = self.finalized(t, tx, &mut snapshot)?;
            for r in reports {
                let key = r.native_trade_id.clone().expect("finalized fill has id");
                if let Some(old) = seen.get(&key) {
                    if old != &r {
                        return Err(invalid("conflicting finalized fill"));
                    }
                } else {
                    if !(self.sink)(VenueAdapterEvent::Reports(vec![r.clone()])) {
                        return Ok(true);
                    }
                    seen.insert(key, r);
                }
            }
            if is_final {
                confirmed.insert(tx);
            }
        }
        match discover {
            Ok(true) => {}
            Ok(false) => return Ok(false),
            Err(error) => {
                // A rejected or cyclic cursor is invalid. Keep all hashes
                // and finalized fills, restart discovery on the next poll.
                *pages = Pages::default();
                return Err(error);
            }
        }
        if confirmed.len() != txs.len() {
            return Ok(false);
        }
        let (q, status) = terminal?;
        if status == OrderStatus::Open {
            return Ok(false);
        }
        let total = seen
            .values()
            .try_fold(Qty::ZERO, |a, r| a.checked_add(r.qty))?;
        if q != total || status == OrderStatus::Matched && q.is_zero() {
            return Ok(false);
        }
        let full = if t.requested.is_positive() {
            q == t.requested
        } else {
            let spent = seen.values().try_fold(Cash::ZERO, |a, r| {
                a.checked_add(r.gross_quote.expect("principal"))
            })?;
            u128::try_from(spent.raw() / 100).ok() == Some(t.maker_units)
        };
        let kind = terminal_kind(t.terms.kind, status, full, q)?;
        let mut end = self.report(t, kind, jsonutil::now_ns())?;
        end.qty = q;
        (self.sink)(VenueAdapterEvent::Reports(vec![end]));
        Ok(true)
    }
    fn schedule(pool: &crate::reconciliation::Scheduler, permit: Permit, mut t: Tracked,
        mut pending: Option<Pending>, mut reply: Option<crate::reconciliation::ResponseSlot>, mut accepted: bool) {
        let restored = reply.is_none();
        let mut initial = !restored;
        let mut txs = BTreeSet::new();
        let mut last_error = String::new();
        let mut seen = BTreeMap::new();
        let mut confirmed = BTreeSet::new();
        let mut last_scan = None;
        let mut recovery = RecoveryScan::default();
        let mut pages = Pages::default();
        let mut last_tx = None;
        pool.submit(restored, move || {
            let client = &permit.0;
            if client.stopping.load(Ordering::Acquire) { return None; }
            if std::mem::take(&mut initial) {
                let response = pending.take().and_then(|p| p.read().ok());
                drop(reply.take());
                let (kind, provenance) = response.as_ref().map_or((K::Unknown, None), |r|
                    placement_result(t.order, t.terms, r.status, &r.body, r.reused));
                if let Ok(mut r) = client.report(&t, kind, jsonutil::now_ns()) {
                    if let Some(reason) = provenance {
                        r.provenance = reason;
                    }
                    (client.sink)(VenueAdapterEvent::Reports(vec![r]));
                }
                if kind == K::Rejected {
                    return None;
                }
                if kind == K::Accepted {
                    if let Some(hashes) = response
                        .as_ref()
                        .and_then(|r| r.body.get("transactionsHashes"))
                        .and_then(Json::as_array)
                    {
                        for h in hashes {
                            if let Some(tx) = h.as_str().and_then(|s| s.parse().ok()) {
                                txs.insert(tx);
                            }
                        }
                    }
                }
                accepted = kind == K::Accepted;
                return Some(Duration::ZERO);
            }
            // Restart never submits. Recover a missing hash only from final evidence.
            if t.order == B256::ZERO {
                match client.find_signed_order(&t.claim, t.metadata, &mut recovery) {
                    Ok(Some((order, tx))) => {
                        t.order = order;
                        txs.insert(tx);
                    }
                    result => {
                        if result.is_ok() && (recovery.pages.cursor.is_some() || !recovery.pending.is_empty()) {
                            return Some(Duration::ZERO);
                        }
                        if let Err(e) = result {
                            recovery = RecoveryScan::default();
                            if last_error != e.to_string() {
                                last_error = e.to_string();
                                (client.sink)(VenueAdapterEvent::Error {
                                    code: "POLYMARKET_RECOVERY_PENDING".into(),
                                    detail: last_error.clone(),
                                });
                            }
                        }
                        return Some(client.poll.max(Duration::from_secs(1)));
                    }
                }
            }
            // Prefer transaction hints. Re-scan the paginated history periodically to pick
            // up later matches or replacement transactions even if one hint never settles.
            let scan = last_scan.is_none_or(|at: std::time::Instant| {
                at.elapsed() >= client.poll.max(Duration::from_secs(5))
            });
            if scan {
                last_scan = Some(std::time::Instant::now());
            }
            match client.reconcile(&t, &mut txs, &mut confirmed, &mut seen, scan, &mut pages, &mut last_tx, &mut accepted) {
                Ok(true) => return None,
                Ok(false) if pages.cursor.is_some() => return Some(Duration::ZERO),
                Ok(false) => {}
                Err(e) if e.to_string() != last_error => {
                    last_scan = None;
                    last_error = e.to_string();
                    (client.sink)(VenueAdapterEvent::Error {
                        code: "POLYMARKET_RECONCILIATION_PENDING".into(),
                        detail: last_error.clone(),
                    });
                }
                Err(_) => { last_scan = None; }
            }
            Some(client.poll)
        });
    }
}
impl VenueTransport for Transport {
    fn endpoint(&self) -> String {
        self.addr.to_string()
    }
    fn capability(&self) -> String {
        self.capability.clone()
    }
    fn send_cancel(
        &self,
        intent: &myrmeon_core::cancel::CancelIntent,
        first: &mut FirstWrite<'_>,
    ) -> io::Result<()> {
        let target = intent.target();
        if !self.credentials_allow_writes()
            || intent.account() != &self.client.account
            || target.venue != self.client.venue
            || target.product != Product::PredictionClaim
            || (!self.client.claims.contains_key(&target.instrument) && self.rolling_claim(&target.instrument).is_err())
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let order = match intent.native_order_id() {
            Some(id) => id.parse::<B256>().ok(),
            None if target.native_order.is_some() => self.client.prepared_identity(
                B256::from(*target.logical_order_id.0.as_bytes()),
                target.client_order_id.as_str(),
                &target.instrument,
            ).map_err(io::Error::other)?,
            None => None,
        }.filter(|id| *id != B256::ZERO)
            .ok_or_else(|| io::Error::other("Polymarket cancellation requires the correlated order hash"))?;
        let response = self.client.clob.cancel(order, now_ms().map_err(io::Error::other)? / 1000, first)?.read()?;
        let id = format!("{order:#x}");
        let canceled = response.body.get("canceled").and_then(Json::as_array);
        let remaining = response.body.get("not_canceled").and_then(Json::as_object);
        // A DELETE reply never establishes the order's final cumulative quantity.
        // The existing observer queries the order and reconciles finalized fills.
        if response.status == 200 && canceled.zip(remaining).is_some_and(|(c, r)| {
            (c.len() == 1 && c[0].as_str() == Some(&id) && r.is_empty())
                || (c.is_empty() && r.len() == 1 && r.get(&id).and_then(Json::as_str).is_some())
        }) {
            Ok(())
        } else {
            Err(io::Error::other("Polymarket cancellation outcome unknown; order reconciliation remains active"))
        }
    }
    fn send_order(&self, m: &Json, first: &mut FirstWrite<'_>) -> io::Result<()> {
        if !self.credentials_allow_writes() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let permit = self.client.reserve()?;
        let prepare = || -> Result<_> {
            if m.str_field("type")? != protocol::VENUE_ORDER
                || Product::parse(m.str_field("product")?)? != Product::PredictionClaim
            {
                return Err(invalid("approved prediction order required"));
            }
            let instrument = InstrumentId::new(m.str_field("instrument")?)?;
            let extra;
            let (claim,tick)=match self.client.claims.get(&instrument){
                Some(row)=>row,
                None=>{ extra=self.rolling_claim(&instrument)?; &extra }
            };
            let quantity = Qty::parse(m.str_field("qty")?)?;
            let side = Side::parse(m.str_field("side")?)?;
            let budget = BuyBudget::read(m)?;
            let native = NativeOrder::read(m)?;
            if let Some(native) = &native {
                native.validate(&self.client.venue, Product::PredictionClaim, side, budget.is_some(), false)?;
            }
            let terms = order_terms(native.as_ref())?;
            let target = order_target(terms, side, quantity, budget)?;
            let price = Price::parse(m.str_field("price")?)?;
            let meta = Digest::parse_hex(m.str_field("logical_order_id")?)?;
            let metadata = B256::from(*meta.as_bytes());
            let attempt = Digest::parse_hex(m.str_field("attempt_id")?)?;
            let salt =
                u64::from_be_bytes(attempt.as_bytes()[..8].try_into().expect("eight bytes")) >> 11;
            let verify = self.client.live || (cfg!(feature="capital-controlled-fixtures") && std::env::var("MYRMEON_LOOPBACK_VERIFY_ALLOWANCE").as_deref()==Ok("1"));
            if verify {
                self.client.clob.overlap_order_handshake();
                let required = match budget {
                    Some(budget) => u128::try_from(budget.total.raw() / 100).map_err(|_| invalid("invalid collateral budget"))?,
                    None if side == Side::Buy => {
                        let principal = price.mul_qty_ceil(quantity)?;
                        let fee = if self.client.claims.contains_key(&instrument) {
                            self.client.fee_bps
                        } else {
                            self.client.ticket_fees.read().map_err(|_| invalid("ticket fee lock"))?
                                .get(&instrument).copied().unwrap_or(self.client.fee_bps)
                        };
                        let reserve = principal.checked_add(principal.fee_ceil(fee)?)?;
                        u128::try_from(reserve.raw()).map_err(|_| invalid("invalid collateral reserve"))?.div_ceil(100)
                    }
                    None => wire_amounts(order_target(terms, side, quantity, budget)?, price, *tick)?.1,
                };
                let begin=std::time::Instant::now();
                let verified=self.client.verify_order_allowance(claim, side, required);
                crate::native_http::record_preflight(begin,false);
                verified?;
            }
            let when = now_ms()?;
            if terms.kind == OrderKind::Gtd && terms.expiration_s < when / 1000 + 180 {
                return Err(invalid("GTD expiration must be at least three minutes in the future"));
            }
            let signed = signed_order_for_intent(
                claim,
                target,
                price,
                *tick,
                salt,
                when,
                self.client.clob.owner(),
                &self.client.key,
                self.client.wallet,
                metadata,
                terms,
            )?;
            let maker_units = field(&Json::parse(&signed.body)?, "order")?
                .str_field("makerAmount")?
                .parse::<u128>()
                .map_err(|_| invalid("maker amount"))?;
            let tracked = Tracked {
                client_id: m.str_field("client_order_id")?.into(),
                order: signed
                    .order_hash
                    .parse()
                    .map_err(|_| invalid("order hash"))?,
                metadata,
                side,
                price,
                requested: quantity,
                claim: claim.clone(),
                maker_units,
                terms,
            };
            Ok((tracked, signed, when, native.is_some()))
        };
        let (t, msg, when, explicit_native) = prepare().map_err(io::Error::other)?;
        let client = self.client.clone();
        let reply = self.scheduler.response_slot()?;
        // Explicit native intents must survive restart even if the reply is lost.
        if explicit_native {
            let begin=std::time::Instant::now();
            let saved=client.save_identity(&t);
            crate::native_http::record_preflight(begin,true);
            saved.map_err(io::Error::other)?;
        }
        let mut wrote = false;
        let outcome = client.clob.submit(&msg, when / 1000, &mut |syscall| {
            let n = first(syscall)?;
            wrote |= n > 0;
            Ok(n)
        });
        let (pending, result) = match outcome {
            Ok(p) => (Some(p), Ok(())),
            Err(e) if wrote => (None, Err(e)),
            Err(e) => return Err(e),
        };
        Client::schedule(&self.scheduler, permit, t, pending, Some(reply), false);
        result
    }
}
impl Drop for Transport {
    fn drop(&mut self) {
        self.client.stopping.store(true, Ordering::Release);
    }
}

#[cfg(test)]
#[path = "transport_tests.rs"]
mod tests;
