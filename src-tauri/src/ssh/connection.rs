use crate::{
    model::{RuntimeSettings, Server},
    ssh::{
        route::{jump_error, ConnectionRoute},
        transport::{self, JumpSocket},
    },
};
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::json;
use sha2::{Digest, Sha256};
use ssh2::Session;
use std::{
    collections::HashMap,
    net::{TcpStream, ToSocketAddrs},
    path::Path,
    sync::{Condvar, Mutex, OnceLock},
    time::{Duration, Instant},
};

#[cfg(unix)]
use std::os::unix::io::{AsRawFd, RawFd};
#[cfg(windows)]
use std::os::windows::io::{AsRawSocket, RawSocket};

/// Transport used for one hop of a connection route. A direct hop owns a TCP
/// stream; a jump hop owns the internal socket whose relay carries the SSH
/// session through the upstream jump server's channel.
enum Transport {
    Direct(TcpStream),
    Jump(JumpSocket),
}

impl Transport {
    fn stream(&self) -> &TcpStream {
        match self {
            Self::Direct(tcp) => tcp,
            Self::Jump(socket) => socket.stream(),
        }
    }
}

#[cfg(unix)]
impl AsRawFd for Transport {
    fn as_raw_fd(&self) -> RawFd {
        self.stream().as_raw_fd()
    }
}

#[cfg(windows)]
impl AsRawSocket for Transport {
    fn as_raw_socket(&self) -> RawSocket {
        self.stream().as_raw_socket()
    }
}

/// Safety cap on simultaneous new SSH connection attempts across all servers.
/// Live session counts are owned by the pool; this bounds local thread and
/// socket growth when many servers start connecting at once.
const MAX_GLOBAL_CONNECTS: usize = 64;

#[derive(Default)]
struct GlobalConnectLimiter {
    active: usize,
}

static GLOBAL_CONNECT_LIMITER: OnceLock<(Mutex<GlobalConnectLimiter>, Condvar)> = OnceLock::new();

struct GlobalConnectSlot;

impl Drop for GlobalConnectSlot {
    fn drop(&mut self) {
        let (state, changed) = GLOBAL_CONNECT_LIMITER
            .get()
            .expect("global connect limiter is initialized");
        let mut limiter = state.lock().unwrap();
        limiter.active = limiter.active.saturating_sub(1);
        changed.notify_all();
    }
}

fn acquire_global_connect(
    deadline: Instant,
    cancelled: Option<&dyn Fn() -> bool>,
) -> Result<GlobalConnectSlot> {
    let (state, changed) = GLOBAL_CONNECT_LIMITER
        .get_or_init(|| (Mutex::new(GlobalConnectLimiter::default()), Condvar::new()));
    let mut limiter = state.lock().unwrap();
    loop {
        if cancelled.is_some_and(|cancel| cancel()) {
            bail!("Connection attempt was cancelled");
        }
        if limiter.active < MAX_GLOBAL_CONNECTS {
            limiter.active += 1;
            return Ok(GlobalConnectSlot);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(crate::error::error_with_details(
                "SSH_SESSION_BUSY",
                "Too many SSH connections are being established; retry shortly",
                json!({"active": limiter.active, "max_global_connects": MAX_GLOBAL_CONNECTS}),
            ));
        }
        let (next, timeout) = changed
            .wait_timeout(limiter, remaining.min(Duration::from_millis(250)))
            .unwrap();
        limiter = next;
        if timeout.timed_out() && Instant::now() >= deadline {
            return Err(crate::error::error_with_details(
                "SSH_SESSION_BUSY",
                "Too many SSH connections are being established; retry shortly",
                json!({"active": limiter.active, "max_global_connects": MAX_GLOBAL_CONNECTS}),
            ));
        }
    }
}

/// Cap on physically live SSH sessions across the whole process. Unlike the
/// handshake cap above, this permit is held for the whole lifetime of a
/// session (including pooled idle sessions and direct port-forward sessions).
const MAX_ACTIVE_CONNECTIONS: usize = 128;

#[derive(Default)]
struct ActiveConnectionLimiter {
    active: usize,
}

static ACTIVE_CONNECTION_LIMITER: OnceLock<(Mutex<ActiveConnectionLimiter>, Condvar)> =
    OnceLock::new();

pub(crate) struct ActiveConnectionPermit;

impl Drop for ActiveConnectionPermit {
    fn drop(&mut self) {
        let (state, changed) = ACTIVE_CONNECTION_LIMITER
            .get()
            .expect("active connection limiter is initialized");
        let mut limiter = state.lock().unwrap();
        limiter.active = limiter.active.saturating_sub(1);
        changed.notify_all();
    }
}

pub(crate) fn acquire_active_connection(deadline: Instant) -> Result<ActiveConnectionPermit> {
    let (state, changed) = ACTIVE_CONNECTION_LIMITER.get_or_init(|| {
        (
            Mutex::new(ActiveConnectionLimiter::default()),
            Condvar::new(),
        )
    });
    let mut limiter = state.lock().unwrap();
    loop {
        if limiter.active < MAX_ACTIVE_CONNECTIONS {
            limiter.active += 1;
            return Ok(ActiveConnectionPermit);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(crate::error::error_with_details(
                "SSH_SESSION_BUSY",
                "Too many live SSH sessions; close an idle session or a port forward",
                json!({"active": limiter.active, "max_active_connections": MAX_ACTIVE_CONNECTIONS}),
            ));
        }
        let (next, timeout) = changed
            .wait_timeout(limiter, remaining.min(Duration::from_millis(250)))
            .unwrap();
        limiter = next;
        if timeout.timed_out() && Instant::now() >= deadline {
            return Err(crate::error::error_with_details(
                "SSH_SESSION_BUSY",
                "Too many live SSH sessions; close an idle session or a port forward",
                json!({"active": limiter.active, "max_active_connections": MAX_ACTIVE_CONNECTIONS}),
            ));
        }
    }
}

struct ConnectThrottle {
    state: Mutex<HashMap<String, usize>>,
    changed: Condvar,
}

impl ConnectThrottle {
    fn new() -> Self {
        Self {
            state: Mutex::new(HashMap::new()),
            changed: Condvar::new(),
        }
    }
}

static CONNECT_THROTTLE: OnceLock<ConnectThrottle> = OnceLock::new();

pub(crate) struct ConnectSlot {
    key: String,
}

impl Drop for ConnectSlot {
    fn drop(&mut self) {
        let throttle = CONNECT_THROTTLE
            .get()
            .expect("connect throttle initialized");
        let mut state = throttle.state.lock().unwrap();
        if let Some(count) = state.get_mut(&self.key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                state.remove(&self.key);
            }
        }
        throttle.changed.notify_all();
    }
}

pub(crate) fn connect_slot(server: &Server, deadline: Instant) -> Result<ConnectSlot> {
    let throttle = CONNECT_THROTTLE.get_or_init(ConnectThrottle::new);
    let key = format!("{}:{}:{}", server.host, server.port, server.username);
    let mut state = throttle.state.lock().unwrap();
    loop {
        let count = state.get(&key).copied().unwrap_or(0);
        if count < 2 {
            state.insert(key.clone(), count + 1);
            return Ok(ConnectSlot { key });
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(crate::error::error(
                "SSH_SESSION_BUSY",
                "Too many concurrent SSH handshakes for this server",
            ));
        }
        let (next, timeout) = throttle
            .changed
            .wait_timeout(state, remaining.min(Duration::from_millis(500)))
            .unwrap();
        state = next;
        if timeout.timed_out() && Instant::now() >= deadline {
            return Err(crate::error::error(
                "SSH_SESSION_BUSY",
                "Too many concurrent SSH handshakes for this server",
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::Server,
        ssh::{route::ConnectionRevision, ConnectionRoute},
    };

    #[test]
    fn stale_route_is_rejected_before_connecting() {
        let revision = ConnectionRevision::new();
        let route = ConnectionRoute::new(vec![Server {
            id: "stale".into(),
            ..Default::default()
        }])
        .with_config(&HashMap::from([("stale".to_owned(), revision.clone())]));
        revision.bump();
        let error = connect_route(&route, &RuntimeSettings::default())
            .err()
            .expect("a stale route must be rejected");
        assert_eq!(crate::error::error_code(&error), "SOURCE_CHANGED");
    }

    #[test]
    fn global_connect_slots_are_bounded_and_returned_by_raii() {
        let deadline = Instant::now() + Duration::from_millis(150);
        let held: Vec<_> = (0..MAX_GLOBAL_CONNECTS)
            .map(|_| acquire_global_connect(deadline, None).unwrap())
            .collect();
        assert!(acquire_global_connect(deadline, None).is_err());
        drop(held);
        assert!(acquire_global_connect(deadline, None).is_ok());
    }
}

#[derive(Clone, Copy, Default)]
pub struct ConnectionStats {
    pub slot_wait_ms: u64,
    pub dns_resolve_ms: u64,
    pub tcp_connect_ms: u64,
    pub handshake_ms: u64,
    pub authentication_ms: u64,
}

#[derive(Default)]
struct HandshakeStats {
    dns_resolve_ms: u64,
    tcp_connect_ms: u64,
    handshake_ms: u64,
}

fn millis(timeout: Duration) -> u32 {
    timeout.as_millis().min(u32::MAX as u128) as u32
}

fn route_deadline(settings: &RuntimeSettings) -> Instant {
    Instant::now()
        + Duration::from_secs(
            settings
                .connect_timeout_secs
                .saturating_add(settings.handshake_timeout_secs)
                .saturating_add(5),
        )
}

/// Authentication and forwarding-channel setup share the connection deadline
/// instead of restarting with a full I/O timeout. Once the target session is
/// delivered, callers restore the configured data-plane timeout.
fn setup_connect_timeout(
    session: &Session,
    stream: &TcpStream,
    deadline: Instant,
    settings: &RuntimeSettings,
) -> Result<()> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    anyhow::ensure!(!remaining.is_zero(), "Connection deadline exceeded");
    let timeout = remaining.min(Duration::from_secs(settings.io_timeout_secs));
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    session.set_timeout(millis(timeout));
    Ok(())
}

/// Opens the first transport hop with local DNS resolution and TCP connect.
fn connect_direct_transport(
    server: &Server,
    settings: &RuntimeSettings,
    deadline: Instant,
    stats: &mut HandshakeStats,
) -> Result<TcpStream> {
    let resolve_start = Instant::now();
    let addresses = (server.host.as_str(), server.port)
        .to_socket_addrs()
        .context("Cannot resolve SSH server address")?;
    stats.dns_resolve_ms = resolve_start.elapsed().as_millis() as u64;

    let connect_start = Instant::now();
    let mut connection = None;
    let mut failures = Vec::new();
    for addr in addresses {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let timeout = Duration::from_secs(settings.connect_timeout_secs).min(remaining);
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(tcp) => {
                connection = Some(tcp);
                break;
            }
            Err(error) => failures.push(json!({
                "address": addr.to_string(),
                "reason": error.to_string(),
                "os_code": error.raw_os_error(),
            })),
        }
    }
    stats.tcp_connect_ms = connect_start.elapsed().as_millis() as u64;
    let tcp = connection.ok_or_else(|| {
        crate::error::error_with_details(
            "SSH_CONNECT_FAILED",
            "Cannot connect to SSH server",
            json!({"host":server.host,"port":server.port,"attempts":failures}),
        )
    })?;
    tcp.set_nodelay(true)?;
    Ok(tcp)
}

/// Completes an SSH handshake over an already established transport.
fn handshake_over_transport(
    transport: Transport,
    settings: &RuntimeSettings,
    deadline: Instant,
    stats: &mut HandshakeStats,
) -> Result<Session> {
    let remaining = deadline
        .saturating_duration_since(Instant::now())
        .min(Duration::from_secs(settings.handshake_timeout_secs));
    if remaining.is_zero() {
        bail!("Connection deadline exceeded before SSH handshake");
    }
    let timeout_socket = transport.stream().try_clone()?;
    timeout_socket.set_read_timeout(Some(remaining))?;
    timeout_socket.set_write_timeout(Some(remaining))?;
    let mut session = Session::new()?;
    session.set_tcp_stream(transport);
    session.set_timeout(millis(remaining));
    let start = Instant::now();
    session.handshake()?;
    stats.handshake_ms += start.elapsed().as_millis() as u64;
    setup_connect_timeout(&session, &timeout_socket, deadline, settings)?;
    Ok(session)
}

fn verify_host_key(session: &Session, server: &Server, is_jump: bool, hop: usize) -> Result<()> {
    let actual = fingerprint(session)?;
    if server.fingerprint.trim().is_empty() {
        return Err(if is_jump {
            jump_error(
                "SSH_JUMP_HOST_UNTRUSTED",
                "Jump server host fingerprint is not verified yet",
                server,
                hop,
                "host_verification",
                json!({"actual_fingerprint": actual}),
            )
        } else {
            crate::error::error_with_details(
                "SSH_HOST_UNTRUSTED",
                "SSH host is not trusted; verify its fingerprint",
                json!({"actual_fingerprint": actual}),
            )
        });
    }
    if actual != server.fingerprint {
        return Err(if is_jump {
            jump_error(
                "SSH_JUMP_HOST_KEY_MISMATCH",
                "Jump server host fingerprint mismatch; connection aborted",
                server,
                hop,
                "host_verification",
                json!({"actual_fingerprint": actual, "expected_fingerprint": server.fingerprint}),
            )
        } else {
            crate::error::error_with_details(
                "SSH_HOST_KEY_MISMATCH",
                "SSH host fingerprint mismatch; connection aborted",
                json!({"actual_fingerprint": actual, "expected_fingerprint": server.fingerprint}),
            )
        });
    }
    Ok(())
}

fn authenticate_session(
    session: &Session,
    server: &Server,
    is_jump: bool,
    hop: usize,
    stats: &mut ConnectionStats,
) -> Result<()> {
    let auth_start = Instant::now();
    let auth_result: Result<()> = (|| -> Result<()> {
        match server.auth.as_str() {
            "password" => {
                let password = keyring::Entry::new("dev.remotedesk.ssh", &server.id)?
                    .get_password()
                    .context("SSH password is not configured")?;
                session.userauth_password(&server.username, &password)?;
            }
            "key" => {
                let passphrase =
                    match keyring::Entry::new("dev.remotedesk.ssh", &server.id)?.get_password() {
                        Ok(passphrase) => Some(passphrase),
                        Err(keyring::Error::NoEntry) => None,
                        Err(error) => return Err(error.into()),
                    };
                session.userauth_pubkey_file(
                    &server.username,
                    None,
                    Path::new(&server.key_path),
                    passphrase.as_deref(),
                )?;
            }
            "agent" => {
                session.userauth_agent(&server.username)?;
            }
            _ => bail!("Unsupported SSH authentication method"),
        }
        Ok(())
    })();
    stats.authentication_ms += auth_start.elapsed().as_millis() as u64;
    if let Err(error) = auth_result {
        return Err(if is_jump {
            jump_error(
                "SSH_JUMP_AUTH_FAILED",
                "Jump server authentication failed",
                server,
                hop,
                "authentication",
                json!({"reason": crate::error::error_message(&error)}),
            )
        } else {
            error
        });
    }
    if !session.authenticated() {
        return Err(if is_jump {
            jump_error(
                "SSH_JUMP_AUTH_FAILED",
                "Jump server authentication failed",
                server,
                hop,
                "authentication",
                json!({}),
            )
        } else {
            bail!("SSH authentication failed")
        });
    }
    Ok(())
}

fn hop_connect_error(
    error: anyhow::Error,
    server: &Server,
    is_jump: bool,
    hop: usize,
) -> anyhow::Error {
    if !is_jump {
        return crate::error::with_stage(error, "connection");
    }
    jump_error(
        "SSH_JUMP_CONNECT_FAILED",
        "Cannot establish SSH session through jump server",
        server,
        hop,
        "connection",
        json!({"reason": crate::error::error_message(&error)}),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetMode {
    Authenticated,
    HandshakeOnly,
}

fn stale_route_error() -> anyhow::Error {
    crate::error::error(
        "SOURCE_CHANGED",
        "Server configuration changed before the connection was ready",
    )
}

fn connect_route_inner(
    route: &ConnectionRoute,
    settings: &RuntimeSettings,
    mode: TargetMode,
    cancelled: Option<&dyn Fn() -> bool>,
    deadline: Instant,
) -> Result<(Session, ConnectionStats)> {
    if !route.is_current() {
        return Err(stale_route_error());
    }
    let mut stats = ConnectionStats::default();
    // Acquire in a fixed order: global safety cap, whole jump chain, then
    // per-server handshake slots. All are RAII and share one deadline, so a
    // partial holder cannot wait forever for a later permit.
    let _global = acquire_global_connect(deadline, cancelled)?;
    let permits = transport::acquire_jump_permits_with(route, cancelled, deadline)
        .map_err(|error| crate::error::with_stage(error, "connection"))?;
    let servers = route.servers();
    let mut transport: Option<Transport> = None;

    for (hop, server) in servers.iter().enumerate() {
        if cancelled.is_some_and(|cancel| cancel()) {
            bail!("Connection attempt was cancelled");
        }
        let is_jump = hop + 1 < servers.len();
        if is_jump {
            transport::validate_jump_server(server, hop)?;
        }
        let slot_start = Instant::now();
        let _slot = connect_slot(server, deadline)
            .map_err(|error| crate::error::with_stage(error, "connection"))?;
        stats.slot_wait_ms += slot_start.elapsed().as_millis() as u64;

        let mut handshake_stats = HandshakeStats::default();
        let next_transport = match transport.take() {
            Some(existing) => existing,
            None => Transport::Direct(connect_direct_transport(
                server,
                settings,
                deadline,
                &mut handshake_stats,
            )?),
        };
        let session =
            handshake_over_transport(next_transport, settings, deadline, &mut handshake_stats)
                .map_err(|error| hop_connect_error(error, server, is_jump, hop))?;
        stats.dns_resolve_ms += handshake_stats.dns_resolve_ms;
        stats.tcp_connect_ms += handshake_stats.tcp_connect_ms;
        stats.handshake_ms += handshake_stats.handshake_ms;

        if is_jump || mode == TargetMode::Authenticated {
            verify_host_key(&session, server, is_jump, hop)?;
            authenticate_session(&session, server, is_jump, hop, &mut stats)?;
        }
        if !is_jump {
            // The path can change while DNS, TCP, the handshake and
            // authentication are in progress. Never deliver a session built
            // from a route that is no longer valid.
            if !route.is_current() {
                return Err(stale_route_error());
            }
            session.set_timeout(millis(Duration::from_secs(settings.io_timeout_secs)));
            return Ok((session, stats));
        }

        let next = &servers[hop + 1];
        let channel = session
            .channel_direct_tcpip(&next.host, next.port, None)
            .map_err(|error| {
                jump_error(
                    "SSH_JUMP_FORWARD_FAILED",
                    "Jump server refused or could not open the TCP forwarding channel",
                    server,
                    hop,
                    "forwarding",
                    json!({
                        "reason": error.to_string(),
                        "next_server_id": next.id,
                        "next_host": next.host,
                        "next_port": next.port,
                    }),
                )
            })?;
        let socket = transport::relay_channel(
            session,
            channel,
            permits.clone(),
            Duration::from_secs(settings.io_timeout_secs),
            server.id.clone(),
            hop,
        )?;
        transport = Some(Transport::Jump(socket));
    }
    unreachable!("a connection route always contains a target server")
}

/// Establishes a fully authenticated session to the target over its route.
pub(crate) fn connect_route(
    route: &ConnectionRoute,
    settings: &RuntimeSettings,
) -> Result<(Session, ConnectionStats)> {
    connect_route_inner(
        route,
        settings,
        TargetMode::Authenticated,
        None,
        route_deadline(settings),
    )
}

/// Connection attempts that retry share the original deadline so a retry
/// cannot restart the full connect/IO budget.
pub(crate) fn connect_route_with_deadline(
    route: &ConnectionRoute,
    settings: &RuntimeSettings,
    cancelled: Option<&dyn Fn() -> bool>,
    deadline: Instant,
) -> Result<(Session, ConnectionStats)> {
    connect_route_inner(
        route,
        settings,
        TargetMode::Authenticated,
        cancelled,
        deadline,
    )
}

/// Handshakes the target without trusting/authenticating it; every upstream
/// jump server is still fully verified and authenticated. Used for the initial
/// host fingerprint probe.
pub(crate) fn handshake_route(
    route: &ConnectionRoute,
    settings: &RuntimeSettings,
) -> Result<Session> {
    connect_route_inner(
        route,
        settings,
        TargetMode::HandshakeOnly,
        None,
        route_deadline(settings),
    )
    .map(|(session, _)| session)
}

#[cfg(feature = "desktop")]
pub(crate) fn probe_fingerprint(
    route: &ConnectionRoute,
    settings: &RuntimeSettings,
) -> Result<String> {
    fingerprint(&handshake_route(route, settings)?)
}

pub fn handshake(server: &Server) -> Result<Session> {
    handshake_with_settings(server, &RuntimeSettings::default())
}
pub fn handshake_with_settings(server: &Server, settings: &RuntimeSettings) -> Result<Session> {
    anyhow::ensure!(
        server.jump_server_id.is_none(),
        "Server has a jump server configured; resolve a ConnectionRoute instead"
    );
    let route = ConnectionRoute::new(vec![server.clone()]);
    handshake_route(&route, settings)
}

pub fn fingerprint(session: &Session) -> Result<String> {
    let (key, _) = session
        .host_key()
        .context("SSH server did not provide a host key")?;
    Ok(format!(
        "SHA256:{}",
        STANDARD.encode(Sha256::digest(key)).trim_end_matches('=')
    ))
}
pub fn connect(server: &Server) -> Result<Session> {
    connect_with_settings(server, &RuntimeSettings::default())
}
pub fn connect_with_settings(server: &Server, settings: &RuntimeSettings) -> Result<Session> {
    connect_with_stats(server, settings).map(|(session, _)| session)
}
pub(crate) fn connect_with_stats(
    server: &Server,
    settings: &RuntimeSettings,
) -> Result<(Session, ConnectionStats)> {
    anyhow::ensure!(
        server.jump_server_id.is_none(),
        "Server has a jump server configured; resolve a ConnectionRoute instead"
    );
    let route = ConnectionRoute::new(vec![server.clone()]);
    connect_route(&route, settings)
}
