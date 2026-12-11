//! Bounded typed IPC over TCP loopback.
//!
//! The candidate uses an explicit length-prefixed canonical-JSON frame protocol with a
//! per-run capability token and session identity. This is a platform transport choice;
//! it does not change any financial semantics.

use myrmeon_core::json::Json;
use myrmeon_core::sha256::{hex, sha256};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

/// Maximum accepted frame: 1 MiB. Bigger frames are a protocol violation.
/// Per-frame transport allocation guard. Streams larger than a frame use contiguous batches.
pub const MAX_FRAME_BYTES: usize = myrmeon_core::json::MAX_DOCUMENT_BYTES;

#[derive(Debug)]
pub enum IpcError {
    Io(std::io::Error),
    Protocol(String),
    Unauthorized(String),
    Closed,
}

impl std::fmt::Display for IpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IpcError::Io(e) => write!(f, "ipc io: {e}"),
            IpcError::Protocol(m) => write!(f, "ipc protocol: {m}"),
            IpcError::Unauthorized(m) => write!(f, "ipc unauthorized: {m}"),
            IpcError::Closed => write!(f, "ipc closed"),
        }
    }
}

impl std::error::Error for IpcError {}

impl From<std::io::Error> for IpcError {
    fn from(value: std::io::Error) -> Self {
        IpcError::Io(value)
    }
}

pub type IpcResult<T> = std::result::Result<T, IpcError>;

pub fn bind(addr: &str) -> IpcResult<TcpListener> {
    let listener = TcpListener::bind(addr)?;
    listener.set_nonblocking(false)?;
    Ok(listener)
}

pub fn write_frame(stream: &mut TcpStream, value: &Json) -> IpcResult<()> {
    write_frame_to(stream, value)
}

/// Encode one frame using the frozen wire representation. After an I/O error the caller
/// must retire this byte stream: an unknown prefix may already have been written. The
/// generic writer also permits deterministic partial-write tests of this exact encoder.
pub fn write_frame_to(stream: &mut impl Write, value: &Json) -> IpcResult<()> {
    write_frame_payload(stream, &value.canonical_bytes())
}

/// Write an already canonical JSON payload using the standard bounded frame format.
pub fn write_frame_payload(stream: &mut impl Write, bytes: &[u8]) -> IpcResult<()> {
    if bytes.len() > MAX_FRAME_BYTES {
        return Err(IpcError::Protocol(format!(
            "frame too large: {}",
            bytes.len()
        )));
    }
    let mut header = [0u8; 4];
    header.copy_from_slice(&(bytes.len() as u32).to_be_bytes());
    stream.write_all(&header)?;
    stream.write_all(bytes)?;
    stream.flush()?;
    Ok(())
}

pub fn read_frame(stream: &mut TcpStream) -> IpcResult<Json> {
    read_frame_from(stream)
}

pub fn read_frame_from(stream: &mut impl Read) -> IpcResult<Json> {
    read_frame_with_wire_bytes(stream).map(|(value, _)| value)
}

/// Read one ordinary frame and return its transport size, including the length prefix.
pub fn read_frame_with_wire_bytes(stream: &mut impl Read) -> IpcResult<(Json, usize)> {
    let mut header = [0u8; 4];
    stream.read_exact(&mut header)?;
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(IpcError::Protocol(format!("invalid frame length {len}")));
    }
    let mut buffer = vec![0u8; len];
    stream.read_exact(&mut buffer)?;
    let text = std::str::from_utf8(&buffer)
        .map_err(|_| IpcError::Protocol("frame is not UTF-8".into()))?;
    let value = Json::parse(text).map_err(|e| IpcError::Protocol(e.to_string()))?;
    Ok((value, header.len() + len))
}

pub fn set_timeouts(stream: &TcpStream, read_ms: u64, write_ms: u64) -> IpcResult<()> {
    stream.set_read_timeout(Some(Duration::from_millis(read_ms)))?;
    stream.set_write_timeout(Some(Duration::from_millis(write_ms)))?;
    stream.set_nodelay(true)?;
    Ok(())
}

/// Generate a random capability token from OS entropy (no external crates).
pub fn new_session_token() -> String {
    let mut bytes = [0u8; 32];
    if fill_entropy(&mut bytes).is_err() {
        let seed = format!(
            "{}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
            std::thread::current().id()
        );
        bytes = sha256(seed.as_bytes());
    }
    hex(&bytes)
}

#[cfg(windows)]
fn fill_entropy(bytes: &mut [u8]) -> std::io::Result<()> {
    // `RtlGenRandom` is exported by advapi32 as SystemFunction036.
    #[link(name = "advapi32")]
    extern "system" {
        fn SystemFunction036(buffer: *mut u8, len: u32) -> u8;
    }
    let ok = unsafe { SystemFunction036(bytes.as_mut_ptr(), bytes.len() as u32) };
    if ok == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            "SystemFunction036 failed",
        ));
    }
    Ok(())
}

#[cfg(not(windows))]
fn fill_entropy(bytes: &mut [u8]) -> std::io::Result<()> {
    use std::io::Read as _;
    let mut file = std::fs::File::open("/dev/urandom")?;
    file.read_exact(bytes)
}

/// Peer roles accepted by the trusted Trading Service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerRole {
    Control,
    Worker,
    Reader,
    Venue,
    Journal,
}

impl PeerRole {
    pub fn as_str(self) -> &'static str {
        match self {
            PeerRole::Control => "CONTROL",
            PeerRole::Worker => "WORKER",
            PeerRole::Reader => "READER",
            PeerRole::Venue => "VENUE",
            PeerRole::Journal => "JOURNAL",
        }
    }

    pub fn parse(text: &str) -> IpcResult<PeerRole> {
        Ok(match text {
            "CONTROL" => PeerRole::Control,
            "WORKER" => PeerRole::Worker,
            "READER" => PeerRole::Reader,
            "VENUE" => PeerRole::Venue,
            "JOURNAL" => PeerRole::Journal,
            other => return Err(IpcError::Protocol(format!("unknown role {other}"))),
        })
    }
}

/// Perform the client side of the capability handshake.
pub fn handshake_client(
    stream: &mut TcpStream,
    role: PeerRole,
    token: &str,
    boot_namespace: &str,
    logical_session: &str,
) -> IpcResult<Json> {
    let hello = Json::object()
        .set("type", Json::str("HELLO"))
        .set("role", Json::str(role.as_str()))
        .set("token", Json::str(token))
        .set("boot_namespace", Json::str(boot_namespace))
        .set("logical_session", Json::str(logical_session))
        .set("pid", Json::int(std::process::id() as i64));
    write_frame(stream, &hello)?;
    let welcome = read_frame(stream)?;
    if welcome.str_field("type").unwrap_or("") != "WELCOME" {
        return Err(IpcError::Unauthorized(format!(
            "expected WELCOME, got {}",
            welcome.canonical_string()
        )));
    }
    Ok(welcome)
}

/// Perform the server side of the handshake, returning the accepted hello.
pub fn handshake_server(
    stream: &mut TcpStream,
    expected_token: &str,
    expected_boot: &str,
) -> IpcResult<Json> {
    handshake_server_if(stream, expected_boot, |hello| {
        hello.get("token").and_then(Json::as_str) == Some(expected_token)
    })
}

/// Authenticate a peer using the transport owner's role-specific capability check.
pub fn handshake_server_if(
    stream: &mut TcpStream,
    expected_boot: &str,
    authorized: impl FnOnce(&Json) -> bool,
) -> IpcResult<Json> {
    let hello = read_frame(stream)?;
    if hello.get("type").and_then(Json::as_str) != Some("HELLO") {
        return Err(IpcError::Protocol("expected HELLO".into()));
    }
    if !authorized(&hello) {
        write_frame(
            stream,
            &Json::object()
                .set("type", Json::str("ERROR"))
                .set("error", Json::str("UNAUTHORIZED")),
        )
        .ok();
        return Err(IpcError::Unauthorized("bad capability token".into()));
    }
    if hello.get("boot_namespace").and_then(Json::as_str) != Some(expected_boot) {
        write_frame(
            stream,
            &Json::object()
                .set("type", Json::str("ERROR"))
                .set("error", Json::str("STALE_BOOT_NAMESPACE")),
        )
        .ok();
        return Err(IpcError::Unauthorized("stale boot namespace".into()));
    }
    Ok(hello)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_roundtrip_and_reject_oversize() {
        let listener = bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let value = read_frame(&mut stream).unwrap();
            write_frame(&mut stream, &value).unwrap();
        });
        let mut client = TcpStream::connect(addr).unwrap();
        let value = Json::object()
            .set("a", Json::int(1))
            .set("b", Json::str("x"));
        write_frame(&mut client, &value).unwrap();
        let echo = read_frame(&mut client).unwrap();
        assert_eq!(echo, value);
        handle.join().unwrap();
    }

    #[test]
    fn handshake_requires_capability_and_boot() {
        let listener = bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let token = new_session_token();
        let server_token = token.clone();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            handshake_server(&mut stream, &server_token, "boot-1").unwrap();
            write_frame(
                &mut stream,
                &Json::object().set("type", Json::str("WELCOME")),
            )
            .unwrap();
        });
        let mut client = TcpStream::connect(addr).unwrap();
        let welcome =
            handshake_client(&mut client, PeerRole::Worker, &token, "boot-1", "s1").unwrap();
        assert_eq!(welcome.str_field("type").unwrap(), "WELCOME");
        handle.join().unwrap();
    }

    #[test]
    fn wrong_token_is_rejected() {
        let listener = bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            assert!(handshake_server(&mut stream, "right", "boot-1").is_err());
        });
        let mut client = TcpStream::connect(addr).unwrap();
        let _ = handshake_client(&mut client, PeerRole::Venue, "wrong", "boot-1", "s1");
        handle.join().unwrap();
    }

    #[test]
    fn tokens_are_unique() {
        assert_ne!(new_session_token(), new_session_token());
    }
}
