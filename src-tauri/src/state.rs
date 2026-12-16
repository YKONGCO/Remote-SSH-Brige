use crate::{database::Database, model::*, terminal::TerminalHandle};
use anyhow::Result;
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
    pub exec_sessions: crate::exec_sessions::ExecSessionManager,
    pub sessions: crate::ssh::pool::SessionPool,
    pub tunnels: crate::tunnels::TunnelManager,
    pub transfers: crate::transfer::TransferManager,
    pub approvals: crate::security::ApprovalQueue,
    pub audit: Mutex<Vec<Audit>>,
    pub terminals: Mutex<HashMap<String, Arc<TerminalHandle>>>,
    pub file_mutation_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    pub mcp: Mutex<McpStatus>,
    pub mcp_token: Mutex<String>,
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
            exec_sessions: crate::exec_sessions::ExecSessionManager::default(),
            sessions: crate::ssh::pool::SessionPool::default(),
            tunnels: crate::tunnels::TunnelManager::default(),
            transfers: crate::transfer::TransferManager::default(),
            approvals: crate::security::ApprovalQueue::default(),
            audit: Mutex::new(audit),
            terminals: Mutex::new(HashMap::new()),
            file_mutation_locks: Mutex::new(HashMap::new()),
            mcp: Mutex::new(McpStatus::default()),
            mcp_token: Mutex::new(String::new()),
            mcp_active: AtomicUsize::new(0),
            mcp_sessions: crate::mcp::McpSessionRegistry::default(),
            cancel: Mutex::new(None),
            service_lock: tokio::sync::Mutex::new(()),
            update: Mutex::new(UpdaterPhase::Idle),
        });
        state.transfers.restore(&state)?;
        let weak = Arc::downgrade(&state);
        std::thread::Builder::new()
            .name("session-cleanup".into())
            .spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_secs(30));
                let Some(state) = weak.upgrade() else { break };
                state.exec_sessions.prune_expired();
                state.sessions.prune();
                state.transfers.prune();
                crate::terminal::prune(&state.terminals);
            })?;
        Ok(state)
    }
    pub fn server(&self, id: &str) -> Result<Server> {
        crate::config::server(self, id)
    }

    pub fn route(&self, server_id: &str) -> Result<crate::ssh::ConnectionRoute> {
        crate::config::route(self, server_id)
    }

    pub fn route_and_server(
        &self,
        server_id: &str,
    ) -> Result<(crate::model::Server, crate::ssh::ConnectionRoute)> {
        crate::config::route_and_server(self, server_id)
    }

    pub fn route_impact(&self, server_id: &str) -> serde_json::Value {
        crate::config::route_impact(self, server_id)
    }

    pub(crate) fn disconnect_server(&self, server_id: &str) {
        self.sessions.remove(server_id);
        self.tunnels.stop_server(server_id);
        self.exec_sessions.close_server(server_id);
        self.transfers.pause_server(server_id);
        crate::terminal::close_server(&self.terminals, server_id);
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
        if crate::security::security_digest(&previous)
            != crate::security::security_digest(&settings)
        {
            self.approvals.cancel_all();
        }
        if previous.approval_mode != settings.approval_mode {
            self.mcp_sessions.notify_tools_changed();
        }
        if previous.mcp_tool_mode != settings.mcp_tool_mode {
            self.mcp_sessions.notify_tools_changed();
        }
        Ok(settings)
    }

    pub fn save_ai_approval(
        &self,
        mut ai_approval: crate::model::AiApprovalSettings,
        api_key: Option<String>,
    ) -> Result<RuntimeSettings> {
        ai_approval.base_url = ai_approval.base_url.trim().to_string();
        ai_approval.model = ai_approval.model.trim().to_string();
        ai_approval.validate()?;
        let new_key = api_key
            .map(|key| key.trim().to_string())
            .filter(|key| !key.is_empty());
        let previous_key = crate::config::read_ai_api_key()?;
        anyhow::ensure!(
            !ai_approval.enabled || new_key.is_some() || previous_key.is_some(),
            "AI 审批已启用，请先填写 API Key"
        );
        if let Some(key) = &new_key {
            crate::config::write_ai_api_key(key)?;
        }
        let next = {
            let mut settings = self.settings.lock().unwrap().clone();
            settings.ai_approval = ai_approval;
            settings
        };
        match self.save_settings(next) {
            Ok(saved) => Ok(saved),
            Err(error) => {
                if new_key.is_some() {
                    if let Err(restore) =
                        crate::config::restore_ai_api_key_value(previous_key.as_deref())
                    {
                        anyhow::bail!("{error:#}；恢复 API Key 失败：{restore}");
                    }
                }
                Err(error)
            }
        }
    }

    pub fn log_ai_approval(
        &self,
        server: &Server,
        op: &Operation,
        source: &str,
        assessment: &crate::security::policy::Assessment,
        review: &crate::security::AiReviewView,
        approved: bool,
        request_id: &str,
    ) -> Result<()> {
        let server_sha256 = {
            use sha2::{Digest, Sha256};
            format!(
                "{:x}",
                Sha256::digest(serde_json::to_vec(&server.without_notes())?)
            )
        };
        let command_sha256 = {
            use sha2::{Digest, Sha256};
            format!("{:x}", Sha256::digest(op.command.as_bytes()))
        };
        let now = chrono::Utc::now().to_rfc3339();
        let payload = json!({"approval": {
            "request_id": request_id,
            "status": if approved { "approved" } else { "rejected" },
            "approved": approved,
            "kind": "exec",
            "request_source": source,
            "decision_by": "ai",
            "ai_model": review.model,
            "ai_decision": review.decision,
            "ai_reason": review.reason,
            "ai_elapsed_ms": review.elapsed_ms,
            "ai_fallback": review.fallback,
            "server_name": server.name,
            "host": format!("{}:{}", server.host, server.port),
            "username": server.username,
            "command": op.command,
            "justification": op.justification,
            "reason": assessment.reason,
            "risk": assessment.risk,
            "matched_rules": assessment.matched_rules,
            "workdir": op.workdir,
            "requested_at": now,
            "decided_at": now,
            "expires_at": null,
            "command_bytes": op.command.len(),
            "command_sha256": command_sha256,
            "server_sha256": server_sha256,
        }});
        let audit_op = Operation {
            kind: if approved {
                "security_approve".into()
            } else {
                "security_reject".into()
            },
            server_id: server.id.clone(),
            command: op.command.clone(),
            ..Default::default()
        };
        self.log_event(
            server,
            source,
            &audit_op,
            &Ok(payload),
            review.elapsed_ms,
            AuditEventKind::ApprovalDecision,
        )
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
                "command":view.command,"justification":view.justification,"reason":view.reason,"risk":view.risk,
                "matched_rules":view.matched_rules,
                "requested_at":view.created_at,"decided_at":chrono::Utc::now().to_rfc3339(),"expires_at":view.expires_at,
                "workdir":view.workdir,
                "command_bytes":view.command_bytes,"command_sha256":view.command_sha256,
                "server_sha256":view.server_sha256,
                "ai_model":view.ai_review.as_ref().map(|r| r.model.clone()).unwrap_or_default(),
                "ai_decision":view.ai_review.as_ref().map(|r| r.decision.clone()),
                "ai_reason":view.ai_review.as_ref().map(|r| r.reason.clone()),
                "ai_elapsed_ms":view.ai_review.as_ref().map(|r| r.elapsed_ms),
            }})), 0, AuditEventKind::ApprovalDecision)
        }).map(|_| ())
    }
    pub fn save_server(&self, server: Server, secret: Option<String>) -> Result<Server> {
        crate::config::save(self, server, secret)
    }

    pub fn save_server_with_login_path(
        &self,
        server: Server,
        secret: Option<String>,
        login_path_update: Option<LoginPathUpdate>,
    ) -> Result<Server> {
        crate::config::save_with_login_path(self, server, secret, login_path_update, None)
    }

    pub fn save_server_with_notes(
        &self,
        server: Server,
        secret: Option<String>,
        login_path_update: Option<LoginPathUpdate>,
        notes_update: Option<String>,
    ) -> Result<Server> {
        crate::config::save_with_login_path(self, server, secret, login_path_update, notes_update)
    }

    pub fn update_server_notes(&self, id: &str, notes: String) -> Result<Server> {
        crate::config::update_notes(self, id, notes)
    }

    pub fn mcp_update_server_notes(&self, id: &str, notes: String) -> Result<Server> {
        crate::config::update_notes_for_mcp(self, id, notes)
    }

    pub fn sync_login_path(&self, id: &str) -> Result<Server> {
        crate::config::sync_login_path(self, id)
    }

    pub fn store_login_path(&self, expected: &Server, path: String) -> Result<Server> {
        crate::config::store_login_path(self, expected, path)
    }

    pub fn remove_server(&self, id: &str) -> Result<()> {
        crate::config::remove(self, id)
    }

    pub fn log(
        &self,
        server: &Server,
        source: &str,
        op: &Operation,
        result: &Result<Value>,
        elapsed: u64,
    ) -> Result<()> {
        crate::audit::log(self, server, source, op, result, elapsed)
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
        crate::audit::log_event(self, server, source, op, result, elapsed, event_kind)
    }
}

fn update_status(state: &AppState) -> UpdateStatus {
    UpdateStatus {
        phase: *state.update.lock().unwrap(),
        mcp_running: state.mcp.lock().unwrap().running,
        mcp_active_requests: state.mcp_active.load(Ordering::SeqCst),
    }
}

pub use crate::operation::{execute, execute_with_progress};
