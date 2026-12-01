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

pub(crate) const CAPACITY: usize = 1024 * 1024;
const HEAD: usize = CAPACITY / 2;
const TAIL: usize = CAPACITY / 2;
pub(crate) const READ_BUDGET: usize = 32 * 1024;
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

/// One page of output. `next` is the absolute byte position after `text`;
/// `omitted` counts bytes skipped because they were already evicted.
pub(crate) struct Chunk {
    pub(crate) text: String,
    pub(crate) next: u64,
    pub(crate) omitted: u64,
}

/// Keeps the first and the last half of the capacity, dropping the middle.
#[derive(Default)]
pub(crate) struct Buffer {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    end: u64,
}
impl Buffer {
    pub(crate) fn append(&mut self, bytes: &[u8]) {
        self.end += bytes.len() as u64;
        let mut rest = bytes;
        if self.head.len() < HEAD {
            let take = (HEAD - self.head.len()).min(rest.len());
            self.head.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
        }
        if !rest.is_empty() {
            self.tail.extend(rest);
            let excess = self.tail.len().saturating_sub(TAIL);
            self.tail.drain(..excess);
        }
    }
    fn tail_start(&self) -> u64 {
        self.end - self.tail.len() as u64
    }
    fn take(&self, start: usize, limit: usize, more: bool) -> Vec<u8> {
        let mut bytes: Vec<u8> = self.tail.iter().skip(start).take(limit).copied().collect();
        if more {
            bytes.truncate(valid_prefix(&bytes));
        }
        bytes
    }
    pub(crate) fn read(&self, cursor: u64, limit: usize, finished: bool) -> Chunk {
        let head_end = self.head.len() as u64;
        let tail_start = self.tail_start();
        let mut pos = cursor.min(self.end);
        let mut budget = limit;
        let mut text = String::new();
        if pos < head_end && budget > 0 {
            let start = pos as usize;
            let take = ((head_end - pos) as usize).min(budget);
            let mut bytes = self.head[start..start + take].to_vec();
            if !finished || pos + (take as u64) < self.end {
                bytes.truncate(valid_prefix(&bytes));
            }
            budget -= bytes.len();
            pos += bytes.len() as u64;
            text.push_str(&String::from_utf8_lossy(&bytes));
        }
        let mut omitted = 0;
        if budget > 0 && pos >= head_end && pos < self.end {
            if pos < tail_start {
                omitted = tail_start - pos;
                pos = tail_start;
            }
            if omitted > 0 {
                mark_omitted(&mut text, omitted);
            }
            let start = (pos - tail_start) as usize;
            let take = ((self.end - pos) as usize).min(budget);
            let bytes = self.take(start, take, !finished || pos + (take as u64) < self.end);
            pos += bytes.len() as u64;
            text.push_str(&String::from_utf8_lossy(&bytes));
        }
        Chunk {
            text,
            next: pos,
            omitted,
        }
    }
    /// Last `bytes` bytes of the whole output, spanning the head boundary when needed.
    fn tail_bytes(&self, bytes: usize) -> Vec<u8> {
        let start = self.end - (bytes as u64).min(self.end);
        let tail_start = self.tail_start();
        if start >= tail_start {
            self.tail
                .iter()
                .skip((start - tail_start) as usize)
                .copied()
                .collect()
        } else {
            let mut out = self.head[(start as usize)..].to_vec();
            out.extend(self.tail.iter().copied());
            out
        }
    }
    /// Keeps the head and the tail of the whole output within one page budget.
    pub(crate) fn head_tail(&self, limit: usize) -> Chunk {
        if self.end <= limit as u64 {
            return self.read(0, limit, true);
        }
        let mut head = self.head[..(limit / 2).min(self.head.len())].to_vec();
        head.truncate(valid_prefix(&head));
        let tail = self.tail_bytes(limit - head.len());
        let tail = &tail[skip_partial_start(&tail)..];
        let omitted = self.end - head.len() as u64 - tail.len() as u64;
        let mut text = String::from_utf8_lossy(&head).into_owned();
        mark_omitted(&mut text, omitted);
        text.push_str(&String::from_utf8_lossy(tail));
        Chunk {
            text,
            next: self.end,
            omitted,
        }
    }
}

fn mark_omitted(text: &mut String, bytes: u64) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&format!("[... {bytes} bytes omitted ...]\n"));
}

/// Length of the longest prefix that ends on a UTF-8 character boundary.
fn valid_prefix(bytes: &[u8]) -> usize {
    let mut checked = 0;
    while let Err(e) = std::str::from_utf8(&bytes[checked..]) {
        match e.error_len() {
            Some(n) => checked += e.valid_up_to() + n,
            None => return checked + e.valid_up_to(),
        }
    }
    bytes.len()
}

/// Number of leading bytes that continue a character started before the slice.
fn skip_partial_start(bytes: &[u8]) -> usize {
    let mut skip = 0;
    while skip < bytes.len().min(3) && (bytes[skip] & 0xC0) == 0x80 {
        skip += 1;
    }
    skip
}

pub(crate) struct Data {
    pub(crate) output: Buffer,
    pub(crate) status: &'static str,
    pub(crate) exit_code: Option<i32>,
    pub(crate) error: Option<String>,
    pub(crate) finished: Option<Instant>,

    pub(crate) submitted: bool,
    pub(crate) hidden: bool,
    pub(crate) close: bool,
    pub(crate) decided: bool,
}
impl Default for Data {
    fn default() -> Self {
        Self {
            output: Buffer::default(),
            status: "running",
            exit_code: None,
            error: None,
            finished: None,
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
        json!({"session_id":self.id,"server_id":self.server_id,"server_name":self.server_name,"command":self.command,"source":self.source,"created_at":self.created_at,"status":d.status,"exit_code":d.exit_code,"error":d.error,"duration_ms":elapsed.as_millis() as u64,"output_end_cursor":d.output.end,"connection":*self.connection.lock().unwrap()})
    }
    fn page(&self, d: &Data, chunk: Chunk) -> Value {
        json!({"session_id":self.id,"server_id":self.server_id,"created_at":self.created_at,"status":d.status,"exit_code":d.exit_code,"error":d.error,"closing":d.close,
            "output":chunk.text,"cursor":chunk.next,"end_cursor":d.output.end,"omitted":chunk.omitted,
            "has_more":chunk.next < d.output.end,
            "connection":*self.connection.lock().unwrap()})
    }
    pub(crate) fn snapshot(&self, cursor: u64, limit: usize) -> Result<Value> {
        let d = self.data.lock().unwrap();
        anyhow::ensure!(
            cursor <= d.output.end,
            "INVALID_ARGUMENT: cursor exceeds received output"
        );
        let chunk = d.output.read(cursor, limit, d.status != "running");
        Ok(self.page(&d, chunk))
    }
    /// Final result of a command that is no longer readable: head and tail in one page.
    pub(crate) fn final_view(&self, limit: usize) -> Result<Value> {
        let d = self.data.lock().unwrap();
        let chunk = d.output.head_tail(limit);
        Ok(self.page(&d, chunk))
    }
    fn wait(&self, cursor: u64, duration: Duration) {
        let d = self.data.lock().unwrap();
        let _ = self
            .changed
            .wait_timeout_while(d, duration, |d| {
                d.status == "running" && !d.close && d.output.end == cursor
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
                None => d.status == "running" || session.started.elapsed() < RETENTION,
            }
        });
    }

    pub(crate) fn register(&self, session: &Arc<ExecSession>) {
        self.sessions
            .lock()
            .unwrap()
            .insert(session.id.clone(), session.clone());
    }

    /// Makes a retained session visible to `list` and `exec_session`.
    pub(crate) fn publish(&self, session: &Arc<ExecSession>) {
        session.data.lock().unwrap().hidden = false;
        self.register(session);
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
            let value = session.snapshot(op.cursor, limit)?;
            if value["status"] != "running"
                || value["closing"] == true
                || value["cursor"] != op.cursor
                || Instant::now() >= deadline
            {
                send_progress(progress, &session, op.cursor);
                return Ok(value);
            }
            session.wait(
                value["end_cursor"].as_u64().unwrap(),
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

pub(crate) fn send_progress(progress: &Progress, session: &ExecSession, cursor: u64) -> u64 {
    if let Some(tx) = progress {
        if let Ok(value) = session.snapshot(cursor, 8192) {
            if value["cursor"] != cursor {
                let next = value["cursor"].as_u64().unwrap();
                if tx.try_send(value).is_ok() {
                    return next;
                }
            }
        }
    }
    cursor
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(chunk: &Chunk) -> &str {
        &chunk.text
    }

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
    fn foreground_session_stays_hidden_until_it_is_published() {
        let manager = ExecSessionManager::default();
        let session = Arc::new(ExecSession::new("server"));
        session.data.lock().unwrap().hidden = true;
        manager.register(&session);
        assert!(manager.list().is_empty());
        manager.publish(&session);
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
            .output
            .append(&vec![b'x'; 70 * 1024]);
        let session = Arc::new(item);
        manager.publish(&session);
        let list = manager.list();
        assert_eq!(list[0]["command"], "tail -f /var/log/app.log");
        assert_eq!(list[0]["server_name"], "Production");
        assert_eq!(list[0]["output_end_cursor"], 70 * 1024);
        assert!(list[0].get("output").is_none());
        let op = Operation {
            server_id: "server".into(),
            session_id: session.id.clone(),
            session_action: "read".into(),
            ..Default::default()
        };
        let first = manager.operate_desktop(&op).unwrap();
        assert_eq!(first["output"].as_str().unwrap().len(), 64 * 1024);
        assert_eq!(first["has_more"], true);
        let second = manager
            .operate_desktop(&Operation {
                cursor: first["cursor"].as_u64().unwrap(),
                ..op.clone()
            })
            .unwrap();
        assert_eq!(second["output"].as_str().unwrap().len(), 6 * 1024);
        assert_eq!(second["has_more"], false);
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
        assert!(closed.get("output").is_none());
    }

    #[test]
    fn buffer_keeps_head_and_tail_and_reports_omitted_bytes() {
        let mut buffer = Buffer::default();
        buffer.append(&vec![b'a'; HEAD + 123]);
        buffer.append(&vec![b'b'; TAIL + 7]);
        let chunk = buffer.read(0, CAPACITY, true);
        assert!(chunk.text.starts_with('a'));
        assert!(chunk.text.ends_with('b'));
        assert_eq!(chunk.omitted, 130);
        assert!(chunk.text.contains("[... 130 bytes omitted ...]"));
        assert_eq!(chunk.next, buffer.end);
        assert_eq!(buffer.head.len(), HEAD);
        assert_eq!(buffer.tail.len(), TAIL);
        assert!(buffer.end > CAPACITY as u64);
    }

    #[test]
    fn buffer_does_not_repeat_or_lose_bytes_below_capacity() {
        let mut buffer = Buffer::default();
        let expected: String = "0123456789".repeat(1000);
        for chunk in expected.as_bytes().chunks(777) {
            buffer.append(chunk);
        }
        let mut cursor = 0;
        let mut collected = String::new();
        loop {
            let chunk = buffer.read(cursor, 1024, true);
            collected.push_str(&chunk.text);
            if chunk.next == cursor {
                break;
            }
            cursor = chunk.next;
        }
        assert_eq!(collected, expected);
        assert_eq!(cursor, expected.len() as u64);
    }

    #[test]
    fn unicode_split_across_reads_is_not_replaced_or_lost() {
        let mut buffer = Buffer::default();
        let bytes = "中🙂".as_bytes();
        buffer.append(&bytes[..5]);
        let chunk = buffer.read(0, CAPACITY, false);
        assert_eq!((text(&chunk), chunk.next), ("中", 3));
        buffer.append(&bytes[5..]);
        let chunk = buffer.read(3, CAPACITY, false);
        assert_eq!((text(&chunk), chunk.next), ("🙂", 7));
        let chunk = buffer.read(0, 5, true);
        assert_eq!((text(&chunk), chunk.next), ("中", 3));
    }

    #[test]
    fn retention_limits_expiry_and_server_isolation() {
        let manager = ExecSessionManager::default();
        let sessions: Vec<_> = (0..4)
            .map(|_| Arc::new(ExecSession::new("server")))
            .collect();
        for session in &sessions {
            manager.publish(session);
        }
        assert!(manager.get("other", &sessions[0].id).is_err());
        sessions[0].finish("exited", Some(7), None);
        assert!(manager.get("server", &sessions[0].id).is_ok());
        sessions[0].data.lock().unwrap().finished = Some(Instant::now() - RETENTION);
        manager.prune_expired();
        assert!(manager.get("server", &sessions[0].id).is_err());
        assert!(ExecSessionManager::default()
            .get("server", &sessions[1].id)
            .is_err());
    }

    #[test]
    fn six_running_sessions_coexist_without_a_separate_quota() {
        let manager = ExecSessionManager::default();
        let sessions: Vec<_> = (0..6)
            .map(|_| Arc::new(ExecSession::new("server")))
            .collect();
        for session in &sessions {
            manager.publish(session);
        }
        assert_eq!(manager.active_count("server"), 6);
        assert_eq!(manager.list().len(), 6);
    }

    #[test]
    fn mcp_reads_stay_within_the_page_budget() {
        let manager = ExecSessionManager::default();
        let session = Arc::new(ExecSession::new("server"));
        session
            .data
            .lock()
            .unwrap()
            .output
            .append(&vec![b'o'; READ_BUDGET * 2]);
        manager.publish(&session);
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
        assert_eq!(value["output"].as_str().unwrap().len(), READ_BUDGET);
        assert_eq!(value["cursor"], READ_BUDGET as u64);
        assert_eq!(value["has_more"], true);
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
            .output
            .append(expected.as_bytes());
        manager.publish(&session);
        let mut cursor = 0;
        let mut collected = String::new();
        loop {
            let value = manager
                .operate(
                    &Operation {
                        server_id: "server".into(),
                        session_id: session.id.clone(),
                        session_action: "read".into(),
                        cursor,
                        ..Default::default()
                    },
                    &None,
                )
                .unwrap();
            collected.push_str(value["output"].as_str().unwrap());
            cursor = value["cursor"].as_u64().unwrap();
            if value["has_more"] != true {
                break;
            }
        }
        assert_eq!(collected, expected);
        assert_eq!(cursor, expected.len() as u64);
    }

    #[test]
    fn overwritten_history_keeps_head_and_tail_behind_the_reported_cursor() {
        let manager = ExecSessionManager::default();
        let session = Arc::new(ExecSession::new("server"));
        session
            .data
            .lock()
            .unwrap()
            .output
            .append(&vec![b'a'; CAPACITY + 100]);
        manager.publish(&session);
        let read = |cursor: u64| Operation {
            server_id: "server".into(),
            session_id: session.id.clone(),
            session_action: "read".into(),
            cursor,
            ..Default::default()
        };
        let mut cursor = 0;
        let mut output = String::new();
        let mut omitted = 0;
        loop {
            let value = manager.operate(&read(cursor), &None).unwrap();
            output.push_str(value["output"].as_str().unwrap());
            omitted += value["omitted"].as_u64().unwrap();
            cursor = value["cursor"].as_u64().unwrap();
            if value["has_more"] != true {
                break;
            }
        }
        assert_eq!(omitted, 100);
        assert!(output.contains("[... 100 bytes omitted ...]"));
        assert!(output.starts_with('a'));
        assert!(output.ends_with('a'));
        assert_eq!(cursor, CAPACITY as u64 + 100);
    }

    #[test]
    fn final_view_keeps_head_and_tail_within_one_page() {
        let session = ExecSession::new("server");
        session
            .data
            .lock()
            .unwrap()
            .output
            .append(&vec![b'a'; 3000]);
        session.data.lock().unwrap().output.append(b"END");
        let value = session.final_view(1024).unwrap();
        let output = value["output"].as_str().unwrap();
        assert!(output.starts_with(&"a".repeat(512)));
        assert!(output.ends_with("END"));
        assert_eq!(value["omitted"], 3003 - 1024);
        assert_eq!(value["cursor"], 3003);
        assert_eq!(value["has_more"], false);
        assert!(value["status"].is_string());
    }

    #[test]
    fn cursor_inside_the_omitted_region_skips_to_the_retained_tail() {
        let mut buffer = Buffer::default();
        buffer.append(&vec![b'h'; HEAD]);
        buffer.append(&vec![b'm'; TAIL]);
        buffer.append(&vec![b't'; TAIL]);
        let chunk = buffer.read(HEAD as u64, CAPACITY, true);
        let marker = "[... 524288 bytes omitted ...]\n";
        assert!(chunk.text.starts_with(marker));
        assert_eq!(chunk.text.len(), marker.len() + TAIL);
        assert!(chunk.text.ends_with(&"t".repeat(64)));
        assert_eq!(chunk.omitted, TAIL as u64);
        assert_eq!(chunk.next, buffer.end);
    }

    #[test]
    fn close_returns_only_the_close_result() {
        let manager = ExecSessionManager::default();
        let session = Arc::new(ExecSession::new("server"));
        session.data.lock().unwrap().output.append(b"already read");
        manager.publish(&session);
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
        assert!(value.get("output").is_none());
    }

    #[test]
    fn close_reports_the_state_the_worker_verified() {
        let manager = ExecSessionManager::default();
        let session = Arc::new(ExecSession::new("server"));
        manager.publish(&session);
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
        manager.publish(&session);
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
        manager.publish(&session);
        manager.close_server("server");
        let data = session.data.lock().unwrap();
        assert!(data.close);
        assert_eq!(data.status, "running");
    }

    #[test]
    fn concurrent_readers_keep_independent_cursors_and_waiting_does_not_block() {
        let manager = Arc::new(ExecSessionManager::default());
        let session = Arc::new(ExecSession::new("server"));
        session.data.lock().unwrap().output.append(b"0123456789");
        manager.publish(&session);
        let read = |cursor: u64| Operation {
            server_id: "server".into(),
            session_id: session.id.clone(),
            session_action: "read".into(),
            cursor,
            ..Default::default()
        };
        let first = manager.operate(&read(0), &None).unwrap();
        let second = manager.operate(&read(5), &None).unwrap();
        assert_eq!(first["output"], "0123456789");
        assert_eq!(second["output"], "56789");
        assert_eq!(first["cursor"], 10);
        assert_eq!(second["cursor"], 10);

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
            writer.data.lock().unwrap().output.append(b"error");
            writer.changed.notify_all();
        });
        session.wait(0, Duration::from_secs(2));
        thread.join().unwrap();
        assert_eq!(session.snapshot(0, CAPACITY).unwrap()["output"], "error");
        let writer = session.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            writer.finish("disconnected", None, Some("network lost".into()));
        });
        session.wait(5, Duration::from_secs(2));
        thread.join().unwrap();
        let final_result = session.snapshot(5, CAPACITY).unwrap();
        assert_eq!(final_result["status"], "disconnected");
        assert!(final_result["exit_code"].is_null());
    }
}
