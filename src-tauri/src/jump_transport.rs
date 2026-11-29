//! Internal TCP relay used to carry an SSH session over an SSH channel of an
//! upstream jump server. The relay is intentionally invisible to the rest of
//! the application: it is not a port-forward task and cannot be managed by
//! agents.

use crate::{
    connection_route::ConnectionRoute,
    tcp_relay::{is_retryable, Relay},
};
use anyhow::{Context, Result};
use ssh2::{Channel, Session};
use std::{
    collections::HashMap,
    net::{Shutdown, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, OnceLock,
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

pub(crate) fn acquire_jump_permits(route: &ConnectionRoute) -> Result<Arc<JumpPermits>> {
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
    let deadline = Instant::now() + PERMIT_WAIT;
    let mut state = limiter.state.lock().unwrap();
    'outer: loop {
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
    /// Duplicate of the relay-side socket, used to unblock the worker on close.
    relay_socket: TcpStream,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Keeps the global jump-server permits alive with the whole chain.
    _permits: Arc<JumpPermits>,
}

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
) -> Result<JumpSocket> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .context("Cannot create internal jump transport listener")?;
    let address = listener.local_addr()?;
    let mut relay_socket =
        TcpStream::connect(address).context("Cannot connect to internal jump transport")?;
    let (session_socket, _) = listener
        .accept()
        .context("Internal jump transport was not accepted")?;
    // Only the established sockets remain; the listener is closed immediately.
    drop(listener);
    relay_socket.set_nodelay(true)?;
    session_socket.set_nodelay(true)?;
    relay_socket.set_nonblocking(true)?;
    upstream_session.set_blocking(false);
    upstream_session.set_keepalive(true, KEEPALIVE_INTERVAL.as_secs() as u32);

    let state = Arc::new(RelayState {
        cancel: AtomicBool::new(false),
        relay_socket: relay_socket.try_clone()?,
        worker: Mutex::new(None),
        _permits: permits,
    });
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
    while !state.cancel.load(Ordering::SeqCst) {
        let (sent, received) = match relay.pump(socket, channel) {
            Ok(bytes) => bytes,
            Err(error) if is_retryable(&error) => (0, 0),
            Err(_) => break,
        };
        if relay.up_done() && !sent_eof {
            match channel.send_eof() {
                Ok(()) => sent_eof = true,
                Err(error) if error.code() == ssh2::ErrorCode::Session(-37) => sent_eof = true,
                Err(_) => break,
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
            std::thread::sleep(IDLE_SLEEP);
        }
    }
    let _ = socket.shutdown(Shutdown::Both);
    let _ = channel.close();
    // Dropping `session` here releases the upstream jump session and, through
    // its own transport, any further upstream chain.
    drop(session);
}

/// Ensures a jump server is usable before it is used as a transport: it must be
/// enabled and must already have a trusted host fingerprint configured.
pub(crate) fn validate_jump_server(server: &crate::model::Server, hop: usize) -> Result<()> {
    if !server.enabled {
        return Err(crate::connection_route::jump_error(
            "SSH_JUMP_DISABLED",
            "Jump server is disabled; enable it before using it as an upstream hop",
            server,
            hop,
            "connection",
            serde_json::json!({}),
        ));
    }
    if server.fingerprint.trim().is_empty() {
        return Err(crate::connection_route::jump_error(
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
    let Some(limiter) = JUMP_LIMITER.get() else {
        return serde_json::json!({
            "active_jump_sessions": 0,
            "max_per_jump_server": MAX_JUMP_SESSIONS,
            "by_server": {},
        });
    };
    let state = limiter.state.lock().unwrap();
    serde_json::json!({
        "active_jump_sessions": state.values().sum::<usize>(),
        "max_per_jump_server": MAX_JUMP_SESSIONS,
        "by_server": &*state,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection_route::ConnectionRoute;
    use crate::model::Server;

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
