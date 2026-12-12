//! One verified TLS connection per HTTP request. There are no automatic redirects,
//! retries or application data in the handshake.
//!
//! T15 authenticated-connection-reuse decision (R9, 20261210): reuse stays
//! **EVIDENCE-GATED and DISABLED by default**. Enabling it requires real controlled
//! evidence for slow read/write, peer close, UNKNOWN transport outcomes, expired
//! authorization/credential rotation and partial writes, proving that the FirstWrite /
//! PROVEN_NOT_SENT / UNKNOWN fences and every per-request signature/authorization and
//! absolute deadline survive reuse without a blind re-send. Until that evidence exists,
//! each request opens a fresh TLS session (`Connection: close`, no pool, no retry) and a
//! failed or uncertain write is surfaced as UNKNOWN rather than repeated.
use crate::gateway::FirstWrite;
use myrmeon_core::json::Json;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};
use ureq_proto::client::state::RecvResponse;
use ureq_proto::client::{Call, RecvResponseResult, SendRequestResult};
use ureq_proto::http::{Method, Request};
use ureq_proto::BodyMode;
use zeroize::Zeroizing;

const MAX_BODY: usize = 4 * 1024 * 1024;

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn http_error(_: impl std::fmt::Display) -> io::Error {
    // HTTP errors may include a signed request target.
    invalid("invalid native venue HTTP framing")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProductionVenue {
    BinanceSpot,
    BinanceUsdM,
    Polymarket,
}

impl ProductionVenue {
    pub(crate) fn from_product(venue: &str, product: &str) -> Option<Self> {
        match (venue, product) {
            ("binance", "SPOT") => Some(Self::BinanceSpot),
            ("binance", "PERP") => Some(Self::BinanceUsdM),
            ("polymarket", "PREDICTION_CLAIM") => Some(Self::Polymarket),
            _ => None,
        }
    }

    pub(crate) fn host(self) -> &'static str {
        match self {
            Self::BinanceSpot => "api.binance.com",
            Self::BinanceUsdM => "fapi.binance.com",
            Self::Polymarket => "clob.polymarket.com",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Target {
    Controlled(SocketAddr),
    Production(ProductionVenue),
    AccountRead(ProductionVenue),
    BinancePortfolioRead,
}

impl Target {
    fn authority(self) -> String {
        match self {
            Self::Controlled(addr) => format!("localhost:{}", addr.port()),
            Self::Production(venue) | Self::AccountRead(venue) => venue.host().into(),
            Self::BinancePortfolioRead => ProductionVenue::BinanceSpot.host().into(),
        }
    }

    pub(crate) fn label(self) -> String {
        match self {
            Self::Controlled(addr) => addr.to_string(),
            Self::Production(venue) | Self::AccountRead(venue) => venue.host().into(),
            Self::BinancePortfolioRead => ProductionVenue::BinanceSpot.host().into(),
        }
    }

    fn connect(self, timeout: Duration) -> io::Result<(TcpStream, &'static str)> {
        match self {
            Self::Controlled(address) if address.ip().is_loopback() => {
                Ok((TcpStream::connect_timeout(&address, timeout)?, "localhost"))
            }
            Self::Controlled(_) => Err(io::ErrorKind::PermissionDenied.into()),
            Self::Production(venue) | Self::AccountRead(venue) => {
                let host = venue.host();
                crate::exchange_network::connect(host, 443, timeout).map(|stream| (stream, host))
            }
            Self::BinancePortfolioRead => {
                let host = ProductionVenue::BinanceSpot.host();
                crate::exchange_network::connect(host, 443, timeout).map(|stream| (stream, host))
            }
        }
    }
}

impl ProductionVenue {
    pub(crate) fn validate_config(self, venue: &myrmeon_core::json::Json) -> myrmeon_core::error::Result<()> {
        use myrmeon_core::error::EconError;
        let adapter = match self {
            Self::BinanceSpot | Self::BinanceUsdM => "BINANCE_NATIVE_LIVE",
            Self::Polymarket => "POLYMARKET_NATIVE_LIVE",
        };
        if venue.str_field("adapter")? != adapter || crate::credentials::Reference::parse(venue)?.is_none() {
            return Err(EconError::Unsupported("LIVE requires the matching official adapter and a vault credential revision"));
        }
        for key in venue.as_object().ok_or(EconError::Unsupported("invalid venue configuration"))?.keys() {
            let common = matches!(key.as_str(), "adapter" | "credential_ref" | "credential_revision" | "timeout_ms");
            let specific = match self {
                Self::Polymarket => matches!(key.as_str(), "claims" | "polygon_rpc_url" | "reconciliation_poll_ms"),
                _ => key == "recv_window_ms",
            };
            if !common && !specific { return Err(EconError::InvalidInput(format!("unsupported official venue setting {key}"))); }
        }
        Ok(())
    }

    pub(crate) fn permits_order(self, method: &Method, target: &str) -> bool {
        let path = target.split('?').next().unwrap_or("");
        match self {
            Self::BinanceSpot => match *method {
                Method::POST => matches!(path,
                    "/api/v3/order" | "/api/v3/sor/order" | "/api/v3/orderList/oco" | "/api/v3/orderList/oto" | "/api/v3/orderList/otoco"),
                Method::DELETE => matches!(path, "/api/v3/order" | "/api/v3/orderList"),
                _ => false,
            },
            Self::BinanceUsdM => matches!(*method, Method::POST | Method::DELETE)
                && matches!(path, "/fapi/v1/order" | "/fapi/v1/algoOrder"),
            Self::Polymarket => matches!(*method, Method::POST | Method::DELETE) && target == "/order",
        }
    }
    fn permits_account_read(self, method: &Method, target: &str, body: &[u8]) -> bool {
        if *method != Method::GET || !body.is_empty() { return false; }
        let path = target.split('?').next().unwrap_or("");
        match self {
            Self::BinanceSpot => path == "/api/v3/account",
            Self::BinanceUsdM => matches!(path, "/fapi/v3/balance" | "/fapi/v3/positionRisk" | "/fapi/v1/positionSide/dual" | "/fapi/v1/multiAssetsMargin"),
            // Account reads are allowlisted deliberately. `/data/wallet-open-orders` is
            // read-only and used only to report collateral locked by resting orders.
            Self::Polymarket => matches!(path,
                "/auth/derive-api-key" | "/auth/api-keys" | "/balance-allowance" | "/data/wallet-open-orders"),
        }
    }
}

/// One unused TLS connection per controlled endpoint. No order, signature,
/// account, credential or application data enters the handshake worker.
pub(crate) struct Standby {
    refill: std::sync::mpsc::SyncSender<()>,
    ready: Arc<std::sync::Mutex<Option<Session>>>,
}
impl Standby {
    fn start(http: &Http) -> Option<Self> {
        if !matches!(http.target, Target::Controlled(_))
            || std::env::var("MYRMEON_LOOPBACK_PRECONNECT").as_deref() != Ok("1") {
            return None;
        }
        let (refill, rx) = std::sync::mpsc::sync_channel(1);
        let ready = Arc::new(std::sync::Mutex::new(None));
        let slot = ready.clone();
        let (target, tls, timeout) = (http.target, http.tls.clone(), http.timeout);
        std::thread::Builder::new().name("loopback-preconnect".into()).spawn(move || {
            while rx.recv().is_ok() {
                if slot.lock().unwrap().is_some() { continue; }
                if let Ok(session) = Http::handshake(target, tls.clone(), timeout) {
                    *slot.lock().unwrap() = Some(session);
                }
            }
        }).ok()?;
        Some(Self { refill, ready })
    }
    fn take(&self) -> Option<Session> {
        let session = self.ready.lock().unwrap().take();
        let _ = self.refill.try_send(());
        let s = session?;
        s.socket.remaining().ok()?;
        // Discard FIN, errors and unsolicited bytes. A later error after
        // checkout never causes an automatic retry.
        s.socket.stream.set_nonblocking(true).ok()?;
        let peek = s.socket.stream.peek(&mut [0u8; 1]);
        s.socket.stream.set_nonblocking(false).ok()?;
        if matches!(peek, Err(ref e) if e.kind() == io::ErrorKind::WouldBlock) { Some(s) } else { None }
    }
}

// Experimental read-only reuse. A connection belongs to this Http instance,
// never crosses credentials or targets, and cannot be borrowed for an order.
type ReadSlot = Arc<std::sync::Mutex<Option<Session>>>;

pub(crate) struct Http {
    pub read_slot: std::sync::OnceLock<Option<ReadSlot>>,
    pub standby: std::sync::OnceLock<Option<Standby>>,
    pub target: Target,
    pub tls: Arc<ClientConfig>,
    pub runtime: tokio::runtime::Runtime,
    pub timeout: Duration,
}

struct TimedSocket {
    stream: TcpStream,
    deadline: Instant,
}

impl TimedSocket {
    fn remaining(&self) -> io::Result<Duration> {
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|time| !time.is_zero())
            .ok_or(io::ErrorKind::TimedOut.into())
    }
}

impl Read for TimedSocket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(Some(self.remaining()?))?;
        self.stream.read(buf)
    }
}

impl Write for TimedSocket {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(Some(self.remaining()?))?;
        self.stream.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) struct Session {
    tls: ClientConnection,
    socket: TimedSocket,
}

pub(crate) struct Pending {
    read_slot: Option<ReadSlot>,
    session: Session,
    call: Call<RecvResponse>,
}

pub(crate) struct Response {
    pub status: u16,
    pub body: Json,
    pub retry_after: Option<Duration>,
}

impl Http {
    pub(crate) fn production(venue: ProductionVenue, timeout: Duration) -> io::Result<Self> {
        Self::with_public_roots(Target::Production(venue), timeout)
    }

    pub(crate) fn account_read(venue: ProductionVenue, timeout: Duration) -> io::Result<Self> {
        Self::with_public_roots(Target::AccountRead(venue), timeout)
    }

    pub(crate) fn binance_portfolio_read(timeout: Duration) -> io::Result<Self> {
        Self::with_public_roots(Target::BinancePortfolioRead, timeout)
    }

    fn with_public_roots(target: Target, timeout: Duration) -> io::Result<Self> {
        let roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        let mut tls = ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions().map_err(io::Error::other)?
            .with_root_certificates(roots).with_no_client_auth();
        tls.enable_early_data = false;
        tls.resumption = rustls::client::Resumption::disabled();
        Ok(Self {
            standby: Default::default(), read_slot: Default::default(), target, tls: Arc::new(tls),
            runtime: tokio::runtime::Builder::new_multi_thread().worker_threads(1)
                .enable_all().build()?,
            timeout,
        })
    }

    fn handshake(target: Target, tls_config: Arc<ClientConfig>, timeout: Duration) -> io::Result<Session> {
        let deadline = Instant::now() + timeout;
        let (stream, name) = target.connect(timeout)?;
        stream.set_nodelay(true)?;
        let mut socket = TimedSocket { stream, deadline };
        let mut tls =
            ClientConnection::new(tls_config, ServerName::try_from(name).map_err(io::Error::other)?)
                .map_err(io::Error::other)?;
        while tls.is_handshaking() || tls.wants_write() {
            tls.complete_io(&mut socket)?;
        }
        Ok(Session { tls, socket })
    }

    pub fn connect(&self) -> io::Result<Session> {
        Self::handshake(self.target, self.tls.clone(), self.timeout)
    }
    fn reads(&self) -> Option<&ReadSlot> {
        self.read_slot.get_or_init(|| {
            (matches!(self.target, Target::Controlled(_))
                && std::env::var("MYRMEON_LOOPBACK_REUSE_READS").as_deref() == Ok("1"))
                .then(ReadSlot::default)
        }).as_ref()
    }

    pub(crate) fn connect_read(&self) -> io::Result<Session> {
        if let Some(mut session) = self.reads().and_then(|slot| slot.lock().ok()?.take()) {
            if session.socket.remaining().is_ok() && session.socket.stream.set_nonblocking(true).is_ok() {
                let quiet = matches!(session.socket.stream.peek(&mut [0u8;1]),
                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock);
                if quiet && session.socket.stream.set_nonblocking(false).is_ok() {
                    session.socket.deadline = Instant::now() + self.timeout;
                    return Ok(session);
                }
            }
        }
        self.connect()
    }

    pub(crate) fn connect_order(&self) -> io::Result<Session> {
        if let Some(session) = self.standby.get_or_init(|| Standby::start(self))
            .as_ref().and_then(Standby::take) { return Ok(session); }
        self.connect()
    }

    pub fn send(
        &self,
        session: Session,
        method: Method,
        path: &str,
        query: &str,
        key: &str,
        first: Option<&mut FirstWrite<'_>>,
    ) -> io::Result<Pending> {
        let target = Zeroizing::new(format!("{path}?{query}"));
        self.send_application(session, method, &target,
            &[("X-MBX-APIKEY", key)], &[], first)
    }

    pub(crate) fn send_application(
        &self,
        mut session: Session,
        method: Method,
        target: &str,
        headers: &[(&str,&str)],
        body: &[u8],
        mut first: Option<&mut FirstWrite<'_>>,
    ) -> io::Result<Pending> {
        if let Target::AccountRead(venue) = self.target {
            if !venue.permits_account_read(&method, target, body) || first.is_some() {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        if matches!(self.target, Target::BinancePortfolioRead)
            && (method != Method::GET || !body.is_empty() || first.is_some()
                || target.split('?').next() != Some("/sapi/v1/portfolio/account"))
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if let Target::Production(site) = self.target {
            if method != Method::GET && !site.permits_order(&method, target) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        if first.is_none() && method != Method::GET {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if !target.starts_with('/') { return Err(invalid("invalid request target")); }
        let read_slot = if method == Method::GET && first.is_none() { self.reads().cloned() } else { None };
        let mut builder = Request::builder().method(method)
            .uri(format!("https://{}{target}", self.target.authority()))
            .header("Connection", if read_slot.is_some() { "keep-alive" } else { "close" }).header("Accept","application/json")
            .header("Content-Length",body.len());
        let mut head_len = 256usize.checked_add(target.len()).ok_or(io::ErrorKind::InvalidInput)?;
        for &(key,value) in headers {
            head_len = head_len.checked_add(key.len()).and_then(|n|n.checked_add(value.len()))
                .and_then(|n| n.checked_add(4)).ok_or(io::ErrorKind::InvalidInput)?;
            builder=builder.header(key,value);
        }
        let request = builder.body(()).map_err(http_error)?;
        let mut call = Call::new(request).map_err(http_error)?.proceed();
        let mut head = Zeroizing::new(vec![0u8; head_len]);
        let used = call.write(&mut head).map_err(http_error)?;
        let response = match call.proceed().map_err(http_error)? {
            Some(SendRequestResult::RecvResponse(call)) if body.is_empty() => call,
            Some(SendRequestResult::SendBody(mut call)) => {
                if !body.is_empty() { call.consume_direct_write(body.len()).map_err(http_error)?; }
                call.proceed().ok_or_else(||invalid("incomplete HTTP body"))?
            },
            _ => return Err(invalid("incomplete request headers")),
        };
        session.tls.writer().write_all(&head[..used])?;
        session.tls.writer().write_all(body)?;
        let mut ciphertext = Vec::new();
        while session.tls.wants_write() {
            session.tls.write_tls(&mut ciphertext)?;
        }
        if ciphertext.is_empty() {
            return Err(invalid("no TLS application record"));
        }
        let deadline = session.socket.deadline;
        session.socket.remaining()?;
        session.socket.stream.set_nonblocking(true)?;
        let io = {
            let _enter = self.runtime.enter();
            tokio::net::TcpStream::from_std(session.socket.stream.try_clone()?)?
        };
        let mut offset = 0;
        while offset < ciphertext.len() {
            if let Err(error) = self.runtime.block_on(async {
                tokio::time::timeout_at(deadline.into(), io.writable()).await?
            }) {
                // Notify the same capital fence immediately on an error
                // outside try_write. This callback cannot send bytes.
                if offset > 0 {
                    if let Some(gate) = first.as_mut() {
                        let _ = gate(&mut || Err(io::ErrorKind::TimedOut.into()));
                    }
                }
                return Err(error);
            }
            let result = if let Some(gate) = first.as_mut() {
                // Expose a positive prefix separately. Every remaining encrypted application
                // byte is governed by the same scoped STOP and expiry as the first byte.
                let end = if offset == 0 { 1 } else { ciphertext.len() };
                gate(&mut || io.try_write(&ciphertext[offset..end]))
            } else {
                io.try_write(&ciphertext[offset..])
            };
            match result {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    offset += n;
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue
                }
                Err(err) => return Err(err),
            }
        }
        drop(io);
        if let Err(error) = session.socket.stream.set_nonblocking(false) {
            if let Some(gate) = first.as_mut() {
                let _ = gate(&mut || Err(io::Error::other("socket mode transition")));
            }
            return Err(error);
        }
        session.socket.deadline = Instant::now() + self.timeout;
        Ok(Pending {
            read_slot,
            session,
            call: response,
        })
    }
}

impl Pending {
    pub fn read(mut self) -> io::Result<Response> {
        let mut stream = rustls::Stream::new(&mut self.session.tls, &mut self.session.socket);
        let mut input = Zeroizing::new(Vec::new());
        let mut buffer = Zeroizing::new([0u8; 8192]);
        let response = loop {
            let (used, response) = self.call.try_response(&input, false).map_err(http_error)?;
            input.drain(..used);
            if let Some(response) = response {
                break response;
            }
            if used > 0 {
                continue;
            }
            if input.len() >= 32768 {
                return Err(invalid("oversize response headers"));
            }
            let n = stream.read(&mut buffer[..])?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            input.extend_from_slice(&buffer[..n]);
        };
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|h| h.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .map(Duration::from_secs);
        let Some(RecvResponseResult::RecvBody(mut body)) = self.call.proceed() else {
            return Err(invalid("missing native HTTP response body"));
        };
        let close_delimited = matches!(body.body_mode(), BodyMode::CloseDelimited);
        let mut result = Zeroizing::new(Vec::new());
        loop {
            let (used, n) = body.read(&input, &mut buffer[..]).map_err(http_error)?;
            if result.len() + n > MAX_BODY {
                return Err(invalid("oversize native HTTP response"));
            }
            result.extend_from_slice(&buffer[..n]);
            input.drain(..used);
            if body.can_proceed() && !close_delimited {
                break;
            }
            if used != 0 {
                continue;
            }
            if input.len() >= 32768 {
                return Err(invalid("oversize HTTP chunk framing"));
            }
            let n = stream.read(&mut buffer[..])?;
            if n == 0 {
                if close_delimited {
                    break;
                }
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            input.extend_from_slice(&buffer[..n]);
        }
        let json =
            exchange_document(std::str::from_utf8(&result).map_err(http_error)?)?;
        // Explicitly framed, successful, single responses only. Never pool
        // EOF-delimited, ambiguous, unsolicited, or partially consumed data.
        if let Some(slot) = self.read_slot {
            let h = response.headers();
            if status == 200 && input.is_empty() && !close_delimited
                && !h.contains_key("transfer-encoding")
                && h.get_all("connection").iter().count() == 1
                && h.get("connection").is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"keep-alive"))
                && h.get_all("content-length").iter().count() == 1
                && h.get("content-length").and_then(|v| v.to_str().ok()?.parse::<usize>().ok()) == Some(result.len())
                && matches!(self.session.tls.reader().read(&mut [0u8;1]),
                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock)
            {
                if let Ok(mut ready) = slot.lock() { *ready = Some(self.session); }
            }
        }
        Ok(Response {
            status,
            body: json,
            retry_after,
        })
    }
}

/// Public exchange metadata uses decimal JSON tokens. Preserve the spelling and
/// precision of those numbers without weakening the canonical financial IPC parser.
pub(crate) fn public_document(agent: &ureq::Agent, url: &str) -> io::Result<Json> {
    let text = agent.get(url).call().and_then(|mut r| r.body_mut().read_to_string())
        .map_err(|_| io::Error::other("public exchange metadata unavailable"))?;
    exchange_document(&text)
}

fn exchange_document(text: &str) -> io::Result<Json> {
    fn exact(value: serde_json::Value) -> Json {
        use serde_json::Value;
        match value {
            Value::Null => Json::Null,
            Value::Bool(b) => Json::Bool(b),
            Value::String(s) => Json::str(s),
            Value::Number(n) => n.as_i64().map(Json::int).unwrap_or_else(|| Json::str(n.to_string())),
            Value::Array(xs) => Json::array(xs.into_iter().map(exact).collect()),
            Value::Object(xs) => Json::Object(xs.into_iter().map(|(k,v)| (k,exact(v))).collect()),
        }
    }
    serde_json::from_str(text).map(exact).map_err(|_| invalid("invalid exchange JSON"))
}

#[cfg(test)]
mod official_scope_tests {
    use super::*;
    #[test]
    fn usd_m_algo_writes_are_scoped_to_the_single_order_endpoint() {
        use ProductionVenue::*;
        for method in [Method::POST, Method::DELETE] {
            assert!(BinanceUsdM.permits_order(&method, "/fapi/v1/algoOrder?clientAlgoId=local"));
            assert!(!BinanceUsdM.permits_order(&method, "/fapi/v1/algoOpenOrders"));
            assert!(!BinanceSpot.permits_order(&method, "/fapi/v1/algoOrder"));
            assert!(!BinanceUsdM.permits_account_read(&method, "/fapi/v1/algoOrder", b""));
            assert!(!Polymarket.permits_order(&method, "/fapi/v1/algoOrder"));
        }
    }

    #[test]
    fn official_hosts_and_credential_purposes_do_not_overlap() {
        let sites=[(ProductionVenue::BinanceSpot,"BINANCE_NATIVE_LIVE","/api/v3/order","/api/v3/account"),
            (ProductionVenue::BinanceUsdM,"BINANCE_NATIVE_LIVE","/fapi/v1/order","/fapi/v3/balance"),
            (ProductionVenue::Polymarket,"POLYMARKET_NATIVE_LIVE","/order","/balance-allowance")];
        for (site,adapter,order,read) in sites {
            let venue=Json::object().set("adapter",Json::str(adapter)).set("credential_ref",Json::str("local-account")).set("credential_revision",Json::int(2));
            site.validate_config(&venue).unwrap();
            for field in ["addr","ca_der","fixture_credentials","base_url"] { assert!(site.validate_config(&venue.clone().set(field,Json::str("local"))).is_err()); }
            assert!(site.permits_order(&Method::POST,order));
            assert!(site.permits_order(&Method::DELETE,order));
            assert!(!site.permits_order(&Method::POST,"/withdraw"));
            assert!(site.permits_account_read(&Method::GET,read,b""));
            assert!(!site.permits_account_read(&Method::POST,order,b""));
            assert!(!site.permits_account_read(&Method::DELETE,order,b""));
            assert!(!site.permits_account_read(&Method::GET,order,b""));
            assert!(!site.permits_account_read(&Method::GET,read,b"{}"));
        }
    }
}
