//! Cancellable, per-session Windows TCP writer. Only the writer thread owns an
//! outstanding OVERLAPPED. Service/STOP threads signal an owned event; they never
//! cancel arbitrary IO, close raw handles, or wait for completion.
use std::io::{self, Write as _};
use std::net::TcpStream;
use std::os::windows::io::{AsRawHandle, AsRawSocket, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::Networking::WinSock::{
    WSAGetLastError, WSAGetOverlappedResult, WSASend, WSABUF, WSA_IO_PENDING, SOCKET,
};
use windows_sys::Win32::System::IO::{CancelIoEx, OVERLAPPED};
use windows_sys::Win32::System::Threading::{
    CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};

fn event() -> io::Result<OwnedHandle> {
    // SAFETY: unnamed manual-reset, initially nonsignaled event. Ownership is
    // transferred once to OwnedHandle; no raw CloseHandle is used elsewhere.
    let raw = unsafe { CreateEventW(null(), 1, 0, null()) };
    if raw.is_null() { return Err(io::Error::last_os_error()); }
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

pub(super) struct CancelSignal {
    event: OwnedHandle,
    requested: AtomicBool,
}

impl CancelSignal {
    pub(super) fn new() -> io::Result<Self> {
        Ok(Self { event: event()?, requested: AtomicBool::new(false) })
    }

    pub(super) fn request(&self) {
        self.requested.store(true, Ordering::Release);
        // A pending sender also checks the latched atomic periodically, so an
        // unexpected SetEvent failure cannot turn a request into a lost wakeup.
        if unsafe { SetEvent(self.event.as_raw_handle()) } == 0 {
            let _ = writeln!(io::stderr().lock(), "session writer cancel event: {}", io::Error::last_os_error());
        }
    }

    fn requested(&self) -> bool { self.requested.load(Ordering::Acquire) }
}

pub(super) struct Sender<'a> {
    socket: &'a TcpStream,
    cancel: &'a CancelSignal,
    completion: OwnedHandle,
    overlapped: Box<OVERLAPPED>,
    pending_total: &'a AtomicU64,
    pending_now: &'a AtomicBool,
}

impl<'a> Sender<'a> {
    pub(super) fn new(socket: &'a TcpStream, cancel: &'a CancelSignal,
                      pending_total: &'a AtomicU64, pending_now: &'a AtomicBool) -> io::Result<Self> {
        Ok(Self { socket, cancel, completion: event()?,
            // Zero is the documented initial state. hEvent is assigned before use.
            overlapped: Box::new(unsafe { std::mem::zeroed() }), pending_total, pending_now })
    }

    pub(super) fn write_frame(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.write_frame_with_timeout(bytes, None)
    }

    pub(super) fn write_frame_with_timeout(&mut self, bytes: &[u8], timeout: Option<Duration>) -> io::Result<()> {
        if bytes.len() > myrmeon_platform::ipc::MAX_FRAME_BYTES || bytes.len() > u32::MAX as usize {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
        }
        // Scatter/gather the frozen four-byte header and original body in one
        // send where possible, without copying. Short completions may cross the
        // header/body boundary, so advance one offset through the entire frame.
        let header = (bytes.len() as u32).to_be_bytes();
        let total = header.len() + bytes.len();
        let mut offset = 0;
        while offset < total {
            if self.cancel.requested() {
                return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "session writer canceled"));
            }
            let (head, body) = if offset < header.len() {
                (&header[offset..], bytes)
            } else {
                (&header[header.len()..], &bytes[offset - header.len()..])
            };
            let transferred = self.send_once(head, body, timeout)?;
            if transferred == 0 || transferred > total - offset {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "invalid overlapped send completion length"));
            }
            offset += transferred;
        }
        Ok(())
    }

    fn send_once(&mut self, head: &[u8], body: &[u8], timeout: Option<Duration>) -> io::Result<usize> {
        let socket = self.socket.as_raw_socket() as SOCKET;
        let done = self.completion.as_raw_handle();
        // No operation from an earlier call is pending here: send_once does not
        // return until initiation fails or this exact operation completes.
        if unsafe { ResetEvent(done) } == 0 { return Err(io::Error::last_os_error()); }
        *self.overlapped = unsafe { std::mem::zeroed() };
        self.overlapped.hEvent = done;
        let op: *mut OVERLAPPED = &mut *self.overlapped;
        let buffers = [
            WSABUF { len: head.len() as u32, buf: head.as_ptr() as *mut u8 },
            WSABUF { len: body.len() as u32, buf: body.as_ptr() as *mut u8 },
        ];
        let buffers = if head.is_empty() { &buffers[1..] }
            else if body.is_empty() { &buffers[..1] } else { &buffers[..] };
        // SAFETY: the boxed operation, event, socket, and immutable bytes remain
        // alive until completion. Only one send is outstanding; no completion
        // callback and no other thread touches `op`. WSASend does not mutate bytes.
        // The immediate-byte-count pointer is deliberately NULL for overlapped IO;
        // obtain the actual length from WSAGetOverlappedResult in both paths.
        let rc = unsafe { WSASend(socket, buffers.as_ptr(), buffers.len() as u32, null_mut(), 0, op, None) };
        if rc != 0 {
            let err = unsafe { WSAGetLastError() };
            if err != WSA_IO_PENDING as i32 { return Err(io::Error::from_raw_os_error(err)); }
            self.pending_total.fetch_add(1, Ordering::Relaxed);
            self.pending_now.store(true, Ordering::Release);
            let events = [self.cancel.event.as_raw_handle(), done];
            let deadline = timeout.and_then(|timeout| Instant::now().checked_add(timeout));
            loop {
                if self.cancel.requested() {
                    Self::cancel_and_reap(socket, op, done);
                    break;
                }
                // Service sends without a deadline. The wakeup interval guards the
                // cancellation signal and also honors a caller's existing write timeout.
                let wait_ms = if let Some(deadline) = deadline {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        Self::cancel_and_reap(socket, op, done);
                        self.pending_now.store(false, Ordering::Release);
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "socket write timed out"));
                    }
                    remaining.as_millis().clamp(1, 250) as u32
                } else {
                    250
                };
                let result = unsafe { WaitForMultipleObjects(2, events.as_ptr(), 0, wait_ms) };
                if result == WAIT_OBJECT_0 + 1 { break; }
                if result == WAIT_OBJECT_0 {
                    Self::cancel_and_reap(socket, op, done);
                    break;
                }
                if result == WAIT_TIMEOUT { continue; }
                // Unexpected wait error: retire this transport, but first ensure
                // that the OS has released every pointer used by the operation.
                let err = io::Error::last_os_error();
                Self::cancel_and_reap(socket, op, done);
                self.pending_now.store(false, Ordering::Release);
                return Err(err);
            }
        }
        let mut transferred = 0u32;
        let mut flags = 0u32;
        // Immediate completion is already signaled. The pending path only reaches
        // here after its own completion event has become signaled, even on cancel.
        let ok = unsafe { WSAGetOverlappedResult(socket, op, &mut transferred, 1, &mut flags) };
        // Capture last error before any other OS call.
        let error = if ok == 0 { Some(unsafe { WSAGetLastError() }) } else { None };
        self.pending_now.store(false, Ordering::Release);
        if let Some(error) = error { return Err(io::Error::from_raw_os_error(error)); }
        Ok(transferred as usize)
    }

    fn cancel_and_reap(socket: SOCKET, op: *mut OVERLAPPED, done: HANDLE) {
        // CancelIoEx requests cancellation; success (or ERROR_NOT_FOUND due to a
        // racing completion) is NOT proof that the buffers may be freed. Never
        // cancel the reader or any unrelated socket IO (non-NULL operation ptr).
        if unsafe { CancelIoEx(socket as HANDLE, op) } == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(1168) { // ERROR_NOT_FOUND
                let _ = writeln!(io::stderr().lock(), "session writer CancelIoEx: {err}");
            }
        }
        // No fake bounded-success path: if a provider does not signal completion,
        // retain the operation and buffers and do not publish writer_exited. The
        // ordinary Windows TCP provider's cancellation bound is a target test.
        // An event here is uniquely owned and cannot be closed concurrently.
        let mut reported = false;
        loop {
            let status = unsafe { WaitForSingleObject(done, 1000) };
            if status == WAIT_OBJECT_0 { return; }
            if !reported {
                // A logging failure must not panic and unwind borrowed buffers
                // while an OS operation may still be using them.
                let _ = writeln!(io::stderr().lock(),
                    "session writer cancellation not yet completed; wait_status={status}; retaining IO buffers");
                reported = true;
            }
            if status != WAIT_TIMEOUT {
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
        }
    }
}
