//! Fenced Polygon redemption submission for a separately authorized EOA.
//! The controlled sender records prepared identities before socket writes and never
//! replays an ambiguous broadcast. A receipt still needs independent verification.
use super::{
    invalid,
    positions::{self, PositionCall, PositionOperation},
    route::CHAIN,
    signing::eoa_address,
    wallet::{Kind, Wallet},
    MarketVersion, OutcomeAsset,
};
use crate::{
    gateway::FirstWrite,
    jsonutil,
    native_http::{Http, Pending, Target},
};
use alloy_primitives::{hex, keccak256, Address, B256, U256};
use alloy_rlp::{Encodable, Header, EMPTY_LIST_CODE};
use k256::ecdsa::SigningKey;
use myrmeon_core::{error::Result, ids::Digest, json::Json};
use rustls::{pki_types::CertificateDer, ClientConfig, RootCertStore};
use std::{
    fs::{self, File, OpenOptions},
    io,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use ureq_proto::http::Method;
use zeroize::Zeroizing;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GasPolicy {
    pub gas_limit: u64,
    pub max_fee_per_gas_wei: u128,
    pub priority_fee_per_gas_wei: u128,
    pub max_total_fee_wei: u128,
}

impl GasPolicy {
    fn worst_case(self) -> Result<u128> {
        let worst = u128::from(self.gas_limit)
            .checked_mul(self.max_fee_per_gas_wei)
            .ok_or_else(|| invalid("redemption gas debit overflow"))?;
        if self.gas_limit < 21_000
            || self.priority_fee_per_gas_wei == 0
            || self.priority_fee_per_gas_wei > self.max_fee_per_gas_wei
            || worst > self.max_total_fee_wei
        {
            return Err(invalid("redemption gas is outside the approved limits"));
        }
        Ok(worst)
    }

    fn to_json(self) -> Json {
        Json::object()
            .set("gas_limit", decimal(self.gas_limit))
            .set("max_fee_per_gas_wei", decimal(self.max_fee_per_gas_wei))
            .set(
                "priority_fee_per_gas_wei",
                decimal(self.priority_fee_per_gas_wei),
            )
            .set("max_total_fee_wei", decimal(self.max_total_fee_wei))
    }
}

/// Built by the trusted economic owner for the registered market and exact shares.
pub(crate) struct Approval<'a> {
    pub intent: Digest,
    pub wallet: Address,
    pub outcomes: &'a [OutcomeAsset],
    pub asset: &'a OutcomeAsset,
    pub amount_1e6: u128,
    pub gas: GasPolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Identity {
    pub hash: B256,
    pub nonce: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Delivery {
    Acknowledged(Identity),
    Ambiguous(Identity),
    PreviouslyPrepared(Identity),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BroadcastError {
    // Available only under the nonce lock after preparation rollback succeeded.
    ProvenUnsent,
    Unverified(myrmeon_core::error::EconError),
}
impl From<myrmeon_core::error::EconError> for BroadcastError {
    fn from(error: myrmeon_core::error::EconError) -> Self { Self::Unverified(error) }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Recovery {
    NoPreparedIdentity,
    Unobserved(Identity),
    Receipt {
        identity: Identity,
        unverified: Json,
    },
}

pub(crate) struct Sender {
    http: Http,
    wallet: Address,
    signer: SigningKey,
    state: PathBuf,
}

impl Sender {
    /// Only synthetic EOA qualification uses this constructor. The TLS peer is pinned
    /// on numeric loopback and public RPC/account-read clients have no send method.
    pub(crate) fn controlled(
        endpoint: SocketAddr,
        certificate: Vec<u8>,
        timeout: Duration,
        identity_root: &Path,
        wallet: Wallet,
        signer: SigningKey,
    ) -> Result<Self> {
        if wallet.kind != Kind::Eoa
            || wallet.funder != wallet.signer
            || wallet.signer != eoa_address(&signer)
        {
            return Err(invalid(
                "direct redemption requires its own EOA funding wallet",
            ));
        }
        if !endpoint.ip().is_loopback() || endpoint.port() == 0 || timeout.is_zero() {
            return Err(invalid(
                "controlled redemption requires a loopback TLS peer",
            ));
        }
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from(certificate))
            .map_err(|_| invalid("invalid controlled Polygon TLS certificate"))?;
        let mut tls =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .map_err(|_| invalid("Polygon TLS protocol unavailable"))?
                .with_root_certificates(roots)
                .with_no_client_auth();
        tls.enable_early_data = false;
        tls.resumption = rustls::client::Resumption::disabled();
        let http = Http {
            standby: Default::default(), read_slot: Default::default(), write_slot: Default::default(),
            target: Target::Controlled(endpoint),
            tls: Arc::new(tls),
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| invalid("Polygon writer runtime unavailable"))?,
            timeout,
        };
        Ok(Self {
            http,
            wallet: wallet.funder,
            signer,
            state: identity_root.join(format!("{CHAIN}-{:#x}", wallet.funder)),
        })
    }

    pub(crate) fn broadcast(
        &self,
        approval: &Approval<'_>,
        first: &mut FirstWrite<'_>,
    ) -> std::result::Result<Delivery, BroadcastError> {
        let binding = self.binding(approval)?;
        let intent = approval.intent.hex();
        let _lease = self.lock()?;
        let records = self.load()?;
        if let Some(row) = records.get(&intent) {
            return Ok(Delivery::PreviouslyPrepared(bound_record(row, &binding)?));
        }
        let call = positions::prepare(
            approval.asset,
            PositionOperation::RedeemExact(approval.amount_1e6),
        )?;
        let nonce = self.preflight(approval, &call)?;
        for row in records
            .as_object()
            .ok_or_else(|| invalid("invalid redemption identity store"))?
            .values()
        {
            if identity(row)?.nonce >= nonce {
                return Err(invalid(
                    "an earlier prepared redemption still owns this wallet nonce",
                ).into());
            }
        }
        let raw = sign(&self.signer, nonce, &call, approval.gas)?;
        let prepared = Identity {
            hash: keccak256(&*raw),
            nonce,
        };
        let row = Json::object()
            .set("binding", binding)
            .set("status", Json::str("PREPARED"))
            .set("tx_hash", hex_value(prepared.hash))
            .set("nonce", decimal(nonce));
        self.save(&records.clone().set(&intent, row))?;

        let raw_hex = Zeroizing::new(hex::encode(&*raw));
        let body = Zeroizing::new(format!(
            r#"{{"id":1,"jsonrpc":"2.0","method":"eth_sendRawTransaction","params":["0x{raw_hex}"]}}"#,
            raw_hex = raw_hex.as_str()
        ));
        let mut wrote = false;
        let delivery = self.post(&body, &mut |operation| {
            let count = first(operation)?;
            wrote |= count > 0;
            Ok(count)
        });
        if !wrote {
            // The lock still covers this nonce, and the native writer observed zero bytes.
            self.save(&records)?;
            return Err(BroadcastError::ProvenUnsent);
        }
        let reply = delivery.ok().and_then(|pending| rpc_result(pending).ok());
        if reply
            .as_ref()
            .and_then(Json::as_str)
            .and_then(|hash| hash.parse::<B256>().ok())
            == Some(prepared.hash)
        {
            Ok(Delivery::Acknowledged(prepared))
        } else {
            Ok(Delivery::Ambiguous(prepared))
        }
    }

    pub(crate) fn recover(&self, approval: &Approval<'_>) -> Result<Recovery> {
        let binding = self.binding(approval)?;
        let records = self.load()?;
        let Some(row) = records.get(&approval.intent.hex()) else {
            return Ok(Recovery::NoPreparedIdentity);
        };
        let prepared = bound_record(row, &binding)?;
        self.verify_chain()?;
        let receipt = self.read("eth_getTransactionReceipt", vec![hex_value(prepared.hash)])?;
        if receipt == Json::Null {
            return Ok(Recovery::Unobserved(prepared));
        }
        if receipt.str_field("transactionHash")?.parse::<B256>().ok() != Some(prepared.hash) {
            return Err(invalid("Polygon returned a different transaction receipt"));
        }
        Ok(Recovery::Receipt {
            identity: prepared,
            unverified: receipt,
        })
    }

    fn binding(&self, approval: &Approval<'_>) -> Result<Json> {
        let asset = approval.asset;
        if approval.wallet != self.wallet
            || approval.amount_1e6 == 0
            || asset.version != MarketVersion::PositionManager
            || approval.outcomes.len() != 2
            || approval.outcomes.get(asset.outcome_index) != Some(asset)
            || approval.outcomes.iter().enumerate().any(|(index, other)| {
                other.outcome_index != index
                    || other.outcome_count != 2
                    || other.version != asset.version
                    || other.market_id != asset.market_id
                    || other.condition != asset.condition
            })
        {
            return Err(invalid(
                "redemption approval is outside the funded PositionManager outcome scope",
            ));
        }
        if !matches!(positions::v2_condition(asset)?[0], 1 | 2) {
            return Err(invalid("unsupported PositionManager payout module"));
        }
        approval.gas.worst_case()?;
        Ok(Json::object()
            .set("chain_id", Json::int(CHAIN as i64))
            .set("wallet", hex_value(self.wallet))
            .set("market_id", Json::str(&asset.market_id))
            .set("condition", Json::str(&asset.condition))
            .set("asset_id", Json::str(&asset.asset_id))
            .set("instrument", Json::str(asset.instrument.as_str()))
            .set("amount_1e6", decimal(approval.amount_1e6))
            .set("gas", approval.gas.to_json()))
    }

    fn preflight(&self, approval: &Approval<'_>, call: &PositionCall) -> Result<u64> {
        let wallet = hex_value(self.wallet);
        let pending = Json::str("pending");
        let snapshot =
            positions::observe_resolution(approval.outcomes, self.wallet, |method, params| {
                self.read(method, params)
            })?;
        let claim = snapshot
            .get("outcomes")
            .and_then(Json::as_array)
            .and_then(|claims| claims.get(approval.asset.outcome_index))
            .ok_or_else(|| invalid("finalized redemption outcome missing"))?;
        if snapshot.str_field("status")? != "PAYOUT_DETERMINED"
            || claim.str_field("asset_id")? != approval.asset.asset_id
            || decimal_field(claim, "wallet_balance_1e6")? < U256::from(approval.amount_1e6)
        {
            return Err(invalid(
                "approved shares lack a finalized outcome or sufficient funding-wallet balance",
            ));
        }
        if self
            .read("eth_getCode", vec![wallet.clone(), pending.clone()])?
            .as_str()
            != Some("0x")
        {
            return Err(invalid("redemption sender is not a plain EOA"));
        }
        let nonce = quantity(self.read(
            "eth_getTransactionCount",
            vec![wallet.clone(), pending.clone()],
        )?)?;
        let finalized = quantity(self.read(
            "eth_getTransactionCount",
            vec![wallet.clone(), Json::str("finalized")],
        )?)?;
        if nonce != finalized {
            return Err(invalid(
                "redemption wallet already has an unfinalized transaction",
            ));
        }
        let params = Json::object()
            .set("from", wallet.clone())
            .set("to", hex_value(call.to))
            .set("value", Json::str("0x0"))
            .set("data", Json::str(format!("0x{}", hex::encode(&call.data))));
        let estimate = quantity(self.read("eth_estimateGas", vec![params, pending.clone()])?)?;
        let balance = quantity(self.read("eth_getBalance", vec![wallet, pending])?)?;
        if estimate < U256::from(21_000)
            || estimate > U256::from(approval.gas.gas_limit)
            || balance < U256::from(approval.gas.worst_case()?)
        {
            return Err(invalid(
                "Polygon gas estimate or wallet balance is outside the approved debit",
            ));
        }
        u64::try_from(nonce).map_err(|_| invalid("Polygon wallet nonce outside transaction range"))
    }

    fn verify_chain(&self) -> Result<()> {
        if quantity(self.read("eth_chainId", vec![])?)? != U256::from(CHAIN) {
            return Err(invalid("Polygon redemption chain mismatch"));
        }
        Ok(())
    }

    fn read(&self, method: &str, params: Vec<Json>) -> Result<Json> {
        if !matches!(
            method,
            "eth_chainId"
                | "eth_getCode"
                | "eth_call"
                | "eth_getBlockByNumber"
                | "eth_getTransactionCount"
                | "eth_estimateGas"
                | "eth_getBalance"
                | "eth_getTransactionReceipt"
        ) {
            return Err(invalid("unsupported redemption RPC read"));
        }
        let body = Json::object()
            .set("id", Json::int(1))
            .set("jsonrpc", Json::str("2.0"))
            .set("method", Json::str(method))
            .set("params", Json::array(params));
        let pending = self
            .post(&body.canonical_string(), &mut |operation| operation())
            .map_err(|_| invalid("Polygon redemption RPC read unavailable"))?;
        rpc_result(pending)
    }

    fn post(&self, body: &str, fence: &mut FirstWrite<'_>) -> io::Result<Pending> {
        self.http.send_application(
            self.http.connect()?,
            Method::POST,
            "/",
            &[("Content-Type", "application/json")],
            body.as_bytes(),
            Some(fence),
        )
    }

    fn lock(&self) -> Result<File> {
        fs::create_dir_all(&self.state)
            .map_err(|_| invalid("cannot create Polygon redemption identity directory"))?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.state.join("writer.lock"))
            .map_err(|_| invalid("cannot open Polygon redemption nonce lock"))?;
        file.try_lock()
            .map_err(|_| invalid("Polygon redemption nonce writer already held"))?;
        Ok(file)
    }

    fn load(&self) -> Result<Json> {
        match fs::read_to_string(self.state.join("prepared.json")) {
            Ok(body) => {
                let row = Json::parse(&body)?;
                if row.as_object().is_none() {
                    return Err(invalid("invalid redemption identity store"));
                }
                Ok(row)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Json::object()),
            Err(_) => Err(invalid("cannot read Polygon redemption identities")),
        }
    }

    fn save(&self, records: &Json) -> Result<()> {
        jsonutil::save_durable(&self.state.join("prepared.json"), records)
    }
}

fn identity(row: &Json) -> Result<Identity> {
    let hash = row
        .str_field("tx_hash")?
        .parse::<B256>()
        .ok()
        .filter(|h| *h != B256::ZERO)
        .ok_or_else(|| invalid("invalid prepared Polygon redemption hash"))?;
    let nonce = row
        .str_field("nonce")?
        .parse::<u64>()
        .map_err(|_| invalid("invalid prepared Polygon nonce"))?;
    if row.str_field("status")? != "PREPARED" {
        return Err(invalid("invalid Polygon redemption identity state"));
    }
    Ok(Identity { hash, nonce })
}

fn bound_record(row: &Json, binding: &Json) -> Result<Identity> {
    if row.get("binding") != Some(binding) {
        return Err(invalid(
            "redemption identity belongs to different approved economics",
        ));
    }
    identity(row)
}

fn rpc_result(pending: Pending) -> Result<Json> {
    let response = pending
        .read()
        .map_err(|_| invalid("Polygon redemption RPC response unavailable"))?;
    let row = response.body;
    if response.status != 200
        || row.int_field("id")? != 1
        || row.str_field("jsonrpc")? != "2.0"
        || row.get("error").is_some_and(|error| *error != Json::Null)
    {
        return Err(invalid(
            "unbound or rejected Polygon redemption RPC response",
        ));
    }
    row.get("result")
        .cloned()
        .ok_or_else(|| invalid("Polygon redemption RPC result missing"))
}

fn decimal(value: impl ToString) -> Json {
    Json::str(value.to_string())
}

fn decimal_field(row: &Json, field: &str) -> Result<U256> {
    U256::from_str_radix(row.str_field(field)?, 10)
        .map_err(|_| invalid("invalid finalized redemption amount"))
}

fn hex_value(value: impl std::fmt::LowerHex) -> Json {
    Json::str(format!("{value:#x}"))
}

fn quantity(value: Json) -> Result<U256> {
    let digits = value
        .as_str()
        .and_then(|value| value.strip_prefix("0x"))
        .ok_or_else(|| invalid("missing Polygon RPC quantity"))?;
    if digits.is_empty() || digits.len() > 1 && digits.starts_with('0') {
        return Err(invalid("noncanonical Polygon RPC quantity"));
    }
    U256::from_str_radix(digits, 16).map_err(|_| invalid("invalid Polygon RPC quantity"))
}

fn sign(
    key: &SigningKey,
    nonce: u64,
    call: &PositionCall,
    gas: GasPolicy,
) -> Result<Zeroizing<Vec<u8>>> {
    let mut fields = Zeroizing::new(Vec::new());
    CHAIN.encode(&mut *fields);
    nonce.encode(&mut *fields);
    gas.priority_fee_per_gas_wei.encode(&mut *fields);
    gas.max_fee_per_gas_wei.encode(&mut *fields);
    gas.gas_limit.encode(&mut *fields);
    call.to.as_slice().encode(&mut *fields);
    0u8.encode(&mut *fields); // Native value is always zero.
    call.data.as_slice().encode(&mut *fields);
    fields.push(EMPTY_LIST_CODE); // No access list is authorized for this call.
    let (sig, recovery) = key
        .sign_prehash_recoverable(keccak256(&*envelope(&fields)).as_slice())
        .map_err(|_| invalid("Polygon redemption signature failed"))?;
    if recovery.is_x_reduced() {
        return Err(invalid("Polygon signature recovery ID outside EIP-1559"));
    }
    u8::from(recovery.is_y_odd()).encode(&mut *fields);
    let (r, s) = sig.split_bytes();
    for scalar in [r, s] {
        let bytes = scalar
            .iter()
            .position(|b| *b != 0)
            .map_or(&[][..], |i| &scalar[i..]);
        bytes.encode(&mut *fields);
    }
    Ok(envelope(&fields))
}

fn envelope(fields: &[u8]) -> Zeroizing<Vec<u8>> {
    let mut out = Zeroizing::new(vec![2]);
    Header {
        list: true,
        payload_length: fields.len(),
    }
    .encode(&mut *out);
    out.extend_from_slice(fields);
    out
}

#[cfg(test)]
#[path = "redemption_tx_tests.rs"]
mod tests;
