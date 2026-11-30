use crate::connection_route::ConnectionRoute;
use crate::model::{ConnectionRevision, RuntimeSettings};
use crate::ssh::ConnectionStats;
use anyhow::Result;
use serde_json::{json, Value};
use ssh2::Session;
use std::{
    collections::HashMap,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

pub const MAX_FOREGROUND: usize = 2;

pub const MAX_JOBS: usize = 4;
pub const MAX_CONNECTIONS: usize = MAX_FOREGROUND + MAX_JOBS;
pub const MAX_IDLE: usize = 2;
pub const IDLE_TTL: Duration = Duration::from_secs(60);
pub const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Default)]
pub struct SessionManager {
    pools: Mutex<HashMap<String, Arc<Pool>>>,
}

struct IdleSession {
    session: Session,
    since: Instant,
    signature: String,
}

#[derive(Default)]
struct Counters {
    created: u64,
    reused: u64,
    failed: u64,
    discarded: u64,
    timed_out: u64,
}

#[derive(Default)]
struct PoolState {
    idle: Vec<IdleSession>,
    foreground: usize,
    jobs: usize,
    terminals: usize,
    connecting: usize,
    terminal_connecting: usize,
    last_error: Option<String>,
    counters: Counters,
}

struct Pool {
    state: Mutex<PoolState>,
    changed: Condvar,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LeaseRole {
    Foreground,
    Job,
    Terminal,
}

struct LeaseCore {
    pool: Arc<Pool>,
    signature: String,
    revision: ConnectionRevision,
    revision_value: u64,
    role: Mutex<LeaseRole>,
    reused: bool,
    stats: ConnectionStats,
}

#[derive(Clone)]
pub struct SessionHandle {
    core: Arc<LeaseCore>,
}

impl SessionHandle {
    pub fn promote_to_job(&self) -> bool {
        let mut role = self.core.role.lock().unwrap();
        if *role != LeaseRole::Foreground {
            return false;
        }
        let mut state = self.core.pool.state.lock().unwrap();
        if state.foreground == 0 {
            return false;
        }
        state.foreground -= 1;
        state.jobs += 1;
        *role = LeaseRole::Job;
        self.core.pool.changed.notify_all();
        true
    }

    pub fn reused(&self) -> bool {
        self.core.reused
    }

    pub fn stats(&self) -> ConnectionStats {
        self.core.stats
    }
}

pub struct SessionLease {
    core: Arc<LeaseCore>,
    session: Option<Session>,
    released: bool,
}

impl SessionLease {
    pub fn session(&mut self) -> &mut Session {
        self.session
            .as_mut()
            .expect("session lease is always populated before release")
    }

    pub fn handle(&self) -> SessionHandle {
        SessionHandle {
            core: self.core.clone(),
        }
    }

    pub fn reused(&self) -> bool {
        self.core.reused
    }

    pub fn stats(&self) -> ConnectionStats {
        self.core.stats
    }

    pub fn release(mut self, healthy: bool) {
        self.release_inner(healthy);
    }

    fn release_inner(&mut self, healthy: bool) {
        if self.released {
            return;
        }
        self.released = true;
        let Some(session) = self.session.take() else {
            return;
        };
        let role = *self.core.role.lock().unwrap();
        let pool = self.core.pool.clone();
        let mut state = pool.state.lock().unwrap();
        match role {
            LeaseRole::Foreground => state.foreground = state.foreground.saturating_sub(1),
            LeaseRole::Job => state.jobs = state.jobs.saturating_sub(1),
            LeaseRole::Terminal => state.terminals = state.terminals.saturating_sub(1),
        }
        // A lease from an older configuration must never touch the idle list:
        // pruning by its stale signature would evict sessions established
        // after the change. Idle entries are pruned when acquiring instead.
        if self.core.revision.is_current(self.core.revision_value)
            && healthy
            && role != LeaseRole::Terminal
            && session.authenticated()
            && state.idle.len() < MAX_IDLE
        {
            session.set_blocking(true);
            state.idle.push(IdleSession {
                session,
                since: Instant::now(),
                signature: self.core.signature.clone(),
            });
        } else {
            state.counters.discarded += 1;
        }
        pool.changed.notify_all();
    }
}

impl Drop for SessionLease {
    fn drop(&mut self) {
        self.release_inner(false);
    }
}

impl SessionManager {
    fn pool(&self, server_id: &str) -> Arc<Pool> {
        let mut pools = self.pools.lock().unwrap();
        pools
            .entry(server_id.to_string())
            .or_insert_with(|| {
                Arc::new(Pool {
                    state: Mutex::new(PoolState::default()),
                    changed: Condvar::new(),
                })
            })
            .clone()
    }

    /// Drops idle sessions whose connection version has changed and wakes
    /// waiters so they can re-check their route before borrowing a session.
    /// The pool itself stays stable for the lifetime of the server.
    pub fn invalidate(&self, server_ids: &[String]) {
        for id in server_ids {
            let pool = self.pools.lock().unwrap().get(id).cloned();
            if let Some(pool) = pool {
                let mut state = pool.state.lock().unwrap();
                state.counters.discarded += state.idle.len() as u64;
                state.idle.clear();
                pool.changed.notify_all();
            }
        }
    }

    fn stale_error() -> anyhow::Error {
        crate::operation_error::error(
            "SOURCE_CHANGED",
            "Server configuration changed before the connection was ready",
        )
    }

    pub fn acquire(
        &self,
        route: &ConnectionRoute,
        settings: &RuntimeSettings,
    ) -> Result<SessionLease> {
        if !route.is_current() {
            return Err(Self::stale_error());
        }
        let signature = route.signature();
        let pool = self.pool(&route.target().id);
        let deadline = Instant::now() + ACQUIRE_TIMEOUT;
        let mut channel_failures = 0;
        loop {
            if !route.is_current() {
                return Err(Self::stale_error());
            }
            enum Step {
                Reuse(Session),
                Connect,
                Wait,
            }
            let step = {
                let mut state = pool.state.lock().unwrap();
                Self::prune_idle(&mut state, &signature);
                if state.foreground + state.connecting >= MAX_FOREGROUND {
                    Step::Wait
                } else if let Some(idle) = state.idle.pop() {
                    state.foreground += 1;
                    Step::Reuse(idle.session)
                } else {
                    if state.idle.len() + state.foreground + state.jobs + state.connecting
                        >= MAX_CONNECTIONS
                    {
                        if let Some(idle) = state.idle.pop() {
                            state.counters.discarded += 1;
                            drop(idle);
                        }
                    }
                    if state.idle.len() + state.foreground + state.jobs + state.connecting
                        >= MAX_CONNECTIONS
                    {
                        Step::Wait
                    } else {
                        state.connecting += 1;
                        Step::Connect
                    }
                }
            };
            match step {
                Step::Reuse(session) => {
                    let healthy = session.channel_session().is_ok();
                    let mut state = pool.state.lock().unwrap();
                    if !route.is_current() {
                        state.foreground = state.foreground.saturating_sub(1);
                        state.counters.discarded += 1;
                        drop(state);
                        drop(session);
                        return Err(Self::stale_error());
                    }
                    if healthy {
                        state.counters.reused += 1;
                        drop(state);
                        return Ok(Self::lease(
                            pool.clone(),
                            route,
                            session,
                            true,
                            LeaseRole::Foreground,
                            ConnectionStats::default(),
                        ));
                    }
                    state.foreground = state.foreground.saturating_sub(1);
                    state.counters.discarded += 1;
                    state.last_error = Some("Idle SSH session could not open a channel".into());
                    pool.changed.notify_all();
                    drop(state);
                    channel_failures += 1;
                    if channel_failures > 2 || Instant::now() >= deadline {
                        return Err(crate::operation_error::error(
                            "SSH_CHANNEL_FAILED",
                            "No healthy SSH session could be reused",
                        ));
                    }
                    continue;
                }
                Step::Connect => {
                    let result = connect_with_retry(route, settings, &|| false);
                    let mut state = pool.state.lock().unwrap();
                    state.connecting = state.connecting.saturating_sub(1);
                    match result {
                        Ok((session, stats)) => {
                            if !route.is_current() {
                                state.counters.discarded += 1;
                                drop(state);
                                drop(session);
                                return Err(Self::stale_error());
                            }
                            state.foreground += 1;
                            state.counters.created += 1;
                            pool.changed.notify_all();
                            drop(state);
                            return Ok(Self::lease(
                                pool.clone(),
                                route,
                                session,
                                false,
                                LeaseRole::Foreground,
                                stats,
                            ));
                        }
                        Err(error) => {
                            state.counters.failed += 1;
                            state.last_error = Some(crate::operation_error::error_message(&error));
                            pool.changed.notify_all();
                            return Err(error);
                        }
                    }
                }
                Step::Wait => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        let mut state = pool.state.lock().unwrap();
                        state.counters.timed_out += 1;
                        return Err(crate::operation_error::error_with_details(
                            "SSH_SESSION_BUSY",
                            "No SSH session became available; retry after a running command finishes",
                            json!({
                                "foreground": state.foreground,
                                "jobs": state.jobs,
                                "idle": state.idle.len(),
                                "max_foreground": MAX_FOREGROUND,
                                "max_connections": MAX_CONNECTIONS,
                            }),
                        ));
                    }
                    let state = pool.state.lock().unwrap();
                    let _ = pool
                        .changed
                        .wait_timeout(state, remaining.min(Duration::from_millis(500)))
                        .unwrap();
                }
            }
        }
    }

    pub fn acquire_terminal(
        &self,
        route: &ConnectionRoute,
        settings: &RuntimeSettings,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<SessionLease> {
        if !route.is_current() {
            return Err(Self::stale_error());
        }
        let signature = route.signature();
        let pool = self.pool(&route.target().id);
        let deadline = Instant::now() + ACQUIRE_TIMEOUT;
        let limit = settings.max_terminals.max(1);
        let mut channel_failures = 0;
        loop {
            if cancelled() {
                return Err(terminal_cancelled());
            }
            if !route.is_current() {
                return Err(Self::stale_error());
            }
            enum Step {
                Reuse(Session),
                Connect,
                Wait,
            }
            let step = {
                let mut state = pool.state.lock().unwrap();
                Self::prune_idle(&mut state, &signature);
                if state.terminals + state.terminal_connecting >= limit {
                    Step::Wait
                } else if let Some(idle) = state.idle.pop() {
                    state.terminals += 1;
                    Step::Reuse(idle.session)
                } else {
                    state.terminal_connecting += 1;
                    Step::Connect
                }
            };
            match step {
                Step::Reuse(session) => {
                    let healthy = session.channel_session().is_ok();
                    let mut state = pool.state.lock().unwrap();
                    if !route.is_current() {
                        state.terminals = state.terminals.saturating_sub(1);
                        state.counters.discarded += 1;
                        drop(state);
                        drop(session);
                        return Err(Self::stale_error());
                    }
                    if healthy {
                        state.counters.reused += 1;
                        drop(state);
                        return Ok(Self::lease(
                            pool.clone(),
                            route,
                            session,
                            true,
                            LeaseRole::Terminal,
                            ConnectionStats::default(),
                        ));
                    }
                    state.terminals = state.terminals.saturating_sub(1);
                    state.counters.discarded += 1;
                    state.last_error = Some("Idle SSH session could not open a channel".into());
                    pool.changed.notify_all();
                    drop(state);
                    channel_failures += 1;
                    if channel_failures > 2 || Instant::now() >= deadline {
                        return Err(crate::operation_error::error(
                            "SSH_CHANNEL_FAILED",
                            "No healthy SSH session could be reused",
                        ));
                    }
                }
                Step::Connect => {
                    let result = connect_with_retry(route, settings, cancelled);
                    let mut state = pool.state.lock().unwrap();
                    state.terminal_connecting = state.terminal_connecting.saturating_sub(1);
                    match result {
                        Ok((session, stats)) => {
                            if cancelled() {
                                state.counters.discarded += 1;
                                pool.changed.notify_all();
                                drop(state);
                                drop(session);
                                return Err(terminal_cancelled());
                            }
                            if !route.is_current() {
                                state.counters.discarded += 1;
                                pool.changed.notify_all();
                                drop(state);
                                drop(session);
                                return Err(Self::stale_error());
                            }
                            state.terminals += 1;
                            state.counters.created += 1;
                            pool.changed.notify_all();
                            drop(state);
                            return Ok(Self::lease(
                                pool.clone(),
                                route,
                                session,
                                false,
                                LeaseRole::Terminal,
                                stats,
                            ));
                        }
                        Err(error) => {
                            state.counters.failed += 1;
                            state.last_error = Some(crate::operation_error::error_message(&error));
                            pool.changed.notify_all();
                            return Err(if cancelled() {
                                terminal_cancelled()
                            } else {
                                error
                            });
                        }
                    }
                }
                Step::Wait => {
                    if cancelled() {
                        return Err(terminal_cancelled());
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        let mut state = pool.state.lock().unwrap();
                        state.counters.timed_out += 1;
                        if state.terminals + state.terminal_connecting >= limit {
                            return Err(crate::operation_error::error(
                                "TERMINAL_LIMIT",
                                "Terminal connection limit reached; close an unused session",
                            ));
                        }
                        return Err(crate::operation_error::error(
                            "SSH_SESSION_BUSY",
                            "No SSH session became available for the terminal",
                        ));
                    }
                    let state = pool.state.lock().unwrap();
                    let _ = pool
                        .changed
                        .wait_timeout(state, remaining.min(Duration::from_millis(250)))
                        .unwrap();
                }
            }
        }
    }

    fn lease(
        pool: Arc<Pool>,
        route: &ConnectionRoute,
        session: Session,
        reused: bool,
        role: LeaseRole,
        stats: ConnectionStats,
    ) -> SessionLease {
        SessionLease {
            core: Arc::new(LeaseCore {
                pool,
                signature: route.signature(),
                revision: route.revision().clone(),
                revision_value: route.revision_value(),
                role: Mutex::new(role),
                reused,
                stats,
            }),
            session: Some(session),
            released: false,
        }
    }

    fn prune_idle(state: &mut PoolState, signature: &str) {
        let before = state.idle.len();
        state
            .idle
            .retain(|idle| idle.signature == signature && idle.since.elapsed() < IDLE_TTL);
        state.counters.discarded += (before - state.idle.len()) as u64;
    }

    pub fn prune(&self) {
        let pools: Vec<_> = self.pools.lock().unwrap().values().cloned().collect();
        for pool in pools {
            let mut state = pool.state.lock().unwrap();
            let before = state.idle.len();
            state.idle.retain(|idle| idle.since.elapsed() < IDLE_TTL);
            state.counters.discarded += (before - state.idle.len()) as u64;
            if state.idle.len() != before {
                pool.changed.notify_all();
            }
        }
    }

    /// Used only when a server is deleted; config changes keep the pool and
    /// invalidate it through its connection revision instead.
    pub fn remove(&self, server_id: &str) {
        let pool = self.pools.lock().unwrap().remove(server_id);
        if let Some(pool) = pool {
            let mut state = pool.state.lock().unwrap();
            state.counters.discarded += state.idle.len() as u64;
            state.idle.clear();
            pool.changed.notify_all();
        }
    }

    pub fn diagnostics(&self, server_id: &str) -> Value {
        let pools = self.pools.lock().unwrap();
        let Some(pool) = pools.get(server_id) else {
            return json!({
                "idle": 0, "foreground": 0, "jobs": 0, "terminals": 0,
                "connecting": 0, "terminal_connecting": 0,
                "created": 0, "reused": 0, "failed": 0, "discarded": 0, "timed_out": 0,
                "last_error": null,
                "jump": crate::jump_transport::diagnostics(),
                "limits": {
                    "max_foreground": MAX_FOREGROUND,
                    "max_jobs": MAX_JOBS,
                    "max_connections": MAX_CONNECTIONS,
                    "max_idle": MAX_IDLE,
                    "idle_ttl_secs": IDLE_TTL.as_secs(),
                },
            });
        };
        let state = pool.state.lock().unwrap();
        json!({
            "idle": state.idle.len(),
            "foreground": state.foreground,
            "jobs": state.jobs,
            "terminals": state.terminals,
            "connecting": state.connecting,
            "terminal_connecting": state.terminal_connecting,
            "created": state.counters.created,
            "reused": state.counters.reused,
            "failed": state.counters.failed,
            "discarded": state.counters.discarded,
            "timed_out": state.counters.timed_out,
            "last_error": state.last_error,
            "jump": crate::jump_transport::diagnostics(),
            "limits": {
                "max_foreground": MAX_FOREGROUND,
                "max_jobs": MAX_JOBS,
                "max_connections": MAX_CONNECTIONS,
                "max_idle": MAX_IDLE,
                "idle_ttl_secs": IDLE_TTL.as_secs(),
            },
        })
    }
}

fn connect_with_retry(
    route: &ConnectionRoute,
    settings: &RuntimeSettings,
    cancelled: &dyn Fn() -> bool,
) -> Result<(Session, ConnectionStats)> {
    let mut attempt = 0u32;
    loop {
        if cancelled() {
            return Err(terminal_cancelled());
        }
        match crate::ssh::connect_route_cancellable(route, settings, cancelled) {
            Ok(session) => return Ok(session),
            Err(error) => {
                if cancelled() {
                    return Err(terminal_cancelled());
                }
                if attempt >= 2 || !crate::operation_error::retryable(&error) {
                    return Err(error.context("Cannot establish SSH session"));
                }
                attempt += 1;
                let base = 250u64 << (attempt - 1);
                let jitter = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.subsec_nanos() as u64 % 150)
                    .unwrap_or(0);
                std::thread::sleep(Duration::from_millis(base + jitter));
            }
        }
    }
}

fn terminal_cancelled() -> anyhow::Error {
    crate::operation_error::error("TERMINAL_CANCELLED", "Terminal creation was cancelled")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Server;

    #[test]
    fn signatures_change_with_connection_identity_but_not_with_name() {
        let mut server = Server {
            id: "s1".into(),
            host: "a.example".into(),
            port: 22,
            username: "root".into(),
            auth: "key".into(),
            key_path: "/k".into(),
            fingerprint: "SHA256:x".into(),
            name: "prod".into(),
            ..Default::default()
        };
        let original = crate::ssh::connection_signature(&server);
        server.name = "renamed".into();
        assert_eq!(original, crate::ssh::connection_signature(&server));
        server.username = "deploy".into();
        assert_ne!(original, crate::ssh::connection_signature(&server));
        server.username = "root".into();
        server.port = 2222;
        assert_ne!(original, crate::ssh::connection_signature(&server));
    }

    #[test]
    fn stale_route_is_rejected_before_connecting() {
        let manager = SessionManager::default();
        let revision = ConnectionRevision::new();
        let route = ConnectionRoute::new(vec![Server {
            id: "stale".into(),
            ..Default::default()
        }])
        .with_config(&HashMap::from([("stale".to_owned(), revision.clone())]));
        revision.bump();
        assert!(manager
            .acquire(&route, &RuntimeSettings::default())
            .is_err());
    }

    #[test]
    fn stale_lease_release_does_not_evict_current_idle_sessions() {
        let pool = Arc::new(Pool {
            state: Mutex::new(PoolState::default()),
            changed: Condvar::new(),
        });
        {
            let mut state = pool.state.lock().unwrap();
            state.idle.push(IdleSession {
                session: Session::new().unwrap(),
                since: Instant::now(),
                signature: "s1:1".into(),
            });
        }
        let revision = ConnectionRevision::new();
        revision.bump();
        let lease = SessionLease {
            core: Arc::new(LeaseCore {
                pool: pool.clone(),
                signature: "s1:0".into(),
                revision,
                revision_value: 0,
                role: Mutex::new(LeaseRole::Foreground),
                reused: false,
                stats: ConnectionStats::default(),
            }),
            session: Some(Session::new().unwrap()),
            released: false,
        };
        lease.release(false);
        assert_eq!(pool.state.lock().unwrap().idle.len(), 1);
    }

    #[test]
    fn idle_pruning_respects_signature_and_ttl() {
        let mut state = PoolState::default();
        state.idle.push(IdleSession {
            session: Session::new().unwrap(),
            since: Instant::now(),
            signature: "one".into(),
        });
        SessionManager::prune_idle(&mut state, "one");
        assert_eq!(state.idle.len(), 1);
        SessionManager::prune_idle(&mut state, "two");
        assert!(state.idle.is_empty());
        assert_eq!(state.counters.discarded, 1);
    }
}
