//! Polymarket EIP-712 and ERC-1271 owner signatures and L2 authentication.
use super::route::CHAIN;
use super::{invalid, OutcomeAsset, wallet::{Kind, Wallet}};
use alloy_primitives::{keccak256, Address, B256, U256};
use alloy_sol_types::{eip712_domain, sol, Eip712Domain, SolStruct};
use myrmeon_core::error::Result;
use myrmeon_core::fixed::{Cash, Price, Qty, SCALE};
use myrmeon_core::ids::Side;
use myrmeon_core::json::Json;
use base64::engine::general_purpose::URL_SAFE;
use base64::Engine;
use k256::ecdsa::SigningKey;
use zeroize::{Zeroize, Zeroizing};

sol! {
    struct Order {
        uint256 salt;
        address maker;
        address signer;
        uint256 tokenId;
        uint256 makerAmount;
        uint256 takerAmount;
        uint8 side;
        uint8 signatureType;
        uint256 timestamp;
        bytes32 metadata;
        bytes32 builder;
    }

    struct TypedDataSign {
        Order contents;
        string name;
        string version;
        uint256 chainId;
        address verifyingContract;
        bytes32 salt;
    }

    struct ClobAuth {
        address address;
        string timestamp;
        uint256 nonce;
        string message;
    }
}

pub(crate) fn eoa_address(key: &SigningKey) -> Address {
    let public = key.verifying_key().to_encoded_point(false);
    Address::from_slice(&keccak256(&public.as_bytes()[1..])[12..])
}

fn eoa_signature(key: &SigningKey, hash: B256) -> Result<String> {
    let (sig, recovery) = key.sign_prehash_recoverable(hash.as_slice())
        .map_err(|_| invalid("EOA signature failed"))?;
    let mut bytes = Zeroizing::new(sig.to_bytes().to_vec());
    bytes.push(27 + recovery.to_byte());
    Ok(format!("0x{}", myrmeon_core::sha256::hex(&bytes)))
}

pub(crate) fn l1_signature(key: &SigningKey, timestamp_s: u64) -> Result<String> {
    let domain = eip712_domain! {name: "ClobAuthDomain", version: "1", chain_id: CHAIN,};
    let auth = ClobAuth {
        address: eoa_address(key),
        timestamp: timestamp_s.to_string(),
        nonce: U256::ZERO,
        message: "This message attests that I control the given wallet".into(),
    };
    eoa_signature(key, auth.eip712_signing_hash(&domain))
}

/// The caller supplies the strategy-declared unit. No conversion of a share cap into a buy budget.
pub enum FakTarget {
    BuyCollateral(Cash),
    SellShares(Qty),
}

pub(super) enum OrderTarget {
    BuyCollateral(Cash),
    Shares(Side, Qty),
}

impl From<FakTarget> for OrderTarget {
    fn from(value: FakTarget) -> Self {
        match value {
            FakTarget::BuyCollateral(amount) => Self::BuyCollateral(amount),
            FakTarget::SellShares(qty) => Self::Shares(Side::Sell, qty),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OrderKind {
    Gtc,
    Gtd,
    Fok,
    Fak,
}

impl OrderKind {
    pub(super) fn parse(value: &str) -> Result<Self> {
        match value {
            "GTC" => Ok(Self::Gtc),
            "GTD" => Ok(Self::Gtd),
            "FOK" => Ok(Self::Fok),
            "FAK" => Ok(Self::Fak),
            _ => Err(invalid("unsupported CLOB order type")),
        }
    }

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Gtc => "GTC",
            Self::Gtd => "GTD",
            Self::Fok => "FOK",
            Self::Fak => "FAK",
        }
    }

    pub(super) fn rests(self) -> bool {
        matches!(self, Self::Gtc | Self::Gtd)
    }
}

#[derive(Clone, Copy)]
pub(super) struct OrderTerms {
    pub kind: OrderKind,
    pub expiration_s: u64,
    pub post_only: bool,
}

impl OrderTerms {
    pub(super) const FAK: Self = Self {
        kind: OrderKind::Fak,
        expiration_s: 0,
        post_only: false,
    };

    pub(super) fn new(kind: OrderKind, expiration: Option<i64>, post_only: bool) -> Result<Self> {
        let expiration_s = match (kind, expiration) {
            (OrderKind::Gtd, Some(s)) if s > 0 => s as u64,
            (OrderKind::Gtd, _) => return Err(invalid("GTD requires a Unix expiration")),
            (_, None) => 0,
            _ => return Err(invalid("expiration is allowed only for GTD")),
        };
        if post_only && !kind.rests() {
            return Err(invalid("post-only requires GTC or GTD"));
        }
        Ok(Self { kind, expiration_s, post_only })
    }
}

pub struct SignedOrder {
    pub order_hash: String,
    pub body: String,
}

impl std::fmt::Debug for SignedOrder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignedOrder").field("order_hash", &self.order_hash)
            .finish_non_exhaustive()
    }
}

impl Drop for SignedOrder {
    fn drop(&mut self) {
        self.body.zeroize();
    }
}

pub(super) fn wire_amounts(
    target: impl Into<OrderTarget>,
    limit: Price,
    tick: Price,
) -> Result<(Side, u128, u128)> {
    let p = i128::from(limit.raw());
    let step = i128::from(tick.raw());
    if step <= 0 || p < step || p > SCALE - step || p % step != 0 {
        return Err(invalid("limit price outside market grid"));
    }
    let (side, size, quote_budget) = match target.into() {
        OrderTarget::BuyCollateral(budget) => (Side::Buy, budget.raw(), true),
        OrderTarget::Shares(side, shares) => (side, i128::from(shares.raw()), false),
    };
    if size <= 0 || size % 100 != 0 {
        return Err(invalid(
            "maker amount is not representable in six decimal base units",
        ));
    }
    // Six base decimals on the wire. The native CLOB precision for the counter amount
    // is tick decimal places plus two, up to the ERC-1155 base precision.
    let mut frac = 8;
    let mut digits = step;
    while frac > 0 && digits % 10 == 0 {
        frac -= 1;
        digits /= 10;
    }
    let counter_unit = 10_i128.pow(6 - (frac + 2).min(6));
    let mut fixed = size / 100;
    if !quote_budget && fixed % 10_000 != 0 {
        return Err(invalid(
            "quantity must align to the native 0.01 share lot",
        ));
    }
    if quote_budget {
        // Choose the greatest whole maker amount whose exact counter leg is on
        // the native grid. Both the authorized spend and limit price are maxima.
        let divisor = p * counter_unit;
        let (mut a, mut b) = (divisor, SCALE);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        let maker_increment = divisor / a;
        fixed -= fixed % maker_increment;
    }
    let (n, d) = if quote_budget {
        (SCALE, p)
    } else {
        (p, SCALE)
    };
    let numerator = fixed
        .checked_mul(n)
        .ok_or_else(|| invalid("counter amount overflow"))?;
    let counter = numerator / d / counter_unit * counter_unit;
    if counter <= 0 || counter.checked_mul(d) != Some(numerator) {
        // The CLOB would truncate: for a BUY this raises its signed maximum price,
        // for a SELL it lowers the signed floor. Never change the requested limit.
        return Err(invalid(
            "signed ratio would weaken the declared limit after rounding",
        ));
    }
    let (maker, taker) = if side == Side::Buy && !quote_budget {
        (counter, fixed)
    } else {
        (fixed, counter)
    };
    Ok((side, maker as u128, taker as u128))
}

pub fn signed_fak(
    asset: &OutcomeAsset,
    target: FakTarget,
    price: Price,
    tick: Price,
    salt: u64,
    timestamp_ms: u64,
    api_owner: &str,
    key: &SigningKey,
) -> Result<SignedOrder> {
    signed_fak_for_intent(
        asset,
        target,
        price,
        tick,
        salt,
        timestamp_ms,
        api_owner,
        key,
        Wallet::eoa(eoa_address(key)),
        B256::ZERO,
    )
}

pub(crate) fn signed_fak_for_intent(
    asset: &OutcomeAsset,
    target: FakTarget,
    price: Price,
    tick: Price,
    salt: u64,
    timestamp_ms: u64,
    api_owner: &str,
    key: &SigningKey,
    wallet: Wallet,
    metadata: B256,
) -> Result<SignedOrder> {
    signed_order_for_intent(asset, target.into(), price, tick, salt, timestamp_ms, api_owner,
        key, wallet, metadata, OrderTerms::FAK)
}

pub(super) fn signed_order_for_intent(
    asset: &OutcomeAsset,
    target: OrderTarget,
    price: Price,
    tick: Price,
    salt: u64,
    timestamp_ms: u64,
    api_owner: &str,
    key: &SigningKey,
    wallet: Wallet,
    metadata: B256,
    terms: OrderTerms,
) -> Result<SignedOrder> {
    if salt > (1u64 << 53) - 1 || timestamp_ms == 0 {
        return Err(invalid("invalid signed timestamp or non-exact JSON salt"));
    }
    if api_owner.len() != 36
        || !api_owner.bytes().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
    {
        return Err(invalid("invalid CLOB API owner UUID"));
    }
    let (side, maker, taker) = wire_amounts(target, price, tick)?;
    if eoa_address(key) != wallet.signer {
        return Err(invalid("signing key differs from the verified wallet signer"));
    }
    let order_signer = wallet.order_signer();
    let token = U256::from_str_radix(&asset.asset_id, 10)
        .map_err(|_| invalid("unrepresentable asset ID"))?;
    let route = asset.route()?;
    if asset.version == super::MarketVersion::PositionManager {
        super::positions::v2_condition(asset)?;
    }
    let exchange: Address = route
        .exchange
        .parse()
        .map_err(|_| invalid("invalid exchange address"))?;
    let domain = eip712_domain! {
        name: "Polymarket CTF Exchange",
        version: route.signing_version,
        chain_id: CHAIN,
        verifying_contract: exchange,
    };
    let order = Order {
        salt: U256::from(salt),
        maker: wallet.funder,
        signer: order_signer,
        tokenId: token,
        makerAmount: U256::from(maker),
        takerAmount: U256::from(taker),
        side: if side == Side::Buy { 0 } else { 1 },
        signatureType: wallet.kind as u8,
        timestamp: U256::from(timestamp_ms),
        metadata,
        builder: B256::ZERO,
    };
    let hash = order.eip712_signing_hash(&domain);
    let zero = format!("{:#x}", B256::ZERO);
    let signature = if wallet.kind == Kind::Deposit {
        deposit_signature(key, &domain, order)?
    } else {
        eoa_signature(key, hash)?
    };
    let wire = Json::object()
        .set("salt", Json::int(salt as i64))
        .set("maker", Json::str(wallet.funder.to_checksum(None)))
        .set("signer", Json::str(order_signer.to_checksum(None)))
        .set("tokenId", Json::str(&asset.asset_id))
        .set("makerAmount", Json::str(maker.to_string()))
        .set("takerAmount", Json::str(taker.to_string()))
        .set("side", Json::str(side.as_str()))
        .set("signatureType", Json::int(wallet.kind as i64))
        .set("timestamp", Json::str(timestamp_ms.to_string()))
        .set("metadata", Json::str(format!("{metadata:#x}")))
        .set("builder", Json::str(&zero))
        .set("expiration", Json::str(terms.expiration_s.to_string()))
        .set("signature", Json::str(signature));
    Ok(SignedOrder {
        order_hash: format!("{hash:#x}"),
        body: Json::object()
            .set("order", wire)
            .set("owner", Json::str(api_owner))
            .set("orderType", Json::str(terms.kind.as_str()))
            .set("deferExec", Json::Bool(false))
            .set("postOnly", Json::Bool(terms.post_only))
            .canonical_string(),
    })
}

// Deposit Wallet's ERC-1271 verifier uses the ERC-7739 typed-data envelope.
// CLOB order identity remains the exchange's plain Order hash.
fn deposit_signature(key: &SigningKey, domain: &Eip712Domain, order: Order) -> Result<String> {
    let contents_hash = order.eip712_hash_struct();
    let wallet = order.signer;
    let contents_type = Order::eip712_encode_type();
    let envelope = TypedDataSign {
        contents: order,
        name: "DepositWallet".into(),
        version: "1".into(),
        chainId: U256::from(CHAIN),
        verifyingContract: wallet,
        salt: B256::ZERO,
    };
    let signature = eoa_signature(key, envelope.eip712_signing_hash(domain))?;
    Ok(format!("{signature}{}{}{}{:04x}",
        alloy_primitives::hex::encode(domain.separator()),
        alloy_primitives::hex::encode(contents_hash),
        alloy_primitives::hex::encode(contents_type.as_bytes()), contents_type.len()))
}

/// HMAC over the exact UTF-8 bytes carried in the request. The timestamp is Unix seconds.
/// The API key/passphrase identify the caller and never enter the signed order struct.
pub fn l2_signature(
    secret: &[u8],
    timestamp_s: u64,
    method: &str,
    path: &str,
    body: &[u8],
) -> Result<String> {
    if !path.starts_with('/')
        || path.contains('?')
        || !matches!(method, "GET" | "POST" | "DELETE")
        || secret.is_empty()
    {
        return Err(invalid("invalid L2 signed request"));
    }
    let mut data = Zeroizing::new(format!("{timestamp_s}{method}{path}").into_bytes());
    data.extend_from_slice(body);
    Ok(URL_SAFE.encode(myrmeon_core::hmac_sha256(secret, &data)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wallets_match_pinned_polymarket_sdk_on_both_market_protocols() {
        let fixture = Json::parse(include_str!("../../tests/fixtures/polymarket-wallet-sdk.json")).unwrap();
        let key = SigningKey::from_slice(&[0x11; 32]).unwrap();
        let signer = eoa_address(&key);
        assert_eq!(fixture.str_field("signer").unwrap().parse::<Address>(), Ok(signer));
        for row in fixture.get("examples").unwrap().as_array().unwrap() {
            let entry = row.get("body").unwrap();
            let order = entry.get("order").unwrap();
            let asset = super::super::market_outcomes(&Json::object()
                .set("id", Json::str("109")).set("conditionId", Json::str(format!("0x{:064x}", 512)))
                .set("version", row.get("protocol").unwrap().clone()).set("negRisk", row.get("neg_risk").unwrap().clone())
                .set("outcomes", Json::str(r#"["Yes","No"]"#)).set("clobTokenIds", Json::str(r#"["17","18"]"#))
                .set("positionIds", Json::array(vec![Json::str("512"), Json::str("513")]))).unwrap().remove(0);
            let wallet = Wallet::bind(signer, row.str_field("funder").unwrap().parse().unwrap()).unwrap();
            assert_eq!(i64::from(wallet.kind as u8), order.int_field("signatureType").unwrap());
            let target = match order.str_field("side").unwrap() {
                "BUY" => FakTarget::BuyCollateral(Cash::parse("5").unwrap()),
                "SELL" => FakTarget::SellShares(Qty::parse("10").unwrap()),
                _ => unreachable!(),
            };
            let signed = signed_fak_for_intent(&asset, target, Price::parse("0.50").unwrap(),
                Price::parse("0.01").unwrap(), 134217731, 1700000000123, entry.str_field("owner").unwrap(),
                &key, wallet, B256::from([0x13; 32])).unwrap();
            assert_eq!(signed.order_hash, row.str_field("order_hash").unwrap(), "{}", row.canonical_string());
            assert_eq!(Json::parse(&signed.body).unwrap(), *entry, "{}", row.canonical_string());
        }
    }

    #[test]
    fn quote_budget_is_the_largest_exact_pair_on_the_venue_grid() {
        let limit = Price::parse("0.70").unwrap();
        let tick = Price::parse("0.01").unwrap();
        let (_, maker, taker) = wire_amounts(
            FakTarget::BuyCollateral(Cash::parse("5").unwrap()),
            limit,
            tick,
        )
        .unwrap();
        assert_eq!((maker, taker), (4_999_960, 7_142_800));
        assert_eq!(maker * 100, taker * 70);
        assert!(wire_amounts(
            FakTarget::SellShares(Qty::parse("0.001").unwrap()),
            limit,
            tick
        )
        .is_err());
    }

    #[test]
    fn order_kind_and_clob_expiration_preserve_the_signed_quantities() {
        let asset = super::super::market_outcomes(&Json::object()
            .set("id", Json::str("109"))
            .set("conditionId", Json::str(format!("0x{:064x}", 512)))
            .set("version", Json::str("v2"))
            .set("outcomes", Json::str(r#"["Yes","No"]"#))
            .set("positionIds", Json::array(vec![Json::str("512"), Json::str("513")]))).unwrap().remove(0);
        let key = SigningKey::from_slice(&[0x11; 32]).unwrap();
        let wallet = Wallet::eoa(eoa_address(&key));
        let price = Price::parse("0.52").unwrap();
        let tick = Price::parse("0.01").unwrap();
        let quantity = Qty::parse("10").unwrap();
        for (kind, side, amount, expiration, post_only, maker, taker) in [
            (OrderKind::Gtc, Side::Buy, None, None, true, "5200000", "10000000"),
            (OrderKind::Gtd, Side::Buy, None, Some(1_700_001_234), true, "5200000", "10000000"),
            (OrderKind::Gtd, Side::Sell, None, Some(1_700_001_234), false, "10000000", "5200000"),
            (OrderKind::Fok, Side::Buy, Some(Cash::parse("5.2").unwrap()), None, false, "5200000", "10000000"),
            (OrderKind::Fak, Side::Sell, None, None, false, "10000000", "5200000"),
        ] {
            let terms = OrderTerms::new(kind, expiration, post_only).unwrap();
            let target = amount.map_or(OrderTarget::Shares(side, quantity), OrderTarget::BuyCollateral);
            let signed = signed_order_for_intent(&asset, target, price, tick, 134217731, 1_700_000_000_123,
                "00000000-0000-0000-0000-000000000000", &key, wallet, B256::ZERO, terms).unwrap();
            let body = Json::parse(&signed.body).unwrap();
            let wire = body.get("order").unwrap();
            assert_eq!(body.str_field("orderType"), Ok(kind.as_str()));
            assert_eq!(body.get("postOnly").and_then(Json::as_bool), Some(post_only));
            assert_eq!(wire.str_field("makerAmount"), Ok(maker));
            assert_eq!(wire.str_field("takerAmount"), Ok(taker));
            assert_eq!(wire.str_field("expiration"), Ok(expiration.unwrap_or_default().to_string().as_str()));
        }
        assert!(OrderTerms::new(OrderKind::Fok, None, true).is_err());
        assert!(OrderTerms::new(OrderKind::Gtd, None, false).is_err());
        assert!(OrderTerms::new(OrderKind::Gtc, Some(1), false).is_err());
        assert!(OrderKind::parse("STOP_LOSS").is_err());
    }
}
