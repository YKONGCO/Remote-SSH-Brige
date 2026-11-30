use crate::{
    connection_route::{jump_error, ConnectionRoute},
    file_tools,
    jump_transport::{self, JumpSocket},
    model::{FileRequest, Operation, RuntimeSettings, Server, WriteMode},
};
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use ssh2::{Session, Sftp};
use std::{
    collections::HashMap,
    io::{BufReader, Read, Write},
    net::{TcpStream, ToSocketAddrs},
    path::{Path, PathBuf},
    sync::{Condvar, Mutex, OnceLock},
    time::{Duration, Instant},
};

#[cfg(unix)]
use std::os::unix::io::{AsRawFd, RawFd};
#[cfg(windows)]
use std::os::windows::io::{AsRawSocket, RawSocket};

#[cfg(test)]
pub(crate) fn connection_signature(server: &Server) -> String {
    crate::connection_route::connection_identity(&ConnectionRoute::new(vec![server.clone()]))
}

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
            return Err(crate::operation_error::error(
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
            return Err(crate::operation_error::error(
                "SSH_SESSION_BUSY",
                "Too many concurrent SSH handshakes for this server",
            ));
        }
    }
}

pub fn command_with_login_path(server: &Server, command: &str) -> String {
    match &server.login_path {
        Some(path) => format!("export PATH='{}'\n{command}", path.replace('\'', "'\\''")),
        None => command.to_owned(),
    }
}

pub fn sync_login_path(route: &ConnectionRoute, settings: &RuntimeSettings) -> Result<String> {
    let (session, _) = connect_route(route, settings)?;
    let mut channel = session.channel_session()?;

    channel.handle_extended_data(ssh2::ExtendedData::Merge)?;
    let marker = format!("remote_path_{}", uuid::Uuid::new_v4().simple());
    let script = format!("printf '\\000{marker}\\000%s\\000' \"$PATH\"");
    channel.exec(&format!(
        "exec \"${{SHELL:-/bin/sh}}\" -lc '{}'",
        script.replace('\'', "'\\''")
    ))?;
    let mut output = Vec::new();
    Read::by_ref(&mut channel)
        .take(1024 * 1024 + 1)
        .read_to_end(&mut output)?;
    anyhow::ensure!(
        output.len() <= 1024 * 1024,
        "Login shell output exceeds limit"
    );
    channel.wait_close()?;
    anyhow::ensure!(
        channel.exit_status()? == 0,
        "Login shell failed to synchronize PATH"
    );
    parse_login_path(&output, &marker)
}

fn parse_login_path(output: &[u8], marker: &str) -> Result<String> {
    let prefix = format!("\0{marker}\0");
    let start = output
        .windows(prefix.len())
        .position(|bytes| bytes == prefix.as_bytes())
        .context("Login shell did not return PATH")?
        + prefix.len();
    let end = output[start..]
        .iter()
        .position(|byte| *byte == 0)
        .context("Login shell returned incomplete PATH")?
        + start;
    anyhow::ensure!(end - start <= 65536, "Login PATH exceeds limit");
    Ok(std::str::from_utf8(&output[start..end])
        .context("Login PATH is not UTF-8")?
        .to_owned())
}

#[cfg(test)]
mod login_path_tests {
    use super::*;

    #[test]
    fn cache_is_quoted_without_changing_original_commands() {
        let mut server = Server::default();
        let command = "python --version; pip --version\nprintf done";
        assert_eq!(command_with_login_path(&server, command), command);
        server.login_path = Some("/opt/a'b:$(touch /tmp/injected):/usr/bin\n/tools".into());
        assert_eq!(
            command_with_login_path(&server, command),
            format!(
                "export PATH='/opt/a'\\''b:$(touch /tmp/injected):/usr/bin\n/tools'\n{command}"
            )
        );
    }

    #[test]
    fn login_output_ignores_startup_messages_and_preserves_path_bytes() {
        assert_eq!(
            parse_login_path(b"welcome\n\0marker\0/opt/a b:/bin\n\0goodbye", "marker").unwrap(),
            "/opt/a b:/bin\n"
        );
        assert_eq!(parse_login_path(b"\0marker\0\0", "marker").unwrap(), "");
        assert!(parse_login_path(b"welcome /bin", "marker").is_err());
        assert!(parse_login_path(b"\0marker\0/bin", "marker").is_err());
        assert!(parse_login_path(b"\0marker\0\xff\0", "marker").is_err());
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
        crate::operation_error::error_with_details(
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
    let io_timeout = Duration::from_secs(settings.io_timeout_secs);
    timeout_socket.set_read_timeout(Some(io_timeout))?;
    timeout_socket.set_write_timeout(Some(io_timeout))?;
    session.set_timeout((settings.io_timeout_secs * 1000) as u32);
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
            crate::operation_error::error_with_details(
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
            crate::operation_error::error_with_details(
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
                json!({"reason": crate::operation_error::error_message(&error)}),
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
        return crate::operation_error::with_stage(error, "connection");
    }
    jump_error(
        "SSH_JUMP_CONNECT_FAILED",
        "Cannot establish SSH session through jump server",
        server,
        hop,
        "connection",
        json!({"reason": crate::operation_error::error_message(&error)}),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetMode {
    Authenticated,
    HandshakeOnly,
}

fn stale_route_error() -> anyhow::Error {
    crate::operation_error::error(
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
    let permits = jump_transport::acquire_jump_permits_with(route, cancelled, deadline)
        .map_err(|error| crate::operation_error::with_stage(error, "connection"))?;
    let servers = route.servers();
    let mut transport: Option<Transport> = None;

    for (hop, server) in servers.iter().enumerate() {
        if cancelled.is_some_and(|cancel| cancel()) {
            bail!("Connection attempt was cancelled");
        }
        let is_jump = hop + 1 < servers.len();
        if is_jump {
            jump_transport::validate_jump_server(server, hop)?;
        }
        let slot_start = Instant::now();
        let _slot = connect_slot(server, deadline)
            .map_err(|error| crate::operation_error::with_stage(error, "connection"))?;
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
        let socket = jump_transport::relay_channel(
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

/// Variant used by cancellable terminal creation; the cancellation signal is
/// also observed while waiting for jump-server permits and handshake slots.
pub(crate) fn connect_route_cancellable(
    route: &ConnectionRoute,
    settings: &RuntimeSettings,
    cancelled: &dyn Fn() -> bool,
) -> Result<(Session, ConnectionStats)> {
    connect_route_inner(
        route,
        settings,
        TargetMode::Authenticated,
        Some(cancelled),
        route_deadline(settings),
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
pub(crate) fn remote_path(
    sftp: &Sftp,
    server: &Server,
    value: &str,
    create: bool,
) -> Result<PathBuf> {
    if !value.starts_with('/')
        || value.contains('\0')
        || value.contains('\\')
        || value.split('/').any(|p| p == "..")
    {
        return Err(crate::operation_error::error_with_details(
            "INVALID_ARGUMENT",
            "path must be an absolute POSIX path without NUL, .. or backslashes",
            json!({"field":"path","path":value}),
        ));
    }
    let root = sftp.realpath(Path::new(&server.root))?;

    let path = Path::new(value);
    let resolved = match sftp.realpath(path) {
        Ok(p) => p,
        Err(e) if create => {
            match sftp.lstat(path) {
                Ok(_) => return Err(e.into()),
                Err(missing) if missing.code() == ssh2::ErrorCode::SFTP(2) => {}
                Err(other) => return Err(other.into()),
            }
            sftp.realpath(path.parent().context("Invalid path")?)
                .map_err(|e| {
                    if e.code() == ssh2::ErrorCode::SFTP(2) {
                        crate::operation_error::error(
                            "PARENT_NOT_FOUND",
                            "Parent directory does not exist; use write_file with create_parents=true or create it first",
                        )
                    } else {
                        e.into()
                    }
                })?
                .join(path.file_name().context("Invalid filename")?)
        }
        Err(e) => return Err(e.into()),
    };
    if resolved != root && !resolved.starts_with(&root) {
        return Err(crate::operation_error::error_with_details(
            "PATH_OUTSIDE_ROOT",
            "Path is outside the allowed file root",
            json!({"field":"path","path":value,"resolved_path":resolved,"allowed_root":root}),
        ));
    }
    Ok(resolved)
}
pub(crate) fn create_parent_directories(sftp: &Sftp, server: &Server, value: &str) -> Result<()> {
    if !value.starts_with('/')
        || value.contains('\0')
        || value.contains('\\')
        || value.split('/').any(|p| p == "..")
        || value.ends_with('/')
    {
        return Err(crate::operation_error::error_with_details(
            "INVALID_ARGUMENT",
            "path must be an absolute file path without .., NUL or backslashes",
            json!({"field":"path","path":value}),
        ));
    }
    let mut ancestor = Path::new(value)
        .parent()
        .context("INVALID_ARGUMENT: path has no parent")?;
    let mut missing = Vec::new();
    loop {
        match sftp.lstat(ancestor) {
            Ok(_) => break,
            Err(e) if e.code() == ssh2::ErrorCode::SFTP(2) => {
                missing.push(ancestor.to_path_buf());
                anyhow::ensure!(
                    missing.len() <= 128,
                    "INVALID_ARGUMENT: create_parents exceeds 128 directory levels"
                );
                ancestor = ancestor
                    .parent()
                    .context("INVALID_ARGUMENT: no existing parent directory")?;
            }
            Err(e) => return Err(e.into()),
        }
    }
    let resolved = remote_path(sftp, server, &ancestor.to_string_lossy(), false)?;
    if !sftp.stat(&resolved)?.is_dir() {
        return Err(crate::operation_error::error_with_details(
            "NOT_A_DIRECTORY",
            "A parent path is not a directory",
            json!({"path":ancestor}),
        ));
    }
    for directory in missing.into_iter().rev() {
        let checked = remote_path(sftp, server, &directory.to_string_lossy(), true)?;
        match sftp.mkdir(&checked, 0o755) {
            Ok(()) => {}
            Err(e) => {
                let existing = remote_path(sftp, server, &directory.to_string_lossy(), false);
                if !existing.is_ok_and(|p| sftp.stat(&p).is_ok_and(|st| st.is_dir())) {
                    return Err(anyhow::Error::from(e).context(format!(
                        "create_parents: cannot create {}",
                        directory.display()
                    )));
                }
            }
        }
    }
    Ok(())
}
fn destructive_path(sftp: &Sftp, server: &Server, value: &str) -> Result<PathBuf> {
    let p = remote_path(sftp, server, value, false)?;
    if p == sftp.realpath(Path::new(&server.root))? {
        bail!("Cannot delete or rename the allowed file root")
    }

    let original = Path::new(value);
    Ok(sftp
        .realpath(original.parent().context("Invalid path")?)?
        .join(original.file_name().context("Invalid filename")?))
}
pub fn operate(server: &Server, op: &Operation) -> Result<Value> {
    operate_with_settings(server, op, &RuntimeSettings::default())
}
pub(crate) fn uses_session_pool(op: &Operation) -> bool {
    matches!(
        op.kind.as_str(),
        "read_file"
            | "write_file"
            | "edit_file"
            | "list_files"
            | "stat_file"
            | "remove_path"
            | "preview_file"
            | "download"
            | "upload"
            | "mkdir"
            | "remove"
            | "rename"
    )
}

pub fn prepare_operation(op: &Operation, settings: &RuntimeSettings) -> Result<Option<Vec<u8>>> {
    anyhow::ensure!(
        op.kind != "exec",
        "Use state::execute for managed SSH execution"
    );
    settings.validate()?;
    validate_payload(op, settings)?;
    let limit = settings.transfer_limit(&op.kind);
    if op.kind == "upload" && op.content.len() as u64 > ((limit + 2) / 3) * 4 {
        bail!(
            "File exceeds the {} MiB upload limit",
            settings.upload_limit_mib
        )
    }
    if op.kind == "write_file" && op.content.len() as u64 > limit {
        bail!(
            "File exceeds the {} MiB write limit",
            settings.upload_limit_mib
        )
    }
    if op.kind == "upload" {
        let bytes = STANDARD.decode(&op.content)?;
        if bytes.len() as u64 > limit {
            bail!(
                "File exceeds the {} MiB upload limit",
                settings.upload_limit_mib
            )
        }
        Ok(Some(bytes))
    } else {
        Ok(None)
    }
}

/// Direct-only entry point. Callers that hold a server with a jump path must
/// resolve the full route through `AppState::route` instead of bypassing it.
pub fn operate_with_settings(
    server: &Server,
    op: &Operation,
    settings: &RuntimeSettings,
) -> Result<Value> {
    anyhow::ensure!(
        server.jump_server_id.is_none(),
        "Server has a jump server configured; resolve a ConnectionRoute instead"
    );
    let route = ConnectionRoute::new(vec![server.clone()]);
    operate_with_route(&route, op, settings)
}

pub(crate) fn operate_with_route(
    route: &ConnectionRoute,
    op: &Operation,
    settings: &RuntimeSettings,
) -> Result<Value> {
    let upload_bytes = prepare_operation(op, settings)?;
    let (session, _) = connect_route(route, settings)?;
    operate_with_session(
        route.target(),
        op,
        settings,
        &session,
        upload_bytes.as_deref(),
    )
}

pub fn operate_with_session(
    server: &Server,
    op: &Operation,
    settings: &RuntimeSettings,
    session: &Session,
    upload_bytes: Option<&[u8]>,
) -> Result<Value> {
    if op.kind == "test" {
        return Ok(json!({"connected": true, "fingerprint": fingerprint(session)?}));
    }
    let limit = settings.transfer_limit(&op.kind);
    let sftp = session.sftp()?;
    if let Some(FileRequest::Remove {
        recursive,
        missing_ok,
    }) = op.file_request
    {
        return crate::safe_remove::remove(
            &SftpRemoval(&sftp),
            &server.root,
            &op.path,
            recursive,
            missing_ok,
        );
    }
    if let Some(FileRequest::Preview) = op.file_request {
        let p = remote_path(&sftp, server, &op.path, false)?;
        let mut file = sftp.open(&p)?;
        let stat = file.stat()?;
        if !stat.is_file() {
            return Err(file_tools::error(
                "UNSUPPORTED_TEXT",
                "Path is not a regular file",
            ));
        }
        return file_tools::read_preview(
            &mut file,
            stat.size.unwrap_or(0),
            file_tools::PREVIEW_BYTES.min(settings.transfer_limit("read_file")),
        );
    }
    if let Some(FileRequest::Read { offset, limit }) = op.file_request {
        let p = remote_path(&sftp, server, &op.path, false)?;
        let mut file = sftp.open(&p)?;
        if !file.stat()?.is_file() {
            return Err(crate::operation_error::error(
                "UNSUPPORTED_TEXT",
                "Path is not a regular file",
            ));
        }
        let scan_limit = settings.transfer_limit("read_file");
        let mut value = file_tools::read_page(
            BufReader::new(file.take(scan_limit + 1)),
            offset,
            limit,
            scan_limit,
        )?;
        value["path"] = json!(p.to_string_lossy().replace('\\', "/"));
        return Ok(value);
    }
    if let Some(FileRequest::Edit { edits }) = &op.file_request {
        let p = remote_path(&sftp, server, &op.path, false)?;
        let mut file = sftp.open(&p)?;
        if !file.stat()?.is_file() {
            return Err(crate::operation_error::error(
                "UNSUPPORTED_TEXT",
                "Path is not a regular file",
            ));
        }
        let mut bytes = Vec::new();
        Read::by_ref(&mut file)
            .take(settings.transfer_limit("read_file") + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > settings.transfer_limit("read_file") {
            return Err(crate::operation_error::error(
                "PAYLOAD_TOO_LARGE",
                "Original file exceeds download limit",
            ));
        }
        let original = std::str::from_utf8(&bytes).map_err(|_| {
            crate::operation_error::error("UNSUPPORTED_TEXT", "Cannot edit non-UTF-8 text")
        })?;
        let mut edit =
            file_tools::edit_text(original, edits, settings.transfer_limit("write_file"))?;
        atomic_write(
            &session,
            &sftp,
            &p,
            edit.content.as_bytes(),
            WriteMode::Overwrite,
        )?;
        edit.response["path"] = json!(p.to_string_lossy().replace('\\', "/"));
        return Ok(edit.response);
    }
    match op.kind.as_str() {
        "list_files" => {
            let p = remote_path(&sftp, server, &op.path, false)?;
            let mut directory = sftp.opendir(&p)?;
            let mut scanned = Vec::new();
            loop {
                match directory.readdir() {
                    Ok((name, stat)) => {
                        if name == Path::new(".") || name == Path::new("..") {
                            continue;
                        }
                        if scanned.len() >= file_tools::DIRECTORY_SCAN_LIMIT {
                            return Err(crate::operation_error::error(
                                "DIRECTORY_SCAN_LIMIT",
                                "Directory exceeds 10000 entries; choose a smaller directory",
                            ));
                        }
                        scanned.push((p.join(name), stat));
                    }
                    Err(e) if e.code() == ssh2::ErrorCode::Session(-16) => break,
                    Err(e) => return Err(e.into()),
                }
            }
            let mut entries = scanned.into_iter().map(|(p, st)| {
                json!({"name":p.file_name().unwrap_or_default().to_string_lossy(), "path": p.to_string_lossy().replace('\\', "/"),
                    "is_dir": st.is_dir(), "is_symlink": st.file_type().is_symlink(),
                    "size":if op.file_request.is_some() {st.size} else {Some(st.size.unwrap_or(0))},
                    "modified":st.mtime.unwrap_or(0), "permissions": format!("{:o}", st.perm.unwrap_or(0) & 0o777)})
            }).collect::<Vec<_>>();
            entries.sort_by(|a, b| {
                b["is_dir"]
                    .as_bool()
                    .cmp(&a["is_dir"].as_bool())
                    .then(a["name"].as_str().cmp(&b["name"].as_str()))
            });
            if let Some(FileRequest::List { offset, limit }) = op.file_request {
                let path = p.to_string_lossy().replace('\\', "/");
                let envelope = serde_json::to_vec(&json!({"path":path,"entries":[],"has_more":true,"next_offset":u64::MAX,"truncated":true,"truncated_by":"requested_limit"}))?.len();
                let mut page = file_tools::list_page_with_budget(
                    entries,
                    offset,
                    limit,
                    file_tools::MAX_BYTES.saturating_sub(envelope),
                )?;
                page["path"] = json!(path);
                Ok(page)
            } else {
                Ok(json!({"path":p.to_string_lossy().replace('\\', "/"), "entries": entries}))
            }
        }
        "stat_file" => {
            let p = remote_path(&sftp, server, &op.path, false)?;
            let stat = sftp
                .stat(&p)
                .context("stat_file: reading resolved path metadata")?;
            let original = sftp.lstat(Path::new(&op.path))?;
            Ok(json!({
                "path":p.to_string_lossy().replace('\\', "/"),
                "name":p.file_name().unwrap_or_default().to_string_lossy(),
                "kind":if stat.is_dir() {"directory"} else if stat.is_file() {"file"} else {"other"},
                "is_dir":stat.is_dir(), "is_symlink":original.file_type().is_symlink(),
                "size":stat.size,"modified":stat.mtime,"accessed":stat.atime,
                "permissions":stat.perm.map(|perm| format!("{:o}",perm & 0o7777)),
                "uid":stat.uid,"gid":stat.gid,
            }))
        }
        "read_file" | "download" => {
            let p = remote_path(&sftp, server, &op.path, false)?;
            let mut bytes = Vec::new();
            sftp.open(&p)?.take(limit + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > limit {
                bail!(
                    "File exceeds the {} MiB read/download limit",
                    settings.download_limit_mib
                )
            }
            if op.kind == "download" {
                Ok(json!({"base64": STANDARD.encode(bytes)}))
            } else {
                Ok(
                    json!({"content":String::from_utf8(bytes).context("File is not UTF-8 text; use download_file")?}),
                )
            }
        }
        "write_file" | "upload" => {
            let mode = match op.file_request {
                Some(FileRequest::Write { mode, .. }) => mode,
                _ => WriteMode::Overwrite,
            };
            if mode == WriteMode::Create {
                match sftp.lstat(Path::new(&op.path)) {
                    Ok(_) => {
                        return Err(crate::operation_error::error(
                            "ALREADY_EXISTS",
                            "Create mode refuses existing targets, including symlinks",
                        ))
                    }
                    Err(e) if e.code() == ssh2::ErrorCode::SFTP(2) => {}
                    Err(e) => return Err(e.into()),
                }
            }
            if matches!(
                op.file_request,
                Some(FileRequest::Write {
                    create_parents: true,
                    ..
                })
            ) {
                create_parent_directories(&sftp, server, &op.path)?;
            }
            let p = remote_path(&sftp, server, &op.path, true)?;
            let bytes = if op.kind == "upload" {
                upload_bytes
                    .context("Upload content was not decoded")?
                    .to_vec()
            } else {
                op.content.as_bytes().to_vec()
            };
            if bytes.len() as u64 > limit {
                bail!(
                    "File exceeds the {} MiB upload/write limit",
                    settings.upload_limit_mib
                )
            }
            let created = atomic_write(&session, &sftp, &p, &bytes, mode)?;
            Ok(
                json!({"path":p.to_string_lossy().replace('\\', "/"), "created":created,"written":bytes.len(),"written_bytes":bytes.len()}),
            )
        }
        "mkdir" => {
            let p = remote_path(&sftp, server, &op.path, true)?;
            mutation_result(sftp.mkdir(&p, 0o755))?;
            Ok(json!({"created":true}))
        }
        "remove" => {
            let p = destructive_path(&sftp, server, &op.path)?;
            let st = sftp.lstat(&p)?;
            if st.is_dir() {
                let mut dir = sftp.opendir(&p)?;
                loop {
                    match dir.readdir() {
                        Ok((name, _)) if name == Path::new(".") || name == Path::new("..") => {
                            continue
                        }
                        Ok(_) => {
                            return Err(crate::operation_error::error(
                                "DIRECTORY_NOT_EMPTY",
                                "Only empty directories can be removed",
                            ))
                        }
                        Err(e) if e.code() == ssh2::ErrorCode::Session(-16) => break,
                        Err(e) => return Err(e.into()),
                    }
                }
                mutation_result(sftp.rmdir(&p))?;
            } else {
                mutation_result(sftp.unlink(&p))?;
            }
            Ok(
                json!({"path":op.path,"removed":true,"kind":if st.is_dir() {"directory"} else if st.file_type().is_symlink() {"symlink"} else {"file"}}),
            )
        }
        "rename" => {
            let p = destructive_path(&sftp, server, &op.path)?;
            let target = remote_path(&sftp, server, &op.target, true)?;
            if sftp.lstat(&target).is_ok() {
                return Err(crate::operation_error::error(
                    "ALREADY_EXISTS",
                    "Rename target already exists",
                ));
            }

            mutation_result(sftp.rename(&p, &target, Some(ssh2::RenameFlags::empty())))?;
            Ok(json!({"path":op.path,"target":op.target,"renamed":true}))
        }
        _ => bail!("Unknown operation: {}", op.kind),
    }
}
struct SftpRemoval<'a>(&'a Sftp);
impl crate::safe_remove::FileSystem for SftpRemoval<'_> {
    fn realpath(&self, path: &str) -> Result<String> {
        Ok(self
            .0
            .realpath(Path::new(path))?
            .to_str()
            .context("Remote path is not UTF-8")?
            .replace('\\', "/"))
    }
    fn metadata(&self, path: &str) -> Result<crate::safe_remove::Metadata> {
        let st = self.0.lstat(Path::new(path))?;
        let kind = if st.file_type().is_symlink() {
            crate::safe_remove::Kind::Symlink
        } else if st.is_dir() {
            crate::safe_remove::Kind::Directory
        } else if st.is_file() {
            crate::safe_remove::Kind::File
        } else {
            return Err(crate::operation_error::error(
                "UNSUPPORTED_FILE_TYPE",
                "Safe deletion supports regular files, directories, and symlinks only",
            ));
        };
        Ok(crate::safe_remove::Metadata {
            kind,
            size: st.size,
            modified: st.mtime,
        })
    }
    fn entries(&self, path: &str, limit: usize, exhaustive: bool) -> Result<Vec<String>> {
        let mut dir = self.0.opendir(Path::new(path))?;
        let mut names = Vec::new();
        loop {
            match dir.readdir() {
                Ok((name, _)) => {
                    if name == Path::new(".") || name == Path::new("..") {
                        continue;
                    }
                    if names.len() >= limit {
                        return Err(crate::operation_error::error(
                            "REMOVE_LIMIT",
                            "Directory exceeds the deletion entry budget; no entries were deleted",
                        ));
                    }
                    names.push(
                        name.to_str()
                            .context("Remote filename is not UTF-8")?
                            .to_string(),
                    );
                    if !exhaustive && names.len() >= limit {
                        break;
                    }
                }
                Err(e) if e.code() == ssh2::ErrorCode::Session(-16) => break,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(names)
    }
    fn unlink(&self, path: &str) -> Result<()> {
        mutation_result(self.0.unlink(Path::new(path)))
    }
    fn rmdir(&self, path: &str) -> Result<()> {
        mutation_result(self.0.rmdir(Path::new(path)))
    }
}

fn mutation_result(result: std::result::Result<(), ssh2::Error>) -> Result<()> {
    result.map_err(|e| match e.code() {
        ssh2::ErrorCode::Session(_) | ssh2::ErrorCode::SFTP(6 | 7) => {
            crate::operation_error::error(
                "COMMIT_STATUS_UNKNOWN",
                "Connection failed during mutation; inspect the path before retrying",
            )
        }
        _ => e.into(),
    })
}

pub(crate) fn commit_extension(
    session: &Session,
    extension: &str,
    from: &Path,
    to: &Path,
) -> Result<()> {
    fn packet(channel: &mut ssh2::Channel, payload: &[u8]) -> Result<()> {
        channel.write_all(&(payload.len() as u32).to_be_bytes())?;
        channel.write_all(payload)?;
        Ok(())
    }
    fn receive(channel: &mut ssh2::Channel) -> Result<Vec<u8>> {
        let mut size = [0; 4];
        channel.read_exact(&mut size)?;
        let size = u32::from_be_bytes(size) as usize;
        anyhow::ensure!((5..=65536).contains(&size), "Invalid SFTP response size");
        let mut bytes = vec![0; size];
        channel.read_exact(&mut bytes)?;
        Ok(bytes)
    }
    fn string(payload: &mut Vec<u8>, value: &str) {
        payload.extend_from_slice(&(value.len() as u32).to_be_bytes());
        payload.extend_from_slice(value.as_bytes());
    }
    let mut channel = session.channel_session()?;
    channel.subsystem("sftp")?;
    packet(&mut channel, &[1, 0, 0, 0, 3])?;
    let version = receive(&mut channel)?;
    anyhow::ensure!(
        version[0] == 2 && version[1..5] == [0, 0, 0, 3],
        "Unsupported SFTP protocol version"
    );

    let mut payload = vec![200, 0, 0, 0, 1];
    string(&mut payload, extension);
    string(
        &mut payload,
        &from
            .to_str()
            .context("Remote path is not UTF-8")?
            .replace('\\', "/"),
    );
    string(
        &mut payload,
        &to.to_str()
            .context("Remote path is not UTF-8")?
            .replace('\\', "/"),
    );
    let response = (|| -> Result<Vec<u8>> {
        packet(&mut channel, &payload)?;
        receive(&mut channel)
    })()
    .map_err(|_| {
        crate::operation_error::error(
            "COMMIT_STATUS_UNKNOWN",
            "Connection failed during commit; read back before retrying",
        )
    })?;
    if response.len() < 9 || response[0] != 101 || response[1..5] != [0, 0, 0, 1] {
        return Err(crate::operation_error::error(
            "COMMIT_STATUS_UNKNOWN",
            "Invalid commit response; read back before retrying",
        ));
    }
    let status = u32::from_be_bytes(response[5..9].try_into().unwrap());
    if status == 0 {
        return Ok(());
    }
    if status == 8 {
        return Err(crate::operation_error::error(
            if extension.starts_with("hardlink") {
                "ATOMIC_CREATE_UNSUPPORTED"
            } else {
                "ATOMIC_WRITE_UNSUPPORTED"
            },
            "Required atomic SFTP extension is unsupported; destination was not replaced",
        ));
    }
    if status == 11 {
        return Err(crate::operation_error::error(
            "ALREADY_EXISTS",
            "Destination already exists",
        ));
    }
    Err(crate::operation_error::error(
        "COMMIT_FAILED",
        "SFTP server rejected atomic commit; destination was not replaced",
    ))
}

fn atomic_write(
    session: &Session,
    sftp: &Sftp,
    path: &Path,
    bytes: &[u8],
    mode: WriteMode,
) -> Result<bool> {
    atomic_write_using(
        session,
        sftp,
        path,
        mode,
        |file| {
            file.write_all(bytes)?;
            Ok(())
        },
        || Ok(()),
    )
}

fn atomic_write_using(
    session: &Session,
    sftp: &Sftp,
    path: &Path,
    mode: WriteMode,
    write: impl FnOnce(&mut ssh2::File) -> Result<()>,
    before_commit: impl FnOnce() -> Result<()>,
) -> Result<bool> {
    let existing = match sftp.stat(path) {
        Ok(st) => {
            if !st.is_file() {
                return Err(crate::operation_error::error(
                    "INVALID_ARGUMENT",
                    "Destination must be a regular file",
                ));
            }
            if mode == WriteMode::Create {
                return Err(crate::operation_error::error(
                    "ALREADY_EXISTS",
                    "Destination already exists",
                ));
            }
            Some(st)
        }
        Err(e) if e.code() == ssh2::ErrorCode::SFTP(2) => None,
        Err(e) => return Err(e.into()),
    };
    let temp = path
        .parent()
        .context("Invalid remote path")?
        .join(format!(".remote-ssh-brige-{}", uuid::Uuid::new_v4()));
    let result = (|| -> Result<()> {
        let mut file = sftp.open_mode(
            &temp,
            ssh2::OpenFlags::WRITE | ssh2::OpenFlags::CREATE | ssh2::OpenFlags::EXCLUSIVE,
            0o600,
            ssh2::OpenType::File,
        )?;
        write(&mut file)?;
        file.close()?;
        if let Some(perm) = existing.as_ref().and_then(|st| st.perm) {
            sftp.setstat(
                &temp,
                ssh2::FileStat {
                    size: None,
                    uid: None,
                    gid: None,
                    perm: Some(perm & 0o777),
                    atime: None,
                    mtime: None,
                },
            )?;
        }
        before_commit()?;
        commit_extension(
            session,
            if mode == WriteMode::Create {
                "hardlink@openssh.com"
            } else {
                "posix-rename@openssh.com"
            },
            &temp,
            path,
        )
    })();

    let _ = sftp.unlink(&temp);
    if let Err(error) = result {
        if mode == WriteMode::Create
            && crate::operation_error::error_code(&error) == "COMMIT_FAILED"
            && sftp.lstat(path).is_ok()
        {
            return Err(crate::operation_error::error(
                "ALREADY_EXISTS",
                "Destination was concurrently created; it was not replaced",
            ));
        }
        return Err(error);
    }
    Ok(existing.is_none())
}

pub fn validate_payload(op: &Operation, settings: &RuntimeSettings) -> Result<()> {
    file_tools::validate(op, settings)?;
    let limit = settings.transfer_limit(&op.kind);
    if op.kind == "write_file" && op.content.len() as u64 > limit {
        bail!(
            "File exceeds the {} MiB write limit",
            settings.upload_limit_mib
        )
    }
    if op.kind == "upload" {
        anyhow::ensure!(
            op.content.len() as u64 <= ((limit + 2) / 3) * 4,
            "File exceeds the {} MiB upload limit",
            settings.upload_limit_mib
        );
        anyhow::ensure!(
            STANDARD.decode(&op.content)?.len() as u64 <= limit,
            "File exceeds the {} MiB upload limit",
            settings.upload_limit_mib
        );
    }
    if op.kind == "terminal_write" {
        anyhow::ensure!(op.content.len() <= 65536, "Terminal input exceeds 64 KiB");
    }
    Ok(())
}
