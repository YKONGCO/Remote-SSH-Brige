use crate::{
    error::error_with_details,
    jobs::{CloseState, Job, Progress},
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

enum Outcome {
    Exited(i32),
    Closed,
    Unknown(String),
}

struct JobWorker {
    job: Arc<Job>,
    channel: Option<ssh2::Channel>,
    lease: Option<crate::ssh::pool::SessionLease>,
    healthy: bool,
    state: Weak<AppState>,
    server: Server,
    op: Operation,
    source: &'static str,
}

impl JobWorker {
    fn run(mut self) {
        let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| self.work()))
            .unwrap_or_else(|_| Outcome::Unknown("SSH worker stopped unexpectedly".into()));
        match outcome {
            Outcome::Exited(code) => self.settle("exited", Some(code), None, true),
            Outcome::Closed => self.settle("closed", None, None, false),
            Outcome::Unknown(reason) => self.settle("disconnected", None, Some(reason), false),
        }
    }

    fn work(&mut self) -> Outcome {
        let mut bytes = [0; 8192];
        loop {
            let closing = self.job.data.lock().unwrap().close;
            match self.pump(&mut bytes) {
                Ok(false) => {}
                Ok(true) => {
                    let Some(channel) = self.channel.as_mut() else {
                        return Outcome::Unknown("SSH channel is gone".into());
                    };
                    match channel.wait_close() {
                        Ok(()) => {
                            match channel.exit_signal() {
                                Ok(signal) if signal.exit_signal.is_some() => {
                                    return Outcome::Unknown(
                                        "SSH command ended by signal; exit code unknown".into(),
                                    )
                                }
                                Ok(_) => {}
                                Err(error) => return Outcome::Unknown(error.to_string()),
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
        for stream_id in [0, 1] {
            let mut stream = channel.stream(stream_id);
            for _ in 0..16 {
                match stream.read(bytes) {
                    Ok(0) => break,
                    Ok(n) => {
                        let mut data = self.job.data.lock().unwrap();
                        if stream_id == 0 {
                            data.stdout.append(&bytes[..n]);
                        } else {
                            data.stderr.append(&bytes[..n]);
                        }
                        drop(data);
                        self.job.changed.notify_all();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(channel.eof())
    }

    fn settle(
        &mut self,
        status: &'static str,
        code: Option<i32>,
        error: Option<String>,
        healthy: bool,
    ) {
        self.healthy = healthy;
        self.channel.take();
        self.job.finish(status, code, error);
        let mut data = self.job.data.lock().unwrap();
        while !data.decided {
            data = self.job.changed.wait(data).unwrap();
        }
        let published = !data.hidden;
        drop(data);
        if published || !matches!(status, "exited" | "closed") {
            audit_final(
                self.state.clone(),
                &self.server,
                &self.op,
                self.source,
                &self.job,
            );
        }
    }
}

impl Drop for JobWorker {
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
    let mut execution = Job::new(&server.id);
    execution.server_name = server.name.clone();
    execution.command = op.command.clone();
    execution.source = source.into();
    let job = Arc::new(execution);

    job.data.lock().unwrap().hidden = true;
    state.jobs.register(&job);

    struct Foreground(Arc<Job>, Arc<AppState>);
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
                self.1.jobs.remove(&self.0.id);
            }
        }
    }
    let _foreground = Foreground(job.clone(), state.clone());

    let (mut lease, mut channel) = acquire_channel(state, settings, route, cancel)?;
    let (worker_tx, worker_rx) = mpsc::sync_channel::<JobWorker>(1);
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
    let reused = lease.reused();
    let handoff = lease.handle();

    {
        let mut data = job.data.lock().unwrap();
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
    if let Err(error) = channel.exec(&command_with_login_path(server, &op.command)) {
        let reason = error.to_string();
        job.finish("disconnected", None, Some(reason.clone()));
        return Err(error_with_details(
            "SSH_SUBMIT_FAILED",
            "Command submission failed; it was not retried and the remote outcome is unknown",
            json!({"job_id":job.id,"outcome_unknown":true,"reason":reason}),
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
    job.set_connection(connection);
    let worker = JobWorker {
        job: job.clone(),
        channel: Some(channel),
        lease: Some(lease),
        healthy: false,
        state: Arc::downgrade(state),
        server: server.clone(),
        op: op.clone(),
        source,
    };
    worker_tx.send(worker).map_err(|_| {
        job.finish("disconnected", None, Some("SSH worker disconnected".into()));
        error_with_details(
            "SSH_WORKER_FAILED",
            "Command was sent but the SSH worker disconnected",
            json!({"job_id":job.id,"command_sent":true,"outcome_unknown":true}),
        )
    })?;
    let timeout = Duration::from_secs(if op.timeout_secs == 0 {
        settings.command_timeout_secs
    } else {
        op.timeout_secs.clamp(1, 300)
    });
    let deadline = Instant::now() + timeout;
    let (mut out, mut err) = (0, 0);
    let mut last_progress = Instant::now() - Duration::from_millis(100);
    loop {
        if last_progress.elapsed() >= Duration::from_millis(100) {
            (out, err) = crate::jobs::send_progress(progress, &job, out, err);
            last_progress = Instant::now();
        }
        let mut data = job.data.lock().unwrap();
        if data.status != "running" {
            let status = data.status;
            drop(data);
            if status == "closed" {
                return close_foreground(
                    &job,
                    "OPERATION_CANCELLED",
                    "Execution session was closed before the command finished",
                );
            }
            let mut value = job.snapshot(0, 0, crate::jobs::CAPACITY * 2)?;
            value["command_sent"] = json!(true);
            value["outcome_unknown"] = json!(status != "exited");
            if status == "exited" {
                value.as_object_mut().unwrap().remove("job_id");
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
            let _guard = job
                .changed
                .wait_timeout(data, Duration::from_millis(100))
                .unwrap();
            continue;
        }
        drop(data);
        if closing {
            return close_foreground(
                &job,
                "OPERATION_CANCELLED",
                "Execution session was closed before the command finished",
            );
        }
        let failure = if !settings.exec_timeout_to_job {
            Some((
                "EXEC_TIMEOUT",
                "Initial wait expired; session retention is disabled",
            ))
        } else if !server.permits_mcp("job") {
            Some((
                "JOB_PERMISSION_DENIED",
                "Initial wait expired; missing job permission prevents retention",
            ))
        } else if !route.is_current() {
            Some((
                "SOURCE_CHANGED",
                "Server configuration changed before session handoff",
            ))
        } else {
            if state.jobs.reserve_slot(&job).is_ok() && !handoff.promote_to_job() {
                state.jobs.rollback_retain(&job);
            }
            if route.is_current() {
                state.jobs.publish(&job);
                None
            } else {
                Some((
                    "SOURCE_CHANGED",
                    "Server configuration changed before session handoff",
                ))
            }
        };
        if let Some((code, reason)) = failure {
            return close_foreground(&job, code, reason);
        }

        let mut value = job.snapshot(0, 0, crate::jobs::READ_BUDGET)?;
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
            eprintln!("Job handoff audit failed for {}: {error:#}", job.id);
        }
        job.changed.notify_all();
        return Ok(value);
    }
}

fn close_foreground(job: &Job, code: &'static str, reason: &'static str) -> Result<Value> {
    let state = job.close();
    let mut value = job.snapshot(0, 0, crate::jobs::CAPACITY * 2)?;
    value["command_sent"] = json!(true);
    value["outcome_unknown"] = json!(state != CloseState::Exited);
    match state {
        CloseState::Exited => {
            value.as_object_mut().unwrap().remove("job_id");
            Ok(value)
        }
        CloseState::Closed => {
            value.as_object_mut().unwrap().remove("job_id");
            value["channel_closed"] = json!(true);
            Err(error_with_details(code, reason, value))
        }
        CloseState::Pending | CloseState::Unconfirmed => {
            job.data.lock().unwrap().hidden = false;
            Err(error_with_details(code, reason, value))
        }
    }
}

fn audit_final(state: Weak<AppState>, server: &Server, op: &Operation, source: &str, job: &Job) {
    if let Some(state) = state.upgrade() {
        let mut op = op.clone();
        op.kind = "job".into();
        op.job_action = "finish".into();
        op.job_id = job.id.clone();
        let result = job.snapshot(0, 0, 16384);
        if let Err(error) = state.log_event(
            server,
            source,
            &op,
            &result,
            job.started.elapsed().as_millis() as u64,
            crate::model::AuditEventKind::JobFinished,
        ) {
            eprintln!("Job final audit failed: {error:#}");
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
}
