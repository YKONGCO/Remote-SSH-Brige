use crate::{
    error::error_with_details,
    jobs::{Job, Progress},
    model::{Operation, RuntimeSettings, Server},
    security::ApprovalView,
    ssh::{connect_route, ConnectionRoute},
    state::AppState,
};
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::{
    io::Read,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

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
    // Register before any connection work: an emergency stop (server disable,
    // delete, trust revocation) can then find and close this task instead of
    // racing a command that is already being submitted.
    state.jobs.register(&job);

    struct Foreground(Arc<Job>, Arc<AppState>);
    impl Drop for Foreground {
        fn drop(&mut self) {
            let mut data = self.0.data.lock().unwrap();
            data.decided = true;
            let retained = data.retained;
            if !retained {
                data.close = true;
            }
            self.0.changed.notify_all();
            drop(data);
            if !retained {
                self.1.jobs.remove(&self.0.id);
            }
        }
    }
    let _foreground = Foreground(job.clone(), state.clone());

    let (mut lease, mut channel) = acquire_channel(state, settings, route, cancel)?;
    // Synchronization boundary: re-confirm that the server is still enabled,
    // the SSH path unchanged and the task not cancelled before committing.
    crate::operation::guard_commit(state, route, cancel)?;
    let reused = lease.reused();
    let handoff = lease.handle();

    {
        // Commit boundary: the close/cancel state is re-read on the live job
        // immediately before submission. The job state lock is not held across
        // the blocking SSH call; if an emergency stop lands between this check
        // and the submission, the worker closes the channel and the command is
        // reported with an unknown outcome instead of a clean cancellation.
        let data = job.data.lock().unwrap();
        anyhow::ensure!(
            !data.close,
            error_with_details(
                "OPERATION_CANCELLED",
                "Command was cancelled before it was sent",
                json!({"command_sent":false,"outcome_unknown":false}),
            )
        );
    }
    channel
        .exec(&command_with_login_path(server, &op.command))
        .map_err(|error| {
            let message = error.to_string();
            error_with_details(
                "SSH_SUBMIT_FAILED",
                "Command submission failed; it was not retried and the remote outcome is unknown",
                json!({"command_sent":false,"outcome_unknown":true,"reason":message}),
            )
        })?;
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
    let worker_job = job.clone();
    let weak = Arc::downgrade(state);
    let worker_server = server.clone();
    let worker_op = op.clone();
    std::thread::Builder::new()
        .name("ssh-exec".into())
        .spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                || -> Result<Option<i32>> {
                    let mut bytes = [0; 8192];
                    loop {
                        if worker_job.data.lock().unwrap().close {
                            let _ = channel.close();
                            let _ =
                                lease
                                    .session()
                                    .disconnect(None, "Execution session closed", None);
                            return Ok(None);
                        }

                        for stream_id in [0, 1] {
                            let mut stream = channel.stream(stream_id);
                            for _ in 0..16 {
                                match stream.read(&mut bytes) {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        let mut data = worker_job.data.lock().unwrap();
                                        if stream_id == 0 {
                                            data.stdout.append(&bytes[..n]);
                                        } else {
                                            data.stderr.append(&bytes[..n]);
                                        }
                                        worker_job.changed.notify_all();
                                    }
                                    Err(error)
                                        if error.kind() == std::io::ErrorKind::WouldBlock =>
                                    {
                                        break
                                    }
                                    Err(error) => return Err(error.into()),
                                }
                            }
                        }
                        if channel.eof() {
                            match channel.wait_close() {
                                Ok(()) => {
                                    if channel.exit_signal()?.exit_signal.is_some() {
                                        anyhow::bail!(
                                            "SSH command ended by signal; exit code unknown"
                                        );
                                    }
                                    return Ok(Some(channel.exit_status()?));
                                }
                                Err(error) if error.code() == ssh2::ErrorCode::Session(-37) => {}
                                Err(error) => return Err(error.into()),
                            }
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                },
            ));
            drop(channel);
            let (healthy, status, code, error) = match outcome {
                Ok(Ok(Some(code))) => (true, "exited", Some(code), None),
                Ok(Ok(None)) => (false, "closed", None, None),
                Ok(Err(error)) => (
                    false,
                    "disconnected",
                    None,
                    Some(crate::error::error_message(&error)),
                ),
                Err(_) => (
                    false,
                    "disconnected",
                    None,
                    Some("SSH worker stopped unexpectedly".into()),
                ),
            };
            worker_job.finish(status, code, error);

            let mut data = worker_job.data.lock().unwrap();
            while !data.decided {
                data = worker_job.changed.wait(data).unwrap();
            }
            let retained = data.retained;
            drop(data);
            lease.release(healthy);
            if retained {
                audit_final(weak, &worker_server, &worker_op, source, &worker_job);
            }
        })
        .context("Cannot start SSH worker")?;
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
            data.close = true;
            job.changed.notify_all();
            drop(data);
            let mut value = job.snapshot(0, 0, crate::jobs::CAPACITY * 2)?;
            if value["status"] == "exited" {
                value.as_object_mut().unwrap().remove("job_id");
                value["command_sent"] = json!(true);
                value["outcome_unknown"] = json!(false);
                return Ok(value);
            }
            return Err(error_with_details(
                "SSH_DISCONNECTED",
                "SSH disconnected; final exit status is unknown",
                json!({
                    "command_sent": true,
                    "outcome_unknown": true,
                    "result": value,
                }),
            ));
        }
        if Instant::now() >= deadline {
            drop(data);
            let failure = if !settings.exec_timeout_to_job {
                Some((
                    "EXEC_TIMEOUT",
                    "Command timed out; job retention is disabled",
                ))
            } else if !state.server(&op.server_id)?.permits_mcp("job") {
                Some((
                    "JOB_PERMISSION_DENIED",
                    "Command timed out; missing job permission prevents retention",
                ))
            } else {
                // Ordering (must all succeed before the job is exposed):
                //   1. acquire the background slot,
                //   2. convert the connection role,
                //   3. update task state,
                //   4. publish. Conversion failure rolls back counts and keeps
                //      the unfinished task tracked internally.
                match state.jobs.reserve_slot(&job) {
                    Err(_) => Some((
                        "JOB_LIMIT",
                        "Cannot retain session: server already has 4 active jobs",
                    )),
                    Ok(()) => {
                        if handoff.promote_to_job() {
                            state.jobs.publish(&job);
                            None
                        } else {
                            state.jobs.rollback_retain(&job);
                            Some((
                                "SOURCE_CHANGED",
                                "Server configuration changed before job handoff; the command was not retained",
                            ))
                        }
                    }
                }
            };
            if let Some((code, reason)) = failure {
                let close_confirmed = job.close();
                let mut value = job.snapshot(0, 0, crate::jobs::CAPACITY * 2)?;
                value["close_confirmed"] = json!(close_confirmed);
                value["command_sent"] = json!(true);
                value["outcome_unknown"] = json!(true);
                return Err(error_with_details(code, reason, value));
            }

            let status = job.data.lock().unwrap().status;
            let value = json!({
                "job_id": job.id,
                "server_id": server.id,
                "status": status,
                "command_sent": true,
                "outcome_unknown": false,
            });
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
        let _guard = job
            .changed
            .wait_timeout(data, Duration::from_millis(100))
            .unwrap();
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
