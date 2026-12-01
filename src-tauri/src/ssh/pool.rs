use crate::{
    model::RuntimeSettings,
    ssh::{ActiveConnectionPermit, ConnectionRevision, ConnectionRoute},
};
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
pub const FILE_OPERATION_LIMIT: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    Command,
    File,
    Transfer,
    Terminal,
}

impl Purpose {
    fn idle_limit(self) -> usize {
        match self {
            Self::Terminal => 0,
            _ => MAX_IDLE,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LeaseRole {
    Foreground,
    Job,
    Terminal,
    File,
    Transfer,
}

impl LeaseRole {
    fn purpose(self) -> Purpose {
        match self {
            Self::Foreground | Self::Job => Purpose::Command,
            Self::File => Purpose::File,
            Self::Transfer => Purpose::Transfer,
            Self::Terminal => Purpose::Terminal,
        }
    }
}

struct IdleSession {
    session: Session,
    since: Instant,
    signature: String,
    io_timeout_secs: u64,

    purpose: Purpose,
    permit: Option<ActiveConnectionPermit>,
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
    file_active: usize,
    transfers: usize,
    connecting: usize,
    terminal_connecting: usize,
    file_connecting: usize,
    transfer_connecting: usize,
    last_error: Option<String>,
    counters: Counters,
}

struct Pool {
    state: Mutex<PoolState>,
    changed: Condvar,
}

struct LeaseInit {
    reused: bool,
    role: LeaseRole,
    io_timeout_secs: u64,
    stats: crate::ssh::ConnectionStats,
}

struct LeaseCore {
    pool: Arc<Pool>,
    signature: String,
    revision: ConnectionRevision,
    revision_value: u64,
    role: Mutex<LeaseRole>,
    reused: bool,
    io_timeout_secs: u64,
    stats: crate::ssh::ConnectionStats,
}

#[derive(Clone)]
pub struct SessionHandle {
    core: Arc<LeaseCore>,
}

impl SessionHandle {
    pub fn promote_to_job(&self) -> bool {
        let mut role = self.core.role.lock().unwrap();
        if *role != LeaseRole::Foreground
            || !self.core.revision.is_current(self.core.revision_value)
        {
            return false;
        }
        let mut state = self.core.pool.state.lock().unwrap();
        // The background-job limit cannot be bypassed by connection reuse:
        // refuse the conversion without mutating any resource counts.
        if state.foreground == 0 || state.jobs >= MAX_JOBS {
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

    pub fn stats(&self) -> crate::ssh::ConnectionStats {
        self.core.stats
    }
}

pub struct SessionLease {
    core: Arc<LeaseCore>,
    session: Option<Session>,
    permit: Option<ActiveConnectionPermit>,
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

    pub fn stats(&self) -> crate::ssh::ConnectionStats {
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
            LeaseRole::File => state.file_active = state.file_active.saturating_sub(1),
            LeaseRole::Transfer => state.transfers = state.transfers.saturating_sub(1),
        }

        if self.core.revision.is_current(self.core.revision_value)
            && healthy
            && role != LeaseRole::Terminal
            && session.authenticated()
            && state
                .idle
                .iter()
                .filter(|idle| idle.purpose == role.purpose())
                .count()
                < role.purpose().idle_limit()
        {
            session.set_blocking(true);
            state.idle.push(IdleSession {
                session,
                since: Instant::now(),
                signature: self.core.signature.clone(),
                io_timeout_secs: self.core.io_timeout_secs,
                purpose: role.purpose(),
                permit: self.permit.take(),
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

#[derive(Default)]
pub struct SessionPool {
    pools: Mutex<HashMap<String, Arc<Pool>>>,
}

impl SessionPool {
    /// Acquire a global live-connection permit. When global capacity is
    /// insufficient, reclaim the least-recently-used idle connection first;
    /// connections currently in use are never affected.
    pub(crate) fn acquire_permit(
        &self,
        deadline: Instant,
        cancelled: Option<&dyn Fn() -> bool>,
    ) -> Result<ActiveConnectionPermit> {
        if crate::ssh::active_connection_count() >= crate::ssh::max_active_connections() {
            while crate::ssh::active_connection_count() >= crate::ssh::max_active_connections() {
                if !self.evict_lru_idle() {
                    break;
                }
            }
        }
        crate::ssh::acquire_active_connection(deadline, cancelled)
    }

    /// Evict the single least-recently-used idle connection (by `since`),
    /// returning whether one was reclaimed. Only idle connections are touched.
    fn evict_lru_idle(&self) -> bool {
        let pools: Vec<_> = self.pools.lock().unwrap().values().cloned().collect();
        let mut chosen: Option<Arc<Pool>> = None;
        let mut chosen_since: Option<Instant> = None;
        for pool in pools {
            let state = pool.state.lock().unwrap();
            let oldest = state.idle.iter().map(|idle| idle.since).min();
            if let Some(since) = oldest {
                if chosen_since.is_none_or(|current| since < current) {
                    chosen_since = Some(since);
                    chosen = Some(pool.clone());
                }
            }
        }
        let Some(pool) = chosen else {
            return false;
        };
        let mut state = pool.state.lock().unwrap();
        let Some(index) = state
            .idle
            .iter()
            .enumerate()
            .min_by_key(|(_, idle)| idle.since)
            .map(|(index, _)| index)
        else {
            return false;
        };
        let idle = state.idle.remove(index);
        state.counters.discarded += 1;
        drop(state);
        drop(idle);
        pool.changed.notify_all();
        true
    }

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
        crate::error::error(
            "SOURCE_CHANGED",
            "Server configuration changed before the connection was ready",
        )
    }

    pub fn acquire(
        &self,
        route: &ConnectionRoute,
        settings: &RuntimeSettings,
        purpose: Purpose,
    ) -> Result<SessionLease> {
        self.acquire_with_cancel(route, settings, purpose, None)
    }

    pub fn acquire_terminal(
        &self,
        route: &ConnectionRoute,
        settings: &RuntimeSettings,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<SessionLease> {
        self.acquire_with_cancel(route, settings, Purpose::Terminal, Some(cancelled))
    }

    pub fn acquire_with_cancel(
        &self,
        route: &ConnectionRoute,
        settings: &RuntimeSettings,
        purpose: Purpose,
        cancelled: Option<&dyn Fn() -> bool>,
    ) -> Result<SessionLease> {
        if !route.is_current() {
            return Err(Self::stale_error());
        }
        let signature = route.signature();
        let io_timeout_secs = settings.io_timeout_secs;
        let pool = self.pool(&route.target().id);
        let deadline = Instant::now() + ACQUIRE_TIMEOUT;
        let mut channel_failures = 0;
        loop {
            if cancelled.is_some_and(|cancel| cancel()) {
                return Err(Self::cancelled_error());
            }
            if !route.is_current() {
                return Err(Self::stale_error());
            }
            enum Step {
                Reuse {
                    session: Session,
                    permit: Option<ActiveConnectionPermit>,
                },
                Connect,
                Wait,
            }
            let step = {
                let mut state = pool.state.lock().unwrap();
                prune_idle(&mut state, &signature, purpose, io_timeout_secs);
                let role = role_for(purpose);

                // Concurrency order (must not be bypassed by connection reuse):
                //   1. reject when the active-task concurrency limit is reached,
                //   2. otherwise reuse a matching idle connection,
                //   3. otherwise create a new connection only if capacity allows.
                if active_over_limit(&state, purpose, settings) {
                    Step::Wait
                } else if let Some((session, permit)) =
                    pop_idle(&mut state, &signature, purpose, io_timeout_secs)
                {
                    increment(&mut state, role);
                    Step::Reuse { session, permit }
                } else if !creation_allowed(&state, purpose, settings) {
                    Step::Wait
                } else {
                    match purpose {
                        Purpose::Command => state.connecting += 1,
                        Purpose::Terminal => state.terminal_connecting += 1,
                        Purpose::File => state.file_connecting += 1,
                        Purpose::Transfer => state.transfer_connecting += 1,
                    }
                    Step::Connect
                }
            };
            let role = role_for(purpose);
            match step {
                Step::Reuse {
                    mut session,
                    permit,
                } => {
                    let healthy = session_healthy(&mut session, role);
                    let mut state = pool.state.lock().unwrap();
                    if !route.is_current() {
                        decrement(&mut state, role);
                        state.counters.discarded += 1;
                        drop(state);
                        drop(session);
                        return Err(Self::stale_error());
                    }
                    if healthy {
                        state.counters.reused += 1;
                        drop(state);
                        return Ok(Self::lease(
                            pool,
                            route,
                            session,
                            permit,
                            LeaseInit {
                                reused: true,
                                role,
                                io_timeout_secs,
                                stats: crate::ssh::ConnectionStats::default(),
                            },
                        ));
                    }
                    decrement(&mut state, role);
                    state.counters.discarded += 1;
                    state.last_error = Some(match purpose {
                        Purpose::File | Purpose::Transfer => {
                            "Idle SFTP session is no longer usable".into()
                        }
                        _ => "Idle SSH session could not open a channel".into(),
                    });
                    pool.changed.notify_all();
                    drop(state);
                    channel_failures += 1;
                    if channel_failures > 2 || Instant::now() >= deadline {
                        return Err(crate::error::error(
                            "SSH_CHANNEL_FAILED",
                            "No healthy SSH session could be reused",
                        ));
                    }
                }
                Step::Connect => {
                    let retries = if matches!(purpose, Purpose::File | Purpose::Transfer) {
                        0
                    } else {
                        2
                    };

                    let permit = match self.acquire_permit(deadline, cancelled) {
                        Ok(permit) => permit,
                        Err(error) => {
                            let mut state = pool.state.lock().unwrap();
                            decrement_connecting(&mut state, purpose);
                            pool.changed.notify_all();
                            return Err(error);
                        }
                    };
                    let result = connect_with_retry(route, settings, cancelled, retries, deadline);
                    let mut state = pool.state.lock().unwrap();
                    match purpose {
                        Purpose::Command => state.connecting = state.connecting.saturating_sub(1),
                        Purpose::File => {
                            state.file_connecting = state.file_connecting.saturating_sub(1)
                        }
                        Purpose::Transfer => {
                            state.transfer_connecting = state.transfer_connecting.saturating_sub(1)
                        }
                        Purpose::Terminal => {
                            state.terminal_connecting = state.terminal_connecting.saturating_sub(1)
                        }
                    }
                    match result {
                        Ok((session, stats)) => {
                            if cancelled.is_some_and(|cancel| cancel()) || !route.is_current() {
                                state.counters.discarded += 1;
                                pool.changed.notify_all();
                                drop(state);
                                drop(session);
                                return Err(if cancelled.is_some_and(|cancel| cancel()) {
                                    Self::cancelled_error()
                                } else {
                                    Self::stale_error()
                                });
                            }
                            match role {
                                LeaseRole::Foreground => state.foreground += 1,
                                LeaseRole::File => state.file_active += 1,
                                LeaseRole::Transfer => state.transfers += 1,
                                LeaseRole::Terminal => state.terminals += 1,
                                LeaseRole::Job => {}
                            }
                            state.counters.created += 1;
                            pool.changed.notify_all();
                            drop(state);
                            return Ok(Self::lease(
                                pool,
                                route,
                                session,
                                Some(permit),
                                LeaseInit {
                                    reused: false,
                                    role,
                                    io_timeout_secs,
                                    stats,
                                },
                            ));
                        }
                        Err(error) => {
                            state.counters.failed += 1;
                            state.last_error = Some(crate::error::error_message(&error));
                            pool.changed.notify_all();
                            return Err(if cancelled.is_some_and(|cancel| cancel()) {
                                Self::cancelled_error()
                            } else {
                                error
                            });
                        }
                    }
                }
                Step::Wait => {
                    if cancelled.is_some_and(|cancel| cancel()) {
                        return Err(Self::cancelled_error());
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        let mut state = pool.state.lock().unwrap();
                        state.counters.timed_out += 1;
                        return Err(Self::busy_error(purpose, &state));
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

    fn cancelled_error() -> anyhow::Error {
        crate::error::error("TERMINAL_CANCELLED", "Terminal creation was cancelled")
    }

    fn busy_error(purpose: Purpose, state: &PoolState) -> anyhow::Error {
        match purpose {
            Purpose::Terminal if state.terminals + state.terminal_connecting >= 1 => {
                crate::error::error(
                    "TERMINAL_LIMIT",
                    "Terminal connection limit reached; close an unused session",
                )
            }
            Purpose::File => crate::error::error_with_details(
                "SSH_SESSION_BUSY",
                "Too many concurrent file operations; retry later",
                json!({"active": state.file_active, "limit": FILE_OPERATION_LIMIT}),
            ),
            _ => crate::error::error_with_details(
                "SSH_SESSION_BUSY",
                "No SSH session became available; retry after a running command finishes",
                json!({
                    "foreground": state.foreground,
                    "jobs": state.jobs,
                    "idle": state.idle.len(),
                    "max_foreground": MAX_FOREGROUND,
                    "max_connections": MAX_CONNECTIONS,
                }),
            ),
        }
    }

    fn lease(
        pool: Arc<Pool>,
        route: &ConnectionRoute,
        session: Session,
        permit: Option<ActiveConnectionPermit>,
        init: LeaseInit,
    ) -> SessionLease {
        SessionLease {
            core: Arc::new(LeaseCore {
                pool,
                signature: route.signature(),
                revision: route.revision().clone(),
                revision_value: route.revision_value(),
                role: Mutex::new(init.role),
                reused: init.reused,
                io_timeout_secs: init.io_timeout_secs,
                stats: init.stats,
            }),
            session: Some(session),
            permit,
            released: false,
        }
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
            return empty_diagnostics();
        };
        let state = pool.state.lock().unwrap();
        json!({
            "idle": state.idle.len(),
            "foreground": state.foreground,
            "jobs": state.jobs,
            "terminals": state.terminals,
            "active": state.file_active + state.transfers,
            "transfers": state.transfers,
            "connecting": state.connecting + state.file_connecting + state.transfer_connecting,
            "terminal_connecting": state.terminal_connecting,
            "total_connections": total_connections(&state),
            "global_active_connections": crate::ssh::active_connection_count(),
            "max_active_connections": crate::ssh::max_active_connections(),
            "created": state.counters.created,
            "reused": state.counters.reused,
            "failed": state.counters.failed,
            "discarded": state.counters.discarded,
            "timed_out": state.counters.timed_out,
            "last_error": state.last_error,
            "jump": crate::ssh::transport::diagnostics(),
            "limits": {
                "max_foreground": MAX_FOREGROUND,
                "max_jobs": MAX_JOBS,
                "max_connections": MAX_CONNECTIONS,
                "max_idle": MAX_IDLE,
                "idle_ttl_secs": IDLE_TTL.as_secs(),
                "file_operation_limit": FILE_OPERATION_LIMIT,
            },
        })
    }
}

fn empty_diagnostics() -> Value {
    json!({
        "idle": 0, "foreground": 0, "jobs": 0, "terminals": 0, "active": 0, "transfers": 0,
        "connecting": 0, "terminal_connecting": 0,
        "total_connections": 0,
        "global_active_connections": crate::ssh::active_connection_count(),
        "max_active_connections": crate::ssh::max_active_connections(),
        "created": 0, "reused": 0, "failed": 0, "discarded": 0, "timed_out": 0,
        "last_error": null,
        "jump": crate::ssh::transport::diagnostics(),
        "limits": {
            "max_foreground": MAX_FOREGROUND,
            "max_jobs": MAX_JOBS,
            "max_connections": MAX_CONNECTIONS,
            "max_idle": MAX_IDLE,
            "idle_ttl_secs": IDLE_TTL.as_secs(),
            "file_operation_limit": FILE_OPERATION_LIMIT,
        },
    })
}

fn role_for(purpose: Purpose) -> LeaseRole {
    match purpose {
        Purpose::Command => LeaseRole::Foreground,
        Purpose::File => LeaseRole::File,
        Purpose::Transfer => LeaseRole::Transfer,
        Purpose::Terminal => LeaseRole::Terminal,
    }
}

fn increment(state: &mut PoolState, role: LeaseRole) {
    match role {
        LeaseRole::Foreground => state.foreground += 1,
        LeaseRole::Job => state.jobs += 1,
        LeaseRole::Terminal => state.terminals += 1,
        LeaseRole::File => state.file_active += 1,
        LeaseRole::Transfer => state.transfers += 1,
    }
}

fn decrement(state: &mut PoolState, role: LeaseRole) {
    match role {
        LeaseRole::Foreground => state.foreground = state.foreground.saturating_sub(1),
        LeaseRole::Job => state.jobs = state.jobs.saturating_sub(1),
        LeaseRole::Terminal => state.terminals = state.terminals.saturating_sub(1),
        LeaseRole::File => state.file_active = state.file_active.saturating_sub(1),
        LeaseRole::Transfer => state.transfers = state.transfers.saturating_sub(1),
    }
}

fn decrement_connecting(state: &mut PoolState, purpose: Purpose) {
    match purpose {
        Purpose::Command => state.connecting = state.connecting.saturating_sub(1),
        Purpose::Terminal => {
            state.terminal_connecting = state.terminal_connecting.saturating_sub(1)
        }
        Purpose::File => state.file_connecting = state.file_connecting.saturating_sub(1),
        Purpose::Transfer => {
            state.transfer_connecting = state.transfer_connecting.saturating_sub(1)
        }
    }
}

fn total_connections(state: &PoolState) -> usize {
    state.idle.len()
        + state.foreground
        + state.jobs
        + state.terminals
        + state.file_active
        + state.transfers
        + state.connecting
        + state.terminal_connecting
        + state.file_connecting
        + state.transfer_connecting
}

fn idle_count(state: &PoolState, purpose: Purpose) -> usize {
    state
        .idle
        .iter()
        .filter(|idle| idle.purpose == purpose)
        .count()
}

fn transfer_limit(settings: &RuntimeSettings) -> usize {
    settings
        .transfers
        .per_server_concurrent
        .saturating_add(2)
        .clamp(2, 10)
}

/// Active-task concurrency limit, checked before any connection reuse so it
/// cannot be bypassed by an idle session. Connection reuse does not consume a
/// new slot, but it still counts toward the active-task total.
fn active_over_limit(state: &PoolState, purpose: Purpose, settings: &RuntimeSettings) -> bool {
    match purpose {
        Purpose::Command => state.foreground + state.connecting >= MAX_FOREGROUND,
        Purpose::Terminal => {
            state.terminals + state.terminal_connecting >= settings.max_terminals.max(1)
        }
        Purpose::File => state.file_active + state.file_connecting >= FILE_OPERATION_LIMIT,
        Purpose::Transfer => {
            state.transfers + state.transfer_connecting >= transfer_limit(settings)
        }
    }
}

/// Whether a brand-new connection may be created. Evaluated only after no
/// matching idle connection is available.
fn creation_allowed(state: &PoolState, purpose: Purpose, settings: &RuntimeSettings) -> bool {
    match purpose {
        Purpose::Command => {
            idle_count(state, Purpose::Command) + state.foreground + state.jobs + state.connecting
                < MAX_CONNECTIONS
        }
        Purpose::Terminal => true,
        Purpose::File => {
            idle_count(state, Purpose::File) + state.file_active + state.file_connecting
                < FILE_OPERATION_LIMIT
        }
        Purpose::Transfer => {
            idle_count(state, Purpose::Transfer) + state.transfers + state.transfer_connecting
                < transfer_limit(settings)
        }
    }
}

fn session_healthy(session: &mut Session, role: LeaseRole) -> bool {
    match role {
        LeaseRole::File | LeaseRole::Transfer => session.sftp().is_ok(),
        _ => session.channel_session().is_ok(),
    }
}

fn prune_idle(state: &mut PoolState, signature: &str, purpose: Purpose, io_timeout_secs: u64) {
    let before = state.idle.len();
    state
        .idle
        .retain(|idle| idle.signature == signature && idle.since.elapsed() < IDLE_TTL);

    state
        .idle
        .retain(|idle| idle.purpose != purpose || idle.io_timeout_secs == io_timeout_secs);
    state.counters.discarded += (before - state.idle.len()) as u64;
}

fn pop_idle(
    state: &mut PoolState,
    signature: &str,
    purpose: Purpose,
    io_timeout_secs: u64,
) -> Option<(Session, Option<ActiveConnectionPermit>)> {
    let index = state.idle.iter().position(|idle| {
        idle.purpose == purpose
            && idle.signature == signature
            && idle.io_timeout_secs == io_timeout_secs
    })?;
    let idle = state.idle.remove(index);
    Some((idle.session, idle.permit))
}

fn connect_with_retry(
    route: &ConnectionRoute,
    settings: &RuntimeSettings,
    cancelled: Option<&dyn Fn() -> bool>,
    retries: u32,
    deadline: Instant,
) -> Result<(Session, crate::ssh::ConnectionStats)> {
    let started = Instant::now();
    let mut attempt = 0u32;
    loop {
        if cancelled.is_some_and(|cancel| cancel()) {
            return Err(SessionPool::cancelled_error());
        }
        match crate::ssh::connect_route_with_deadline(route, settings, cancelled, deadline) {
            Ok(session) => return Ok(session),
            Err(error) => {
                if cancelled.is_some_and(|cancel| cancel()) {
                    return Err(SessionPool::cancelled_error());
                }
                // Retry is safe only before any remote operation is committed
                // (this is connection establishment) and only for retryable
                // errors; the retry shares the same overall time budget.
                if attempt >= retries
                    || !crate::error::retryable(&error)
                    || Instant::now() >= deadline
                {
                    // Connection diagnostics stay local: attempt count, elapsed
                    // time and the failing phase are reported once, with the
                    // error, instead of on every command.
                    let attempts = attempt + 1;
                    let elapsed = started.elapsed().as_millis() as u64;
                    eprintln!(
                        "SSH connect to {}:{} failed after {attempts} attempt(s) in {elapsed} ms: {}",
                        route.target().host,
                        route.target().port,
                        crate::error::error_message(&error),
                    );
                    return Err(error
                        .context(format!("after {attempts} attempt(s) in {elapsed} ms"))
                        .context("Cannot establish SSH session"));
                }
                attempt += 1;
                let base = 250u64 << (attempt - 1);
                let jitter = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.subsec_nanos() as u64 % 150)
                    .unwrap_or(0);
                let sleep = Duration::from_millis(base + jitter)
                    .min(deadline.saturating_duration_since(Instant::now()));
                // Cancellable backoff sharing the overall time budget.
                let sleep_until = Instant::now() + sleep;
                while Instant::now() < sleep_until {
                    if cancelled.is_some_and(|cancel| cancel()) {
                        return Err(SessionPool::cancelled_error());
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                if cancelled.is_some_and(|cancel| cancel()) {
                    return Err(SessionPool::cancelled_error());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Server;

    fn pool() -> Arc<Pool> {
        Arc::new(Pool {
            state: Mutex::new(PoolState::default()),
            changed: Condvar::new(),
        })
    }

    fn idle(purpose: Purpose, signature: &str, io_timeout_secs: u64) -> IdleSession {
        IdleSession {
            session: Session::new().unwrap(),
            since: Instant::now(),
            signature: signature.into(),
            io_timeout_secs,
            purpose,
            permit: None,
        }
    }

    #[test]
    fn command_and_file_partitions_do_not_share_idle_sessions() {
        let mut state = PoolState::default();
        state.idle.push(idle(Purpose::Command, "s1:0", 15));
        assert!(pop_idle(&mut state, "s1:0", Purpose::File, 15).is_none());
        assert!(pop_idle(&mut state, "s1:0", Purpose::Command, 15).is_some());
    }

    #[test]
    fn job_role_sessions_reuse_the_command_partition() {
        assert_eq!(LeaseRole::Job.purpose(), Purpose::Command);
        let mut state = PoolState::default();
        state.idle.push(idle(Purpose::Command, "s1:0", 15));
        assert!(pop_idle(&mut state, "s1:0", Purpose::Command, 15).is_some());
    }

    #[test]
    fn pruning_one_partition_keeps_healthy_sessions_in_others() {
        let mut state = PoolState::default();
        state.idle.push(idle(Purpose::Command, "s1:0", 15));
        state.idle.push(idle(Purpose::File, "s1:0", 60));
        state.idle.push(idle(Purpose::Transfer, "s1:0", 30));
        prune_idle(&mut state, "s1:0", Purpose::Command, 15);
        assert_eq!(idle_count(&state, Purpose::Command), 1);
        assert_eq!(idle_count(&state, Purpose::File), 1);
        assert_eq!(idle_count(&state, Purpose::Transfer), 1);
        assert_eq!(state.counters.discarded, 0);

        prune_idle(&mut state, "s1:1", Purpose::Command, 15);
        assert!(state.idle.is_empty());
        assert_eq!(state.counters.discarded, 3);
    }

    #[test]
    fn stale_lease_release_does_not_evict_current_idle_sessions() {
        let pool = pool();
        {
            let mut state = pool.state.lock().unwrap();
            state.idle.push(idle(Purpose::File, "s1:1", 15));
        }
        let revision = ConnectionRevision::new();
        revision.bump();
        let lease = SessionLease {
            core: Arc::new(LeaseCore {
                pool: pool.clone(),
                signature: "s1:0".into(),
                revision,
                revision_value: 0,
                role: Mutex::new(LeaseRole::File),
                reused: false,
                io_timeout_secs: 15,
                stats: crate::ssh::ConnectionStats::default(),
            }),
            session: Some(Session::new().unwrap()),
            permit: None,
            released: false,
        };
        lease.release(false);
        let state = pool.state.lock().unwrap();
        assert_eq!(state.idle.len(), 1);
        assert_eq!(state.file_active, 0);
    }

    #[test]
    fn stale_foreground_lease_cannot_be_promoted_to_a_job() {
        let pool = pool();
        pool.state.lock().unwrap().foreground = 1;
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
                io_timeout_secs: 15,
                stats: crate::ssh::ConnectionStats::default(),
            }),
            session: Some(Session::new().unwrap()),
            permit: None,
            released: false,
        };
        assert!(!lease.handle().promote_to_job());
        let state = pool.state.lock().unwrap();
        assert_eq!(state.foreground, 1);
        assert_eq!(state.jobs, 0);
    }

    #[test]
    fn stale_route_is_rejected_before_connecting() {
        let manager = SessionPool::default();
        let revision = ConnectionRevision::new();
        let route = ConnectionRoute::new(vec![Server {
            id: "stale".into(),
            ..Default::default()
        }])
        .with_config(&HashMap::from([("stale".to_owned(), revision.clone())]));
        revision.bump();
        assert!(manager
            .acquire(&route, &RuntimeSettings::default(), Purpose::Command)
            .is_err());
    }
}
