use crate::{
    error::{error, error_with_details},
    model::Operation,
};
use anyhow::Result;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

pub(crate) const CAPACITY: usize = 4 * 1024 * 1024;
pub(crate) const READ_BUDGET: usize = 32 * 1024;
pub(crate) const MAX_SESSIONS: usize = 4;
const RETENTION: Duration = Duration::from_secs(30 * 60);
pub(crate) const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
pub type Progress = Option<tokio::sync::mpsc::Sender<Value>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CloseState {
    Closed,
    Exited,
    Pending,
    Disconnected,
}

#[derive(Default)]
pub(crate) struct Buffer {
    bytes: VecDeque<u8>,
    end: u64,
}
impl Buffer {
    pub(crate) fn append(&mut self, bytes: &[u8]) {
        self.end += bytes.len() as u64;
        let bytes = &bytes[bytes.len().saturating_sub(CAPACITY)..];
        let excess = (self.bytes.len() + bytes.len()).saturating_sub(CAPACITY);
        self.bytes.drain(..excess);
        self.bytes.extend(bytes);
    }
    fn start(&self) -> u64 {
        self.end - self.bytes.len() as u64
    }
    fn read(&self, cursor: u64, limit: usize, finished: bool) -> (String, u64, bool) {
        let start = self.start();
        let offset = cursor.max(start).min(self.end);
        let mut bytes: Vec<u8> = self
            .bytes
            .iter()
            .skip((offset - start) as usize)
            .take(limit)
            .copied()
            .collect();

        if !finished || offset + (bytes.len() as u64) < self.end {
            let mut checked = 0;
            while let Err(e) = std::str::from_utf8(&bytes[checked..]) {
                match e.error_len() {
                    Some(n) => checked += e.valid_up_to() + n,
                    None => {
                        bytes.truncate(checked + e.valid_up_to());
                        break;
                    }
                }
            }
        }
        (
            String::from_utf8_lossy(&bytes).into_owned(),
            offset + bytes.len() as u64,
            cursor < start,
        )
    }
}
pub(crate) struct Data {
    pub(crate) stdout: Buffer,
    pub(crate) stderr: Buffer,
    pub(crate) status: &'static str,
    pub(crate) exit_code: Option<i32>,
    pub(crate) error: Option<String>,
    pub(crate) finished: Option<Instant>,
    pub(crate) retained: bool,

    pub(crate) submitted: bool,
    pub(crate) hidden: bool,
    pub(crate) close: bool,
    pub(crate) decided: bool,
}
impl Default for Data {
    fn default() -> Self {
        Self {
            stdout: Buffer::default(),
            stderr: Buffer::default(),
            status: "running",
            exit_code: None,
            error: None,
            finished: None,
            retained: false,
            submitted: false,
            hidden: false,
            close: false,
            decided: false,
        }
    }
}
pub struct ExecSession {
    pub(crate) id: String,
    server_id: String,
    pub(crate) server_name: String,
    pub(crate) command: String,
    pub(crate) source: String,
    created_at: String,
    pub(crate) started: Instant,
    pub(crate) data: Mutex<Data>,
    pub(crate) changed: Condvar,
    connection: Mutex<Value>,
}
impl ExecSession {
    pub(crate) fn new(server_id: &str) -> Self {
        Self {
            id: format!("exec_{}", uuid::Uuid::new_v4().simple()),
            server_id: server_id.into(),
            server_name: String::new(),
            command: String::new(),
            source: String::new(),
            created_at: chrono::Utc::now().to_rfc3339(),
            started: Instant::now(),
            data: Mutex::new(Data::default()),
            changed: Condvar::new(),
            connection: Mutex::new(Value::Null),
        }
    }
    pub(crate) fn set_connection(&self, value: Value) {
        *self.connection.lock().unwrap() = value;
    }
    fn info(&self) -> Value {
        let d = self.data.lock().unwrap();
        let elapsed = d
            .finished
            .map(|end| end.duration_since(self.started))
            .unwrap_or_else(|| self.started.elapsed());
        json!({"session_id":self.id,"server_id":self.server_id,"server_name":self.server_name,"command":self.command,"source":self.source,"created_at":self.created_at,"status":d.status,"exit_code":d.exit_code,"error":d.error,"duration_ms":elapsed.as_millis() as u64,"stdout_end_cursor":d.stdout.end,"stderr_end_cursor":d.stderr.end,"connection":*self.connection.lock().unwrap()})
    }
    pub(crate) fn snapshot(&self, out: u64, err: u64, limit: usize) -> Result<Value> {
        let d = self.data.lock().unwrap();
        anyhow::ensure!(
            out <= d.stdout.end && err <= d.stderr.end,
            "INVALID_ARGUMENT: cursor exceeds received output"
        );
        let finished = d.status != "running";
        let out_start = d.stdout.start();
        let err_start = d.stderr.start();
        let (mut stdout, mut next_out, out_truncated) = d.stdout.read(out, limit / 2, finished);
        let out_consumed = next_out.saturating_sub(out.max(out_start)) as usize;
        let err_budget = limit.saturating_sub(out_consumed);
        let (stderr, next_err, err_truncated) = d.stderr.read(err, err_budget, finished);
        let err_consumed = next_err.saturating_sub(err.max(err_start)) as usize;
        let leftover = err_budget.saturating_sub(err_consumed);
        if leftover > 0 && next_out < d.stdout.end {
            let (extra, extra_next, _) = d.stdout.read(next_out, leftover, finished);
            stdout.push_str(&extra);
            next_out = extra_next;
        }
        let out_lost = out_start.saturating_sub(out);
        let err_lost = err_start.saturating_sub(err);
        Ok(
            json!({"session_id":self.id,"server_id":self.server_id,"created_at":self.created_at,"status":d.status,"exit_code":d.exit_code,"error":d.error,"closing":d.close,
            "stdout":stdout,"stderr":stderr,"next_stdout_cursor":next_out,"next_stderr_cursor":next_err,
            "stdout_advanced":next_out != out,"stderr_advanced":next_err != err,
            "stdout_start_cursor":out_start,"stderr_start_cursor":err_start,
            "stdout_end_cursor":d.stdout.end,"stderr_end_cursor":d.stderr.end,
            "stdout_lost_bytes":out_lost,"stderr_lost_bytes":err_lost,
            "stdout_truncated":out_truncated,"stderr_truncated":err_truncated,"truncated":out_truncated || err_truncated,
            "stdout_has_more":next_out < d.stdout.end,"stderr_has_more":next_err < d.stderr.end,
            "connection":*self.connection.lock().unwrap()}),
        )
    }
    fn wait(&self, out: u64, err: u64, duration: Duration) {
        let d = self.data.lock().unwrap();
        let _ = self
            .changed
            .wait_timeout_while(d, duration, |d| {
                d.status == "running" && !d.close && d.stdout.end == out && d.stderr.end == err
            })
            .unwrap();
    }
    pub(crate) fn finish(&self, status: &'static str, code: Option<i32>, error: Option<String>) {
        let mut d = self.data.lock().unwrap();
        d.status = status;
        d.exit_code = code;
        d.error = error;
        d.finished = Some(Instant::now());
        self.changed.notify_all();
    }

    pub(crate) fn close(&self) -> CloseState {
        {
            let mut d = self.data.lock().unwrap();
            if d.status == "running" {
                d.close = true;
                self.changed.notify_all();
            }
        }
        let deadline = Instant::now() + CLOSE_TIMEOUT;
        let mut d = self.data.lock().unwrap();
        while d.status == "running" {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (next, _) = self.changed.wait_timeout(d, remaining).unwrap();
            d = next;
        }
        match d.status {
            "closed" => CloseState::Closed,
            "exited" => CloseState::Exited,
            "running" => CloseState::Pending,
            _ => CloseState::Disconnected,
        }
    }
}

#[derive(Default)]
pub struct ExecSessionManager {
    sessions: Mutex<HashMap<String, Arc<ExecSession>>>,
}
impl ExecSessionManager {
    pub fn list(&self) -> Vec<Value> {
        let mut sessions = self.sessions.lock().unwrap();
        Self::prune(&mut sessions);
        let mut items: Vec<_> = sessions
            .values()
            .filter(|session| !session.data.lock().unwrap().hidden)
            .map(|session| session.info())
            .collect();
        items.sort_by(|a, b| b["created_at"].as_str().cmp(&a["created_at"].as_str()));
        items
    }
    fn prune(sessions: &mut HashMap<String, Arc<ExecSession>>) {
        sessions.retain(|_, session| {
            let d = session.data.lock().unwrap();
            match d.finished {
                Some(finished) => finished.elapsed() < RETENTION,
                None => {
                    d.retained || d.status == "running" || session.started.elapsed() < RETENTION
                }
            }
        });
    }

    pub(crate) fn register(&self, session: &Arc<ExecSession>) {
        self.sessions
            .lock()
            .unwrap()
            .insert(session.id.clone(), session.clone());
    }

    #[cfg(test)]
    pub(crate) fn retain(&self, session: &Arc<ExecSession>) -> Result<()> {
        self.reserve_slot(session)?;
        self.publish(session);
        Ok(())
    }

    pub(crate) fn reserve_slot(&self, session: &Arc<ExecSession>) -> Result<()> {
        let mut sessions = self.sessions.lock().unwrap();
        Self::prune(&mut sessions);
        let active = sessions
            .values()
            .filter(|item| {
                item.server_id == session.server_id
                    && item.data.lock().unwrap().retained
                    && item.data.lock().unwrap().status == "running"
            })
            .count();
        if active >= MAX_SESSIONS && session.data.lock().unwrap().status == "running" {
            return Err(error(
                "SESSION_LIMIT",
                "Cannot retain an execution session: this server already has 4 running sessions",
            ));
        }
        let mut data = session.data.lock().unwrap();
        data.retained = true;
        drop(data);
        sessions.insert(session.id.clone(), session.clone());
        Ok(())
    }

    pub(crate) fn reserve_slot_waiting(
        &self,
        session: &Arc<ExecSession>,
        wait: Duration,
    ) -> Result<()> {
        let deadline = Instant::now() + wait;
        loop {
            match self.reserve_slot(session) {
                Ok(()) => return Ok(()),
                Err(error) => {
                    if Instant::now() >= deadline {
                        return Err(error);
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }

    pub(crate) fn publish(&self, session: &Arc<ExecSession>) {
        session.data.lock().unwrap().hidden = false;
    }

    pub(crate) fn rollback_retain(&self, session: &Arc<ExecSession>) {
        let mut data = session.data.lock().unwrap();
        data.retained = false;
        data.hidden = true;
    }

    pub(crate) fn remove(&self, id: &str) {
        self.sessions.lock().unwrap().remove(id);
    }

    fn get(&self, server: &str, id: &str) -> Result<Arc<ExecSession>> {
        let mut sessions = self.sessions.lock().unwrap();
        Self::prune(&mut sessions);
        sessions
            .get(id)
            .filter(|j| j.server_id == server)
            .cloned()
            .ok_or_else(|| {
                error(
                    "SESSION_NOT_FOUND",
                    "Execution session does not exist or has expired",
                )
            })
    }
    pub fn prune_expired(&self) {
        Self::prune(&mut self.sessions.lock().unwrap());
    }
    pub fn operate(&self, op: &Operation, progress: &Progress) -> Result<Value> {
        self.operate_with_limit(op, progress, READ_BUDGET)
    }
    pub fn operate_desktop(&self, op: &Operation) -> Result<Value> {
        anyhow::ensure!(
            matches!(op.session_action.as_str(), "read" | "close")
                && !op.server_id.is_empty()
                && op.server_id.len() <= 128
                && !op.session_id.is_empty()
                && op.session_id.len() <= 128,
            "INVALID_ARGUMENT: server_id, session_id and read/close action are required"
        );
        self.operate_with_limit(op, &None, 64 * 1024)
    }
    fn operate_with_limit(
        &self,
        op: &Operation,
        progress: &Progress,
        limit: usize,
    ) -> Result<Value> {
        if op.session_action == "list" {
            let items: Vec<_> = self
                .list()
                .into_iter()
                .filter(|session| session["server_id"] == op.server_id)
                .collect();
            return Ok(json!({"sessions":items}));
        }
        let session = self.get(&op.server_id, &op.session_id)?;
        if op.session_action == "close" {
            return match session.close() {
                CloseState::Closed => Ok(json!({"session_id":session.id,"status":"closed","closed":true,"outcome_unknown":true})),
                CloseState::Exited => {
                    let exit_code = session.data.lock().unwrap().exit_code;
                    Ok(json!({"session_id":session.id,"status":"exited","exit_code":exit_code,"closed":true}))
                }
                CloseState::Pending => Err(error_with_details(
                    "SESSION_CLOSE_PENDING",
                    "Close not yet confirmed.\nUse exec_session.read to check the final state.",
                    json!({"session_id":session.id,"status":"running","close_pending":true}),
                )),
                CloseState::Disconnected => Err(error_with_details(
                    "SSH_DISCONNECTED",
                    "SSH execution session disconnected; remote outcome unknown.\nInspect remote state before retrying.",
                    json!({"session_id":session.id,"status":"disconnected","closed":false,"outcome_unknown":true}),
                )),
            };
        }
        let deadline = Instant::now() + Duration::from_secs(op.wait_secs);
        loop {
            let value = session.snapshot(op.stdout_cursor, op.stderr_cursor, limit)?;
            if value["status"] != "running"
                || value["closing"] == true
                || value["next_stdout_cursor"] != op.stdout_cursor
                || value["next_stderr_cursor"] != op.stderr_cursor
                || Instant::now() >= deadline
            {
                send_progress(progress, &session, op.stdout_cursor, op.stderr_cursor);
                return Ok(value);
            }
            session.wait(
                value["stdout_end_cursor"].as_u64().unwrap(),
                value["stderr_end_cursor"].as_u64().unwrap(),
                deadline.saturating_duration_since(Instant::now()),
            );
        }
    }
    pub fn close_all(&self) {
        let sessions: Vec<_> = self.sessions.lock().unwrap().values().cloned().collect();
        Self::stop(&sessions, true);
    }

    pub fn close_server(&self, server_id: &str) {
        let sessions: Vec<_> = self
            .sessions
            .lock()
            .unwrap()
            .values()
            .filter(|session| session.server_id == server_id)
            .cloned()
            .collect();
        Self::stop(&sessions, false);
    }

    fn stop(sessions: &[Arc<ExecSession>], wait: bool) {
        let mut running = Vec::new();
        for session in sessions {
            let mut data = session.data.lock().unwrap();
            if data.status == "running" {
                data.close = true;
                running.push(session.clone());
                session.changed.notify_all();
            }
        }
        if !wait {
            return;
        }
        let deadline = Instant::now() + CLOSE_TIMEOUT;
        for session in running {
            let mut data = session.data.lock().unwrap();
            while data.status == "running" {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let (next, _) = session.changed.wait_timeout(data, remaining).unwrap();
                data = next;
            }
        }
    }

    pub fn active_count(&self, server_id: &str) -> usize {
        self.sessions
            .lock()
            .unwrap()
            .values()
            .filter(|session| {
                session.server_id == server_id && session.data.lock().unwrap().status == "running"
            })
            .count()
    }
}
impl Drop for ExecSessionManager {
    fn drop(&mut self) {
        let sessions: Vec<_> = self.sessions.lock().unwrap().values().cloned().collect();
        Self::stop(&sessions, false);
    }
}

pub(crate) fn send_progress(
    progress: &Progress,
    session: &ExecSession,
    out: u64,
    err: u64,
) -> (u64, u64) {
    if let Some(tx) = progress {
        if let Ok(value) = session.snapshot(out, err, 8192) {
            if value["next_stdout_cursor"] != out || value["next_stderr_cursor"] != err {
                let next = (
                    value["next_stdout_cursor"].as_u64().unwrap(),
                    value["next_stderr_cursor"].as_u64().unwrap(),
                );
                if tx.try_send(value).is_ok() {
                    return next;
                }
            }
        }
    }
    (out, err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreground_session_is_removed_when_no_longer_needed() {
        let manager = ExecSessionManager::default();
        let session = Arc::new(ExecSession::new("server"));
        session.data.lock().unwrap().hidden = true;
        manager.register(&session);
        assert_eq!(manager.sessions.lock().unwrap().len(), 1);
        manager.remove(&session.id);
        assert!(manager.sessions.lock().unwrap().is_empty());
    }

    #[test]
    fn foreground_session_stays_hidden_until_it_is_retained() {
        let manager = ExecSessionManager::default();
        let session = Arc::new(ExecSession::new("server"));
        session.data.lock().unwrap().hidden = true;
        manager.register(&session);
        assert!(manager.list().is_empty());
        manager.retain(&session).unwrap();
        assert_eq!(manager.list().len(), 1);
    }

    #[test]
    fn desktop_list_exposes_metadata_and_reads_bounded_pages_without_replaying_output() {
        let manager = ExecSessionManager::default();
        let mut item = ExecSession::new("server");
        item.server_name = "Production".into();
        item.command = "tail -f /var/log/app.log".into();
        item.source = "mcp".into();
        item.data
            .lock()
            .unwrap()
            .stdout
            .append(&vec![b'x'; 70 * 1024]);
        let session = Arc::new(item);
        manager.retain(&session).unwrap();
        let list = manager.list();
        assert_eq!(list[0]["command"], "tail -f /var/log/app.log");
        assert_eq!(list[0]["server_name"], "Production");
        assert!(list[0].get("stdout").is_none());
        let op = Operation {
            server_id: "server".into(),
            session_id: session.id.clone(),
            session_action: "read".into(),
            ..Default::default()
        };
        let first = manager.operate_desktop(&op).unwrap();
        assert_eq!(first["stdout"].as_str().unwrap().len(), 64 * 1024);
        assert_eq!(first["stdout_has_more"], true);
        let second = manager
            .operate_desktop(&Operation {
                stdout_cursor: first["next_stdout_cursor"].as_u64().unwrap(),
                ..op.clone()
            })
            .unwrap();
        assert_eq!(second["stdout"].as_str().unwrap().len(), 6 * 1024);
        assert_eq!(second["stdout_has_more"], false);
        assert!(manager
            .operate_desktop(&Operation {
                server_id: "other-server".into(),
                ..op.clone()
            })
            .is_err());
        session.finish("exited", Some(7), None);
        let closed = manager
            .operate_desktop(&Operation {
                session_action: "close".into(),
                ..op
            })
            .unwrap();
        assert_eq!(closed["status"], "exited");
        assert_eq!(closed["closed"], true);
        assert!(closed.get("stdout").is_none());
    }

    #[test]
    fn buffer_is_bounded_and_cursors_report_overwrites() {
        let mut buffer = Buffer::default();
        buffer.append(&vec![b'a'; CAPACITY + 123]);
        buffer.append(b"tail");
        let (text, next, truncated) = buffer.read(0, CAPACITY, true);
        assert!(truncated);
        assert_eq!(text.len(), CAPACITY);
        assert!(text.ends_with("tail"));
        assert_eq!(next, CAPACITY as u64 + 127);
        assert!(buffer.bytes.capacity() <= CAPACITY);
        assert_eq!(
            buffer.read(next, CAPACITY, true),
            (String::new(), next, false)
        );
    }

    #[test]
    fn unicode_split_across_reads_is_not_replaced_or_lost() {
        let mut buffer = Buffer::default();
        let bytes = "中🙂".as_bytes();
        buffer.append(&bytes[..5]);
        assert_eq!(buffer.read(0, CAPACITY, false), ("中".into(), 3, false));
        buffer.append(&bytes[5..]);
        assert_eq!(buffer.read(3, CAPACITY, false), ("🙂".into(), 7, false));
        assert_eq!(buffer.read(0, 5, true), ("中".into(), 3, false));
    }

    #[test]
    fn retention_limits_expiry_and_server_isolation() {
        let manager = ExecSessionManager::default();
        let sessions: Vec<_> = (0..4)
            .map(|_| Arc::new(ExecSession::new("server")))
            .collect();
        for session in &sessions {
            manager.retain(session).unwrap();
        }
        let overflow = Arc::new(ExecSession::new("server"));
        assert!(manager.retain(&overflow).is_err());
        manager.register(&overflow);
        manager.publish(&overflow);
        assert!(manager.get("server", &overflow.id).is_ok());
        assert!(manager.retain(&Arc::new(ExecSession::new("other"))).is_ok());
        assert!(manager.get("other", &sessions[0].id).is_err());
        sessions[0].finish("exited", Some(7), None);
        assert!(manager.get("server", &sessions[0].id).is_ok());
        assert!(manager
            .retain(&Arc::new(ExecSession::new("server")))
            .is_ok());
        sessions[0].data.lock().unwrap().finished = Some(Instant::now() - RETENTION);
        manager.prune_expired();
        assert!(manager.get("server", &sessions[0].id).is_err());
        assert!(ExecSessionManager::default()
            .get("server", &sessions[1].id)
            .is_err());
    }

    #[test]
    fn reserve_slot_waiting_reports_the_limit_only_after_waiting() {
        let manager = ExecSessionManager::default();
        let sessions: Vec<_> = (0..MAX_SESSIONS)
            .map(|_| Arc::new(ExecSession::new("server")))
            .collect();
        for session in &sessions {
            manager.retain(session).unwrap();
        }
        let pending = Arc::new(ExecSession::new("server"));
        let started = Instant::now();
        assert!(manager
            .reserve_slot_waiting(&pending, Duration::from_millis(250))
            .is_err());
        assert!(started.elapsed() >= Duration::from_millis(250));
        sessions[0].finish("exited", Some(0), None);
        assert!(manager
            .reserve_slot_waiting(&pending, Duration::from_millis(250))
            .is_ok());
    }

    #[test]
    fn mcp_reads_share_the_budget_without_starving_either_stream() {
        let manager = ExecSessionManager::default();
        let session = Arc::new(ExecSession::new("server"));
        {
            let mut data = session.data.lock().unwrap();
            data.stdout.append(&vec![b'o'; READ_BUDGET]);
            data.stderr.append(&vec![b'e'; READ_BUDGET]);
        }
        manager.retain(&session).unwrap();
        let value = manager
            .operate(
                &Operation {
                    server_id: "server".into(),
                    session_id: session.id.clone(),
                    session_action: "read".into(),
                    ..Default::default()
                },
                &None,
            )
            .unwrap();
        let stdout = value["stdout"].as_str().unwrap().len();
        let stderr = value["stderr"].as_str().unwrap().len();
        assert_eq!(stdout + stderr, READ_BUDGET);
        assert!(stdout > 0 && stderr > 0);
        assert_eq!(value["next_stdout_cursor"], stdout as u64);
        assert_eq!(value["next_stderr_cursor"], stderr as u64);
        assert_eq!(value["stdout_has_more"], true);
        assert_eq!(value["stderr_has_more"], true);
    }

    #[test]
    fn mcp_reads_page_through_large_output_without_duplicates() {
        let manager = ExecSessionManager::default();
        let session = Arc::new(ExecSession::new("server"));
        let expected: String = "0123456789".repeat(10_000);
        session
            .data
            .lock()
            .unwrap()
            .stdout
            .append(expected.as_bytes());
        manager.retain(&session).unwrap();
        let mut cursor = 0;
        let mut collected = String::new();
        loop {
            let value = manager
                .operate(
                    &Operation {
                        server_id: "server".into(),
                        session_id: session.id.clone(),
                        session_action: "read".into(),
                        stdout_cursor: cursor,
                        ..Default::default()
                    },
                    &None,
                )
                .unwrap();
            collected.push_str(value["stdout"].as_str().unwrap());
            cursor = value["next_stdout_cursor"].as_u64().unwrap();
            if value["stdout_has_more"] != true {
                break;
            }
        }
        assert_eq!(collected, expected);
        assert_eq!(cursor, expected.len() as u64);
    }

    #[test]
    fn overwritten_history_reports_lost_bytes_and_a_contiguous_cursor() {
        let manager = ExecSessionManager::default();
        let session = Arc::new(ExecSession::new("server"));
        session
            .data
            .lock()
            .unwrap()
            .stdout
            .append(&vec![b'a'; CAPACITY + 100]);
        manager.retain(&session).unwrap();
        let value = manager
            .operate(
                &Operation {
                    server_id: "server".into(),
                    session_id: session.id.clone(),
                    session_action: "read".into(),
                    ..Default::default()
                },
                &None,
            )
            .unwrap();
        assert_eq!(value["stdout_truncated"], true);
        assert_eq!(value["stdout_lost_bytes"], 100);
        assert_eq!(
            value["next_stdout_cursor"],
            100 + value["stdout"].as_str().unwrap().len() as u64
        );
    }

    #[test]
    fn close_returns_only_the_close_result() {
        let manager = ExecSessionManager::default();
        let session = Arc::new(ExecSession::new("server"));
        session.data.lock().unwrap().stdout.append(b"already read");
        manager.retain(&session).unwrap();
        session.finish("exited", Some(0), None);
        let value = manager
            .operate(
                &Operation {
                    server_id: "server".into(),
                    session_id: session.id.clone(),
                    session_action: "close".into(),
                    ..Default::default()
                },
                &None,
            )
            .unwrap();
        assert_eq!(value["closed"], true);
        assert_eq!(value["status"], "exited");
        assert!(value.get("stdout").is_none());
    }

    #[test]
    fn close_reports_the_state_the_worker_verified() {
        let manager = ExecSessionManager::default();
        let session = Arc::new(ExecSession::new("server"));
        manager.retain(&session).unwrap();
        let worker = session.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            assert!(worker.data.lock().unwrap().close);
            worker.finish("closed", None, None);
        });
        let value = manager
            .operate(
                &Operation {
                    server_id: "server".into(),
                    session_id: session.id.clone(),
                    session_action: "close".into(),
                    ..Default::default()
                },
                &None,
            )
            .unwrap();
        thread.join().unwrap();
        assert_eq!(value["status"], "closed");
        assert_eq!(value["closed"], true);
    }

    #[test]
    fn close_of_a_disconnected_session_is_reported_as_unknown() {
        let manager = ExecSessionManager::default();
        let session = Arc::new(ExecSession::new("server"));
        manager.retain(&session).unwrap();
        let worker = session.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            worker.finish(
                "disconnected",
                None,
                Some("SSH execution session disconnected".into()),
            );
        });
        let error = manager
            .operate(
                &Operation {
                    server_id: "server".into(),
                    session_id: session.id.clone(),
                    session_action: "close".into(),
                    ..Default::default()
                },
                &None,
            )
            .unwrap_err();
        thread.join().unwrap();
        assert_eq!(crate::error::error_code(&error), "SSH_DISCONNECTED");
    }

    #[test]
    fn emergency_stop_only_requests_close() {
        let manager = ExecSessionManager::default();
        let session = Arc::new(ExecSession::new("server"));
        manager.retain(&session).unwrap();
        manager.close_server("server");
        let data = session.data.lock().unwrap();
        assert!(data.close);
        assert_eq!(data.status, "running");
    }

    #[test]
    fn concurrent_readers_keep_independent_cursors_and_waiting_does_not_block() {
        let manager = Arc::new(ExecSessionManager::default());
        let session = Arc::new(ExecSession::new("server"));
        session.data.lock().unwrap().stdout.append(b"0123456789");
        manager.retain(&session).unwrap();
        let read = |cursor: u64| Operation {
            server_id: "server".into(),
            session_id: session.id.clone(),
            session_action: "read".into(),
            stdout_cursor: cursor,
            ..Default::default()
        };
        let first = manager.operate(&read(0), &None).unwrap();
        let second = manager.operate(&read(5), &None).unwrap();
        assert_eq!(first["stdout"], "0123456789");
        assert_eq!(second["stdout"], "56789");
        assert_eq!(first["next_stdout_cursor"], 10);
        assert_eq!(second["next_stdout_cursor"], 10);

        let waiting = {
            let manager = manager.clone();
            let mut op = read(10);
            op.wait_secs = 2;
            std::thread::spawn(move || manager.operate(&op, &None))
        };
        std::thread::sleep(Duration::from_millis(50));
        let started = Instant::now();
        let immediate = manager.operate(&read(10), &None).unwrap();
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(immediate["status"], "running");
        session.finish("exited", Some(0), None);
        assert_eq!(waiting.join().unwrap().unwrap()["status"], "exited");
    }

    #[test]
    fn waiting_reader_wakes_on_output_and_on_completion() {
        let session = Arc::new(ExecSession::new("server"));
        let writer = session.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            writer.data.lock().unwrap().stderr.append(b"error");
            writer.changed.notify_all();
        });
        session.wait(0, 0, Duration::from_secs(2));
        thread.join().unwrap();
        assert_eq!(session.snapshot(0, 0, CAPACITY).unwrap()["stderr"], "error");
        let writer = session.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            writer.finish("disconnected", None, Some("network lost".into()));
        });
        session.wait(0, 5, Duration::from_secs(2));
        thread.join().unwrap();
        let final_result = session.snapshot(0, 5, CAPACITY).unwrap();
        assert_eq!(final_result["status"], "disconnected");
        assert!(final_result["exit_code"].is_null());
    }
}
