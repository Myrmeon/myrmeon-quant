//! Polymarket authenticated user channel: a small supervised WebSocket client
//! and bounded raw-frame decoder.
//!
//! This module only produces read-only `Observation`s. It never books a fill,
//! acknowledges an order or writes economic state. The wakeup layer
//! (`polymarket::wake`) decides which bound own order a hint refers to and
//! either wakes existing REST reconciliation, or (for a confirmed trade with a
//! transaction hash) seeds the existing finalized-receipt verifier. Both paths
//! still end in `VenueReport -> sink -> Core`: no frame is applied directly.
//!
//! Connection policy: one socket per bound venue/account lane (never per
//! strategy), application-level `PING`/`PONG` every 10 s by default, bounded
//! reconnect backoff, a monotonically increasing connection generation and a
//! bounded observation queue. Non-loopback URLs are rejected except the exact
//! official user channel; redirects are never followed and TLS verification is
//! never disabled. Secrets are sent once in the authenticated subscription
//! frame and never logged.
use super::invalid;
use alloy_primitives::B256;
use myrmeon_core::{
    error::Result,
    fixed::{Price, Qty},
    ids::Digest,
    json::Json,
};
use std::{
    io,
    net::{IpAddr, SocketAddr, TcpStream},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tungstenite::{stream::MaybeTlsStream, Message};
use zeroize::Zeroizing;

const FRAME_LIMIT: usize = 2 * 1024 * 1024;
const QUEUE_BYTES: u64 = 8 * 1024 * 1024;

pub(crate) const OFFICIAL_USER_WS: &str = "wss://ws-subscriptions-clob.polymarket.com/ws/user";

#[derive(Clone)]
pub(super) enum SubscriptionSecret {
    ReadOnly,
    Controlled,
    Official(Zeroizing<String>),
}

impl SubscriptionSecret {
    pub(super) fn for_mode<'a>(&'a self, live: bool, key: &'a [u8]) -> io::Result<&'a str> {
        match (self, live) {
            (Self::Official(text), true) => Ok(text.as_str()),
            (Self::Controlled, false) => std::str::from_utf8(key).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "controlled H1 requires a text secret")
            }),
            _ => Err(io::Error::new(io::ErrorKind::InvalidInput, "H1 credential mode")),
        }
    }
}

fn millis(raw: &Json, key: &str, default: u64, min: u64, max: u64) -> Result<Duration> {
    let n = match raw.get(key) {
        None | Some(Json::Null) => default,
        Some(_) => {
            let n = raw.int_field(key)?;
            u64::try_from(n).map_err(|_| invalid(key))?
        }
    };
    if !(min..=max).contains(&n) {
        return Err(invalid(key));
    }
    Ok(Duration::from_millis(n))
}

fn loopback_host(host: &str) -> bool {
    let host = host.trim_matches(|c| c == '[' || c == ']');
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// The only non-loopback endpoint this client may ever reach. It is the exact
/// official user channel; a different port, path, host or scheme is rejected.
fn official_user_url(url: &str) -> bool {
    url == OFFICIAL_USER_WS
}

fn validate_url(url: &str, ca: bool) -> Result<()> {
    let uri: ureq_proto::http::Uri = url
        .parse()
        .map_err(|_| invalid("invalid Polymarket user stream URL"))?;
    if uri.authority().is_none_or(|a| a.as_str().contains('@')) {
        return Err(invalid("user stream URL must not carry credentials"));
    }
    let scheme = uri.scheme_str();
    let host = uri.host().ok_or_else(|| invalid("user stream URL has no host"))?;
    if official_user_url(url) {
        if ca {
            return Err(invalid("official user stream cannot use a local CA override"));
        }
        return Ok(());
    }
    if !loopback_host(host) {
        return Err(invalid("user stream only resolves loopback or the official user channel"));
    }
    match scheme {
        Some("ws") if !ca => Ok(()),
        Some("wss") if ca => Ok(()),
        Some("wss") => Err(invalid("loopback wss requires a local ca_der")),
        _ => Err(invalid("user stream scheme/CA combination is not allowed")),
    }
}

#[derive(Clone, Debug)]
pub(crate) struct H1Config {
    pub(crate) url: String,
    pub(crate) ca_der: Option<PathBuf>,
    pub(crate) ping: Duration,
    pub(crate) pong_timeout: Duration,
    pub(crate) connect_timeout: Duration,
    pub(crate) reconnect: Duration,
    pub(crate) max_reconnect: Duration,
    pub(crate) queue: usize,
    pub(crate) status_file: Option<PathBuf>,
}

impl H1Config {
    /// H1 is opt-in: an absent `venue.h1` (or `enabled != true`) leaves the
    /// pure REST path completely untouched. After formal acceptance the
    /// default may be flipped here, but this candidate keeps it off.
    pub(crate) fn parse(
        venue: &Json,
        live: bool,
        default_status: Option<&Path>,
    ) -> Result<Option<Self>> {
        let Some(raw) = venue.get("h1") else { return Ok(None) };
        match raw {
            Json::Null | Json::Bool(false) => return Ok(None),
            Json::Object(_) if !raw.config_bool("enabled")?.unwrap_or(false) => return Ok(None),
            Json::Object(_) => {}
            _ => return Err(invalid("venue.h1 must be false or an object with enabled")),
        }
        let ca_der = raw.config_str("ca_der")?.map(PathBuf::from);
        let url = raw
            .config_str("url")?
            .map(str::to_owned)
            .unwrap_or_else(|| OFFICIAL_USER_WS.to_owned());
        validate_url(&url, ca_der.is_some())?;
        if official_user_url(&url) != live {
            return Err(invalid("H1 endpoint does not match LIVE/controlled mode"));
        }
        let ping = millis(raw, "ping_ms", 10_000, 20, 3_600_000)?;
        if live && ping != Duration::from_secs(10) {
            return Err(invalid("official user stream requires ping_ms=10000"));
        }
        let reconnect = millis(raw, "reconnect_ms", 500, 20, 300_000)?;
        let max_reconnect = millis(raw, "max_reconnect_ms", 30_000, 20, 900_000)?;
        if reconnect > max_reconnect {
            return Err(invalid("reconnect_ms exceeds max_reconnect_ms"));
        }
        let queue = raw.config_integer_in("queue", 1, 65_536)?.unwrap_or(256) as usize;
        let status_file = match raw.config_str("status_file")? {
            Some("") => None,
            Some(path) => Some(PathBuf::from(path)),
            None => default_status.map(|path| path.with_extension("h1.json")),
        };
        if let Some(path) = status_file.as_deref() {
            let dedicated = default_status.map(|p| p.with_extension("h1.json"));
            if Some(path) == default_status || Some(path) == ca_der.as_deref()
                || (live && dedicated.is_some() && dedicated.as_deref() != Some(path))
                || path.components().any(|part| matches!(part, std::path::Component::ParentDir))
            {
                return Err(invalid("unsafe H1 status path"));
            }
        }
        Ok(Some(Self {
            url,
            ca_der,
            ping,
            pong_timeout: millis(raw, "pong_timeout_ms", 5_000, 20, 300_000)?,
            connect_timeout: millis(raw, "connect_timeout_ms", 3_000, 20, 120_000)?,
            reconnect,
            max_reconnect,
            queue,
            status_file,
        }))
    }
}

/// Raw order-channel observation. `size_matched` is the venue's cumulative
/// quantity, never an increment. Every field needed to attribute the frame is
/// preserved; unrecognised fields are ignored and nothing is interpreted as an
/// economic fact here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OrderObservation {
    pub(crate) fingerprint: u64,
    pub(crate) order_id: String,
    pub(crate) owner: Option<String>,
    pub(crate) market: Option<String>,
    pub(crate) asset_id: Option<String>,
    pub(crate) side: Option<String>,
    pub(crate) event_kind: Option<String>,
    pub(crate) order_type: Option<String>,
    pub(crate) status: Option<String>,
    pub(crate) original_size: Option<Qty>,
    pub(crate) size_matched: Qty,
    pub(crate) price: Option<Price>,
    pub(crate) associate_trades: Vec<String>,
    pub(crate) timestamp: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MakerLeg {
    pub(crate) order_id: String,
    pub(crate) matched_amount: Qty,
    pub(crate) owner: Option<String>,
    pub(crate) asset_id: Option<String>,
    pub(crate) side: Option<String>,
    pub(crate) price: Option<Price>,
}

/// Raw trade-channel observation. A maker leg's `matched_amount` is that
/// order's part of the trade; the top-level `size` is never assigned to every
/// maker order. `transaction_hash` is empty/absent while status is MATCHED.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TradeObservation {
    pub(crate) fingerprint: u64,
    pub(crate) trade_id: String,
    pub(crate) taker_order_id: Option<String>,
    pub(crate) owner: Option<String>,
    pub(crate) market: Option<String>,
    pub(crate) asset_id: Option<String>,
    pub(crate) side: Option<String>,
    pub(crate) size: Option<Qty>,
    pub(crate) price: Option<Price>,
    pub(crate) status: Option<String>,
    pub(crate) transaction_hash: Option<B256>,
    pub(crate) timestamp: Option<i64>,
    pub(crate) maker_orders: Vec<MakerLeg>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Observation {
    Order(OrderObservation),
    Trade(TradeObservation),
}
impl Observation {
    pub(crate) fn fingerprint(&self) -> u64 {
        match self {
            Self::Order(row) => row.fingerprint,
            Self::Trade(row) => row.fingerprint,
        }
    }
}

#[derive(Default)]
pub(crate) struct DecodedFrame {
    pub(crate) observations: Vec<Observation>,
    pub(crate) ignored: u64,
    rejected: bool,
    incomplete: bool,
}

fn token(text: &str, max: usize) -> bool {
    !text.is_empty() && text.len() <= max && text.bytes().all(|b| b.is_ascii_graphic())
}

fn order_key(text: &str) -> bool {
    let hex = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")).unwrap_or(text);
    hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

fn bounded_text<'a>(value: &'a Json, key: &str, max: usize) -> Option<&'a str> {
    value.get(key)?.as_str().filter(|s| token(s, max))
}

// Outer None rejects the entire event. Only an absent key is missing evidence.
fn optional_text(value: &Json, key: &str, max: usize) -> Option<Option<String>> {
    if value.get(key).is_none() {
        return Some(None);
    }
    let text = bounded_text(value, key, max)?;
    match key {
        "side" if !matches!(text, "BUY" | "SELL") => return None,
        "taker_order_id" if !order_key(text) => return None,
        "asset_id" if !text.bytes().all(|b| b.is_ascii_digit()) => return None,
        _ => {}
    }
    Some(Some(text.to_owned()))
}

fn textual(value: &Json, key: &str) -> Option<String> {
    match value.get(key)? {
        Json::Str(text) if text.len() <= 64 => Some(text.clone()),
        Json::Int(n) => Some(n.to_string()),
        _ => None,
    }
}
fn qty_field(value: &Json, key: &str) -> Option<Qty> {
    let text = textual(value, key)?;
    Qty::parse(&text).ok()
}
fn price_field(value: &Json, key: &str) -> Option<Price> {
    let text = textual(value, key)?;
    Price::parse(&text).ok()
}
fn timestamp_field(value: &Json) -> Option<i64> {
    match value.get("timestamp")? {
        Json::Int(n) => Some(*n),
        Json::Str(text) if text.len() <= 32 => text.parse::<i64>().ok(),
        _ => None,
    }
}
fn decode_order(value: &Json, fingerprint: u64) -> Option<Observation> {
    let order_id = bounded_text(value, "id", 128).filter(|id| order_key(id))?.to_owned();
    let size_matched = qty_field(value, "size_matched")?;
    let original_size = match value.get("original_size") {
        None | Some(Json::Null) => None,
        Some(_) => Some(qty_field(value, "original_size")?),
    };
    if let Some(original) = original_size {
        if !original.is_positive() || size_matched > original {
            return None;
        }
    }
    let associate_trades = match value.get("associate_trades") {
        None | Some(Json::Null) => Vec::new(),
        Some(Json::Array(items)) if items.len() <= 64 => {
            let mut ids = Vec::with_capacity(items.len());
            for item in items {
                let id = item.as_str().filter(|s| token(s, 128))?;
                ids.push(id.to_owned());
            }
            ids
        }
        Some(_) => return None,
    };
    Some(Observation::Order(OrderObservation {
        fingerprint,
        order_id,
        owner: optional_text(value, "owner", 128)?,
        market: optional_text(value, "market", 128)?,
        asset_id: optional_text(value, "asset_id", 256)?,
        side: optional_text(value, "side", 16)?,
        event_kind: optional_text(value, "type", 32)?,
        order_type: optional_text(value, "order_type", 16)?,
        status: optional_text(value, "status", 32)?,
        original_size,
        size_matched,
        price: price_field(value, "price"),
        associate_trades,
        timestamp: timestamp_field(value),
    }))
}

fn decode_trade(value: &Json, fingerprint: u64) -> Option<Observation> {
    let trade_id = bounded_text(value, "id", 128)?.to_owned();
    let maker_orders = match value.get("maker_orders") {
        None | Some(Json::Null) => Vec::new(),
        Some(Json::Array(items)) if items.len() <= 64 => {
            let mut legs = Vec::with_capacity(items.len());
            for item in items {
                if !matches!(item, Json::Object(_)) {
                    return None;
                }
                let order_id = bounded_text(item, "order_id", 128).filter(|id| order_key(id))?.to_owned();
                let matched_amount = qty_field(item, "matched_amount").filter(|q| q.is_positive())?;
                legs.push(MakerLeg {
                    order_id,
                    matched_amount,
                    owner: optional_text(item, "owner", 128)?,
                    asset_id: optional_text(item, "asset_id", 256)?,
                    side: optional_text(item, "side", 16)?,
                    price: price_field(item, "price"),
                });
            }
            legs
        }
        Some(_) => return None,
    };
    let status = optional_text(value, "status", 48)?;
    let phase = status.as_deref().map(|s| s.strip_prefix("TRADE_STATUS_").unwrap_or(s));
    if !matches!(phase, None | Some("MATCHED" | "MINED" | "RETRYING" | "CONFIRMED" | "FAILED")) {
        return None;
    }
    let taker_order_id = optional_text(value, "taker_order_id", 128)?;
    let size = match value.get("size") {
        None => None,
        Some(_) => Some(qty_field(value, "size").filter(|q| q.is_positive())?),
    };
    if maker_orders.is_empty() && (taker_order_id.is_none() || size.is_none()) {
        return None;
    }
    let snake = value.get("transaction_hash");
    let camel = value.get("transactionHash");
    if snake.is_some() && camel.is_some() {
        return None;
    }
    let transaction_hash = match snake.or(camel) {
        None | Some(Json::Null) => None,
        Some(Json::Str(text)) if text.is_empty() => None,
        Some(Json::Str(text)) if order_key(text) => Some(text.parse::<B256>().ok()?),
        _ => return None,
    };
    Some(Observation::Trade(TradeObservation {
        fingerprint,
        trade_id,
        taker_order_id,
        owner: optional_text(value, "owner", 128)?,
        market: optional_text(value, "market", 128)?,
        asset_id: optional_text(value, "asset_id", 256)?,
        side: optional_text(value, "side", 16)?,
        size,
        price: price_field(value, "price"),
        transaction_hash: if phase == Some("CONFIRMED") { transaction_hash } else { None },
        status,
        timestamp: timestamp_field(value),
        maker_orders,
    }))
}

fn rejected(value: &Json) -> bool {
    value.get("error").is_some_and(|err| !matches!(err, Json::Null | Json::Bool(false)))
        || matches!(value.get("success"), Some(Json::Bool(false)))
        || matches!(value.get("code"), Some(Json::Int(401 | 403)))
        || ["type", "event_type", "status"].iter().any(|field| {
            value.get(field).and_then(Json::as_str).is_some_and(|s| {
                matches!(s.to_ascii_lowercase().as_str(), "error" | "unauthorized" | "auth_failed" | "forbidden")
            })
        })
}

fn decode_one(value: &Json, fingerprint: u64) -> Option<Observation> {
    match value.get("event_type").and_then(Json::as_str) {
        Some("order") => decode_order(value, fingerprint),
        Some("trade") => decode_trade(value, fingerprint),
        _ => None,
    }
}

/// Bounded decode of one text frame. A frame may hold one raw user event or an
/// array of them. Malformed elements are counted and ignored; no partial
/// maker-leg list is ever attributed. The fingerprint is content-based so an
/// identical retransmit does not advance any order's hint version.
pub(crate) fn decode_frame(text: &str) -> DecodedFrame {
    let mut decoded = DecodedFrame::default();
    if text.len() > FRAME_LIMIT {
        decoded.ignored = 1;
        decoded.incomplete = true;
        return decoded;
    }
    let Ok(root) = Json::parse(text) else {
        decoded.ignored = 1;
        decoded.rejected = matches!(text.to_ascii_uppercase().as_str(),
            "INVALID AUTH" | "UNAUTHORIZED" | "INVALID API KEY" | "AUTHENTICATION FAILED"
            | "INVALID OPERATION" | "FORBIDDEN" | "ERROR");
        return decoded;
    };
    let elements = match &root {
        Json::Array(items) => items.as_slice(),
        _ => std::slice::from_ref(&root),
    };
    if elements.len() > 1024 || elements.iter().any(rejected) {
        decoded.ignored = elements.len() as u64;
        decoded.incomplete = elements.len() > 1024;
        decoded.rejected = !decoded.incomplete;
        return decoded;
    }
    for element in elements {
        let bytes = element.canonical_bytes();
        let digest = Digest::of(&bytes);
        let fingerprint = u64::from_be_bytes(digest.as_bytes()[..8].try_into().expect("eight bytes"));
        match decode_one(element, fingerprint) {
            Some(observation) => decoded.observations.push(observation),
            None => {
                decoded.ignored += 1;
                decoded.incomplete |= matches!(element.get("event_type").and_then(Json::as_str),
                    Some("order" | "trade"));
            }
        }
    }
    decoded
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[derive(Default)]
pub(crate) struct StreamMetrics {
    pub(crate) generation: AtomicU64,
    /// Set only after a decoded event. Subscription and PONG alone prove no coverage.
    pub(crate) connected: AtomicBool,
    pub(crate) subscribed: AtomicBool,
    pub(crate) auth_rejections: AtomicU64,
    pub(crate) gaps: AtomicU64,
    pub(crate) dropped: AtomicU64,
    pub(crate) queue_bytes: AtomicU64,
    delivery: Mutex<()>,
    handshake: Mutex<Option<TcpStream>>,
    pub(crate) connects: AtomicU64,
    pub(crate) reconnects: AtomicU64,
    pub(crate) connect_failures: AtomicU64,
    pub(crate) observations: AtomicU64,
    pub(crate) ignored: AtomicU64,
    pub(crate) overflow: AtomicU64,
    pub(crate) queue_depth: AtomicI64,
    pub(crate) last_pong_ms: AtomicI64,
    pub(crate) last_connect_ms: AtomicI64,
}

impl StreamMetrics {
    fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
}

enum UserSocket {
    /// Loopback plain WS or official TLS via the shared exchange transport.
    Shared(crate::exchange_network::PublicWebSocket),
    /// Loopback WSS with a locally supplied CA and normal hostname verification.
    LocalTls(tungstenite::WebSocket<MaybeTlsStream<TcpStream>>),
}

impl UserSocket {
    fn send_text(&mut self, text: &str) -> io::Result<()> {
        let result = match self {
            Self::Shared(socket) => socket
                .send(Message::Text(text.to_owned().into()))
                .and_then(|_| socket.flush()),
            Self::LocalTls(socket) => socket
                .send(Message::Text(text.to_owned().into()))
                .and_then(|_| socket.flush()),
        };
        result.map_err(|_| io::Error::other("user stream write failed"))
    }
    fn read(&mut self) -> std::result::Result<Message, tungstenite::Error> {
        match self {
            Self::Shared(socket) => socket.read(),
            Self::LocalTls(socket) => socket.read(),
        }
    }
    fn tick_timeouts(&mut self, timeout: Duration) {
        match self {
            Self::Shared(socket) => match socket.get_mut() {
                MaybeTlsStream::Plain(stream) => {
                    let _ = stream.set_read_timeout(Some(timeout));
                    let _ = stream.set_write_timeout(Some(timeout));
                }
                MaybeTlsStream::Rustls(stream) => {
                    let _ = stream.sock.set_read_timeout(Some(timeout));
                    let _ = stream.sock.set_write_timeout(Some(timeout));
                }
                _ => {}
            },
            Self::LocalTls(socket) => match socket.get_mut() {
                MaybeTlsStream::Plain(stream) => {
                    let _ = stream.set_read_timeout(Some(timeout));
                    let _ = stream.set_write_timeout(Some(timeout));
                }
                MaybeTlsStream::Rustls(stream) => {
                    let _ = stream.sock.set_read_timeout(Some(timeout));
                    let _ = stream.sock.set_write_timeout(Some(timeout));
                }
                _ => {}
            },
        }
    }
    fn send_pong(&mut self, payload: Vec<u8>) {
        let result = match self {
            Self::Shared(socket) => socket
                .send(Message::Pong(payload.into()))
                .and_then(|_| socket.flush()),
            Self::LocalTls(socket) => socket
                .send(Message::Pong(payload.into()))
                .and_then(|_| socket.flush()),
        };
        let _ = result;
    }
    fn close(&mut self) {
        match self {
            Self::Shared(socket) => {
                let _ = socket.close(None);
                let _ = socket.flush();
            }
            Self::LocalTls(socket) => {
                let _ = socket.close(None);
                let _ = socket.flush();
            }
        }
    }
}

fn loopback_socket(host: &str, port: u16, timeout: Duration) -> io::Result<TcpStream> {
    let host = host.trim_matches(|c| c == '[' || c == ']');
    let ip = if host.eq_ignore_ascii_case("localhost") {
        IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
    } else {
        host.parse::<IpAddr>().map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "loopback host required"))?
    };
    if !ip.is_loopback() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "loopback host required"));
    }
    TcpStream::connect_timeout(&SocketAddr::new(ip, port), timeout)
}

/// Drive the local TLS and WebSocket upgrade on a nonblocking socket so a
/// stalled peer can never hold the reader thread past the connect deadline or
/// a stop request. Windows does not reliably wake a blocked `recv` when a
/// duplicated handle is shut down, so the deadline/stop check must be ours.
fn local_tls_upgrade(
    cfg: &H1Config,
    tls: rustls::ClientConfig,
    host: &str,
    tcp: TcpStream,
    stop: &AtomicBool,
) -> io::Result<tungstenite::WebSocket<MaybeTlsStream<TcpStream>>> {
    use tungstenite::client::IntoClientRequest;
    use tungstenite::{ClientHandshake, HandshakeError};
    let deadline = Instant::now() + cfg.connect_timeout;
    let server = rustls::pki_types::ServerName::try_from(host.to_owned())
        .map_err(|_| io::Error::other("invalid user stream TLS server name"))?
        .to_owned();
    let mut connection = rustls::ClientConnection::new(Arc::new(tls), server)
        .map_err(|_| io::Error::other("user stream TLS configuration"))?;
    tcp.set_nonblocking(true)?;
    loop {
        if stop.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "user stream stopping"));
        }
        let mut sock = &tcp;
        match connection.complete_io(&mut sock) {
            Ok(_) => {
                if !connection.is_handshaking() {
                    break;
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(error) => {
                return Err(io::Error::other(format!("user stream TLS handshake failed: {error}")));
            }
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "user stream TLS handshake timed out",
            ));
        }
        thread::sleep(Duration::from_millis(2));
    }
    let stream = MaybeTlsStream::Rustls(rustls::StreamOwned::new(connection, tcp));
    let request = cfg
        .url
        .as_str()
        .into_client_request()
        .map_err(|_| io::Error::other("invalid user stream WebSocket request"))?;
    let mut limits = tungstenite::protocol::WebSocketConfig::default();
    limits.max_frame_size = Some(FRAME_LIMIT);
    limits.max_message_size = Some(FRAME_LIMIT);
    let mut mid = ClientHandshake::start(stream, request, Some(limits))
        .map_err(|_| io::Error::other("user stream WebSocket handshake failed"))?;
    loop {
        if stop.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "user stream stopping"));
        }
        match mid.handshake() {
            Ok((mut socket, _response)) => {
                if let MaybeTlsStream::Rustls(stream) = socket.get_mut() {
                    stream.sock.set_nonblocking(false)?;
                }
                return Ok(socket);
            }
            Err(HandshakeError::Interrupted(next)) => {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "user stream WebSocket handshake timed out",
                    ));
                }
                mid = next;
                thread::sleep(Duration::from_millis(2));
            }
            Err(HandshakeError::Failure(error)) => {
                return Err(io::Error::other(format!(
                    "user stream WebSocket handshake failed: {error}"
                )));
            }
        }
    }
}

fn connect_local_tls(cfg: &H1Config, ca: &Path, metrics: &StreamMetrics, stop: &AtomicBool) -> io::Result<UserSocket> {
    let uri: ureq_proto::http::Uri = cfg
        .url
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid user stream URL"))?;
    let host = uri
        .host()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing user stream host"))?;
    let port = uri.port_u16().unwrap_or(443);
    let tcp = loopback_socket(host, port, cfg.connect_timeout)?;
    tcp.set_nodelay(true)?;
    tcp.set_read_timeout(Some(cfg.connect_timeout))?;
    tcp.set_write_timeout(Some(cfg.connect_timeout))?;
    let certificate = std::fs::read(ca).map_err(|_| io::Error::other("cannot read user stream CA"))?;
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(rustls::pki_types::CertificateDer::from(certificate))
        .map_err(|_| io::Error::other("invalid user stream CA"))?;
    let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|_| io::Error::other("user stream TLS configuration"))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    tls.enable_early_data = false;
    tls.resumption = rustls::client::Resumption::disabled();
    {
        let mut pending = metrics.handshake.lock().unwrap();
        if stop.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "user stream stopping"));
        }
        *pending = Some(tcp.try_clone()?);
    }
    let result = local_tls_upgrade(cfg, tls, host, tcp, stop);
    metrics.handshake.lock().unwrap().take();
    result.map(UserSocket::LocalTls)
}

fn connect(cfg: &H1Config, metrics: &StreamMetrics, stop: &AtomicBool) -> io::Result<UserSocket> {
    validate_url(&cfg.url, cfg.ca_der.is_some())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "user stream URL rejected"))?;
    if let Some(ca) = &cfg.ca_der {
        connect_local_tls(cfg, ca, metrics, stop)
    } else {
        let mut socket = crate::exchange_network::websocket(&cfg.url, cfg.connect_timeout)
            .map_err(|_| io::Error::other("user stream connect failed"))?;
        socket.set_config(|limits| {
            limits.max_frame_size = Some(FRAME_LIMIT);
            limits.max_message_size = Some(FRAME_LIMIT);
        });
        Ok(UserSocket::Shared(socket))
    }
}

fn sleep_interruptible(mut wait: Duration, stop: &AtomicBool) -> bool {
    while !wait.is_zero() {
        if stop.load(Ordering::Acquire) {
            return true;
        }
        let slice = wait.min(Duration::from_millis(25));
        thread::sleep(slice);
        wait = wait.saturating_sub(slice);
    }
    stop.load(Ordering::Acquire)
}

fn is_idle(error: &tungstenite::Error) -> bool {
    matches!(error, tungstenite::Error::Io(io) if matches!(io.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted))
}

// One outstanding application ping. Control-frame pongs and unsolicited
// text cannot acknowledge it or advance the stability window.
struct Heartbeat {
    next: Instant,
    deadline: Option<Instant>,
    answered: bool,
}

impl Heartbeat {
    fn new(now: Instant, ping: Duration) -> Self {
        Self { next: now + ping, deadline: None, answered: false }
    }
    fn expired(&self, now: Instant) -> bool {
        self.deadline.is_some_and(|at| now >= at)
    }
    fn start_ping(&mut self, now: Instant, ping: Duration, timeout: Duration) -> bool {
        if self.deadline.is_some() || now < self.next {
            return false;
        }
        self.next = now + ping;
        self.deadline = Some(now + timeout);
        true
    }
    fn pong(&mut self, now: Instant) -> bool {
        if self.deadline.is_none() || self.expired(now) {
            return false;
        }
        self.deadline = None;
        self.answered = true;
        true
    }
}

// Conservative charge for decoded objects, including inline headers and
// each field's maximum accepted length. A single reader makes reservations.
fn queue_cost(row: &Observation) -> u64 {
    let extra = match row {
        Observation::Order(order) => order.associate_trades.len() * 160,
        Observation::Trade(trade) => trade.maker_orders.len() * 1024,
    };
    (2048 + extra) as u64
}

struct Charge(Arc<StreamMetrics>, u64);
impl Drop for Charge {
    fn drop(&mut self) {
        self.0.queue_depth.fetch_sub(1, Ordering::Relaxed);
        self.0.queue_bytes.fetch_sub(self.1, Ordering::Relaxed);
    }
}

type Queued = (u64, Observation, Charge);

fn enqueue(
    metrics: &Arc<StreamMetrics>,
    queue: &SyncSender<Queued>,
    generation: u64,
    observation: Observation,
) -> bool {
    let cost = queue_cost(&observation);
    if metrics.queue_bytes.load(Ordering::Relaxed) + cost > QUEUE_BYTES {
        return false;
    }
    metrics.queue_bytes.fetch_add(cost, Ordering::Relaxed);
    metrics.queue_depth.fetch_add(1, Ordering::Relaxed);
    // The guard also rolls back failed sends and abandoned messages.
    queue.try_send((generation, observation, Charge(metrics.clone(), cost))).is_ok()
}

fn dispatch(
    receiver: Receiver<Queued>,
    metrics: Arc<StreamMetrics>,
    stop: Arc<AtomicBool>,
    sink: Arc<dyn Fn(Observation) + Send + Sync>,
) {
    while let Ok((generation, observation, charge)) = receiver.recv() {
        drop(charge);
        let _delivery = metrics.delivery.lock().unwrap();
        if stop.load(Ordering::Acquire) || generation == 0 || generation != metrics.generation() {
            metrics.dropped.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        sink(observation);
    }
}

impl StreamMetrics {
    fn invalidate(&self) {
        self.generation.store(0, Ordering::Release);
        self.connected.store(false, Ordering::Release);
        self.subscribed.store(false, Ordering::Release);
        // Wait for an admitted callback before notifying recovery or allowing
        // a new generation. Never hold the gate while waiting for network I/O.
        drop(self.delivery.lock().unwrap());
    }
}

fn reader_loop(
    cfg: H1Config,
    auth: Zeroizing<String>,
    metrics: Arc<StreamMetrics>,
    queue: SyncSender<Queued>,
    stop: Arc<AtomicBool>,
    notify: Arc<dyn Fn() + Send + Sync>,
) {
    let mut generation = 0u64;
    let mut backoff = cfg.reconnect;
    let tick = (cfg.ping.min(cfg.pong_timeout) / 4)
        .min(Duration::from_millis(200)).max(Duration::from_millis(5));
    while !stop.load(Ordering::Acquire) {
        let mut socket = match connect(&cfg, &metrics, &stop) {
            Ok(socket) => socket,
            Err(_) => {
                metrics.connect_failures.fetch_add(1, Ordering::Relaxed);
                notify();
                if sleep_interruptible(backoff, &stop) {
                    break;
                }
                backoff = (backoff.saturating_mul(2)).min(cfg.max_reconnect);
                continue;
            }
        };
        if stop.load(Ordering::Acquire) {
            break;
        }
        generation += 1;
        metrics.connects.fetch_add(1, Ordering::Relaxed);
        metrics.last_connect_ms.store(now_ms(), Ordering::Relaxed);
        metrics.last_pong_ms.store(0, Ordering::Relaxed);
        socket.tick_timeouts(tick);
        let sent = socket.send_text(auth.as_str()).is_ok();
        if sent {
            metrics.generation.store(generation, Ordering::Release);
            metrics.subscribed.store(true, Ordering::Release);
            notify();
        } else {
            metrics.connect_failures.fetch_add(1, Ordering::Relaxed);
        }
        let started = Instant::now();
        let mut heartbeat = Heartbeat::new(started, cfg.ping);
        let mut stable = false;
        let mut next_loss_notice = started;
        'session: while sent && !stop.load(Ordering::Acquire) {
            let now = Instant::now();
            if heartbeat.expired(now) {
                break;
            }
            if heartbeat.start_ping(now, cfg.ping, cfg.pong_timeout)
                && socket.send_text("PING").is_err()
            {
                break;
            }
            let frame = socket.read();
            if heartbeat.expired(Instant::now()) || stop.load(Ordering::Acquire) {
                break;
            }
            match frame {
                Ok(Message::Text(text)) => {
                    let text = text.as_str().trim();
                    if text.eq_ignore_ascii_case("PONG") {
                        if heartbeat.pong(Instant::now()) {
                            metrics.last_pong_ms.store(now_ms(), Ordering::Relaxed);
                            notify();
                        }
                        continue;
                    }
                    if text.is_empty() {
                        continue;
                    }
                    let decoded = decode_frame(text);
                    metrics.ignored.fetch_add(decoded.ignored, Ordering::Relaxed);
                    if decoded.rejected {
                        metrics.auth_rejections.fetch_add(1, Ordering::Relaxed);
                        break;
                    }
                    if decoded.incomplete && now >= next_loss_notice {
                        // Preserve valid siblings. Bound rechecks on repeated malformed input.
                        next_loss_notice = now + Duration::from_secs(1);
                        metrics.gaps.fetch_add(1, Ordering::Release);
                        notify();
                    }
                    let mut rows = decoded.observations.into_iter();
                    while let Some(observation) = rows.next() {
                        metrics.observations.fetch_add(1, Ordering::Relaxed);
                        if !enqueue(&metrics, &queue, generation, observation) {
                            metrics.overflow.fetch_add(1, Ordering::Relaxed);
                            metrics.dropped.fetch_add(1 + rows.len() as u64, Ordering::Relaxed);
                            break 'session;
                        }
                        if !metrics.connected.swap(true, Ordering::AcqRel) {
                            notify();
                        }
                    }
                }
                Ok(Message::Binary(_)) => {
                    metrics.ignored.fetch_add(1, Ordering::Relaxed);
                }
                Ok(Message::Ping(payload)) => socket.send_pong(payload.into()),
                Ok(Message::Pong(_) | Message::Frame(_)) => {}
                Ok(Message::Close(_)) => break,
                Err(error) if is_idle(&error) => {}
                Err(_) => break,
            }
            if !stable && heartbeat.answered && started.elapsed() >= cfg.ping.saturating_mul(2)
                && metrics.connected.load(Ordering::Acquire)
            {
                stable = true;
                backoff = cfg.reconnect;
            }
        }
        metrics.invalidate();
        if !stop.load(Ordering::Acquire) {
            metrics.gaps.fetch_add(1, Ordering::Release);
            metrics.reconnects.fetch_add(1, Ordering::Relaxed);
        }
        notify();
        socket.close();
        if sleep_interruptible(backoff, &stop) {
            break;
        }
        backoff = (backoff.saturating_mul(2)).min(cfg.max_reconnect);
    }
    metrics.invalidate();
    notify();
}

fn finish_start(
    dispatcher: JoinHandle<()>,
    reader: io::Result<JoinHandle<()>>,
) -> io::Result<(JoinHandle<()>, JoinHandle<()>)> {
    match reader {
        Ok(reader) => Ok((reader, dispatcher)),
        Err(error) => {
            let _ = dispatcher.join();
            Err(error)
        }
    }
}

/// Spawn the single connection + dispatcher pair for this lane. Observations
/// are delivered in arrival order through a bounded queue. A reconnect bumps
/// the generation; any still-queued observation from an older generation is
/// dropped before it reaches the wake layer.
pub(crate) struct UserStream {
    metrics: Arc<StreamMetrics>,
    stop: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
    dispatcher: Option<JoinHandle<()>>,
    notify: Arc<dyn Fn() + Send + Sync>,
}

impl UserStream {
    pub(crate) fn spawn(
        cfg: H1Config,
        auth: zeroize::Zeroizing<String>,
        metrics: Arc<StreamMetrics>,
        sink: Arc<dyn Fn(Observation) + Send + Sync>,
        notify: Arc<dyn Fn() + Send + Sync>,
    ) -> io::Result<Self> {
        let (sender, receiver) = mpsc::sync_channel(cfg.queue.max(1));
        let stop = Arc::new(AtomicBool::new(false));
        // Start the receiver first. A failed reader spawn drops the only
        // sender and unblocks recv, so rollback needs no network timeouts.
        let dispatcher_metrics = metrics.clone();
        let dispatcher_stop = stop.clone();
        let dispatcher = thread::Builder::new()
            .name("pm-user-hints".into())
            .spawn(move || dispatch(receiver, dispatcher_metrics, dispatcher_stop, sink))?;
        let reader_stop = stop.clone();
        let reader_metrics = metrics.clone();
        let reader_notify = notify.clone();
        let reader = thread::Builder::new()
            .name("pm-user-stream".into())
            .spawn(move || reader_loop(cfg, auth, reader_metrics, sender, reader_stop, reader_notify));
        let (reader, dispatcher) = finish_start(dispatcher, reader)?;
        Ok(Self {
            metrics,
            stop,
            reader: Some(reader),
            dispatcher: Some(dispatcher),
            notify,
        })
    }
}

impl Drop for UserStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(tcp) = self.metrics.handshake.lock().unwrap().take() {
            let _ = tcp.shutdown(std::net::Shutdown::Both);
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        if let Some(dispatcher) = self.dispatcher.take() {
            let _ = dispatcher.join();
        }
        (self.notify)();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::time::Instant;

    fn order_frame() -> String {
        Json::object()
            .set("event_type", Json::str("order"))
            .set("id", Json::str(format!("0x{}", "77".repeat(32))))
            .set("owner", Json::str("owner"))
            .set("market", Json::str("0x01"))
            .set("asset_id", Json::str("17"))
            .set("side", Json::str("BUY"))
            .set("type", Json::str("UPDATE"))
            .set("order_type", Json::str("GTC"))
            .set("status", Json::str("MATCHED"))
            .set("original_size", Json::str("10"))
            .set("size_matched", Json::str("6"))
            .set("price", Json::str("0.5"))
            .set("timestamp", Json::str("100"))
            .canonical_string()
    }

    fn trade_frame(trade_id: &str) -> String {
        let leg = Json::object()
            .set("order_id", Json::str(format!("0x{}", "77".repeat(32))))
            .set("matched_amount", Json::str("6"))
            .set("side", Json::str("BUY"));
        Json::object()
            .set("event_type", Json::str("trade"))
            .set("id", Json::str(trade_id))
            .set("taker_order_id", Json::str(format!("0x{}", "ab".repeat(32))))
            .set("market", Json::str("0x01"))
            .set("asset_id", Json::str("17"))
            .set("side", Json::str("SELL"))
            .set("size", Json::str("6"))
            .set("price", Json::str("0.5"))
            .set("status", Json::str("MATCHED"))
            .set("transaction_hash", Json::str(""))
            .set("maker_orders", Json::array(vec![leg]))
            .set("timestamp", Json::str("101"))
            .canonical_string()
    }

    fn wait_until(mut check: impl FnMut() -> bool, timeout: Duration) -> bool {
        let end = Instant::now() + timeout;
        loop {
            if check() {
                return true;
            }
            if Instant::now() >= end {
                return false;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn test_config(url: String) -> H1Config {
        H1Config {
            url,
            ca_der: None,
            ping: Duration::from_millis(80),
            pong_timeout: Duration::from_millis(400),
            connect_timeout: Duration::from_secs(2),
            reconnect: Duration::from_millis(60),
            max_reconnect: Duration::from_millis(300),
            queue: 16,
            status_file: None,
        }
    }

    fn subscription() -> Zeroizing<String> {
        Zeroizing::new(
            Json::object()
                .set(
                    "auth",
                    Json::object()
                        .set("apiKey", Json::str("test-api-key"))
                        .set("secret", Json::str("test-api-secret"))
                        .set("passphrase", Json::str("test-passphrase")),
                )
                .set("type", Json::str("user"))
                .canonical_string(),
        )
    }

    #[test]
    fn h1_endpoint_mode_and_configuration_are_checked_together() {
        let cfg = |url: &str| Json::object()
            .set("enabled", Json::Bool(true))
            .set("url", Json::str(url));
        let parse = |raw, live| H1Config::parse(&Json::object().set("h1", raw),
            live, Some(Path::new("lane.json")));
        assert!(parse(Json::Bool(true), true).is_err());
        assert!(parse(Json::Bool(false), true).unwrap().is_none());
        let local = cfg("ws://127.0.0.1:9000/ws/user");
        let official = cfg(OFFICIAL_USER_WS);
        assert!(parse(local.clone(), true).is_err());
        assert!(parse(cfg("wss://localhost:10000/ws/user").set("ca_der", Json::str("ca.der")), true).is_err());
        assert!(parse(official.clone(), false).is_err());
        assert!(parse(official.clone(), true).unwrap().is_some());
        assert!(parse(local.clone(), false).unwrap().is_some());
        assert!(parse(official.clone().set("ping_ms", Json::int(100)), true).is_err());
        assert!(parse(official.set("status_file", Json::str("elsewhere.json")), true).is_err());
        assert!(parse(local.clone().set("status_file", Json::str("lane.json")), false).is_err());
        assert!(parse(local.set("max_reconnect_ms", Json::int(100)), false).is_err());
    }

    #[test]
    fn subscription_only_uses_credentials_for_the_selected_mode() {
        let official = SubscriptionSecret::Official(Zeroizing::new("encoded".to_owned()));
        assert_eq!(official.for_mode(true, &[0xff]).unwrap(), "encoded");
        assert!(official.for_mode(false, b"controlled").is_err());
        assert!(SubscriptionSecret::ReadOnly.for_mode(false, b"raw").is_err());
        assert!(SubscriptionSecret::ReadOnly.for_mode(true, b"raw").is_err());
        assert!(SubscriptionSecret::Controlled.for_mode(true, b"raw").is_err());
        assert!(SubscriptionSecret::Controlled.for_mode(false, &[0xff]).is_err());
        assert_eq!(SubscriptionSecret::Controlled.for_mode(false, b"synthetic").unwrap(), "synthetic");
    }

    #[test]
    fn unanswered_ping_expires_even_if_another_ping_is_due() {
        let now = Instant::now();
        for (interval, timeout) in [(10000, 5000), (80, 80), (80, 400)] {
            let ping = Duration::from_millis(interval);
            let timeout = Duration::from_millis(timeout);
            let mut hb = Heartbeat::new(now, ping);
            assert!(!hb.pong(now));
            assert!(hb.start_ping(now + ping, ping, timeout));
            assert!(!hb.start_ping(now + ping + ping, ping, timeout));
            assert!(hb.expired(now + ping + timeout));
            assert!(!hb.pong(now + ping + timeout));
            assert!(!hb.answered);
            let mut hb = Heartbeat::new(now, ping);
            assert!(hb.start_ping(now + ping, ping, timeout));
            assert!(hb.pong(now + ping + timeout / 2));
            assert!(!hb.expired(now + ping + timeout));
        }
    }

    fn test_leg(n: usize) -> Json {
        Json::object().set("order_id", Json::str(format!("0x{n:064x}")))
            .set("matched_amount", Json::str("1"))
    }

    fn raw_trade(legs: usize) -> Json {
        Json::object().set("event_type", Json::str("trade"))
            .set("id", Json::str("trade-1"))
            .set("status", Json::str("CONFIRMED"))
            .set("transaction_hash", Json::str(format!("0x{}", "01".repeat(32))))
            .set("maker_orders", Json::array((1..=legs).map(test_leg).collect()))
    }

    #[test]
    fn malformed_identity_is_distinct_from_missing_identity() {
        let trade = raw_trade(1);
        assert!(decode_trade(&trade, 1).is_some());
        for key in ["owner", "asset_id", "side", "market", "taker_order_id"] {
            for bad in [Json::Null, Json::int(12), Json::str(""), Json::str(" "),
                        Json::str("a".repeat(257))] {
                assert!(decode_trade(&trade.clone().set(key, bad.clone()), 1).is_none());
                if matches!(key, "owner" | "asset_id" | "side") {
                    let legs = Json::array(vec![test_leg(1), test_leg(2).set(key, bad)]);
                    assert!(decode_trade(&trade.clone().set("maker_orders", legs), 1).is_none());
                }
            }
        }
        for (key, bad) in [("side", "MAYBE"), ("asset_id", "x"), ("status", "UNKNOWN"),
                           ("transaction_hash", "0x12"), ("taker_order_id", "garbage")] {
            assert!(decode_trade(&trade.clone().set(key, Json::str(bad)), 1).is_none());
        }
        let row = trade.set("status", Json::str("MATCHED"));
        let Some(Observation::Trade(event)) = decode_trade(&row, 1) else { panic!() };
        assert!(event.transaction_hash.is_none());
    }

    #[test]
    fn rejection_does_not_count_as_a_user_event() {
        assert!(rejected(&Json::object().set("error", Json::str("invalid auth"))));
        assert!(rejected(&Json::object().set("code", Json::int(403))));
        assert!(rejected(&Json::object().set("success", Json::Bool(false))));
        assert!(!rejected(&raw_trade(1)));
    }

    #[test]
    fn maker_budget_and_closed_generations_are_accounted() {
        let row = decode_trade(&raw_trade(64), 1).unwrap();
        assert!(decode_trade(&raw_trade(65), 1).is_none());
        let metrics = Arc::new(StreamMetrics::default());
        metrics.generation.store(1, Ordering::Release);
        let (tx, rx) = mpsc::sync_channel(2);
        assert!(enqueue(&metrics, &tx, 1, row.clone()));
        metrics.invalidate();
        metrics.generation.store(2, Ordering::Release);
        assert!(enqueue(&metrics, &tx, 2, row.clone()));
        assert!(!enqueue(&metrics, &tx, 2, row.clone()));
        assert_eq!(metrics.queue_depth.load(Ordering::Relaxed), 2);
        drop(tx);
        let delivered = Arc::new(AtomicU64::new(0));
        let seen = delivered.clone();
        dispatch(rx, metrics.clone(), Arc::new(AtomicBool::new(false)), Arc::new(move |_| {
            seen.fetch_add(1, Ordering::Relaxed);
        }));
        assert_eq!(delivered.load(Ordering::Relaxed), 1);
        assert_eq!(metrics.dropped.load(Ordering::Relaxed), 1);
        let (tx, rx) = mpsc::sync_channel(512);
        for _ in 0..QUEUE_BYTES / queue_cost(&row) {
            assert!(enqueue(&metrics, &tx, 2, row.clone()));
        }
        assert!(!enqueue(&metrics, &tx, 2, row));
        assert!(metrics.queue_bytes.load(Ordering::Relaxed) <= QUEUE_BYTES);
        drop(tx);
        dispatch(rx, metrics.clone(), Arc::new(AtomicBool::new(true)), Arc::new(|_| panic!()));
        assert_eq!(metrics.queue_depth.load(Ordering::Relaxed), 0);
        assert_eq!(metrics.queue_bytes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn startup_failure_joins_the_waiting_dispatcher() {
        let (tx, rx) = mpsc::sync_channel(1);
        let done = Arc::new(AtomicBool::new(false));
        let completed = done.clone();
        let dispatcher = thread::spawn(move || {
            dispatch(rx, Arc::new(StreamMetrics::default()), Arc::new(AtomicBool::new(false)),
                Arc::new(|_| panic!()));
            completed.store(true, Ordering::Release);
        });
        drop(tx); // A failed spawn drops the closure holding the only sender.
        assert!(finish_start(dispatcher, Err(io::Error::other("injected"))).is_err());
        assert!(done.load(Ordering::Acquire));
    }

    #[test]
    fn oversized_or_malformed_events_signal_recovery_without_partial_legs() {
        let decoded = decode_frame(&raw_trade(65).canonical_string());
        assert!(decoded.incomplete && decoded.observations.is_empty());
        assert!(decode_frame(&" ".repeat(FRAME_LIMIT + 1)).incomplete);
        let array = Json::array(vec![raw_trade(1); 1025]);
        let decoded = decode_frame(&array.canonical_string());
        assert!(decoded.incomplete && decoded.observations.is_empty());
        assert!(decode_frame(r#"{"type":"error","message":"bad key"}"#).rejected);
    }

    #[test]
    fn rejected_subscription_and_control_pong_cannot_claim_coverage() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let metrics = Arc::new(StreamMetrics::default());
        let stream = UserStream::spawn(test_config(format!("ws://{addr}/ws/user")),
            subscription(), metrics.clone(), Arc::new(|_| panic!()), Arc::new(|| {})).unwrap();
        for round in 0..2 {
            let mut incoming = None;
            assert!(wait_until(|| {
                incoming = listener.accept().ok();
                incoming.is_some()
            }, Duration::from_secs(3)));
            let (tcp, _) = incoming.unwrap();
            tcp.set_nonblocking(false).unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut ws = tungstenite::accept(tcp).unwrap();
            assert!(matches!(ws.read(), Ok(Message::Text(_))));
            if round == 0 {
                ws.send(Message::Text(r#"{"type":"error"}"#.into())).unwrap();
                assert!(wait_until(|| metrics.auth_rejections.load(Ordering::Acquire) == 1,
                    Duration::from_secs(2)));
            } else {
                assert!(matches!(ws.read(), Ok(Message::Text(text)) if text.as_str() == "PING"));
                ws.send(Message::Pong(Vec::new().into())).unwrap();
                assert!(wait_until(|| metrics.reconnects.load(Ordering::Acquire) >= 2,
                    Duration::from_secs(2)));
            }
            assert!(!metrics.connected.load(Ordering::Acquire));
            assert_eq!(metrics.last_pong_ms.load(Ordering::Relaxed), 0);
        }
        drop(stream);
        assert_eq!(metrics.queue_depth.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn stalled_loopback_tls_is_interrupted_on_drop() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut cfg = test_config(format!("wss://localhost:{port}/ws/user"));
        cfg.ca_der = Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/binance_fixture/ca.der"));
        cfg.connect_timeout = Duration::from_secs(15);
        let metrics = Arc::new(StreamMetrics::default());
        let stream = UserStream::spawn(cfg, subscription(), metrics.clone(), Arc::new(|_| panic!()),
            Arc::new(|| {})).unwrap();
        let mut silent = None;
        assert!(wait_until(|| {
            if silent.is_none() { silent = listener.accept().ok(); }
            silent.is_some() && metrics.handshake.lock().unwrap().is_some()
        }, Duration::from_secs(3)));
        let start = Instant::now();
        drop(stream);
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(!metrics.connected.load(Ordering::Acquire));
        drop(silent);
    }

    /// Real loopback socket: raw user subscription + auth, PING/PONG heartbeat,
    /// raw order/trade frame decode, reconnect with a new generation and clean
    /// shutdown of both tasks.
    #[test]
    fn loopback_user_stream_subscribes_heartbeats_decodes_and_reconnects() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = stop.clone();
        let server_seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = server_seen.clone();
        let server = thread::spawn(move || {
            let mut connections = 0u32;
            while !server_stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((tcp, _)) => {
                        tcp.set_nonblocking(false).unwrap();
                        tcp.set_nodelay(true).unwrap();
                        let mut ws = match tungstenite::accept(tcp) {
                            Ok(ws) => ws,
                            Err(_) => continue,
                        };
                        connections += 1;
                        let mut subscribed = false;
                        let mut pings = 0u32;
                        let mut sent_first = false;
                        let mut sent_second = false;
                        loop {
                            if server_stop.load(Ordering::Acquire) {
                                break;
                            }
                            match ws.read() {
                                Ok(Message::Text(text)) => {
                                    let text = text.as_str().to_owned();
                                    seen.lock().unwrap().push(text.clone());
                                    if !subscribed {
                                        subscribed = true;
                                        assert_eq!(text, subscription().as_str());
                                        if connections == 2 && !sent_second {
                                            sent_second = true;
                                            let _ = ws.send(Message::Text(trade_frame("trade-2").into()));
                                        }
                                    } else if text == "PING" {
                                        pings += 1;
                                        let _ = ws.send(Message::Text("PONG".into()));
                                        let _ = ws.flush();
                                        if connections == 1 && !sent_first {
                                            sent_first = true;
                                            let _ = ws.send(Message::Text(order_frame().into()));
                                            let _ = ws.send(Message::Text(trade_frame("trade-1").into()));
                                            let _ = ws.flush();
                                        }
                                    }
                                }
                                Ok(Message::Close(_)) => break,
                                Ok(_) => {}
                                Err(tungstenite::Error::Io(error))
                                    if matches!(
                                        error.kind(),
                                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                                    ) => {}
                                Err(_) => break,
                            }
                            // Close the first connection after at least one
                            // heartbeat exchange and the two frames were sent.
                            if connections == 1 && sent_first && pings >= 2 {
                                let _ = ws.close(None);
                                let _ = ws.flush();
                                break;
                            }
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let metrics = Arc::new(StreamMetrics::default());
        let sink_seen = Arc::new(Mutex::new(Vec::<Observation>::new()));
        let sink_buf = sink_seen.clone();
        let sink: Arc<dyn Fn(Observation) + Send + Sync> =
            Arc::new(move |observation| sink_buf.lock().unwrap().push(observation));
        let stream = UserStream::spawn(
            test_config(format!("ws://{addr}/ws/user")),
            subscription(),
            metrics.clone(),
            sink,
            Arc::new(|| {}),
        )
        .unwrap();

        let ready = wait_until(
            || {
                sink_seen.lock().unwrap().len() >= 3
                    && metrics.generation.load(Ordering::Acquire) >= 2
                    && metrics.connects.load(Ordering::Relaxed) >= 2
                    && metrics.last_pong_ms.load(Ordering::Relaxed) > 0
            },
            Duration::from_secs(6),
        );
        assert!(
            ready,
            "loopback user stream did not subscribe/decod/reconnect: gen={} connects={} reconnects={} obs={}",
            metrics.generation.load(Ordering::Acquire),
            metrics.connects.load(Ordering::Relaxed),
            metrics.reconnects.load(Ordering::Relaxed),
            sink_seen.lock().unwrap().len()
        );
        let observations = sink_seen.lock().unwrap().clone();
        let order = observations
            .iter()
            .find_map(|observation| match observation {
                Observation::Order(row) => Some(row),
                _ => None,
            })
            .expect("order frame decoded");
        assert_eq!(order.size_matched, Qty::parse("6").unwrap());
        assert_eq!(order.original_size, Some(Qty::parse("10").unwrap()));
        let trades: Vec<_> = observations
            .iter()
            .filter_map(|observation| match observation {
                Observation::Trade(row) => Some(row),
                _ => None,
            })
            .collect();
        assert!(trades.iter().any(|row| row.trade_id == "trade-1"));
        assert!(trades.iter().any(|row| row.trade_id == "trade-2"), "second generation frame missing");
        assert!(trades.iter().all(|row| row.maker_orders.len() == 1
            && row.maker_orders[0].matched_amount == Qty::parse("6").unwrap()));
        assert!(metrics.reconnects.load(Ordering::Relaxed) >= 1);
        assert!(metrics.connected.load(Ordering::Acquire));
        assert!(metrics.overflow.load(Ordering::Relaxed) == 0);
        // Subscription text (contains the test auth fields) was sent once per
        // connection and then only application PINGs.
        let sent = server_seen.lock().unwrap().clone();
        assert_eq!(sent.iter().filter(|text| text.contains("apiKey")).count(), 2);
        assert!(sent.iter().filter(|text| text.as_str() == "PING").count() >= 2);

        let started = Instant::now();
        drop(stream);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "user stream shutdown blocked: {:?}",
            started.elapsed()
        );
        assert!(!metrics.connected.load(Ordering::Acquire));
        // The reader/dispatcher tasks are fully joined: no generation, no
        // subscription and no queued callback survives the dropped stream.
        assert_eq!(metrics.generation.load(Ordering::Acquire), 0);
        assert!(!metrics.subscribed.load(Ordering::Acquire));
        assert_eq!(metrics.queue_depth.load(Ordering::Relaxed), 0);
        stop.store(true, Ordering::Release);
        let _ = server.join();
    }

    /// Loopback WSS with a locally supplied CA: certificate/hostname validation
    /// stays enabled (the fixture certificate is for `localhost`).
    #[test]
    fn loopback_wss_validates_local_ca_and_delivers_frames() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = stop.clone();
        let server = thread::spawn(move || {
            while !server_stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((tcp, _)) => {
                        tcp.set_nonblocking(false).unwrap();
                        let mut ws = match tungstenite::accept(crate::polymarket::clob::tests::peer(tcp)) {
                            Ok(ws) => ws,
                            Err(_) => continue,
                        };
                        loop {
                            if server_stop.load(Ordering::Acquire) {
                                break;
                            }
                            match ws.read() {
                                Ok(Message::Text(text)) => {
                                    if text.as_str() == "PING" {
                                        let _ = ws.send(Message::Text("PONG".into()));
                                        let _ = ws.flush();
                                    } else if text.as_str().contains("apiKey") {
                                        let _ = ws.send(Message::Text(order_frame().into()));
                                        let _ = ws.flush();
                                    }
                                }
                                Ok(Message::Close(_)) => break,
                                Ok(_) => {}
                                Err(tungstenite::Error::Io(error))
                                    if matches!(
                                        error.kind(),
                                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                                    ) => {}
                                Err(_) => break,
                            }
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        let metrics = Arc::new(StreamMetrics::default());
        let seen = Arc::new(Mutex::new(Vec::<Observation>::new()));
        let buf = seen.clone();
        let mut cfg = test_config(format!("wss://localhost:{}/ws/user", addr.port()));
        cfg.ca_der = Some(
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/binance_fixture/ca.der"),
        );
        let stream = UserStream::spawn(
            cfg,
            subscription(),
            metrics.clone(),
            Arc::new(move |observation| buf.lock().unwrap().push(observation)),
            Arc::new(|| {}),
        )
        .unwrap();
        let ready = wait_until(
            || seen.lock().unwrap().iter().any(|o| matches!(o, Observation::Order(row) if row.size_matched == Qty::parse("6").unwrap())),
            Duration::from_secs(6),
        );
        assert!(ready, "loopback WSS did not deliver the order frame");
        drop(stream);
        stop.store(true, Ordering::Release);
        let _ = server.join();
    }

    /// T04: callbacks already queued from an old/closed connection generation
    /// are inert after a reconnect; only the current generation reaches the
    /// hint sink. A late old-generation callback cannot claim coverage or
    /// revoke the new generation's events.
    #[test]
    fn t04_stale_generation_callback_is_inert_across_reconnect() {
        let row = decode_trade(&raw_trade(1), 1).unwrap();
        let metrics = Arc::new(StreamMetrics::default());
        let (tx, rx) = mpsc::sync_channel(8);
        metrics.generation.store(2, Ordering::Release);
        // A callback still carrying the previous connection's generation is
        // queued after the reconnect already published generation 2.
        assert!(enqueue(&metrics, &tx, 1, row.clone()));
        assert!(enqueue(&metrics, &tx, 2, row.clone()));
        drop(tx);
        let delivered = Arc::new(AtomicU64::new(0));
        let seen = delivered.clone();
        dispatch(rx, metrics.clone(), Arc::new(AtomicBool::new(false)), Arc::new(move |_| {
            seen.fetch_add(1, Ordering::Relaxed);
        }));
        assert_eq!(delivered.load(Ordering::Relaxed), 1, "old-generation callback was delivered");
        assert_eq!(metrics.dropped.load(Ordering::Relaxed), 1);
        // Disconnect invalidates the current generation before the next connect:
        // a late callback from the just-closed connection is inert as well.
        metrics.invalidate();
        metrics.generation.store(3, Ordering::Release);
        let (tx, rx) = mpsc::sync_channel(8);
        assert!(enqueue(&metrics, &tx, 2, row.clone()));
        assert!(enqueue(&metrics, &tx, 3, row));
        drop(tx);
        let delivered = Arc::new(AtomicU64::new(0));
        let seen = delivered.clone();
        dispatch(rx, metrics.clone(), Arc::new(AtomicBool::new(false)), Arc::new(move |_| {
            seen.fetch_add(1, Ordering::Relaxed);
        }));
        assert_eq!(delivered.load(Ordering::Relaxed), 1, "closed-generation callback was delivered");
        assert_eq!(metrics.dropped.load(Ordering::Relaxed), 2);
    }
}
