use crate::connection_route::{route_signature, ConnectionRoute};
use crate::model::RuntimeSettings;
use anyhow::Result;
use serde_json::{json, Value};
use ssh2::Session;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Condvar, Mutex,
    },
    time::{Duration, Instant},
};

const MAX_IDLE: usize = 2;
const IDLE_TTL: Duration = Duration::from_secs(60);
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(30);
const FILE_OPERATION_LIMIT: usize = 2;

#[derive(Default)]
pub struct SftpSessionManager {
    pools: Mutex<HashMap<String, Arc<Pool>>>,
    file_operations: Mutex<HashMap<String, Arc<FileOperationPool>>>,
    epoch: AtomicU64,
}

struct IdleSession {
    session: Session,
    since: Instant,
    signature: String,
    io_timeout_secs: u64,
}

#[derive(Default)]
struct FileOperationState {
    active: usize,
}

struct FileOperationPool {
    state: Mutex<FileOperationState>,
    changed: Condvar,
}

pub struct FileOperationPermit {
    pool: Arc<FileOperationPool>,
}

impl Drop for FileOperationPermit {
    fn drop(&mut self) {
        let mut state = self.pool.state.lock().unwrap();
        state.active = state.active.saturating_sub(1);
        self.pool.changed.notify_all();
    }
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
    active: usize,
    connecting: usize,
    last_error: Option<String>,
    counters: Counters,
}

struct Pool {
    state: Mutex<PoolState>,
    changed: Condvar,
    invalidated: AtomicBool,
}

struct LeaseCore {
    pool: Arc<Pool>,
    signature: String,
    reused: bool,
    io_timeout_secs: u64,
}

pub struct SftpLease {
    core: Arc<LeaseCore>,
    session: Option<Session>,
    released: bool,
}

impl SftpLease {
    pub fn session(&mut self) -> &mut Session {
        self.session
            .as_mut()
            .expect("SFTP lease is always populated before release")
    }

    pub fn reused(&self) -> bool {
        self.core.reused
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
        let pool = self.core.pool.clone();
        let mut state = pool.state.lock().unwrap();
        state.active = state.active.saturating_sub(1);
        Self::prune_locked(&mut state, &self.core.signature, self.core.io_timeout_secs);
        if healthy
            && !pool.invalidated.load(Ordering::SeqCst)
            && session.authenticated()
            && state.idle.len() < MAX_IDLE
        {
            state.idle.push(IdleSession {
                session,
                since: Instant::now(),
                signature: self.core.signature.clone(),
                io_timeout_secs: self.core.io_timeout_secs,
            });
        } else {
            state.counters.discarded += 1;
        }
        pool.changed.notify_all();
    }

    fn prune_locked(state: &mut PoolState, signature: &str, io_timeout_secs: u64) {
        let before = state.idle.len();
        state.idle.retain(|idle| {
            idle.signature == signature
                && idle.io_timeout_secs == io_timeout_secs
                && idle.since.elapsed() < IDLE_TTL
        });
        state.counters.discarded += (before - state.idle.len()) as u64;
    }
}

impl Drop for SftpLease {
    fn drop(&mut self) {
        self.release_inner(false);
    }
}

impl SftpSessionManager {
    fn pool(&self, server_id: &str) -> Arc<Pool> {
        let mut pools = self.pools.lock().unwrap();
        if pools
            .get(server_id)
            .is_some_and(|pool| pool.invalidated.load(Ordering::SeqCst))
        {
            pools.remove(server_id);
        }
        pools
            .entry(server_id.to_string())
            .or_insert_with(|| {
                Arc::new(Pool {
                    state: Mutex::new(PoolState::default()),
                    changed: Condvar::new(),
                    invalidated: AtomicBool::new(false),
                })
            })
            .clone()
    }

    pub fn set_epoch(&self, epoch: u64) {
        self.epoch.store(epoch, Ordering::SeqCst);
    }

    fn is_current(&self, route: &ConnectionRoute) -> bool {
        route.is_current(self.epoch.load(Ordering::SeqCst))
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
    ) -> Result<SftpLease> {
        if !self.is_current(route) {
            return Err(Self::stale_error());
        }
        let signature = route_signature(route, route.epoch());
        let io_timeout_secs = settings.io_timeout_secs;
        let pool = self.pool(&route.target().id);
        let max_connections = settings
            .transfers
            .per_server_concurrent
            .saturating_add(2)
            .clamp(2, 10);
        let deadline = Instant::now() + ACQUIRE_TIMEOUT;
        loop {
            if pool.invalidated.load(Ordering::SeqCst) || !self.is_current(route) {
                return Err(Self::stale_error());
            }
            enum Step {
                Reuse(Session),
                Connect,
                Wait,
            }
            let step = {
                let mut state = pool.state.lock().unwrap();
                SftpLease::prune_locked(&mut state, &signature, io_timeout_secs);
                if let Some(idle) = state.idle.pop() {
                    state.active += 1;
                    Step::Reuse(idle.session)
                } else if state.active + state.idle.len() + state.connecting < max_connections {
                    state.connecting += 1;
                    Step::Connect
                } else {
                    Step::Wait
                }
            };
            match step {
                Step::Reuse(session) => {
                    let healthy = session.sftp().is_ok();
                    let mut state = pool.state.lock().unwrap();
                    if !self.is_current(route) || pool.invalidated.load(Ordering::SeqCst) {
                        state.active = state.active.saturating_sub(1);
                        state.counters.discarded += 1;
                        drop(state);
                        drop(session);
                        return Err(Self::stale_error());
                    }
                    if healthy {
                        state.counters.reused += 1;
                        drop(state);
                        return Ok(SftpLease {
                            core: Arc::new(LeaseCore {
                                pool: pool.clone(),
                                signature,
                                reused: true,
                                io_timeout_secs,
                            }),
                            session: Some(session),
                            released: false,
                        });
                    }
                    state.active = state.active.saturating_sub(1);
                    state.counters.discarded += 1;
                    state.last_error = Some("Idle SFTP session is no longer usable".into());
                    pool.changed.notify_all();
                }
                Step::Connect => {
                    let result =
                        crate::ssh::connect_route(route, settings).map(|(session, _)| session);
                    let mut state = pool.state.lock().unwrap();
                    state.connecting = state.connecting.saturating_sub(1);
                    match result {
                        Ok(session) => {
                            if !self.is_current(route) || pool.invalidated.load(Ordering::SeqCst) {
                                state.counters.discarded += 1;
                                drop(state);
                                drop(session);
                                return Err(Self::stale_error());
                            }
                            state.active += 1;
                            state.counters.created += 1;
                            pool.changed.notify_all();
                            drop(state);
                            return Ok(SftpLease {
                                core: Arc::new(LeaseCore {
                                    pool: pool.clone(),
                                    signature,
                                    reused: false,
                                    io_timeout_secs,
                                }),
                                session: Some(session),
                                released: false,
                            });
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
                            "No SFTP session became available; retry later",
                            json!({
                                "active": state.active,
                                "connecting": state.connecting,
                                "idle": state.idle.len(),
                                "max_connections": max_connections,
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

    pub fn acquire_file_operation(&self, server_id: &str) -> Result<FileOperationPermit> {
        let pool = {
            let mut pools = self.file_operations.lock().unwrap();
            pools
                .entry(server_id.to_string())
                .or_insert_with(|| {
                    Arc::new(FileOperationPool {
                        state: Mutex::new(FileOperationState::default()),
                        changed: Condvar::new(),
                    })
                })
                .clone()
        };
        let deadline = Instant::now() + ACQUIRE_TIMEOUT;
        let mut state = pool.state.lock().unwrap();
        loop {
            if state.active < FILE_OPERATION_LIMIT {
                state.active += 1;
                drop(state);
                return Ok(FileOperationPermit { pool });
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(crate::operation_error::error_with_details(
                    "SSH_SESSION_BUSY",
                    "Too many concurrent file operations; retry later",
                    json!({
                        "active": state.active,
                        "limit": FILE_OPERATION_LIMIT,
                    }),
                ));
            }
            let (next, _) = pool
                .changed
                .wait_timeout(state, remaining.min(Duration::from_millis(500)))
                .unwrap();
            state = next;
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
            pool.invalidated.store(true, Ordering::SeqCst);
            let mut state = pool.state.lock().unwrap();
            state.counters.discarded += state.idle.len() as u64;
            state.idle.clear();
            pool.changed.notify_all();
        }
        self.file_operations.lock().unwrap().remove(server_id);
    }

    pub fn diagnostics(&self, server_id: &str) -> Value {
        let pools = self.pools.lock().unwrap();
        let Some(pool) = pools.get(server_id) else {
            return json!({
                "idle": 0, "active": 0, "connecting": 0,
                "created": 0, "reused": 0, "failed": 0, "discarded": 0, "timed_out": 0,
                "last_error": null,
                "jump": crate::jump_transport::diagnostics(),
                "limits": { "max_idle": MAX_IDLE, "idle_ttl_secs": IDLE_TTL.as_secs(), "file_operation_limit": FILE_OPERATION_LIMIT },
            });
        };
        let state = pool.state.lock().unwrap();
        json!({
            "idle": state.idle.len(),
            "active": state.active,
            "connecting": state.connecting,
            "created": state.counters.created,
            "reused": state.counters.reused,
            "failed": state.counters.failed,
            "discarded": state.counters.discarded,
            "timed_out": state.counters.timed_out,
            "last_error": state.last_error,
            "jump": crate::jump_transport::diagnostics(),
            "limits": { "max_idle": MAX_IDLE, "idle_ttl_secs": IDLE_TTL.as_secs(), "file_operation_limit": FILE_OPERATION_LIMIT },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_pruning_respects_signature_and_reports_empty_diagnostics() {
        let mut state = PoolState::default();
        state.idle.push(IdleSession {
            session: Session::new().unwrap(),
            since: Instant::now(),
            signature: "one".into(),
            io_timeout_secs: 15,
        });
        SftpLease::prune_locked(&mut state, "one", 15);
        assert_eq!(state.idle.len(), 1);
        SftpLease::prune_locked(&mut state, "one", 30);
        assert!(state.idle.is_empty());
        assert_eq!(state.counters.discarded, 1);
        let manager = SftpSessionManager::default();
        let diagnostics = manager.diagnostics("missing");
        assert_eq!(diagnostics["created"], 0);
        assert_eq!(diagnostics["active"], 0);
    }

    #[test]
    fn idle_sessions_are_not_reused_with_a_different_io_timeout() {
        let mut state = PoolState::default();
        state.idle.push(IdleSession {
            session: Session::new().unwrap(),
            since: Instant::now(),
            signature: "one".into(),
            io_timeout_secs: 15,
        });
        SftpLease::prune_locked(&mut state, "one", 15);
        assert_eq!(state.idle.len(), 1);
        SftpLease::prune_locked(&mut state, "one", 60);
        assert!(state.idle.is_empty());
        assert_eq!(state.counters.discarded, 1);
    }

    #[test]
    fn file_operation_permits_are_bounded_per_server_and_release_slots() {
        let manager = SftpSessionManager::default();
        let first = manager.acquire_file_operation("server").unwrap();
        let second = manager.acquire_file_operation("server").unwrap();
        let other = manager.acquire_file_operation("other").unwrap();
        drop(first);
        drop(second);
        let first = manager.acquire_file_operation("server").unwrap();
        let second = manager.acquire_file_operation("server").unwrap();
        drop((first, second, other));
    }
}
