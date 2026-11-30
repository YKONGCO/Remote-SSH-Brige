// Shared relay primitives and jump-server transport for SSH sessions.

//! Shared bidirectional copy primitives used by user port forwards and by the
//! internal jump-server transport. The buffered pump handles non-blocking
//! reads, partial writes, backpressure and EOF on both directions.

use std::io::{self, Read, Write};

/// Maximum bytes held in one direction before the writer catches up.
pub const RELAY_BUFFER: usize = 32 * 1024;

pub(crate) fn is_retryable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

#[derive(Default)]
pub struct Pending {
    bytes: Vec<u8>,
    offset: usize,
    eof: bool,
}

impl Pending {
    /// Reads at most [`RELAY_BUFFER`] bytes from `from` and writes as much of
    /// the buffered data as `to` accepts. Returns the number of bytes written.
    pub fn pump(&mut self, from: &mut impl Read, to: &mut impl Write) -> io::Result<u64> {
        if self.offset == self.bytes.len() {
            self.bytes.clear();
            self.offset = 0;
            if !self.eof {
                let mut buffer = [0; RELAY_BUFFER];
                match from.read(&mut buffer) {
                    Ok(0) => self.eof = true,
                    Ok(n) => self.bytes.extend_from_slice(&buffer[..n]),
                    Err(error) if is_retryable(&error) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        if self.offset < self.bytes.len() {
            match to.write(&self.bytes[self.offset..]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    self.offset += n;
                    return Ok(n as u64);
                }
                Err(error) if is_retryable(&error) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(0)
    }

    pub fn done(&self) -> bool {
        self.eof && self.offset == self.bytes.len()
    }

    pub fn buffered(&self) -> usize {
        self.bytes.len() - self.offset
    }
}

/// One bidirectional relay between two streams (typically a TCP socket and an
/// SSH channel). Each direction is pumped independently so a blocked writer in
/// one direction cannot stall the other.
#[derive(Default)]
pub struct Relay {
    pub up: Pending,
    pub down: Pending,
}

impl Relay {
    pub fn pump<A: Read + Write, B: Read + Write>(
        &mut self,
        a: &mut A,
        b: &mut B,
    ) -> io::Result<(u64, u64)> {
        let sent = self.up.pump(a, b)?;
        let received = self.down.pump(b, a)?;
        Ok((sent, received))
    }

    pub fn up_done(&self) -> bool {
        self.up.done()
    }

    pub fn down_done(&self) -> bool {
        self.down.done()
    }

    pub fn done(&self) -> bool {
        self.up_done() && self.down_done()
    }
}

#[cfg(test)]
mod relay_tests {
    use super::*;

    #[test]
    fn pump_preserves_partial_writes_and_half_close() {
        struct Slow(Vec<u8>);
        impl Write for Slow {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                let count = bytes.len().min(3);
                self.0.extend_from_slice(&bytes[..count]);
                Ok(count)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let data = vec![42; 100_000];
        let mut input = io::Cursor::new(data.clone());
        let mut output = Slow(Vec::new());
        let mut pending = Pending::default();
        while !pending.done() {
            pending.pump(&mut input, &mut output).unwrap();
            assert!(pending.buffered() <= RELAY_BUFFER);
        }
        assert_eq!(output.0, data);
    }

    #[test]
    fn retryable_classifies_nonblocking_io() {
        assert!(is_retryable(&io::Error::from(io::ErrorKind::WouldBlock)));
        assert!(is_retryable(&io::Error::from(io::ErrorKind::Interrupted)));
        assert!(!is_retryable(&io::Error::from(io::ErrorKind::BrokenPipe)));
    }
}

use crate::ssh::ConnectionRoute;
use anyhow::{Context, Result};
use ssh2::{Channel, Session};
use std::{
    collections::HashMap,
    net::{Shutdown, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, OnceLock, Weak,
    },
    time::{Duration, Instant},
};

#[cfg(unix)]
use std::os::unix::io::{AsRawFd, RawFd};
#[cfg(windows)]
use std::os::windows::io::{AsRawSocket, RawSocket};

/// Maximum number of concurrently established upstream sessions per jump
/// server. This is an internal default; no user-facing setting is added.
const MAX_JUMP_SESSIONS: usize = 16;
#[cfg(test)]
const PERMIT_WAIT: Duration = Duration::from_secs(30);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
const IDLE_SLEEP: Duration = Duration::from_millis(5);

#[derive(Default)]
struct JumpLimiter {
    state: Mutex<HashMap<String, usize>>,
    changed: Condvar,
}

static JUMP_LIMITER: OnceLock<JumpLimiter> = OnceLock::new();

/// All resource permits needed by one connection route, acquired together in a
/// stable order so multi-hop connections cannot deadlock each other.
#[derive(Debug)]
pub(crate) struct JumpPermits {
    keys: Vec<String>,
}

impl Drop for JumpPermits {
    fn drop(&mut self) {
        let limiter = JUMP_LIMITER.get().expect("jump limiter initialized");
        let mut state = limiter.state.lock().unwrap();
        for key in &self.keys {
            if let Some(count) = state.get_mut(key) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    state.remove(key);
                }
            }
        }
        limiter.changed.notify_all();
    }
}

#[cfg(test)]
pub(crate) fn acquire_jump_permits(route: &ConnectionRoute) -> Result<Arc<JumpPermits>> {
    acquire_jump_permits_with(route, None, Instant::now() + PERMIT_WAIT)
}

pub(crate) fn acquire_jump_permits_with(
    route: &ConnectionRoute,
    cancelled: Option<&dyn Fn() -> bool>,
    deadline: Instant,
) -> Result<Arc<JumpPermits>> {
    let mut keys: Vec<String> = route
        .hops()
        .iter()
        .map(|server| server.id.clone())
        .collect();
    keys.sort();
    keys.dedup();
    let limiter = JUMP_LIMITER.get_or_init(JumpLimiter::default);
    if keys.is_empty() {
        return Ok(Arc::new(JumpPermits { keys }));
    }
    let mut state = limiter.state.lock().unwrap();
    'outer: loop {
        if cancelled.is_some_and(|cancel| cancel()) {
            anyhow::bail!("Jump connection attempt was cancelled");
        }
        if Instant::now() >= deadline {
            return Err(crate::operation_error::error_with_details(
                "SSH_JUMP_RESOURCE_LIMIT",
                "Timed out waiting for a jump server connection slot",
                serde_json::json!({"max_jump_sessions": MAX_JUMP_SESSIONS}),
            ));
        }
        // Check every hop before taking any slot: either the whole chain fits
        // or nothing is reserved.
        if keys
            .iter()
            .all(|key| state.get(key).copied().unwrap_or(0) < MAX_JUMP_SESSIONS)
        {
            for key in &keys {
                *state.entry(key.clone()).or_insert(0) += 1;
            }
            return Ok(Arc::new(JumpPermits { keys }));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(crate::operation_error::error_with_details(
                "SSH_JUMP_RESOURCE_LIMIT",
                "Too many connections are using a jump server; retry later",
                serde_json::json!({"max_jump_sessions": MAX_JUMP_SESSIONS}),
            ));
        }
        let (next, _) = limiter
            .changed
            .wait_timeout(state, remaining.min(Duration::from_millis(500)))
            .unwrap();
        state = next;
        continue 'outer;
    }
}

struct RelayState {
    cancel: AtomicBool,
    broken: AtomicBool,
    /// Duplicate of the relay-side socket, used to unblock the worker on close.
    relay_socket: TcpStream,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Keeps the global jump-server permits alive with the whole chain.
    _permits: Arc<JumpPermits>,
    server_id: String,
    hop: usize,
    last_error: Mutex<Option<String>>,
    disconnected_at: Mutex<Option<chrono::DateTime<chrono::Utc>>>,
}

impl RelayState {
    fn record_error(&self, reason: String) {
        *self.last_error.lock().unwrap() = Some(reason);
        *self.disconnected_at.lock().unwrap() = Some(chrono::Utc::now());
        self.broken.store(true, Ordering::SeqCst);
        self.cancel.store(true, Ordering::SeqCst);
        let _ = self.relay_socket.shutdown(Shutdown::Both);
    }
}

static RELAY_LOG: Mutex<Vec<Weak<RelayState>>> = Mutex::new(Vec::new());

pub(crate) struct RelayGuard {
    state: Arc<RelayState>,
}

impl Drop for RelayGuard {
    fn drop(&mut self) {
        self.state.cancel.store(true, Ordering::SeqCst);
        let _ = self.state.relay_socket.shutdown(Shutdown::Both);
        let Some(worker) = self.state.worker.lock().unwrap().take() else {
            return;
        };
        if worker.is_finished() {
            let _ = worker.join();
        } else {
            // Never wait for a worker while the caller may still hold a pool
            // lock: reap it on a detached thread instead.
            let _ = std::thread::Builder::new()
                .name("jump-relay-reaper".into())
                .spawn(move || {
                    let _ = worker.join();
                });
        }
    }
}

/// The socket handed to `ssh2::Session::set_tcp_stream`. It owns the relay
/// guard, so dropping the target session tears down the whole upstream chain.
pub(crate) struct JumpSocket {
    stream: TcpStream,
    _guard: RelayGuard,
}

impl JumpSocket {
    pub(crate) fn stream(&self) -> &TcpStream {
        &self.stream
    }
}

#[cfg(unix)]
impl AsRawFd for JumpSocket {
    fn as_raw_fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }
}

#[cfg(windows)]
impl AsRawSocket for JumpSocket {
    fn as_raw_socket(&self) -> RawSocket {
        self.stream.as_raw_socket()
    }
}

/// Creates a local connected socket pair and relays one end to `channel` on
/// `upstream_session`. The returned socket is the other end, used by the next
/// SSH session in the chain.
pub(crate) fn relay_channel(
    upstream_session: Session,
    mut channel: Channel,
    permits: Arc<JumpPermits>,
    io_timeout: Duration,
    server_id: String,
    hop: usize,
) -> Result<JumpSocket> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .context("Cannot create internal jump transport listener")?;
    let address = listener.local_addr()?;
    let mut relay_socket =
        TcpStream::connect(address).context("Cannot connect to internal jump transport")?;
    let expected_peer = relay_socket.local_addr()?;
    listener.set_nonblocking(true)?;
    let accept_deadline = Instant::now() + Duration::from_secs(5);
    let (session_socket, _) = loop {
        match listener.accept() {
            Ok(pair) if pair.1 == expected_peer => break pair,
            Ok((unexpected, _)) => {
                let _ = unexpected.shutdown(Shutdown::Both);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= accept_deadline {
                    return Err(anyhow::anyhow!(
                        "Internal jump transport was not paired in time"
                    ));
                }
                std::thread::sleep(IDLE_SLEEP);
            }
            Err(error) => return Err(error.into()),
        }
    };
    // Only the established sockets remain; the listener is closed immediately.
    drop(listener);
    relay_socket.set_nodelay(true)?;
    session_socket.set_nodelay(true)?;
    relay_socket.set_nonblocking(true)?;
    upstream_session.set_blocking(false);
    upstream_session.set_keepalive(true, KEEPALIVE_INTERVAL.as_secs() as u32);

    let state = Arc::new(RelayState {
        cancel: AtomicBool::new(false),
        broken: AtomicBool::new(false),
        relay_socket: relay_socket.try_clone()?,
        worker: Mutex::new(None),
        _permits: permits,
        server_id,
        hop,
        last_error: Mutex::new(None),
        disconnected_at: Mutex::new(None),
    });
    RELAY_LOG.lock().unwrap().push(Arc::downgrade(&state));
    let worker_state = state.clone();
    let worker = std::thread::Builder::new()
        .name("jump-relay".into())
        .spawn(move || {
            run_relay(
                &mut relay_socket,
                &mut channel,
                upstream_session,
                &worker_state,
                io_timeout,
            );
        })
        .context("Cannot start jump transport relay")?;
    *state.worker.lock().unwrap() = Some(worker);
    Ok(JumpSocket {
        stream: session_socket,
        _guard: RelayGuard { state },
    })
}

fn run_relay(
    socket: &mut TcpStream,
    channel: &mut Channel,
    session: Session,
    state: &RelayState,
    io_timeout: Duration,
) {
    let _ = socket.set_read_timeout(Some(io_timeout));
    let _ = socket.set_write_timeout(Some(io_timeout));
    let mut relay = Relay::default();
    let mut sent_eof = false;
    let mut received_eof = false;
    let mut keepalive = Instant::now();
    let mut idle_ticks: u32 = 0;
    while !state.cancel.load(Ordering::SeqCst) {
        let (sent, received) = match relay.pump(socket, channel) {
            Ok(bytes) => bytes,
            Err(error) if is_retryable(&error) => (0, 0),
            Err(error) => {
                state.record_error(error.to_string());
                break;
            }
        };
        if relay.up_done() && !sent_eof {
            match channel.send_eof() {
                Ok(()) => sent_eof = true,
                // Session(-37) is libssh2's EAGAIN: retry on the next tick
                // instead of pretending the EOF was delivered.
                Err(error) if error.code() == ssh2::ErrorCode::Session(-37) => {}
                Err(error) => {
                    state.record_error(error.to_string());
                    break;
                }
            }
        }
        if relay.down_done() && !received_eof {
            let _ = socket.shutdown(Shutdown::Write);
            received_eof = true;
        }
        if relay.done() && sent_eof && received_eof {
            break;
        }
        if keepalive.elapsed() >= KEEPALIVE_INTERVAL {
            // A non-blocking keepalive can fail transiently (EAGAIN); the pump
            // below still detects a real disconnect through EOF or I/O errors.
            let _ = session.keepalive_send();
            keepalive = Instant::now();
        }
        if sent + received == 0 {
            idle_ticks = (idle_ticks + 1).min(8);
            std::thread::sleep(IDLE_SLEEP.saturating_mul(idle_ticks));
        } else {
            idle_ticks = 0;
        }
    }
    let _ = socket.shutdown(Shutdown::Both);
    for _ in 0..8 {
        match channel.close() {
            Ok(()) => break,
            Err(error) if error.code() == ssh2::ErrorCode::Session(-37) => {
                std::thread::sleep(IDLE_SLEEP);
            }
            Err(error) => {
                state.record_error(error.to_string());
                break;
            }
        }
    }
    // Dropping `session` here releases the upstream jump session and, through
    // its own transport, any further upstream chain.
    drop(session);
}

/// Ensures a jump server is usable before it is used as a transport: it must be
/// enabled and must already have a trusted host fingerprint configured.
pub(crate) fn validate_jump_server(server: &crate::model::Server, hop: usize) -> Result<()> {
    if !server.enabled {
        return Err(crate::ssh::jump_error(
            "SSH_JUMP_DISABLED",
            "Jump server is disabled; enable it before using it as an upstream hop",
            server,
            hop,
            "connection",
            serde_json::json!({}),
        ));
    }
    if server.fingerprint.trim().is_empty() {
        return Err(crate::ssh::jump_error(
            "SSH_JUMP_HOST_UNTRUSTED",
            "Jump server host fingerprint is not verified yet",
            server,
            hop,
            "connection",
            serde_json::json!({}),
        ));
    }
    Ok(())
}

/// Snapshot of jump-server resource usage for connection diagnostics.
pub(crate) fn diagnostics() -> serde_json::Value {
    let active = JUMP_LIMITER
        .get()
        .map(|limiter| {
            let state = limiter.state.lock().unwrap();
            serde_json::json!({
                "active_jump_sessions": state.values().sum::<usize>(),
                "by_server": &*state,
            })
        })
        .unwrap_or_else(|| {
            serde_json::json!({
                "active_jump_sessions": 0,
                "by_server": {},
            })
        });

    let mut log = RELAY_LOG.lock().unwrap();
    log.retain(|state| state.upgrade().is_some());
    let mut failures: Vec<serde_json::Value> = Vec::new();
    for weak in log.iter() {
        if let Some(state) = weak.upgrade() {
            if let Some(error) = state.last_error.lock().unwrap().as_ref() {
                failures.push(serde_json::json!({
                    "server_id": state.server_id,
                    "hop": state.hop,
                    "reason": error,
                    "at": state.disconnected_at.lock().unwrap().map(|time| time.to_rfc3339()),
                }));
            }
        }
    }
    serde_json::json!({
        "active_jump_sessions": active["active_jump_sessions"],
        "max_per_jump_server": MAX_JUMP_SESSIONS,
        "by_server": active["by_server"],
        "recent_failures": failures,
    })
}

#[cfg(test)]
mod jump_tests {
    use super::*;
    use crate::model::Server;
    use crate::ssh::ConnectionRoute;

    #[test]
    fn permits_are_bounded_per_jump_server() {
        let a = Server {
            id: "a".into(),
            ..Default::default()
        };
        let target = Server {
            id: "target".into(),
            jump_server_id: Some("a".into()),
            ..Default::default()
        };
        let route = ConnectionRoute::new(vec![a, target]);
        let mut held = Vec::new();
        for _ in 0..MAX_JUMP_SESSIONS {
            held.push(acquire_jump_permits(&route).unwrap());
        }
        let error = acquire_jump_permits(&route).unwrap_err();
        assert_eq!(
            crate::operation_error::error_code(&error),
            "SSH_JUMP_RESOURCE_LIMIT"
        );
        drop(held);
        assert!(acquire_jump_permits(&route).is_ok());
    }

    #[test]
    fn direct_routes_need_no_permits() {
        let route = ConnectionRoute::new(vec![Server::default()]);
        assert!(acquire_jump_permits(&route).unwrap().keys.is_empty());
    }
}
