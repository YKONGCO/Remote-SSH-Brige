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
                let mut attempts = 0;
                let mut init_attempts = 0;
                loop {
                    let mut lease = state
                        .sessions
                        .acquire_with_cancel(
                            &route,
                            &settings,
                            crate::ssh::pool::Purpose::File,
                            Some(&|| cancel.is_cancelled()),
                        )
                        .map_err(|error| crate::error::with_stage(error, "connection"))?;
                    if let Err(error) = guard_commit(&state, &route, &cancel) {
                        lease.release(false);
                        return Err(error);
                    }
                    let sftp = match crate::files::open_sftp(lease.session()) {
                        Ok(sftp) => sftp,
                        Err(error) => {
                            lease.release(false);
                            init_attempts += 1;
                            if init_attempts >= 2 || cancel.is_cancelled() {
                                return Err(error);
                            }
                            std::thread::sleep(std::time::Duration::from_millis(250));
                            continue;
                        }
                    };
                    let result = crate::files::operate_with_sftp(
                        &live,
                        &op,
                        &settings,
                        lease.session(),
                        &sftp,
                        prepared.as_deref(),
                    );
                    drop(sftp);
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
                        || !result.as_ref().err().is_some_and(crate::error::retryable)
                    {
                        break result;
                    }
                    attempts += 1;
                    std::thread::sleep(std::time::Duration::from_millis(250 * (1 << attempts)));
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
            let security_digest = crate::security::security_digest(&settings);
            let revision_value = route.revision_value();
            if settings.ai_approval.enabled {
                let review = ai_review_for_command(&server, &op, &assessment, &settings).await;
                let review_view: crate::security::AiReviewView = review.clone().into();
                match review.decision {
                    crate::security::ai_approval::AiDecision::Approve => {
                        let live_settings = state.settings.lock().unwrap().clone();
                        let live = match state.server(&server.id) {
                            Ok(live) => live,
                            Err(error) => {
                                return exec_failure(&state, &server, &op, source, start, error)
                            }
                        };
                        let unchanged = crate::security::security_digest(&live_settings)
                            == security_digest
                            && serde_json::to_value(live.without_notes())?
                                == serde_json::to_value(server.without_notes())?
                            && route.is_current()
                            && route.revision_value() == revision_value;
                        if !unchanged {
                            return exec_failure(
                                &state,
                                &server,
                                &op,
                                source,
                                start,
                                crate::error::error(
                                    "SOURCE_CHANGED",
                                    "Security settings or server configuration changed during AI review; approval is invalid",
                                ),
                            );
                        }
                        match state.approvals.approve_with_ai(
                            &server,
                            &op,
                            &assessment,
                            source,
                            revision_value,
                            review_view.clone(),
                            &security_digest,
                        ) {
                            Ok(view) => {
                                if let Err(error) = state.log_ai_approval(
                                    &server,
                                    &op,
                                    source,
                                    &assessment,
                                    &review_view,
                                    true,
                                    &view.id,
                                ) {
                                    eprintln!("Audit write failed for AI approval: {error:#}");
                                }
                                approval = Some(view);
                            }
                            Err(error) => {
                                return exec_failure(&state, &server, &op, source, start, error)
                            }
                        }
                    }
                    crate::security::ai_approval::AiDecision::Reject => {
                        let request_id = crate::id::generate();
                        if let Err(error) = state.log_ai_approval(
                            &server,
                            &op,
                            source,
                            &assessment,
                            &review_view,
                            false,
                            &request_id,
                        ) {
                            eprintln!("Audit write failed for AI rejection: {error:#}");
                        }
                        return exec_failure(
                            &state,
                            &server,
                            &op,
                            source,
                            start,
                            crate::error::error_with_details(
                                "APPROVAL_REJECTED",
                                format!(
                                    "AI approval rejected this command: {}",
                                    review_view.reason
                                ),
                                serde_json::json!({
                                    "reason": review_view.reason,
                                    "risk": assessment.risk,
                                    "matched_rules": assessment.matched_rules,
                                    "ai_review": review_view,
                                    "command_sent": false,
                                    "outcome_unknown": false,
                                }),
                            ),
                        );
                    }
                }
            }
            if approval.is_none() {
                let view = match state
                    .approvals
                    .request(
                        &server,
                        &op,
                        &assessment,
                        source,
                        settings.approval_timeout_secs,
                        revision_value,
                        None,
                        &security_digest,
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
                    || view.justification != op.justification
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
                if view.security_digest != crate::security::security_digest(&live_settings) {
                    return exec_failure(
                        &state,
                        &server,
                        &op,
                        source,
                        start,
                        crate::error::error(
                            "SOURCE_CHANGED",
                            "Security settings changed; approval is invalid",
                        ),
                    );
                }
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

async fn ai_review_for_command(
    server: &Server,
    op: &Operation,
    assessment: &crate::security::policy::Assessment,
    settings: &RuntimeSettings,
) -> crate::security::ai_approval::AiReview {
    use crate::security::ai_approval::{self, AiReview};
    let started = std::time::Instant::now();
    let elapsed = || started.elapsed().as_millis() as u64;
    if assessment.uncertain || crate::security::policy::requires_manual_approval(assessment) {
        return AiReview::rejected_fallback(
            "存在无法静态确认的风险或系统级破坏性操作，AI 自动审批已拒绝",
            elapsed(),
        );
    }
    if ai_approval::contains_sensitive(&op.command)
        || ai_approval::contains_sensitive(&op.justification)
    {
        return AiReview::rejected_fallback(
            "命令或申请说明可能包含敏感信息，AI 自动审批已拒绝",
            elapsed(),
        );
    }
    let key = match crate::config::read_ai_api_key() {
        Ok(Some(key)) => key,
        Ok(None) => {
            return AiReview::rejected_fallback("尚未配置 API Key，AI 自动审批已拒绝", elapsed())
        }
        Err(error) => {
            return AiReview::rejected_fallback(
                format!("无法读取 API Key，AI 自动审批已拒绝：{error:#}"),
                elapsed(),
            )
        }
    };
    let mut rules = Vec::new();
    for rule in &assessment.matched_rules {
        if !rules.contains(&rule.command) {
            rules.push(rule.command.clone());
        }
    }
    let context = ai_approval::build_context(
        &server.name,
        &server.root,
        &op.command,
        &op.workdir,
        &op.justification,
        rules,
        assessment.uncertain,
    );
    match ai_approval::review(&settings.ai_approval, &key, &context).await {
        Ok(review) => review,
        Err(error) => {
            AiReview::rejected_fallback(format!("AI 审批不可用，已拒绝：{error:#}"), elapsed())
        }
    }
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
            anyhow::ensure!(
                op.justification.chars().count() <= crate::model::APPROVAL_JUSTIFICATION_MAX_CHARS
                    && !op.justification.contains('\0'),
                "INVALID_ARGUMENT: reason must be at most {} characters without NUL",
                crate::model::APPROVAL_JUSTIFICATION_MAX_CHARS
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
