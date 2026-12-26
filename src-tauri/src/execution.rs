use crate::{
    error::error_with_details,
    exec_sessions::{CloseState, ExecSession, Progress},
    model::{Operation, RuntimeSettings, Server},
    security::ApprovalView,
    ssh::{connect_route, ConnectionRoute},
    state::AppState,
};
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::{
    io::Read,
    panic::AssertUnwindSafe,
    sync::{mpsc, Arc, Weak},
    time::{Duration, Instant},
};

pub fn command_with_login_path(server: &Server, command: &str) -> String {
    match &server.login_path {
        Some(path) => format!("export PATH='{}'\n{command}", path.replace('\'', "'\\''")),
        None => command.to_owned(),
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

pub fn remote_command(server: &Server, command: &str, workdir: &str) -> String {
    let inner = command_with_login_path(server, command);
    if workdir.is_empty() {
        inner
    } else {
        format!("cd {} && {{\n{}\n}}", shell_quote(workdir), inner)
    }
}

enum Outcome {
    Exited(i32),
    Signaled(String),
    Closed,
    Unknown(String),
}

struct ExecWorker {
    session: Arc<ExecSession>,
    channel: Option<ssh2::Channel>,
    lease: Option<crate::ssh::pool::SessionLease>,
    healthy: bool,
    eof_failure: Option<String>,
    state: Weak<AppState>,
    server: Server,
    op: Operation,
    source: &'static str,
}

impl ExecWorker {
    fn run(mut self) {
        let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| self.work()))
            .unwrap_or_else(|_| Outcome::Unknown("SSH worker stopped unexpectedly".into()));
        match outcome {
            Outcome::Exited(code) => self.settle("exited", Some(code), None, None, true),
            Outcome::Signaled(signal) => self.settle("exited", None, None, Some(signal), true),
            Outcome::Closed => {
                let eof_failure = self.eof_failure.take();
                self.settle("closed", None, eof_failure, None, false)
            }
            Outcome::Unknown(reason) => {
                let error = match self.eof_failure.take() {
                    Some(eof_failure) => {
                        format!("{reason}\nstdin could not be closed: {eof_failure}")
                    }
                    None => reason,
                };
                self.settle("disconnected", None, Some(error), None, false)
            }
        }
    }

    fn work(&mut self) -> Outcome {
        self.send_eof();
        let mut bytes = [0; 8192];
        loop {
            let closing = self.session.data.lock().unwrap().close;
            match self.pump(&mut bytes) {
                Ok(false) => {}
                Ok(true) => {
                    let Some(channel) = self.channel.as_mut() else {
                        return Outcome::Unknown("SSH channel is gone".into());
                    };
                    match channel.wait_close() {
                        Ok(()) => {
                            if let Ok(signal) = channel.exit_signal() {
                                if let Some(signal) = signal.exit_signal {
                                    return Outcome::Signaled(format!(
                                        "SIG{}",
                                        signal.to_uppercase()
                                    ));
                                }
                            }
                            return match channel.exit_status() {
                                Ok(code) => Outcome::Exited(code),
                                Err(error) => Outcome::Unknown(error.to_string()),
                            };
                        }
                        Err(error) if error.code() == ssh2::ErrorCode::Session(-37) => {}
                        Err(error) => return Outcome::Unknown(error.to_string()),
                    }
                }
                Err(error) => return Outcome::Unknown(error.to_string()),
            }
            if closing {
                let _ = self.pump(&mut bytes);
                if let Some(channel) = self.channel.as_mut() {
                    let _ = channel.close();
                }
                if let Some(lease) = self.lease.as_mut() {
                    let _ = lease
                        .session()
                        .disconnect(None, "Execution session closed", None);
                }
                return Outcome::Closed;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn pump(&mut self, bytes: &mut [u8]) -> std::io::Result<bool> {
        let Some(channel) = self.channel.as_mut() else {
            return Ok(true);
        };
        let mut stream = channel.stream(0);
        for _ in 0..16 {
            match stream.read(bytes) {
                Ok(0) => break,
                Ok(n) => {
                    self.session.data.lock().unwrap().output.append(&bytes[..n]);
                    self.session.changed.notify_all();
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error),
            }
        }
        Ok(channel.eof())
    }

    fn send_eof(&mut self) {
        let mut bytes = [0; 8192];
        for _ in 0..50 {
            let Some(channel) = self.channel.as_mut() else {
                return;
            };
            match channel.send_eof() {
                Ok(()) => return,
                Err(error) if error.code() == ssh2::ErrorCode::Session(-27) => return,
                Err(error) if error.code() == ssh2::ErrorCode::Session(-37) => {
                    let _ = self.pump(&mut bytes);
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(error) => {
                    let reason = error.to_string();
                    eprintln!("Failed to close remote stdin after submitting a command: {reason}");
                    self.eof_failure = Some(reason);
                    return;
                }
            }
        }
        self.eof_failure =
            Some("remote stdin could not be closed; the command may be waiting for input".into());
    }

    fn settle(
        &mut self,
        status: &'static str,
        code: Option<i32>,
        error: Option<String>,
        signal: Option<String>,
        healthy: bool,
    ) {
        self.healthy = healthy;
        self.channel.take();
        self.session.finish(status, code, signal, error);
        if let Some(lease) = self.lease.take() {
            lease.release(self.healthy);
        }
        let mut data = self.session.data.lock().unwrap();
        while !data.decided {
            data = self.session.changed.wait(data).unwrap();
        }
        let published = !data.hidden;
        drop(data);
        if published || !matches!(status, "exited" | "closed") {
            audit_final(
                self.state.clone(),
                &self.server,
                &self.op,
                self.source,
                &self.session,
            );
        }
    }
}

impl Drop for ExecWorker {
    fn drop(&mut self) {
        self.channel.take();
        if let Some(lease) = self.lease.take() {
            lease.release(self.healthy);
        }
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

pub(crate) struct CapturedCommand {
    pub exit_code: i32,
    pub output: Vec<u8>,
}

const MAX_CAPTURE_BYTES: usize = 1024 * 1024;

pub(crate) fn capture_command(
    state: &Arc<AppState>,
    settings: &RuntimeSettings,
    route: &ConnectionRoute,
    command: &str,
    cancel: &crate::operation::Cancel,
) -> Result<CapturedCommand> {
    let (lease, mut channel) = acquire_channel(state, settings, route, cancel)?;
    let result = (|| -> Result<CapturedCommand> {
        channel.handle_extended_data(ssh2::ExtendedData::Merge)?;
        channel.exec(command)?;
        let mut output = Vec::new();
        Read::by_ref(&mut channel)
            .take(MAX_CAPTURE_BYTES as u64 + 1)
            .read_to_end(&mut output)?;
        anyhow::ensure!(
            output.len() <= MAX_CAPTURE_BYTES,
            "Remote command output exceeds capture limit"
        );
        channel.wait_close()?;
        let exit_code = channel.exit_status()?;
        Ok(CapturedCommand { exit_code, output })
    })();
    let healthy = result
        .as_ref()
        .err()
        .is_none_or(|error| !crate::transfer::engine::session_unhealthy(error));
    drop(channel);
    lease.release(healthy);
    result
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

fn acquire_channel(
    state: &Arc<AppState>,
    settings: &RuntimeSettings,
    route: &ConnectionRoute,
    cancel: &crate::operation::Cancel,
) -> Result<(crate::ssh::pool::SessionLease, ssh2::Channel)> {
    let cancelled = || cancel.is_cancelled();
    let mut attempts = 0;
    loop {
        let mut lease = state.sessions.acquire_with_cancel(
            route,
            settings,
            crate::ssh::pool::Purpose::Command,
            Some(&cancelled),
        )?;
        match lease.session().channel_session() {
            Ok(channel) => return Ok((lease, channel)),
            Err(error) => {
                let reason = error.to_string();
                lease.release(false);
                attempts += 1;
                if attempts >= 2 {
                    return Err(error_with_details(
                        "SSH_CHANNEL_FAILED",
                        "Cannot open an SSH channel; the command was not sent",
                        json!({"command_sent":false,"outcome_unknown":false,"attempts":attempts,"reason":reason}),
                    ));
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn execute(
    state: &Arc<AppState>,
    op: &Operation,
    settings: &RuntimeSettings,
    source: &'static str,
    progress: &Progress,
    approval: Option<&ApprovalView>,
    route: &ConnectionRoute,
    cancel: &crate::operation::Cancel,
) -> Result<Value> {
    anyhow::ensure!(!op.command.trim().is_empty(), "command must not be empty");
    let server = route.target();
    let session = state.exec_sessions.create(
        &server.id,
        server.name.clone(),
        op.command.clone(),
        op.workdir.clone(),
        source,
    )?;

    struct Foreground(Arc<ExecSession>, Arc<AppState>);
    impl Drop for Foreground {
        fn drop(&mut self) {
            let mut data = self.0.data.lock().unwrap();
            data.decided = true;
            let published = !data.hidden;
            let unsettled = data.submitted && !matches!(data.status, "exited" | "closed");
            if !published {
                data.close = true;
                if unsettled {
                    data.hidden = false;
                }
            }
            self.0.changed.notify_all();
            drop(data);
            if !published && !unsettled {
                self.1.exec_sessions.remove(&self.0.id);
            }
        }
    }
    let _foreground = Foreground(session.clone(), state.clone());

    let retain = settings.retain_exec_session && server.permits_mcp("exec_session");

    let (mut lease, mut channel) = acquire_channel(state, settings, route, cancel)?;
    if let Err(error) = channel.handle_extended_data(ssh2::ExtendedData::Merge) {
        let reason = error.to_string();
        session.finish("closed", None, None, Some(reason.clone()));
        return Err(error_with_details(
            "SSH_CHANNEL_FAILED",
            "Cannot merge stdout and stderr on this channel; the command was not sent",
            json!({"session_id":session.id,"command_sent":false,"outcome_unknown":false,"reason":reason}),
        ));
    }
    let (worker_tx, worker_rx) = mpsc::sync_channel::<ExecWorker>(1);
    std::thread::Builder::new()
        .name("ssh-exec".into())
        .spawn(move || {
            if let Ok(worker) = worker_rx.recv() {
                worker.run();
            }
        })
        .map_err(|error| {
            error_with_details(
                "SSH_WORKER_FAILED",
                "Cannot start SSH worker; the command was not sent",
                json!({"command_sent":false,"outcome_unknown":false,"reason":error.to_string()}),
            )
        })?;
    crate::operation::guard_commit(state, route, cancel)?;
    if source == "mcp" {
        let live = state
            .server(&server.id)
            .map_err(|error| crate::error::with_stage(error, "authorization"))?;
        crate::files::require_mcp_permissions(&live, &["exec"])
            .map_err(|error| crate::error::with_stage(error, "authorization"))?;
    }
    let live_settings = state.settings.lock().unwrap().clone();
    crate::security::check(&live_settings, op, source)
        .map_err(|error| crate::error::with_stage(error, "policy"))?;
    if let Some(approval) = approval {
        if approval.command != op.command
            || approval.workdir != op.workdir
            || approval.justification != op.justification
            || approval.server_id != server.id
            || approval.revision_value != route.revision_value()
        {
            return Err(error_with_details(
                "SOURCE_CHANGED",
                "Approval does not match this command; it was not executed",
                json!({"command_sent":false,"outcome_unknown":false}),
            ));
        }
        if approval.security_digest != crate::security::security_digest(&live_settings) {
            return Err(error_with_details(
                "SOURCE_CHANGED",
                "Security settings changed after approval; the command was not executed",
                json!({"command_sent":false,"outcome_unknown":false}),
            ));
        }
        if approval.decided_by == "ai" && !live_settings.ai_approval.enabled {
            return Err(error_with_details(
                "SOURCE_CHANGED",
                "AI approval was disabled after approval; the command was not executed",
                json!({"command_sent":false,"outcome_unknown":false}),
            ));
        }
    }
    let assessment = crate::security::policy::assess(&op.command, &live_settings);
    match assessment.decision {
        crate::security::policy::Decision::Allow => {}
        crate::security::policy::Decision::Deny => {
            return Err(error_with_details(
                "COMMAND_POLICY_DENIED",
                "Command policy changed before it was committed; the command was not sent",
                json!({
                    "command_sent":false,
                    "outcome_unknown":false,
                    "reason":assessment.reason,
                    "risk":assessment.risk,
                    "matched_rules":assessment.matched_rules,
                }),
            ));
        }
        crate::security::policy::Decision::RequireApproval if approval.is_none() => {
            if live_settings.approval_mode {
                return Err(error_with_details(
                    "APPROVAL_REQUIRED",
                    "Command policy changed before it was committed; this command now requires one-time approval",
                    json!({
                        "command":op.command,
                        "reason":assessment.reason,
                        "risk":assessment.risk,
                        "matched_rules":assessment.matched_rules,
                        "uncertain":assessment.uncertain,
                        "next_tool":"exec_approved",
                        "next_action":"Call exec_approved with the same server_id, command and workdir",
                        "command_sent":false,
                        "outcome_unknown":false,
                    }),
                ));
            }
            return Err(error_with_details(
                "APPROVAL_DISABLED",
                "Command policy changed before it was committed and approval mode is disabled",
                json!({
                    "reason":assessment.reason,
                    "risk":assessment.risk,
                    "matched_rules":assessment.matched_rules,
                    "next_action":"Enable approval mode in desktop settings to allow a one-time approval",
                    "command_sent":false,
                    "outcome_unknown":false,
                }),
            ));
        }
        crate::security::policy::Decision::RequireApproval => {}
    }
    let reused = lease.reused();

    {
        let mut data = session.data.lock().unwrap();
        anyhow::ensure!(
            !data.close,
            error_with_details(
                "OPERATION_CANCELLED",
                "Command was cancelled before it was sent",
                json!({"command_sent":false,"outcome_unknown":false}),
            )
        );
        data.submitted = true;
    }
    if let Err(error) = channel.exec(&remote_command(server, &op.command, &op.workdir)) {
        let reason = error.to_string();
        session.finish("disconnected", None, None, Some(reason.clone()));
        return Err(error_with_details(
            "SSH_SUBMIT_FAILED",
            "Command submission failed; it was not retried and the remote outcome is unknown",
            json!({"session_id":session.id,"outcome_unknown":true,"reason":reason}),
        ));
    }
    lease.session().set_blocking(false);
    let mut connection = json!({
        "reused": reused,
        "command_sent": true,
        "session": if reused { "reused" } else { "created" },
    });
    if let Some(approval) = approval {
        connection["approval_id"] = json!(approval.id);
    }
    session.set_connection(connection);
    let worker = ExecWorker {
        session: session.clone(),
        channel: Some(channel),
        lease: Some(lease),
        healthy: false,
        eof_failure: None,
        state: Arc::downgrade(state),
        server: server.clone(),
        op: op.clone(),
        source,
    };
    worker_tx.send(worker).map_err(|_| {
        session.finish(
            "disconnected",
            None,
            None,
            Some("SSH worker disconnected".into()),
        );
        error_with_details(
            "SSH_WORKER_FAILED",
            "Command was sent but the SSH worker disconnected",
            json!({"session_id":session.id,"command_sent":true,"outcome_unknown":true}),
        )
    })?;
    let timeout = Duration::from_secs(settings.command_wait_secs);
    let deadline = Instant::now() + timeout;
    let mut cursor = 0;
    let mut last_progress = Instant::now() - Duration::from_millis(100);
    loop {
        if last_progress.elapsed() >= Duration::from_millis(100) {
            cursor = crate::exec_sessions::send_progress(progress, &session, cursor);
            last_progress = Instant::now();
        }
        let data = session.data.lock().unwrap();
        if data.status != "running" {
            let status = data.status;
            drop(data);
            if status == "closed" {
                return close_foreground(
                    &session,
                    "OPERATION_CANCELLED",
                    "Execution session was closed before the command finished",
                );
            }
            let mut value = session.final_view(crate::exec_sessions::READ_BUDGET)?;
            value["command_sent"] = json!(true);
            value["outcome_unknown"] = json!(status != "exited");
            if status == "exited" {
                value.as_object_mut().unwrap().remove("session_id");
                return Ok(value);
            }
            return Err(error_with_details(
                "SSH_DISCONNECTED",
                "SSH disconnected; final exit status is unknown",
                value,
            ));
        }
        let closing = data.close;
        let expired = Instant::now() >= deadline;
        if !closing && !expired {
            let _guard = session
                .changed
                .wait_timeout(data, Duration::from_millis(100))
                .unwrap();
            continue;
        }
        drop(data);
        if closing {
            return close_foreground(
                &session,
                "OPERATION_CANCELLED",
                "Execution session was closed before the command finished",
            );
        }
        let failure = if cancel.is_cancelled() {
            Some((
                "OPERATION_CANCELLED",
                "Execution was cancelled before the session was handed off",
            ))
        } else if !retain {
            Some(if settings.retain_exec_session {
                (
                    "SESSION_PERMISSION_DENIED",
                    "Initial wait expired; this server does not permit exec_session, so the session cannot be retained",
                )
            } else {
                (
                    "EXEC_TIMEOUT",
                    "Initial wait expired; session retention is disabled",
                )
            })
        } else if !route.is_current() {
            Some((
                "SOURCE_CHANGED",
                "Server configuration changed before session handoff",
            ))
        } else {
            None
        };
        if let Some((code, reason)) = failure {
            return close_foreground(&session, code, reason);
        }
        state.exec_sessions.publish(&session);

        let mut value = session.snapshot(0, crate::exec_sessions::READ_BUDGET)?;
        value["command_sent"] = json!(true);
        value["outcome_unknown"] = json!(matches!(
            value["status"].as_str(),
            Some("closed" | "disconnected")
        ));
        if let Err(error) = state.log(
            server,
            source,
            op,
            &Ok(value.clone()),
            timeout.as_millis() as u64,
        ) {
            eprintln!(
                "Execution session handoff audit failed for {}: {error:#}",
                session.id
            );
        }
        session.changed.notify_all();
        return Ok(value);
    }
}

fn close_foreground(
    session: &ExecSession,
    code: &'static str,
    reason: &'static str,
) -> Result<Value> {
    let state = session.close();
    let mut value = session.final_view(crate::exec_sessions::READ_BUDGET)?;
    value["command_sent"] = json!(true);
    value["outcome_unknown"] = json!(state != CloseState::Exited);
    match state {
        CloseState::Exited => {
            value.as_object_mut().unwrap().remove("session_id");
            Ok(value)
        }
        CloseState::Closed => {
            value.as_object_mut().unwrap().remove("session_id");
            value["channel_closed"] = json!(true);
            Err(error_with_details(code, reason, value))
        }
        CloseState::Pending | CloseState::Disconnected => {
            session.data.lock().unwrap().hidden = false;
            Err(error_with_details(code, reason, value))
        }
    }
}

fn audit_final(
    state: Weak<AppState>,
    server: &Server,
    op: &Operation,
    source: &str,
    session: &ExecSession,
) {
    if let Some(state) = state.upgrade() {
        let mut op = op.clone();
        op.kind = "exec_session".into();
        op.session_action = "finish".into();
        op.session_id = session.id.clone();
        let result = session.final_view(16384);
        if let Err(error) = state.log_event(
            server,
            source,
            &op,
            &result,
            session.started.elapsed().as_millis() as u64,
            crate::model::AuditEventKind::ExecSessionFinished,
        ) {
            eprintln!("Execution session final audit failed: {error:#}");
        }
    }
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

    #[test]
    fn a_workdir_is_guarded_and_shell_quoted() {
        let server = Server::default();
        assert_eq!(
            remote_command(&server, "cargo build", "/srv/project"),
            "cd '/srv/project' && {\ncargo build\n}"
        );
        assert_eq!(
            remote_command(&server, "ls", "/srv/my app$(touch pwned)'x"),
            "cd '/srv/my app$(touch pwned)'\\''x' && {\nls\n}"
        );
        let server = Server {
            login_path: Some("/tools".into()),
            ..Default::default()
        };
        assert_eq!(
            remote_command(&server, "cargo build", ""),
            "export PATH='/tools'\ncargo build"
        );
        assert_eq!(
            remote_command(&server, "cargo build", "/srv/app"),
            "cd '/srv/app' && {\nexport PATH='/tools'\ncargo build\n}"
        );
        assert_eq!(
            remote_command(&server, "echo a\necho b", "/srv/app"),
            "cd '/srv/app' && {\nexport PATH='/tools'\necho a\necho b\n}"
        );
    }
}
