use crate::{database::Database, model::*, terminal::TerminalHandle};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
};
use tokio_util::sync::CancellationToken;

pub struct AppState {
    pub dir: PathBuf,
    pub(crate) database: Mutex<Database>,
    pub config: Mutex<Config>,
    pub settings: Mutex<RuntimeSettings>,
    pub jobs: crate::jobs::JobManager,
    pub sessions: crate::ssh::pool::SessionPool,
    pub tunnels: crate::tunnels::TunnelManager,
    pub transfers: crate::transfer::TransferManager,
    pub approvals: crate::security::ApprovalQueue,
    pub audit: Mutex<Vec<Audit>>,
    pub terminals: Mutex<HashMap<String, Arc<TerminalHandle>>>,
    pub file_mutation_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    pub mcp: Mutex<McpStatus>,
    pub mcp_active: AtomicUsize,
    pub mcp_sessions: crate::mcp::McpSessionRegistry,
    pub cancel: Mutex<Option<CancellationToken>>,
    pub service_lock: tokio::sync::Mutex<()>,
    pub update: Mutex<UpdaterPhase>,
}
impl AppState {
    pub fn open(dir: PathBuf) -> Result<Arc<Self>> {
        let database = Database::open(&dir)?;
        let servers = database.servers()?;
        // Every server needs a shared version token from the start: routes
        // created before the first config change must become stale together
        // with routes created later, otherwise an old lease could re-enter a
        // pool with a signature the config no longer accepts.
        let config = Config {
            revisions: servers
                .iter()
                .map(|server| (server.id.clone(), ConnectionRevision::new()))
                .collect(),
            servers,
        };
        let audit = database.recent_audits(500)?;
        let settings = database.settings()?;

        for mut info in database.tunnel_history()? {
            if info.status != "closed" {
                info.status = "closed".into();
                info.connections = 0;
                info.error = Some("应用已重启，端口转发已关闭".into());
                database.save_tunnel(&info)?;
            }
        }
        let state = Arc::new(Self {
            dir,
            database: Mutex::new(database),
            config: Mutex::new(config),
            settings: Mutex::new(settings),
            jobs: crate::jobs::JobManager::default(),
            sessions: crate::ssh::pool::SessionPool::default(),
            tunnels: crate::tunnels::TunnelManager::default(),
            transfers: crate::transfer::TransferManager::default(),
            approvals: crate::security::ApprovalQueue::default(),
            audit: Mutex::new(audit),
            terminals: Mutex::new(HashMap::new()),
            file_mutation_locks: Mutex::new(HashMap::new()),
            mcp: Mutex::new(McpStatus::default()),
            mcp_active: AtomicUsize::new(0),
            mcp_sessions: crate::mcp::McpSessionRegistry::default(),
            cancel: Mutex::new(None),
            service_lock: tokio::sync::Mutex::new(()),
            update: Mutex::new(UpdaterPhase::Idle),
        });
        state.transfers.restore(&state)?;
        let weak = Arc::downgrade(&state);
        std::thread::Builder::new()
            .name("job-cleanup".into())
            .spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_secs(30));
                let Some(state) = weak.upgrade() else { break };
                state.jobs.prune_expired();
                state.sessions.prune();
                state.transfers.prune();
                crate::terminal::prune(&state.terminals);
            })?;
        Ok(state)
    }
    pub fn server(&self, id: &str) -> Result<Server> {
        self.config
            .lock()
            .unwrap()
            .servers
            .iter()
            .find(|s| s.id == id)
            .cloned()
            .ok_or_else(|| {
                crate::operation_error::error_with_details(
                    "SERVER_NOT_FOUND",
                    "Server not found; use a server_id from list_servers",
                    json!({"field":"server_id","server_id":id}),
                )
            })
    }
    /// Resolves a server's full connection path from a configuration snapshot.
    /// The configuration lock is released before this returns, so callers can
    /// safely perform network operations with the resulting route.
    pub fn route(&self, server_id: &str) -> Result<crate::ssh::ConnectionRoute> {
        let config = self.config.lock().unwrap();
        let route = crate::ssh::resolve_route(&config.servers, server_id)?;
        Ok(route.with_config(&config.revisions))
    }

    /// Counts active tasks that would be affected by a connection change.
    pub fn route_impact(&self, server_id: &str) -> serde_json::Value {
        let dependents = {
            let config = self.config.lock().unwrap();
            crate::ssh::dependents(&config.servers, server_id)
        };
        let mut ids = vec![server_id.to_owned()];
        ids.extend(dependents.clone());
        let terminals = self
            .terminals
            .lock()
            .unwrap()
            .values()
            .filter(|t| ids.contains(&t.info().server_id) && t.info().alive)
            .count();
        let tunnels = self
            .tunnels
            .list(None)
            .into_iter()
            .filter(|t| ids.contains(&t.server_id))
            .count();
        let jobs: usize = ids.iter().map(|id| self.jobs.active_count(id)).sum();
        let transfers: usize = ids.iter().map(|id| self.transfers.active_count(id)).sum();
        serde_json::json!({
            "server_id": server_id,
            "dependent_servers": dependents,
            "terminals": terminals,
            "tunnels": tunnels,
            "jobs": jobs,
            "transfers": transfers,
        })
    }

    /// Applies the config-change rules to live work. Pool invalidation is
    /// driven solely by the connection revision, so this function only deals
    /// with tasks that must be stopped or closed.
    fn invalidate_connections(
        &self,
        server_ids: &[String],
        connection_changed: bool,
        security_revoked: bool,
    ) {
        for id in server_ids {
            if connection_changed {
                self.tunnels.stop_server(id);
                crate::terminal::close_server(&self.terminals, id);
            }
            if security_revoked {
                // Closing SSH does not necessarily stop a remote process; mark
                // the job outcome as cancelled/unknown and keep transfer
                // checkpoints so the user can resume deliberately.
                self.jobs.close_server(id);
                self.transfers.pause_server(id);
            }
        }
    }

    pub fn save_settings(&self, mut settings: RuntimeSettings) -> Result<RuntimeSettings> {
        settings.settings_version = SETTINGS_VERSION;
        settings.validate()?;
        let mut current = self.settings.lock().unwrap();
        let previous = current.clone();
        self.database.lock().unwrap().save_settings(&settings)?;
        *current = settings.clone();
        drop(current);
        self.transfers.configure(&settings.transfers);
        if settings.remote_read_only {
            self.tunnels.stop_all();
        }
        if previous.advanced_mcp_tools != settings.advanced_mcp_tools {
            if previous.advanced_mcp_tools.terminal && !settings.advanced_mcp_tools.terminal {
                crate::terminal::stop_mcp(&self.terminals);
            }
            if previous.advanced_mcp_tools.port_forward && !settings.advanced_mcp_tools.port_forward
            {
                self.tunnels.stop_mcp();
            }
            self.mcp_sessions.notify_tools_changed();
        }
        if previous.approval_mode && !settings.approval_mode {
            self.approvals.cancel_all();
        }
        if previous.approval_mode != settings.approval_mode {
            self.mcp_sessions.notify_tools_changed();
        }
        Ok(settings)
    }
    pub fn snapshot(&self) -> Value {
        self.snapshot_with_audits(true)
    }
    pub fn snapshot_with_audits(&self, include_audits: bool) -> Value {
        let terminals: Vec<_> = self
            .terminals
            .lock()
            .unwrap()
            .values()
            .map(|h| h.info())
            .collect();
        let audits: Vec<_> = self
            .audit
            .lock()
            .unwrap()
            .iter()
            .filter(|_| include_audits)
            .map(|entry| {
                let mut summary = entry.clone();
                summary.response = None;
                summary
            })
            .collect();
        json!({"servers": self.config.lock().unwrap().servers, "audits": audits,
            "terminals": terminals, "mcp": self.mcp.lock().unwrap().clone(), "data_dir": self.dir.to_string_lossy(), "database_path": self.dir.join(crate::database::DATABASE_FILE).to_string_lossy()})
    }
    pub fn update_status(&self) -> UpdateStatus {
        update_status(self)
    }

    pub fn begin_update(&self) -> Result<UpdateStatus> {
        let mut phase = self.update.lock().unwrap();
        anyhow::ensure!(
            *phase == UpdaterPhase::Idle,
            "UPDATE_IN_PROGRESS: Another update flow is already active"
        );
        *phase = UpdaterPhase::Preparing;
        drop(phase);
        Ok(self.update_status())
    }

    pub fn set_update_phase(&self, phase: UpdaterPhase) {
        *self.update.lock().unwrap() = phase;
    }

    pub fn audit_details(&self, id: &str) -> Result<Audit> {
        self.database.lock().unwrap().audit(id)
    }
    pub fn delete_audits(&self, range: &crate::database::AuditDeleteRange) -> Result<usize> {
        let mut audits = self.audit.lock().unwrap();
        let (deleted, recent) = self.database.lock().unwrap().delete_audits(range)?;
        *audits = recent;
        Ok(deleted)
    }
    pub fn audit_page(
        &self,
        query: &crate::database::AuditQuery,
    ) -> Result<crate::database::AuditPage> {
        self.database.lock().unwrap().audit_page(query)
    }
    pub fn export_audits(
        &self,
        query: &crate::database::AuditQuery,
        path: &std::path::Path,
    ) -> Result<()> {
        Database::open_reader(&self.dir)?.export_audits(query, std::fs::File::create(path)?)
    }
    pub fn resolve_approval(&self, id: &str, approved: bool) -> Result<()> {
        self.approvals.decide(id, approved, |view| {
            let server = Server { id: view.server_id.clone(), name: view.server_name.clone(), ..Default::default() };
            let op = Operation {
                kind: if approved { "security_approve".into() } else { "security_reject".into() },
                server_id: view.server_id.clone(), command: view.command.clone(), ..Default::default()
            };
            self.log_event(&server, &view.source, &op, &Ok(json!({"approval":{
                "request_id":view.id,"status":if approved {"approved"} else {"rejected"},
                "approved":approved,"kind":view.kind,"request_source":view.source,"decision_by":"desktop",
                "server_name":view.server_name,"host":view.host,"username":view.username,
                "command":view.command,"reason":view.reason,"risk":view.risk,
                "matched_rules":view.matched_rules,
                "requested_at":view.created_at,"decided_at":chrono::Utc::now().to_rfc3339(),"expires_at":view.expires_at,
                "timeout_secs":view.timeout_secs,
                "command_bytes":view.command_bytes,"command_sha256":view.command_sha256,
                "server_sha256":view.server_sha256
            }})), 0, AuditEventKind::ApprovalDecision)
        }).map(|_| ())
    }
    pub fn save_server(&self, server: Server, secret: Option<String>) -> Result<Server> {
        self.save_server_with_login_path(server, secret, None)
    }

    pub fn save_server_with_login_path(
        &self,
        mut server: Server,
        secret: Option<String>,
        login_path_update: Option<LoginPathUpdate>,
    ) -> Result<Server> {
        if let Some(path) = login_path_update
            .as_ref()
            .and_then(|update| update.value.as_ref())
        {
            anyhow::ensure!(
                !path.contains('\0') && path.len() <= 65536,
                "Invalid PATH: must not contain NUL or exceed 65536 bytes"
            );
        }
        if let Some(permissions) = &mut server.mcp_permissions {
            permissions.retain(|kind| kind != "terminal_resize");
            anyhow::ensure!(
                permissions
                    .iter()
                    .all(|kind| MCP_OPERATIONS.contains(&kind.as_str())),
                "Unknown MCP permission"
            );
            permissions.sort();
            permissions.dedup();
            server.allow_exec = permissions.iter().any(|kind| kind == "exec");
            server.allow_write = permissions
                .iter()
                .any(|kind| matches!(kind.as_str(), "write_file" | "edit_file" | "remove_path"));
            server.allow_terminal = permissions
                .iter()
                .any(|kind| kind.starts_with("terminal_") || kind == "list_terminals");
        }
        server.name = server.name.trim().to_string();
        server.host = server.host.trim().to_string();
        if server.name.is_empty()
            || server.host.is_empty()
            || server.username.trim().is_empty()
            || server.port == 0
        {
            bail!("Server name, host, username and a valid port are required")
        }
        if !["password", "key", "agent"].contains(&server.auth.as_str()) {
            bail!("Unsupported authentication method")
        }
        if server.auth == "key" && server.key_path.is_empty() {
            bail!("Private key path must be absolute")
        }
        if !server.root.starts_with('/') || server.root.split('/').any(|p| p == "..") {
            bail!("File root must be absolute and must not contain ..")
        }
        if server.id.is_empty() {
            server.id = uuid::Uuid::new_v4().to_string();
        }
        let mut config = self.config.lock().unwrap();
        let previous = config.servers.iter().find(|s| s.id == server.id).cloned();
        let identity_changed = config
            .servers
            .iter()
            .find(|s| s.id == server.id)
            .is_some_and(|old| {
                old.host != server.host
                    || old.port != server.port
                    || old.username != server.username
                    || old.jump_server_id != server.jump_server_id
            });
        if let Some(old) = config.servers.iter().find(|s| s.id == server.id) {
            server.login_path = old.login_path.clone();
            server.login_path_synced_at = old.login_path_synced_at.clone();
            if old.host != server.host || old.port != server.port || old.username != server.username
            {
                server.login_path = None;
                server.login_path_synced_at = None;
            }
            if old.host != server.host || old.port != server.port {
                server.fingerprint.clear();
            }
            // A different upstream path may reach a different host behind the
            // same address; the user must re-verify the target fingerprint.
            if old.jump_server_id != server.jump_server_id {
                server.fingerprint.clear();
                server.login_path = None;
                server.login_path_synced_at = None;
            }
        } else {
            server.login_path = None;
            server.login_path_synced_at = None;
            if !server.fingerprint.is_empty() {
                bail!("Leave the fingerprint empty for a new server, then verify the host")
            }
        }
        if let Some(update) = login_path_update.filter(|_| !identity_changed) {
            server.login_path = update.value;
            server.login_path_synced_at = None;
        }
        let mut next = config.clone();
        if let Some(s) = next.servers.iter_mut().find(|s| s.id == server.id) {
            *s = server.clone();
        } else {
            next.servers.push(server.clone());
        }
        // Validate the whole snapshot before persisting: the new jump path must
        // not leave this or any dependent server with an invalid route.
        crate::ssh::validate_config(&next.servers)?;
        let affected = {
            let mut ids = vec![server.id.clone()];
            ids.extend(crate::ssh::dependents(&config.servers, &server.id));
            ids
        };
        let connection_identity_changed = |id: &str| match (
            crate::ssh::resolve_route(&config.servers, id),
            crate::ssh::resolve_route(&next.servers, id),
        ) {
            (Ok(before), Ok(after)) => {
                crate::ssh::connection_identity(&before) != crate::ssh::connection_identity(&after)
            }
            _ => true,
        };
        // Disabling a server, revoking its host trust or removing terminal
        // access is a security change even though it is not part of the path
        // identity. It still requires fresh connections to be established.
        let security_changed = previous.as_ref().is_some_and(|old| {
            (old.enabled && !server.enabled)
                || (!old.fingerprint.is_empty() && server.fingerprint.is_empty())
                || (old.allow_terminal && !server.allow_terminal)
        });
        let connection_changed = security_changed
            || affected.iter().any(|id| connection_identity_changed(id))
            || secret.as_deref().is_some_and(|secret| !secret.is_empty())
            || previous
                .as_ref()
                .is_some_and(|old| old.auth != server.auth || old.key_path != server.key_path);

        // Credentials are written only after the whole configuration passed
        // validation, so a rejected path change cannot replace a password.
        if let Some(secret) = secret.filter(|secret| !secret.is_empty()) {
            keyring::Entry::new("dev.remotedesk.ssh", &server.id)?
                .set_password(&secret)
                .context("Cannot save system credentials")?;
        }

        // Publish config first: validation, credentials and SQLite have all
        // succeeded by this point. Bumping afterwards avoids invalidating live
        // connections for a save that ultimately failed.
        self.database.lock().unwrap().save_server(&server)?;
        if connection_changed {
            // One version per affected server. Upstream hops and every
            // dependent target are bumped together; unrelated servers keep
            // their pools.
            for id in &affected {
                next.revisions
                    .entry(id.clone())
                    .or_insert_with(ConnectionRevision::new)
                    .bump();
            }
            // Idle eviction is cheap and stays under the config lock: no new
            // route can be resolved with the new version until the lock is
            // released, so a fresh idle session cannot be evicted here.
            self.sessions.invalidate(&affected);
        }
        *config = next;
        drop(config);
        // Stopping tunnels/terminals/jobs/transfers may wait for task exit.
        // Never hold the global config lock while doing so.
        self.invalidate_connections(&affected, connection_changed, security_changed);
        // Changing the upstream path changes which host `host:port` reaches.
        // The fingerprint must be re-verified explicitly by the user; obtaining
        // a candidate fingerprint and trusting it stay separate operations.
        Ok(server)
    }
    pub fn sync_login_path(&self, id: &str) -> Result<Server> {
        let server = self.server(id)?;
        anyhow::ensure!(server.enabled, "Server is disabled");
        let settings = self.settings.lock().unwrap().clone();
        let route = self.route(&server.id)?;
        let path = crate::execution::sync_login_path(&route, &settings)?;
        self.store_login_path(&server, path)
    }

    pub fn store_login_path(&self, expected: &Server, path: String) -> Result<Server> {
        anyhow::ensure!(
            !path.contains('\0') && path.len() <= 65536,
            "Invalid login PATH"
        );
        let mut config = self.config.lock().unwrap();
        let live = config
            .servers
            .iter_mut()
            .find(|s| s.id == expected.id)
            .context("Server was removed during PATH synchronization")?;
        anyhow::ensure!(
            serde_json::to_value(&*live)? == serde_json::to_value(expected)?,
            "Server configuration changed during PATH synchronization; retry"
        );
        let mut updated = live.clone();
        updated.login_path = Some(path);
        updated.login_path_synced_at = Some(chrono::Utc::now().to_rfc3339());
        self.database.lock().unwrap().save_server(&updated)?;
        *live = updated.clone();
        Ok(updated)
    }

    pub fn remove_server(&self, id: &str) -> Result<()> {
        if self
            .terminals
            .lock()
            .unwrap()
            .values()
            .any(|t| t.info().server_id == id && t.info().alive)
        {
            bail!("Close this server's terminal sessions first")
        }
        let mut config = self.config.lock().unwrap();
        let dependents = crate::ssh::dependents(&config.servers, id);
        if !dependents.is_empty() {
            let names: Vec<String> = config
                .servers
                .iter()
                .filter(|s| dependents.contains(&s.id))
                .map(|s| s.name.clone())
                .collect();
            bail!(
                "Cannot delete a jump server that is still in use by: {}",
                names.join(", ")
            );
        }
        let mut next = config.clone();
        next.servers.retain(|s| s.id != id);
        // Routes resolved earlier still hold a clone of this revision. Bump it
        // before removing the config entry so those routes become stale and a
        // late lease return cannot re-enter a pool for a deleted server.
        if let Some(revision) = next.revisions.get(id) {
            revision.bump();
        }
        next.revisions.remove(id);
        self.database.lock().unwrap().remove_server(id)?;
        *config = next;
        drop(config);
        self.sessions.remove(id);
        self.tunnels.stop_server(id);
        self.jobs.close_server(id);
        self.transfers.pause_server(id);
        crate::terminal::remove_server(&self.terminals, id);
        match keyring::Entry::new("dev.remotedesk.ssh", id)?.delete_credential() {
            Ok(_) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
    pub fn log(
        &self,
        server: &Server,
        source: &str,
        op: &Operation,
        result: &Result<Value>,
        elapsed: u64,
    ) -> Result<()> {
        let event_kind = if op.kind == "job" && op.job_action == "finish" {
            AuditEventKind::JobFinished
        } else {
            AuditEventKind::ToolCall
        };
        self.log_event(server, source, op, result, elapsed, event_kind)
    }

    pub fn log_event(
        &self,
        server: &Server,
        source: &str,
        op: &Operation,
        result: &Result<Value>,
        elapsed: u64,
        event_kind: AuditEventKind,
    ) -> Result<()> {
        if source != "mcp" {
            return Ok(());
        }
        let detail = if op.kind.starts_with("port_forward_") {
            if op.kind == "port_forward_open" {
                format!(
                    "127.0.0.1:{} → {}:{}",
                    op.local_port, op.remote_host, op.remote_port
                )
            } else {
                op.tunnel_id.clone()
            }
        } else if op.kind.starts_with("terminal") {
            op.session_id.clone()
        } else if op.kind == "exec" || (op.kind.starts_with("security_") && !op.command.is_empty())
        {
            op.command.chars().take(1000).collect()
        } else {
            if op.kind == "job" {
                op.job_id.clone()
            } else {
                op.path.clone()
            }
        };
        let (outcome, reason_code, related_id) = classify_audit(op, result, event_kind);
        let entry = Audit {
            id: uuid::Uuid::new_v4().to_string(),
            time: chrono::Utc::now().to_rfc3339(),
            server_id: server.id.clone(),
            server_name: server.name.clone(),
            source: source.into(),
            kind: op.kind.clone(),
            detail,
            success: matches!(outcome, AuditOutcome::Success | AuditOutcome::Running),
            duration_ms: elapsed,
            summary: audit_summary(op, result, event_kind, outcome),
            outcome,
            event_kind,
            reason_code,
            related_id,
            response: Some(audit_response(op, result)),
        };
        let mut audits = self.audit.lock().unwrap();
        self.database
            .lock()
            .unwrap()
            .insert_audit(&entry)
            .context("Cannot write audit record to SQLite")?;
        audits.push(entry);
        if audits.len() > 500 {
            audits.remove(0);
        }
        Ok(())
    }
}

fn update_status(state: &AppState) -> UpdateStatus {
    UpdateStatus {
        phase: *state.update.lock().unwrap(),
        mcp_running: state.mcp.lock().unwrap().running,
        mcp_active_requests: state.mcp_active.load(Ordering::SeqCst),
    }
}

fn audit_related_id(op: &Operation, result: &Result<Value>) -> Option<String> {
    if !op.job_id.is_empty() {
        return Some(op.job_id.clone());
    }
    if let Ok(value) = result {
        for pointer in [
            "/approval/request_id",
            "/transfer_id",
            "/group_id",
            "/tunnel_id",
            "/session_id",
        ] {
            if let Some(id) = value.pointer(pointer).and_then(Value::as_str) {
                if !id.is_empty() {
                    return Some(id.to_owned());
                }
            }
        }
    }
    if !op.transfer_id.is_empty() {
        return Some(op.transfer_id.clone());
    }
    op.transfer_group
        .clone()
        .or_else(|| (!op.tunnel_id.is_empty()).then(|| op.tunnel_id.clone()))
}

fn classify_transfer(value: &Value) -> (AuditOutcome, Option<String>) {
    match value["status"].as_str() {
        Some("completed") => (AuditOutcome::Success, None),
        Some("failed") => {
            let completed = value["completed"].as_u64().unwrap_or(0);
            if completed > 0 {
                (AuditOutcome::Partial, Some("TRANSFER_PARTIAL".into()))
            } else {
                (AuditOutcome::Failed, Some("TRANSFER_FAILED".into()))
            }
        }
        Some("cancelled") => (AuditOutcome::Cancelled, Some("TRANSFER_CANCELLED".into())),
        Some("paused") => (AuditOutcome::Cancelled, Some("TRANSFER_PAUSED".into())),
        Some("partial") => (AuditOutcome::Partial, Some("TRANSFER_PARTIAL".into())),
        Some("running" | "queued" | "preparing" | "retrying" | "verifying") => {
            (AuditOutcome::Running, None)
        }
        Some("unknown") => (AuditOutcome::Unknown, None),
        _ => (AuditOutcome::Success, None),
    }
}

fn classify_tool_call(op: &Operation, value: &Value) -> (AuditOutcome, Option<String>) {
    match op.kind.as_str() {
        "security_approve" => (AuditOutcome::Success, None),
        "security_reject" => (AuditOutcome::Rejected, Some("APPROVAL_REJECTED".into())),
        "exec" => {
            if value.get("job_id").is_some() {
                return (AuditOutcome::Running, None);
            }
            if value["status"] == "disconnected" {
                return (AuditOutcome::Unknown, Some("SSH_DISCONNECTED".into()));
            }
            if let Some(code) = value["exit_code"].as_i64() {
                if code == 0 {
                    (AuditOutcome::Success, None)
                } else {
                    (AuditOutcome::NonzeroExit, Some(format!("EXIT_{code}")))
                }
            } else if value["status"] == "exited" {
                (AuditOutcome::Success, None)
            } else {
                (AuditOutcome::Success, None)
            }
        }
        "job" => match value["status"].as_str() {
            Some("failed") => (AuditOutcome::Failed, Some("JOB_FAILED".into())),
            _ => (AuditOutcome::Success, None),
        },
        "transfer" => match op.transfer_action.as_str() {
            "pause" | "cancel" | "resume" | "read" | "list" => (AuditOutcome::Success, None),
            _ => match value["status"].as_str() {
                Some("failed") => (AuditOutcome::Failed, Some("TRANSFER_FAILED".into())),
                Some("cancelled") => (AuditOutcome::Cancelled, Some("TRANSFER_CANCELLED".into())),
                Some("disconnected") => (AuditOutcome::Unknown, Some("OUTCOME_UNKNOWN".into())),
                Some("partial") => (AuditOutcome::Partial, None),
                _ => (AuditOutcome::Success, None),
            },
        },
        "upload_file" | "download_file" => match value["status"].as_str() {
            Some("failed") => (AuditOutcome::Failed, Some("TRANSFER_FAILED".into())),
            Some("cancelled") => (AuditOutcome::Cancelled, Some("TRANSFER_CANCELLED".into())),
            Some("paused") => (AuditOutcome::Cancelled, Some("TRANSFER_PAUSED".into())),
            _ if value.get("transfer_id").is_some() || value.get("group_id").is_some() => {
                (AuditOutcome::Running, None)
            }
            _ => (AuditOutcome::Success, None),
        },
        "port_forward_open" => match value["status"].as_str() {
            Some("failed") => (AuditOutcome::Failed, Some("TUNNEL_FAILED".into())),
            Some("disconnected") => (AuditOutcome::Unknown, Some("TUNNEL_DISCONNECTED".into())),
            Some("closed") => (AuditOutcome::Failed, Some("TUNNEL_CLOSED".into())),
            _ => (AuditOutcome::Success, None),
        },
        "port_forward_close" => match value["status"].as_str() {
            Some("closing" | "closed") => (AuditOutcome::Success, None),
            Some("disconnected") => (AuditOutcome::Unknown, Some("TUNNEL_DISCONNECTED".into())),
            Some("failed") => (AuditOutcome::Failed, Some("TUNNEL_FAILED".into())),
            Some("cancelled") => (AuditOutcome::Cancelled, Some("TUNNEL_CANCELLED".into())),
            _ => (AuditOutcome::Success, None),
        },
        "port_forward_read" | "port_forward_list" | "terminal_read" | "terminal_close" => {
            (AuditOutcome::Success, None)
        }
        _ => {
            if let Some(code) = value["exit_code"].as_i64().filter(|code| *code != 0) {
                return (AuditOutcome::NonzeroExit, Some(format!("EXIT_{code}")));
            }
            match value["status"].as_str() {
                Some("failed") => (AuditOutcome::Failed, Some("OPERATION_FAILED".into())),
                Some("disconnected") => (AuditOutcome::Unknown, Some("OUTCOME_UNKNOWN".into())),
                Some("cancelled") => (AuditOutcome::Cancelled, Some("CANCELLED".into())),
                Some("partial") => (AuditOutcome::Partial, None),
                _ => (AuditOutcome::Success, None),
            }
        }
    }
}

fn classify_audit(
    op: &Operation,
    result: &Result<Value>,
    event_kind: AuditEventKind,
) -> (AuditOutcome, Option<String>, Option<String>) {
    let related_id = audit_related_id(op, result);
    let (outcome, reason_code) = match result {
        Err(error) => {
            let code = crate::operation_error::error_code(error);
            let details = error
                .downcast_ref::<crate::operation_error::OperationError>()
                .and_then(|error| error.details.as_ref());
            let outcome = if details.is_some_and(|details| details["outcome_unknown"] == true) {
                AuditOutcome::Unknown
            } else if code == "SSH_DISCONNECTED" || code == "COMMIT_STATUS_UNKNOWN" {
                AuditOutcome::Unknown
            } else if details.is_some_and(|details| details["partial"] == true) {
                AuditOutcome::Partial
            } else {
                match code {
                    "APPROVAL_REQUIRED" | "APPROVAL_TIMEOUT" => AuditOutcome::ActionRequired,
                    "APPROVAL_REJECTED"
                    | "APPROVAL_CANCELLED"
                    | "COMMAND_POLICY_DENIED"
                    | "READ_ONLY_POLICY"
                    | "DELETION_PROTECTED"
                    | "EXEC_DISABLED"
                    | "TERMINAL_POLICY_DENIED" => AuditOutcome::Rejected,
                    _ => AuditOutcome::Failed,
                }
            };
            (outcome, Some(code.to_owned()))
        }
        Ok(value) => match event_kind {
            AuditEventKind::JobFinished => match value["status"].as_str() {
                Some("exited") => match value["exit_code"].as_i64() {
                    Some(0) => (AuditOutcome::Success, None),
                    Some(code) => (AuditOutcome::NonzeroExit, Some(format!("EXIT_{code}"))),
                    None => (AuditOutcome::Unknown, Some("EXIT_UNKNOWN".into())),
                },
                Some("closed") => (AuditOutcome::Cancelled, Some("JOB_CLOSED".into())),
                Some("disconnected") => (AuditOutcome::Unknown, Some("JOB_DISCONNECTED".into())),
                _ => (AuditOutcome::Unknown, Some("JOB_OUTCOME_UNKNOWN".into())),
            },
            AuditEventKind::TransferFinished => classify_transfer(value),
            AuditEventKind::ApprovalDecision => {
                let approved = value["approval"]["approved"] == true
                    || value["approval"]["status"] == "approved";
                if approved {
                    (AuditOutcome::Success, None)
                } else {
                    (AuditOutcome::Rejected, Some("APPROVAL_REJECTED".into()))
                }
            }
            AuditEventKind::ToolCall => classify_tool_call(op, value),
        },
    };
    (outcome, reason_code, related_id)
}

fn audit_summary(
    op: &Operation,
    result: &Result<Value>,
    event_kind: AuditEventKind,
    outcome: AuditOutcome,
) -> String {
    if event_kind == AuditEventKind::JobFinished {
        return match outcome {
            AuditOutcome::Success => format!("Job {}: 正常结束", op.job_id),
            AuditOutcome::NonzeroExit => format!(
                "Job {}: 非零退出 (Exit {})",
                op.job_id,
                result
                    .as_ref()
                    .ok()
                    .and_then(|value| value["exit_code"].as_i64())
                    .unwrap_or_default()
            ),
            AuditOutcome::Cancelled => format!("Job {}: 已关闭", op.job_id),
            AuditOutcome::Unknown => format!("Job {}: 结果未知", op.job_id),
            _ => format!("Job {}: 失败", op.job_id),
        };
    }
    if event_kind == AuditEventKind::ApprovalDecision {
        return if outcome == AuditOutcome::Success {
            "审批已批准".into()
        } else {
            "审批已拒绝，操作未执行".into()
        };
    }
    match result {
        Ok(v) if op.kind == "exec" && v.get("job_id").is_some() => {
            format!("已转入 Job: {}", v["job_id"])
        }
        Ok(v) if op.kind == "job" => match op.job_action.as_str() {
            "read" => match (v["status"].as_str(), v["exit_code"].as_i64()) {
                (Some("exited"), Some(code)) if code != 0 => {
                    format!("Job {}: 已读取 · 任务 Exit {code}", op.job_id)
                }
                (Some("disconnected"), _) => format!("Job {}: 已读取 · 结果未知", op.job_id),
                _ => format!("Job {}: 已读取", op.job_id),
            },
            "close" => format!("Job {}: 已关闭", op.job_id),
            _ => format!("Job {}: {}", op.job_id, v["status"]),
        },
        Ok(v) if op.kind == "transfer" && op.transfer_action != "list" => {
            format!("Transfer {}: {}", op.transfer_id, v["status"])
        }
        Ok(v) if matches!(op.kind.as_str(), "upload_file" | "download_file") => {
            format!("{}: {}", op.transfer_id, v["status"])
        }
        Ok(v) if op.kind == "exec" => match outcome {
            AuditOutcome::Success => "exit: 0".into(),
            AuditOutcome::NonzeroExit => format!("非零退出: {}", v["exit_code"]),
            AuditOutcome::Unknown => "结果未知".into(),
            _ => "完成".into(),
        },
        Ok(_) => "完成".into(),
        Err(e) => match outcome {
            AuditOutcome::ActionRequired => "需要人工审批".into(),
            AuditOutcome::Rejected => "已拒绝，命令未执行".into(),
            AuditOutcome::Unknown => "结果未知".into(),
            AuditOutcome::Partial => format!(
                "部分完成: {}",
                crate::operation_error::error_message(e)
                    .chars()
                    .take(1000)
                    .collect::<String>()
            ),
            _ => crate::operation_error::error_message(e)
                .chars()
                .take(1000)
                .collect(),
        },
    }
}

pub async fn execute(state: Arc<AppState>, op: Operation, source: &'static str) -> Result<Value> {
    execute_with_progress(state, op, source, None).await
}

pub async fn execute_with_progress(
    state: Arc<AppState>,
    mut op: Operation,
    source: &'static str,
    progress: crate::jobs::Progress,
) -> Result<Value> {
    if op.kind == "port_forward_open" {
        op.path = format!("127.0.0.1:{}", op.local_port);
        op.target = format!("{}:{}", op.remote_host, op.remote_port);
    }
    if matches!(op.kind.as_str(), "upload_file" | "download_file") {
        return crate::transfer::start(state, op, source).await;
    }
    if op.kind == "transfer" {
        let start = std::time::Instant::now();
        let result = state.transfers.operate(&state, &op, source).await;
        if source == "mcp" {
            state.log(
                &state.server(&op.server_id)?,
                source,
                &op,
                &result,
                start.elapsed().as_millis() as u64,
            )?;
        }
        return result;
    }
    let start = std::time::Instant::now();
    let server = state.server(&op.server_id)?;
    if op.kind == "exec" {
        return execute_exec(state, server, op, source, progress, start).await;
    }
    tokio::task::spawn_blocking(move || {
        let result = (|| -> Result<Value> {
            let file_lock = if crate::files::mutates(&op.kind) {
                Some(
                    state
                        .file_mutation_locks
                        .lock()
                        .unwrap()
                        .entry(op.server_id.clone())
                        .or_default()
                        .clone(),
                )
            } else {
                None
            };
            let _guard = file_lock.as_ref().map(|lock| lock.lock().unwrap());
            let live = state.server(&op.server_id)?;
            let settings = validate_operation(&state, &live, &op, source)?;
            if op.kind.starts_with("port_forward_") {
                crate::tunnels::operate(&state, &live, &op, source)
            } else if op.kind == "job" {
                state.jobs.operate(&op, &progress)
            } else if op.kind.starts_with("terminal_") {
                crate::terminal::operate(&state, &live, &op, source)
            } else if crate::files::uses_session_pool(&op) {
                let mut settings = settings;
                let prepared = crate::files::prepare_operation(&op, &settings)?;
                let mut attempts = 0;
                loop {
                    let route = state.route(&live.id)?;
                    let mut lease = state
                        .sessions
                        .acquire(&route, &settings, crate::ssh::pool::Purpose::File)
                        .map_err(|error| crate::operation_error::with_stage(error, "connection"))?;
                    let result = crate::files::operate_with_session(
                        &live,
                        &op,
                        &settings,
                        lease.session(),
                        prepared.as_deref(),
                    );
                    let healthy = result
                        .as_ref()
                        .err()
                        .is_none_or(|error| !crate::transfer::engine::session_unhealthy(error));
                    lease.release(healthy);
                    let safe = matches!(
                        op.kind.as_str(),
                        "list_files" | "stat_file" | "read_file" | "preview_file"
                    );
                    if attempts >= 2
                        || !safe
                        || !result
                            .as_ref()
                            .err()
                            .is_some_and(crate::operation_error::retryable)
                    {
                        break result;
                    }
                    attempts += 1;
                    std::thread::sleep(std::time::Duration::from_millis(250 * (1 << attempts)));
                    let current = state.server(&op.server_id)?;
                    anyhow::ensure!(
                        serde_json::to_value(&current)? == serde_json::to_value(&live)?,
                        "Server configuration changed during retry"
                    );
                    settings = validate_operation(&state, &current, &op, source)?;
                }
            } else {
                let route = state.route(&live.id)?;
                crate::files::operate_with_route(&route, &op, &settings)
            }
        })();
        if source == "mcp" {
            state
                .log(
                    &server,
                    source,
                    &op,
                    &result,
                    start.elapsed().as_millis() as u64,
                )
                .context("Operation processed, but audit write failed; check the data directory")?;
        }
        result
    })
    .await?
}

async fn execute_exec(
    state: Arc<AppState>,
    server: Server,
    op: Operation,
    source: &'static str,
    progress: crate::jobs::Progress,
    start: std::time::Instant,
) -> Result<Value> {
    let mut settings = match validate_operation(&state, &server, &op, source) {
        Ok(settings) => settings,
        Err(error) => return exec_failure(&state, &server, &op, source, start, error),
    };
    let assessment = crate::command_policy::assess(&op.command, &settings);
    let mut approval = None;
    match assessment.decision {
        crate::command_policy::Decision::Deny => {
            return exec_failure(
                &state,
                &server,
                &op,
                source,
                start,
                crate::operation_error::error_with_details(
                    "COMMAND_POLICY_DENIED",
                    "Command rejected by the command policy",
                    serde_json::json!({
                        "reason": assessment.reason,
                        "risk": assessment.risk,
                        "matched_rules": assessment.matched_rules,
                        "command_sent": false,
                        "outcome_unknown": false,
                    }),
                ),
            );
        }
        crate::command_policy::Decision::RequireApproval if !settings.approval_mode => {
            return exec_failure(
                &state,
                &server,
                &op,
                source,
                start,
                crate::operation_error::error_with_details(
                    "APPROVAL_DISABLED",
                    "This command is protected and approval mode is disabled",
                    serde_json::json!({
                        "reason": assessment.reason,
                        "risk": assessment.risk,
                        "matched_rules": assessment.matched_rules,
                        "next_action": "Enable approval mode in desktop settings to allow a one-time approval",
                        "command_sent": false,
                        "outcome_unknown": false,
                    }),
                ),
            );
        }
        crate::command_policy::Decision::RequireApproval if source == "mcp" => {
            if !op.approval_request {
                return exec_failure(
                    &state,
                    &server,
                    &op,
                    source,
                    start,
                    crate::operation_error::error_with_details(
                        "APPROVAL_REQUIRED",
                        "This command is protected and requires one-time approval",
                        serde_json::json!({
                            "command": op.command,
                            "reason": assessment.reason,
                            "risk": assessment.risk,
                            "matched_rules": assessment.matched_rules,
                            "uncertain": assessment.uncertain,
                            "next_tool": "exec_approved",
                            "next_action": "Call exec_approved with the same server_id, command and timeout_secs",
                            "command_sent": false,
                            "outcome_unknown": false,
                        }),
                    ),
                );
            }

            let revision_value = match state.route(&server.id) {
                Ok(route) => route.revision_value(),
                Err(error) => return exec_failure(&state, &server, &op, source, start, error),
            };
            let view = match state
                .approvals
                .request(
                    &server,
                    &op,
                    &assessment,
                    source,
                    settings.approval_timeout_secs,
                    revision_value,
                )
                .await
                .map_err(|error| crate::operation_error::with_stage(error, "approval"))
            {
                Ok(view) => view,
                Err(error) => return exec_failure(&state, &server, &op, source, start, error),
            };
            let live = match state.server(&server.id) {
                Ok(live) => live,
                Err(error) => return exec_failure(&state, &server, &op, source, start, error),
            };
            if serde_json::to_value(&live)? != serde_json::to_value(&server)? {
                return exec_failure(
                    &state,
                    &server,
                    &op,
                    source,
                    start,
                    crate::operation_error::error(
                        "SOURCE_CHANGED",
                        "Server configuration changed; approval is invalid",
                    ),
                );
            }
            let current_revision = match state.route(&live.id) {
                Ok(route) => route.revision_value(),
                Err(error) => return exec_failure(&state, &server, &op, source, start, error),
            };
            if view.command != op.command
                || view.server_id != live.id
                || view.revision_value != current_revision
            {
                return exec_failure(
                    &state,
                    &server,
                    &op,
                    source,
                    start,
                    crate::operation_error::error(
                        "SOURCE_CHANGED",
                        "Approval does not match this command; it was not executed",
                    ),
                );
            }
            settings = match validate_operation(&state, &live, &op, source) {
                Ok(settings) => settings,
                Err(error) => return exec_failure(&state, &server, &op, source, start, error),
            };
            let fresh = crate::command_policy::assess(&op.command, &settings);
            if fresh.decision == crate::command_policy::Decision::Deny {
                return exec_failure(
                    &state,
                    &server,
                    &op,
                    source,
                    start,
                    crate::operation_error::error(
                        "COMMAND_POLICY_DENIED",
                        "Command policy changed after approval; the command was not executed",
                    ),
                );
            }
            approval = Some(view);
        }
        crate::command_policy::Decision::RequireApproval
        | crate::command_policy::Decision::Allow => {}
    }
    tokio::task::spawn_blocking(move || {
        let result = crate::execution::execute(
            &state,
            &server,
            &op,
            &settings,
            source,
            &progress,
            approval.as_ref(),
        );
        let handed_off = result
            .as_ref()
            .ok()
            .is_some_and(|value| value.get("job_id").is_some());
        if source == "mcp" && !handed_off {
            state
                .log(
                    &server,
                    source,
                    &op,
                    &result,
                    start.elapsed().as_millis() as u64,
                )
                .context("Operation processed, but audit write failed; check the data directory")?;
        }
        result
    })
    .await?
}

fn exec_failure(
    state: &AppState,
    server: &Server,
    op: &Operation,
    source: &str,
    start: std::time::Instant,
    error: anyhow::Error,
) -> Result<Value> {
    let result: Result<Value> = Err(error);
    if source == "mcp" {
        state
            .log(
                server,
                source,
                op,
                &result,
                start.elapsed().as_millis() as u64,
            )
            .context("Operation processed, but audit write failed; check the data directory")?;
    }
    result
}

fn validate_operation(
    state: &AppState,
    server: &Server,
    op: &Operation,
    source: &str,
) -> Result<RuntimeSettings> {
    if !server.enabled
        && !(source == "desktop"
            && matches!(
                op.kind.as_str(),
                "terminal_close" | "port_forward_close" | "port_forward_read" | "port_forward_list"
            ))
    {
        return Err(crate::operation_error::error(
            "SERVER_DISABLED",
            "Server is disabled",
        ));
    }
    if source == "mcp" {
        let mut required = vec![op.kind.as_str()];
        if op.kind == "edit_file" {
            required.push("read_file");
        }
        crate::files::require_mcp_permissions(server, &required)
            .map_err(|e| crate::operation_error::with_stage(e, "authorization"))?;
    }
    if op.kind.starts_with("port_forward_") {
        crate::tunnels::validate(op)?;
    }
    if source == "mcp" {
        anyhow::ensure!(
            !op.server_id.is_empty() && op.server_id.len() <= 128,
            "INVALID_ARGUMENT: server_id is required"
        );
        if matches!(
            op.kind.as_str(),
            "read_file"
                | "write_file"
                | "edit_file"
                | "list_files"
                | "stat_file"
                | "download"
                | "upload"
                | "remove"
                | "remove_path"
                | "rename"
                | "mkdir"
        ) {
            anyhow::ensure!(!op.path.is_empty(), "INVALID_ARGUMENT: path is required");
        }
        if op.kind == "rename" {
            anyhow::ensure!(
                !op.target.is_empty(),
                "INVALID_ARGUMENT: target is required"
            );
        }
        if op.kind == "exec" {
            anyhow::ensure!(
                !op.command.trim().is_empty() && op.timeout_secs <= 300,
                "INVALID_ARGUMENT: command is required; timeout_secs must be 0-300"
            );
        }
        if matches!(op.kind.as_str(), "terminal_open" | "terminal_resize") {
            anyhow::ensure!(
                (20..=500).contains(&op.cols) && (5..=200).contains(&op.rows),
                "INVALID_ARGUMENT: cols must be 20-500; rows must be 5-200"
            );
        }
        if op.kind.starts_with("terminal_") && op.kind != "terminal_open" {
            anyhow::ensure!(
                !op.session_id.is_empty(),
                "INVALID_ARGUMENT: session_id is required"
            );
        }
        if op.kind == "terminal_read" {
            anyhow::ensure!(
                op.wait_secs <= 30,
                "INVALID_ARGUMENT: wait_secs must be 0-30"
            );
        }
    }
    anyhow::ensure!(
        op.path.len() <= 8192
            && op.target.len() <= 8192
            && op.command.len() <= 16384
            && op.session_id.len() <= 128,
        "Operation arguments exceed size limits"
    );
    if op.kind == "job" {
        anyhow::ensure!(
            matches!(op.job_action.as_str(), "list" | "read" | "close") && op.wait_secs <= 30,
            "INVALID_ARGUMENT: job action must be list/read/close; wait_secs must be 0-30"
        );
        anyhow::ensure!(
            op.job_action == "list" || (!op.job_id.is_empty() && op.job_id.len() <= 128),
            "INVALID_ARGUMENT: job_id is required (max 128 bytes)"
        );
    }
    let settings = state.settings.lock().unwrap().clone();
    crate::files::validate_payload(op, &settings)?;
    crate::security::check(&settings, op, source)
        .map_err(|e| crate::operation_error::with_stage(e, "policy"))?;
    Ok(settings)
}

fn clip_text(text: &str, max_bytes: usize, truncated: &mut bool) -> String {
    let mut end = text.len().min(max_bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    if end < text.len() {
        *truncated = true;
    }
    text[..end].to_string()
}

fn audit_response(op: &Operation, result: &Result<Value>) -> AuditResponse {
    let mut truncated = false;
    let data = match result {
        Err(e) if matches!(op.kind.as_str(), "upload_file" | "download_file") => {
            let spec = op.transfer_request.as_ref();
            json!({"transfer_id":op.transfer_id,"server_id":op.server_id,"direction":if op.kind == "upload_file" {"upload"} else {"download"},"local_path":spec.map(|s| &s.local_path),"remote_path":spec.map(|s| &s.remote_path),"overwrite":spec.map(|s| s.overwrite),"status":"failed","transferred_bytes":0,"error":crate::operation_error::error_response(e, op)})
        }
        Ok(value) if matches!(op.kind.as_str(), "upload_file" | "download_file") => {
            json!({"transfer_id":value["transfer_id"],"direction":value["direction"],"server_id":op.server_id,"local_path":value["local_path"],"remote_path":value["remote_path"],"overwrite":value["overwrite"],"status":value["status"],"total_bytes":value["total_bytes"],"transferred_bytes":value["transferred_bytes"],"created_at":value["created_at"],"finished_at":value["finished_at"],"elapsed_ms":value["elapsed_ms"],"retry_count":value["retry_count"],"resumed_bytes":value["resumed_bytes"],"sha256":value["sha256"],"group_id":value["group_id"],"phase":value["phase"],"error":value["error"]})
        }
        Err(error) => {
            let mut response = crate::operation_error::error_response(error, op);
            response["message"] = json!(clip_text(
                response["message"].as_str().unwrap_or(""),
                16384,
                &mut truncated
            ));
            response
        }
        Ok(value) if op.kind == "terminal_read" => {
            let stdout = clip_text(
                value["stdout"].as_str().unwrap_or(""),
                16384,
                &mut truncated,
            );
            truncated |= value["truncated"].as_bool().unwrap_or(false);
            json!({"stdout":stdout,"cursor":value["cursor"],"alive":value["alive"],"truncated":value["truncated"],"has_more":value["has_more"]})
        }
        Ok(value) if op.kind == "exec" || (op.kind == "job" && op.job_action != "list") => {
            let stdout = clip_text(
                value["stdout"].as_str().unwrap_or(""),
                16384,
                &mut truncated,
            );
            let stderr = clip_text(
                value["stderr"].as_str().unwrap_or(""),
                16384,
                &mut truncated,
            );
            truncated |= value["truncated"].as_bool().unwrap_or(false);
            truncated |= value["stdout_has_more"].as_bool().unwrap_or(false)
                || value["stderr_has_more"].as_bool().unwrap_or(false);
            json!({"stdout": stdout, "stderr": stderr, "exit_code":value["exit_code"],"status":value["status"],"job_id":value["job_id"],"action":op.job_action,"error":value["error"],"next_stdout_cursor":value["next_stdout_cursor"],"next_stderr_cursor":value["next_stderr_cursor"],"stdout_truncated":value["stdout_truncated"],"stderr_truncated":value["stderr_truncated"]})
        }
        Ok(value) if op.kind == "read_file" => {
            json!({"bytes": value["content"].as_str().unwrap_or("").len(), "message":"读取完成，文件正文不写入操作记录"})
        }
        Ok(value) if op.kind == "edit_file" => {
            json!({"path":op.path,"applied_edits":value["applied_edits"],"written_bytes":value["written_bytes"],"diff_truncated":value["diff_truncated"],"message":"编辑完成，正文及 diff 不写入操作记录"})
        }
        Ok(value) if op.kind == "download" => {
            use base64::Engine;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(value["base64"].as_str().unwrap_or(""))
                .map(|b| b.len())
                .unwrap_or(0);
            json!({"bytes":bytes,"message":"下载完成，文件正文不写入操作记录"})
        }
        Ok(value) => value.clone(),
    };
    let encoded = serde_json::to_string(&data).unwrap_or_default();
    let data = if encoded.len() > 65536 {
        json!({"preview": clip_text(&encoded, 65536, &mut truncated)})
    } else {
        data
    };
    AuditResponse {
        data,
        truncated,
        input: Some(crate::audit_input::capture(op)),
    }
}
