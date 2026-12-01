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
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

/// Private directory holding per-task identity files on the remote host. The
/// wrapper writes it and the termination script removes it; nothing is added
/// to the command's own output.
const TASK_DIR: &str = ".remotessh-bridge";
/// Time the worker spends draining output after a confirmed termination.
const DRAIN_AFTER_TERMINATION: Duration = Duration::from_millis(200);

pub fn command_with_login_path(server: &Server, command: &str) -> String {
    match &server.login_path {
        Some(path) => format!("export PATH='{}'\n{command}", path.replace('\'', "'\\''")),
        None => command.to_owned(),
    }
}

fn escape_single(value: &str) -> String {
    value.replace('\'', "'\\''")
}

/// Queue the command behind a small remote wrapper.
///
/// The wrapper runs the command in its own session/process group (when
/// `setsid` exists) and records `pid starttime grouped` in a private file, so a
/// later close can verify the identity before signalling it. The shell, PATH,
/// working directory, environment, stdout, stderr and exit status of the user
/// command are unchanged.
fn wrapped_command(server: &Server, command: &str, token: &str) -> String {
    let inner = concat!(
        "p=$$; s=; ",
        "if [ -r \"/proc/$p/stat\" ]; then s=$(cut -d\" \" -f22 \"/proc/$p/stat\" 2>/dev/null); fi; ",
        "printf \"%s %s %s\\n\" \"$p\" \"$s\" \"$2\" > \"$0\" 2>/dev/null; ",
        "\"${SHELL:-/bin/sh}\" -c \"$1\"; r=$?; rm -f \"$0\" 2>/dev/null; exit $r"
    );
    let script = format!(
        "d=\"${{TMPDIR:-/tmp}}/{TASK_DIR}\"; mkdir -p \"$d\" 2>/dev/null; chmod 700 \"$d\" 2>/dev/null; \
         [ -O \"$d\" ] 2>/dev/null || {{ d=\"$HOME/{TASK_DIR}\"; mkdir -p \"$d\" 2>/dev/null; chmod 700 \"$d\" 2>/dev/null; }}; \
         if command -v setsid >/dev/null 2>&1; then \
         if setsid -w true >/dev/null 2>&1; then setsid -w sh -c '{inner}' \"$d/{token}\" \"$1\" 1; \
         else setsid sh -c '{inner}' \"$d/{token}\" \"$1\" 1; fi; \
         else sh -c '{inner}' \"$d/{token}\" \"$1\" 0; fi"
    );
    format!(
        "sh -c '{}' remotessh '{}'",
        escape_single(&script),
        escape_single(&command_with_login_path(server, command))
    )
}

/// Terminate only the task recorded for `token`.
///
/// Exit status: 0 terminated, 3 no longer running, 4 identity mismatch,
/// 5 still alive after SIGKILL. A refusal (4) is deliberate: a reused pid must
/// never be signalled.
fn terminate_script(token: &str) -> String {
    format!(
        "d=\"${{TMPDIR:-/tmp}}/{TASK_DIR}\"; [ -O \"$d\" ] 2>/dev/null || d=\"$HOME/{TASK_DIR}\"; f=\"$d/{token}\"; \
         [ -r \"$f\" ] || {{ echo gone; exit 3; }}; \
         read p s g < \"$f\" 2>/dev/null; \
         case \"$p\" in ''|*[!0-9]*) rm -f \"$f\" 2>/dev/null; echo invalid; exit 4;; esac; \
         kill -s 0 \"$p\" 2>/dev/null || {{ rm -f \"$f\" 2>/dev/null; echo gone; exit 3; }}; \
         c=; if [ -r \"/proc/$p/stat\" ]; then c=$(cut -d\" \" -f22 \"/proc/$p/stat\" 2>/dev/null); fi; \
         if [ -n \"$s\" ] && [ -n \"$c\" ] && [ \"$c\" != \"$s\" ]; then echo mismatch; exit 4; fi; \
         if [ \"$g\" = 1 ]; then kill -s TERM \"-$p\" 2>/dev/null || kill -s TERM \"$p\" 2>/dev/null; \
         else kill -s TERM \"$p\" 2>/dev/null; fi; \
         i=0; while [ \"$i\" -lt 12 ]; do kill -s 0 \"$p\" 2>/dev/null || break; sleep 0.1; i=$((i+1)); done; \
         if kill -s 0 \"$p\" 2>/dev/null; then \
         if [ \"$g\" = 1 ]; then kill -s KILL \"-$p\" 2>/dev/null; fi; kill -s KILL \"$p\" 2>/dev/null; fi; \
         i=0; while [ \"$i\" -lt 8 ]; do kill -s 0 \"$p\" 2>/dev/null || break; sleep 0.1; i=$((i+1)); done; \
         if kill -s 0 \"$p\" 2>/dev/null; then echo unconfirmed; exit 5; fi; \
         rm -f \"$f\" 2>/dev/null; echo terminated; exit 0"
    )
}

enum Termination {
    /// The managed task group was signalled and is gone.
    Terminated,
    /// The task had already ended; its exit status can still be read.
    AlreadyGone,
    /// The identity could not be verified or the connection failed.
    Unconfirmed(String),
}

fn terminate_remote(session: &mut ssh2::Session, token: &str) -> Termination {
    // The control channel needs blocking I/O; the worker restores the
    // non-blocking mode used for stream polling afterwards.
    session.set_blocking(true);
    let outcome = run_terminate(session, token);
    session.set_blocking(false);
    outcome
}

fn run_terminate(session: &mut ssh2::Session, token: &str) -> Termination {
    let mut channel = match session.channel_session() {
        Ok(channel) => channel,
        Err(error) => {
            return Termination::Unconfirmed(format!("Cannot open a control channel: {error}"))
        }
    };
    if let Err(error) = channel.exec(&format!(
        "sh -c '{}'",
        escape_single(&terminate_script(token))
    )) {
        return Termination::Unconfirmed(format!("Cannot run remote termination: {error}"));
    }
    let mut output = Vec::new();
    let _ = Read::by_ref(&mut channel)
        .take(4096)
        .read_to_end(&mut output);
    let _ = channel.wait_close();
    let status = channel.exit_status().unwrap_or(-1);
    let text = String::from_utf8_lossy(&output);
    let text = text.trim();
    match status {
        0 => Termination::Terminated,
        3 => Termination::AlreadyGone,
        4 => Termination::Unconfirmed(
            "The recorded task identity no longer matches; it was not signalled".into(),
        ),
        _ if text.is_empty() => {
            Termination::Unconfirmed(format!("Remote termination exited with status {status}"))
        }
        _ => Termination::Unconfirmed(text.to_string()),
    }
}

enum Outcome {
    Exited(i32),
    Closed,
    Unknown(String),
}

/// Owns the connection and channel of a submitted command. It is responsible
/// for ending the remote task, reading its final output and releasing the
/// lease; dropping it without `run` (thread creation failure) still closes the
/// channel and records that termination could not be confirmed.
struct JobWorker {
    job: Arc<Job>,
    channel: Option<ssh2::Channel>,
    lease: Option<crate::ssh::pool::SessionLease>,
    token: String,
    healthy: bool,
    started: bool,
    state: Weak<AppState>,
    server: Server,
    op: Operation,
    source: &'static str,
}

impl JobWorker {
    fn run(mut self) {
        self.started = true;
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
        // Termination is attempted a bounded number of times: a missing
        // identity file is also what a just-finished task looks like, and a
        // close request must not turn into a remote command loop.
        let mut close_attempts = 0;
        loop {
            let closing = self.job.data.lock().unwrap().close;
            if close_attempts < 5 && closing {
                close_attempts += 1;
                match self.terminate() {
                    Termination::Terminated => {
                        self.drain();
                        if let Some(channel) = self.channel.as_mut() {
                            let _ = channel.close();
                        }
                        return Outcome::Closed;
                    }
                    Termination::AlreadyGone => std::thread::sleep(Duration::from_millis(200)),
                    Termination::Unconfirmed(reason) => {
                        return Outcome::Unknown(format!(
                            "Remote termination could not be confirmed: {reason}"
                        ))
                    }
                }
            }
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
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Read whatever is available; `true` means the remote side reached EOF.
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

    fn drain(&mut self) {
        let mut bytes = [0; 8192];
        let deadline = Instant::now() + DRAIN_AFTER_TERMINATION;
        while Instant::now() < deadline {
            match self.pump(&mut bytes) {
                Ok(true) | Err(_) => break,
                Ok(false) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }

    fn terminate(&mut self) -> Termination {
        let Some(lease) = self.lease.as_mut() else {
            return Termination::Unconfirmed("The execution session is gone".into());
        };
        terminate_remote(lease.session(), &self.token)
    }

    fn settle(
        &mut self,
        status: &'static str,
        code: Option<i32>,
        error: Option<String>,
        healthy: bool,
    ) {
        self.healthy = healthy;
        self.job.finish(status, code, error);
        // Hold the lease until the foreground handler records its decision, so
        // a retained job keeps its connection and a released one is not
        // recycled while the request is still finishing.
        let mut data = self.job.data.lock().unwrap();
        while !data.decided {
            data = self.job.changed.wait(data).unwrap();
        }
        let retained = data.retained;
        drop(data);
        // A task that ended without a verified result stays traceable.
        if retained || !matches!(status, "exited" | "closed") {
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
        if !self.started {
            self.job.finish(
                "disconnected",
                None,
                Some(
                    "SSH worker could not be started; remote termination could not be confirmed"
                        .into(),
                ),
            );
        }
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
            // Keep the record while a submitted command has not reached a
            // verified end: dropping it would hide a task that may still be
            // running on the remote host.
            let settled = matches!(data.status, "exited" | "closed");
            let tracked = retained || (data.submitted && !settled);
            self.0.changed.notify_all();
            drop(data);
            if !tracked {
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
        // and the submission, the worker terminates the managed remote task and
        // the command is never reported as cleanly cancelled.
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
        .exec(&wrapped_command(server, &op.command, &job.id))
        .map_err(|error| {
            let message = error.to_string();
            error_with_details(
                "SSH_SUBMIT_FAILED",
                "Command submission failed; it was not retried and the remote outcome is unknown",
                json!({"command_sent":false,"outcome_unknown":true,"reason":message}),
            )
        })?;
    job.data.lock().unwrap().submitted = true;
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
        token: job.id.clone(),
        healthy: false,
        started: false,
        state: Arc::downgrade(state),
        server: server.clone(),
        op: op.clone(),
        source,
    };
    std::thread::Builder::new()
        .name("ssh-exec".into())
        .spawn(move || worker.run())
        .map_err(|error| {
            // The closure is dropped without running, so the job is finished as
            // unconfirmed and the channel is closed instead of losing the
            // management path of an already submitted command.
            error_with_details(
                "SSH_WORKER_FAILED",
                "Command was sent but its worker could not start; remote termination was not attempted",
                json!({"command_sent":true,"outcome_unknown":true,"reason":error.to_string()}),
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
            data.close = true;
            job.changed.notify_all();
            drop(data);
            let mut value = job.snapshot(0, 0, crate::jobs::CAPACITY * 2)?;
            value["command_sent"] = json!(true);
            value["outcome_unknown"] = json!(false);
            if status == "exited" {
                value.as_object_mut().unwrap().remove("job_id");
                return Ok(value);
            }
            if status == "closed" {
                return Err(error_with_details(
                    "OPERATION_CANCELLED",
                    "Command was terminated before it completed",
                    value,
                ));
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
            // Emergency stop or an earlier close request: wait for the worker's
            // verified result instead of reporting a state we have not observed.
            let (message, unknown) = match job.close() {
                CloseState::Closed => ("Command was terminated before it completed", false),
                CloseState::Exited => ("Command finished before cancellation was applied", false),
                _ => ("Command cancellation could not be confirmed", true),
            };
            let mut value = job.snapshot(0, 0, crate::jobs::CAPACITY * 2)?;
            value["command_sent"] = json!(true);
            value["outcome_unknown"] = json!(unknown);
            return Err(error_with_details("OPERATION_CANCELLED", message, value));
        }
        let failure = if !settings.exec_timeout_to_job {
            Some((
                "EXEC_TIMEOUT",
                "Command timed out; job retention is disabled",
            ))
        } else if !server.permits_mcp("job") {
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
            // The command already ran: the same termination path decides
            // whether the remote task is really gone.
            let confirmed = matches!(job.close(), CloseState::Closed | CloseState::Exited);
            let mut value = job.snapshot(0, 0, crate::jobs::CAPACITY * 2)?;
            value["command_sent"] = json!(true);
            value["terminated"] = json!(confirmed);
            value["outcome_unknown"] = json!(!confirmed);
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

#[cfg(test)]
mod remote_task_tests {
    use super::*;

    #[test]
    fn wrapper_passes_the_command_as_one_quoted_argument() {
        let server = Server {
            login_path: Some("/opt/a'b:$(echo x):/usr/bin".into()),
            ..Default::default()
        };
        let command = "printf 'quoted' \"double\"\nexit 3";
        let wrapped = wrapped_command(&server, command, "job_1");
        assert!(wrapped.starts_with("sh -c '"));
        assert!(wrapped.ends_with(&format!(
            " '{}'",
            escape_single(&command_with_login_path(&server, command))
        )));
        assert!(wrapped.contains("\"$d/job_1\""));
        // The wrapper records the task identity before running the command and
        // removes it afterwards, without touching the command's own streams.
        assert!(wrapped.contains("rm -f \"$0\""));
        assert!(wrapped.contains("printf \"%s %s %s"));
    }

    #[test]
    fn termination_refuses_to_signall_an_unverified_identity() {
        let script = terminate_script("job_9");
        assert!(script.contains("f=\"$d/job_9\""));
        assert!(script.contains("echo mismatch; exit 4"));
        assert!(script.contains("kill -s TERM \"-$p\""));
        assert!(script.contains("kill -s KILL"));
    }
}
