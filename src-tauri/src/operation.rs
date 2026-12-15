use crate::{
    model::{Operation, RuntimeSettings, Server},
    state::AppState,
};
use anyhow::Result;
use serde_json::Value;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Default)]
pub(crate) struct Cancel(Option<CancellationToken>);

impl Cancel {
    pub(crate) fn observe(state: &AppState, source: &str) -> Self {
        Self(if source == "mcp" {
            state.cancel.lock().unwrap().clone()
        } else {
            None
        })
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.0.as_ref().is_some_and(|token| token.is_cancelled())
    }
}

pub async fn execute(state: Arc<AppState>, op: Operation, source: &'static str) -> Result<Value> {
    execute_with_progress(state, op, source, None).await
}

pub async fn execute_with_progress(
    state: Arc<AppState>,
    mut op: Operation,
    source: &'static str,
    progress: crate::exec_sessions::Progress,
) -> Result<Value> {
    let cancel = Cancel::observe(&state, source);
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
            let server = state.server(&op.server_id);
            let audit_result = match &server {
                Ok(server) => state.log(
                    server,
                    source,
                    &op,
                    &result,
                    start.elapsed().as_millis() as u64,
                ),
                Err(error) => Err(anyhow::anyhow!(error.to_string())),
            };
            if let Err(error) = audit_result {
                eprintln!("Audit write failed for transfer: {error:#}");
            }
        }
        return result;
    }
    let start = std::time::Instant::now();
    if op.kind == "exec" {
        return execute_exec(state, op, source, progress, start, cancel).await;
    }
    let server = state.server(&op.server_id)?;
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
            if op.kind == "exec_session" {
                let live = state.server(&op.server_id)?;
                validate_operation(&state, &live, &op, source)?;
                return state.exec_sessions.operate(&op, &progress);
            }
            let (live, route) = state.route_and_server(&op.server_id)?;
            let settings = validate_operation(&state, &live, &op, source)?;
            if op.kind.starts_with("port_forward_") {
                crate::tunnels::operate(&state, &live, &route, &settings, &op, source, &cancel)
            } else if op.kind.starts_with("terminal_") {
                let route = (op.kind == "terminal_open").then_some(&route);
                crate::terminal::operate(&state, &live, route, &op, source, &cancel)
            } else if crate::files::uses_session_pool(&op) {
                let prepared = crate::files::prepare_operation(&op, &settings)?;
                let signature = route.signature();
                let connection_identity = crate::ssh::connection_identity(&route);
                if let Some((snapshot_id, offset, limit)) = crate::files::snapshot_continuation(&op)
                {
                    guard_commit(&state, &route, &cancel)?;
                    crate::files::list_snapshot_page(
                        &state.dir_snapshots,
                        snapshot_id,
                        &live.id,
                        &op.path,
                        &signature,
                        offset,
                        limit,
                    )
                } else {
                    let mut attempts = 0u32;
                    loop {
                        let mut lease = match state.sessions.acquire_with_cancel(
                            &route,
                            &settings,
                            crate::ssh::pool::Purpose::File,
                            Some(&|| cancel.is_cancelled()),
                        ) {
                            Ok(lease) => lease,
                            Err(error) => {
                                let error = crate::error::with_stage(error, "connection");
                                if attempts < 2 && crate::error::retryable(&error) {
                                    attempts += 1;
                                    std::thread::sleep(std::time::Duration::from_millis(
                                        250 * (1 << attempts),
                                    ));
                                    continue;
                                }
                                return Err(error);
                            }
                        };
                        if let Err(error) = guard_commit(&state, &route, &cancel) {
                            lease.release(false);
                            return Err(error);
                        }
                        let result = crate::files::operate_with_session(
                            &live,
                            &op,
                            &settings,
                            lease.session(),
                            &connection_identity,
                            prepared.as_deref(),
                            Some((&state.dir_snapshots, &signature)),
                        );
                        let healthy = result
                            .as_ref()
                            .err()
                            .is_none_or(|error| !crate::transfer::engine::session_unhealthy(error));
                        lease.release(healthy);
                        let retry = result.as_ref().err().is_some_and(|error| {
                            crate::error::error_code(error) == "SFTP_INIT_FAILED"
                                || (matches!(
                                    op.kind.as_str(),
                                    "list_files" | "stat_file" | "read_file" | "preview_file"
                                ) && crate::error::retryable(error))
                        });
                        if attempts >= 2 || !retry {
                            if result.is_ok() && crate::files::mutates(&op.kind) {
                                crate::files::invalidate_snapshots(
                                    &state.dir_snapshots,
                                    &live.id,
                                    &op,
                                );
                            }
                            break result;
                        }
                        attempts += 1;
                        std::thread::sleep(std::time::Duration::from_millis(250 * (1 << attempts)));
                    }
                }
            } else {
                guard_commit(&state, &route, &cancel)?;
                crate::files::operate_with_route(&route, &op, &settings)
            }
        })();
        if source == "mcp" {
            if let Err(error) = state.log(
                &server,
                source,
                &op,
                &result,
                start.elapsed().as_millis() as u64,
            ) {
                eprintln!("Audit write failed after operation: {error:#}");
            }
        }
        result
    })
    .await?
}

async fn execute_exec(
    state: Arc<AppState>,
    op: Operation,
    source: &'static str,
    progress: crate::exec_sessions::Progress,
    start: std::time::Instant,
    cancel: Cancel,
) -> Result<Value> {
    let (server, route) = match state.route_and_server(&op.server_id) {
        Ok(pair) => pair,
        Err(error) => {
            let server = state.server(&op.server_id).unwrap_or_default();
            return exec_failure(&state, &server, &op, source, start, error);
        }
    };
    let settings = match validate_operation(&state, &server, &op, source) {
        Ok(settings) => settings,
        Err(error) => return exec_failure(&state, &server, &op, source, start, error),
    };
    let assessment = crate::security::policy::assess(&op.command, &settings);
    let mut approval = None;
    match assessment.decision {
        crate::security::policy::Decision::Deny => {
            return exec_failure(
                &state,
                &server,
                &op,
                source,
                start,
                crate::error::error_with_details(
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
        crate::security::policy::Decision::RequireApproval if !settings.approval_mode => {
            return exec_failure(
                &state,
                &server,
                &op,
                source,
                start,
                crate::error::error_with_details(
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
        crate::security::policy::Decision::RequireApproval if source == "mcp" => {
            if !op.approval_request {
                return exec_failure(
                    &state,
                    &server,
                    &op,
                    source,
                    start,
                    crate::error::error_with_details(
                        "APPROVAL_REQUIRED",
                        "This command is protected and requires one-time approval",
                        serde_json::json!({
                            "command": op.command,
                            "reason": assessment.reason,
                            "risk": assessment.risk,
                            "matched_rules": assessment.matched_rules,
                            "uncertain": assessment.uncertain,
                            "next_tool": "exec_approved",
                            "next_action": "Call exec_approved with the same server_id, command and workdir",
                            "command_sent": false,
                            "outcome_unknown": false,
                        }),
                    ),
                );
            }

            let revision_value = route.revision_value();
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
                .map_err(|error| crate::error::with_stage(error, "approval"))
            {
                Ok(view) => view,
                Err(error) => return exec_failure(&state, &server, &op, source, start, error),
            };
            let live = match state.server(&server.id) {
                Ok(live) => live,
                Err(error) => return exec_failure(&state, &server, &op, source, start, error),
            };
            if serde_json::to_value(live.without_notes())?
                != serde_json::to_value(server.without_notes())?
            {
                return exec_failure(
                    &state,
                    &server,
                    &op,
                    source,
                    start,
                    crate::error::error(
                        "SOURCE_CHANGED",
                        "Server configuration changed; approval is invalid",
                    ),
                );
            }
            if view.command != op.command
                || view.workdir != op.workdir
                || view.server_id != live.id
                || view.revision_value != route.revision_value()
            {
                return exec_failure(
                    &state,
                    &server,
                    &op,
                    source,
                    start,
                    crate::error::error(
                        "SOURCE_CHANGED",
                        "Approval does not match this command; it was not executed",
                    ),
                );
            }
            let live_settings = state.settings.lock().unwrap().clone();
            if let Err(error) = crate::security::check(&live_settings, &op, source)
                .map_err(|error| crate::error::with_stage(error, "policy"))
            {
                return exec_failure(&state, &server, &op, source, start, error);
            }
            let fresh = crate::security::policy::assess(&op.command, &live_settings);
            if fresh.decision == crate::security::policy::Decision::Deny {
                return exec_failure(
                    &state,
                    &server,
                    &op,
                    source,
                    start,
                    crate::error::error(
                        "COMMAND_POLICY_DENIED",
                        "Command policy changed after approval; the command was not executed",
                    ),
                );
            }
            approval = Some(view);
        }
        crate::security::policy::Decision::RequireApproval
        | crate::security::policy::Decision::Allow => {}
    }
    tokio::task::spawn_blocking(move || {
        let result = crate::execution::execute(
            &state,
            &op,
            &settings,
            source,
            &progress,
            approval.as_ref(),
            &route,
            &cancel,
        );
        let handed_off = result
            .as_ref()
            .ok()
            .is_some_and(|value| value.get("session_id").is_some());
        if source == "mcp" && !handed_off {
            if let Err(error) = state.log(
                &server,
                source,
                &op,
                &result,
                start.elapsed().as_millis() as u64,
            ) {
                eprintln!("Audit write failed after execution: {error:#}");
            }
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
        if let Err(audit_error) = state.log(
            server,
            source,
            op,
            &result,
            start.elapsed().as_millis() as u64,
        ) {
            eprintln!("Audit write failed after failed execution: {audit_error:#}");
        }
    }
    result
}

pub(crate) fn validate_operation(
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
        return Err(crate::error::error("SERVER_DISABLED", "Server is disabled"));
    }
    if source == "mcp" {
        let mut required = vec![op.kind.as_str()];
        if op.kind == "edit_file" {
            required.push("read_file");
        }
        crate::files::require_mcp_permissions(server, &required)
            .map_err(|e| crate::error::with_stage(e, "authorization"))?;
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
                !op.command.trim().is_empty(),
                "INVALID_ARGUMENT: command is required"
            );
            anyhow::ensure!(
                op.workdir.len() <= 8192 && !op.workdir.contains('\0'),
                "INVALID_ARGUMENT: workdir must be at most 8192 bytes without NUL"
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
            && op.workdir.len() <= 8192
            && op.session_id.len() <= 128,
        "Operation arguments exceed size limits"
    );
    if op.kind == "exec_session" {
        anyhow::ensure!(
            matches!(op.session_action.as_str(), "list" | "read" | "close") && op.wait_secs <= 30,
            "INVALID_ARGUMENT: exec_session action must be list/read/close; wait_secs must be 0-30"
        );
        anyhow::ensure!(
            op.session_action == "list"
                || (!op.session_id.is_empty() && op.session_id.len() <= 128),
            "INVALID_ARGUMENT: session_id is required (max 128 bytes)"
        );
    }
    let settings = state.settings.lock().unwrap().clone();
    crate::files::validate_payload(op, &settings)?;
    crate::security::check(&settings, op, source)
        .map_err(|e| crate::error::with_stage(e, "policy"))?;
    Ok(settings)
}

pub(crate) fn guard_commit(
    state: &AppState,
    route: &crate::ssh::ConnectionRoute,
    cancel: &Cancel,
) -> Result<()> {
    anyhow::ensure!(
        !cancel.is_cancelled(),
        crate::error::error(
            "OPERATION_CANCELLED",
            "Operation was cancelled before it was committed"
        )
    );
    let live = state.server(&route.target().id)?;
    anyhow::ensure!(
        live.enabled,
        crate::error::error("SERVER_DISABLED", "Server is disabled")
    );
    anyhow::ensure!(
        route.is_current(),
        crate::error::error(
            "SOURCE_CHANGED",
            "Server configuration changed before committing the operation"
        )
    );
    anyhow::ensure!(
        crate::ssh::connection_unchanged(route.target(), &live),
        crate::error::error(
            "SOURCE_CHANGED",
            "SSH connection configuration changed before committing the operation"
        )
    );
    Ok(())
}
