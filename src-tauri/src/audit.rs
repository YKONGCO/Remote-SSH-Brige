use crate::{
    model::{
        Audit, AuditEventKind, AuditInput, AuditOutcome, AuditResponse, FileRequest, Operation,
        Server,
    },
    state::AppState,
};
use anyhow::{Context, Result};
use serde_json::{json, Value};

pub fn capture(op: &Operation) -> AuditInput {
    let mut truncated = false;
    let mut text = |value: &str| {
        let mut end = value.len().min(16384);
        while !value.is_char_boundary(end) {
            end -= 1;
        }
        truncated |= end < value.len();
        json!(&value[..end])
    };
    let mut args = json!({"server_id": text(&op.server_id)});
    let mut tool = op.kind.as_str();
    match op.kind.as_str() {
        kind if kind.starts_with("port_forward_") => {
            tool = "port_forward";
            args["action"] = json!(kind.trim_start_matches("port_forward_"));
            if kind == "port_forward_open" {
                args["local_port"] = json!(op.local_port);
                args["remote_host"] = text(&op.remote_host);
                args["remote_port"] = json!(op.remote_port);
            } else if kind != "port_forward_list" {
                args["tunnel_id"] = text(&op.tunnel_id);
            }
        }
        "list_servers" => {
            args = json!({});
        }
        "server_notes" => {
            // Notes are local application data; never persist their body in the audit log.
            args = json!({"server_id": text(&op.server_id)});
        }
        "list_terminals" => {
            tool = "terminal";
            args = json!({"action":"list"});
        }
        "exec" => {
            args["command"] = text(&op.command);
            if !op.workdir.is_empty() {
                args["workdir"] = text(&op.workdir);
            }
        }
        "exec_session" => {
            args["action"] = text(&op.session_action);
            if op.session_action != "list" {
                args["session_id"] = text(&op.session_id);
            }
            if op.session_action == "read" {
                args["cursor"] = json!(op.cursor);
                args["wait_secs"] = json!(op.wait_secs);
            }
        }
        "upload_file" | "download_file" => {
            if let Some(spec) = &op.transfer_request {
                args["local_path"] = text(&spec.local_path);
                args["remote_path"] = text(&spec.remote_path);
                args["overwrite"] = json!(spec.overwrite);
            }
        }
        "transfer" => {
            args["action"] = text(&op.transfer_action);
            if op.transfer_action != "list" {
                args["transfer_id"] = text(&op.transfer_id);
            }
            if op.transfer_action == "read" {
                args["version"] = json!(op.version);
                args["wait_secs"] = json!(op.wait_secs);
            }
        }
        kind if kind.starts_with("terminal_") => {
            tool = "terminal";
            args["action"] = json!(kind.trim_start_matches("terminal_"));
            if kind != "terminal_open" {
                args["session_id"] = text(&op.session_id);
            }
            if matches!(kind, "terminal_open" | "terminal_resize") {
                args["cols"] = json!(op.cols);
                args["rows"] = json!(op.rows);
            }
            if kind == "terminal_read" {
                args["cursor"] = json!(op.cursor);
            }
            if kind == "terminal_write" {
                args["content_bytes"] = json!(op.content.len());
                args["content_omitted"] = json!(true);
            }
        }
        _ => {
            args["path"] = text(&op.path);
            if !op.target.is_empty() {
                args["target"] = text(&op.target);
            }
            if let Some(request) = &op.file_request {
                match request {
                    FileRequest::Preview => {
                        args["preview"] = json!(true);
                        args["preview_limit_bytes"] = json!(crate::files::PREVIEW_BYTES);
                    }
                    FileRequest::Read { offset, limit, .. }
                    | FileRequest::List { offset, limit, .. } => {
                        args["offset"] = json!(offset);
                        args["limit"] = json!(limit);
                    }
                    FileRequest::Remove {
                        recursive,
                        missing_ok,
                    } => {
                        args["recursive"] = json!(recursive);
                        args["missing_ok"] = json!(missing_ok);
                    }
                    FileRequest::Write {
                        mode,
                        create_parents,
                    } => {
                        args["mode"] = json!(mode);
                        args["create_parents"] = json!(create_parents);
                    }
                    FileRequest::Edit { edits } => {
                        args["edit_count"] = json!(edits.len());
                        args["old_text_bytes"] =
                            json!(edits.iter().map(|edit| edit.old_text.len()).sum::<usize>());
                        args["new_text_bytes"] =
                            json!(edits.iter().map(|edit| edit.new_text.len()).sum::<usize>());
                        args["content_omitted"] = json!(true);
                    }
                }
            }
            if matches!(op.kind.as_str(), "write_file" | "upload") {
                args["content_bytes"] = json!(op.content.len());
                args["content_omitted"] = json!(true);
            }
        }
    }
    let mut data = json!({"tool":tool,"arguments":args});
    let encoded = data.to_string();
    if encoded.len() > 65536 {
        let mut end = 65536;
        while !encoded.is_char_boundary(end) {
            end -= 1;
        }
        data = json!({"preview": &encoded[..end]});
        truncated = true;
    }
    AuditInput { data, truncated }
}

pub fn log(
    state: &AppState,
    server: &Server,
    source: &str,
    op: &Operation,
    result: &Result<Value>,
    elapsed: u64,
) -> Result<()> {
    let event_kind = if op.kind == "exec_session" && op.session_action == "finish" {
        AuditEventKind::ExecSessionFinished
    } else {
        AuditEventKind::ToolCall
    };
    log_event(state, server, source, op, result, elapsed, event_kind)
}

pub fn log_event(
    state: &AppState,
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
    } else if op.kind == "exec" || (op.kind.starts_with("security_") && !op.command.is_empty()) {
        op.command.chars().take(1000).collect()
    } else {
        if op.kind == "exec_session" {
            op.session_id.clone()
        } else {
            op.path.clone()
        }
    };
    let (outcome, reason_code, related_id) = classify_audit(op, result, event_kind);
    let mut entry = Audit {
        id: String::new(),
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
    for _ in 0..crate::id::MAX_ATTEMPTS {
        entry.id = crate::id::generate();
        let inserted = state
            .database
            .lock()
            .unwrap()
            .insert_audit(&entry)
            .context("Cannot write audit record to SQLite")?;
        if inserted {
            let mut audits = state.audit.lock().unwrap();
            audits.push(entry);
            if audits.len() > 500 {
                audits.remove(0);
            }
            return Ok(());
        }
    }
    anyhow::bail!("Cannot allocate a unique audit ID");
}

fn audit_related_id(op: &Operation, result: &Result<Value>) -> Option<String> {
    if !op.session_id.is_empty() {
        return Some(op.session_id.clone());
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
            // A handed-off command may already have exited: its real state wins over
            // the fact that a session id is present.
            match value["status"].as_str() {
                Some("disconnected") => {
                    return (AuditOutcome::Unknown, Some("SSH_DISCONNECTED".into()))
                }
                Some("closed") => return (AuditOutcome::Cancelled, Some("SESSION_CLOSED".into())),
                _ => {}
            }
            if let Some(signal) = value["exit_signal"].as_str() {
                return (AuditOutcome::NonzeroExit, Some(signal.to_owned()));
            }
            if let Some(code) = value["exit_code"].as_i64() {
                return if code == 0 {
                    (AuditOutcome::Success, None)
                } else {
                    (AuditOutcome::NonzeroExit, Some(format!("EXIT_{code}")))
                };
            }
            if value.get("session_id").is_some() && value["status"] == "running" {
                (AuditOutcome::Running, None)
            } else {
                (AuditOutcome::Success, None)
            }
        }
        "exec_session" => match value["status"].as_str() {
            Some("failed") => (AuditOutcome::Failed, Some("SESSION_FAILED".into())),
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
            let code = crate::error::error_code(error);
            let details = error
                .downcast_ref::<crate::error::OperationError>()
                .and_then(|error| error.details.as_ref());
            let outcome = if details.is_some_and(|details| details["outcome_unknown"] == true)
                || code == "SSH_DISCONNECTED"
                || code == "COMMIT_STATUS_UNKNOWN"
            {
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
            AuditEventKind::ExecSessionFinished => match value["status"].as_str() {
                Some("exited") => {
                    if let Some(signal) = value["exit_signal"].as_str() {
                        return (
                            AuditOutcome::NonzeroExit,
                            Some(signal.to_owned()),
                            related_id,
                        );
                    }
                    match value["exit_code"].as_i64() {
                        Some(0) => (AuditOutcome::Success, None),
                        Some(code) => (AuditOutcome::NonzeroExit, Some(format!("EXIT_{code}"))),
                        None => (AuditOutcome::Unknown, Some("EXIT_UNKNOWN".into())),
                    }
                }
                Some("closed") => (AuditOutcome::Cancelled, Some("SESSION_CLOSED".into())),
                Some("disconnected") => {
                    (AuditOutcome::Unknown, Some("SESSION_DISCONNECTED".into()))
                }
                _ => (
                    AuditOutcome::Unknown,
                    Some("SESSION_OUTCOME_UNKNOWN".into()),
                ),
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
    if event_kind == AuditEventKind::ExecSessionFinished {
        return match outcome {
            AuditOutcome::Success => format!("执行会话 {}: 正常结束", op.session_id),
            AuditOutcome::NonzeroExit => match exit_of(result) {
                Some(code) => format!("执行会话 {}: 非零退出 (Exit {code})", op.session_id),
                None => format!("执行会话 {}: 未能正常退出", op.session_id),
            },
            AuditOutcome::Cancelled => format!("执行会话 {}: 已关闭", op.session_id),
            AuditOutcome::Unknown => format!("执行会话 {}: 结果未知", op.session_id),
            _ => format!("执行会话 {}: 失败", op.session_id),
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
        Ok(v) if op.kind == "exec" && v.get("session_id").is_some() => {
            format!("已转入执行会话: {}", v["session_id"])
        }
        Ok(v) if op.kind == "exec_session" => match op.session_action.as_str() {
            "read" => match (v["status"].as_str(), v["exit_code"].as_i64()) {
                (Some("exited"), Some(code)) if code != 0 => {
                    format!("执行会话 {}: 已读取 · Exit {code}", op.session_id)
                }
                (Some("disconnected"), _) => {
                    format!("执行会话 {}: 已读取 · 结果未知", op.session_id)
                }
                _ => format!("执行会话 {}: 已读取", op.session_id),
            },
            "close" => format!("执行会话 {}: 已关闭", op.session_id),
            _ => format!("执行会话 {}: {}", op.session_id, v["status"]),
        },
        Ok(v) if op.kind == "transfer" && op.transfer_action != "list" => {
            format!("Transfer {}: {}", op.transfer_id, v["status"])
        }
        Ok(v) if matches!(op.kind.as_str(), "upload_file" | "download_file") => {
            format!("{}: {}", op.transfer_id, v["status"])
        }
        Ok(v) if op.kind == "exec" => match outcome {
            AuditOutcome::Success => "exit: 0".into(),
            AuditOutcome::NonzeroExit => match exit_of(result) {
                Some(code) => format!("非零退出: {code}"),
                None => match v["exit_signal"].as_str() {
                    Some(signal) => format!("被 {signal} 终止"),
                    None => "非零退出".into(),
                },
            },
            AuditOutcome::Unknown => "结果未知".into(),
            _ => "完成".into(),
        },
        Ok(_) if op.kind == "server_notes" => "服务器备注已更新".into(),
        Ok(_) => "完成".into(),
        Err(e) => match outcome {
            AuditOutcome::ActionRequired => "需要人工审批".into(),
            AuditOutcome::Rejected => "已拒绝，命令未执行".into(),
            AuditOutcome::Unknown => "结果未知".into(),
            AuditOutcome::Partial => format!(
                "部分完成: {}",
                crate::error::error_message(e)
                    .chars()
                    .take(1000)
                    .collect::<String>()
            ),
            _ => crate::error::error_message(e).chars().take(1000).collect(),
        },
    }
}

/// Exit code reported by an execution result, if it exited normally.
fn exit_of(result: &Result<Value>) -> Option<i64> {
    result
        .as_ref()
        .ok()
        .and_then(|value| value["exit_code"].as_i64())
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
            json!({"transfer_id":op.transfer_id,"server_id":op.server_id,"direction":if op.kind == "upload_file" {"upload"} else {"download"},"local_path":spec.map(|s| &s.local_path),"remote_path":spec.map(|s| &s.remote_path),"overwrite":spec.map(|s| s.overwrite),"status":"failed","transferred_bytes":0,"error":crate::error::error_response(e, op)})
        }
        Ok(value) if matches!(op.kind.as_str(), "upload_file" | "download_file") => {
            json!({"transfer_id":value["transfer_id"],"direction":value["direction"],"server_id":op.server_id,"local_path":value["local_path"],"remote_path":value["remote_path"],"overwrite":value["overwrite"],"status":value["status"],"total_bytes":value["total_bytes"],"transferred_bytes":value["transferred_bytes"],"created_at":value["created_at"],"finished_at":value["finished_at"],"elapsed_ms":value["elapsed_ms"],"retry_count":value["retry_count"],"resumed_bytes":value["resumed_bytes"],"sha256":value["sha256"],"group_id":value["group_id"],"phase":value["phase"],"error":value["error"]})
        }
        Err(error) => {
            let mut response = crate::error::error_response(error, op);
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
        Ok(value)
            if op.kind == "exec" || (op.kind == "exec_session" && op.session_action != "list") =>
        {
            let output = clip_text(
                value["output"].as_str().unwrap_or(""),
                16384,
                &mut truncated,
            );
            truncated |= value["has_more"].as_bool().unwrap_or(false)
                || value["omitted"].as_u64().is_some_and(|bytes| bytes > 0);
            json!({"output": output, "exit_code":value["exit_code"],"exit_signal":value["exit_signal"],"status":value["status"],"session_id":value["session_id"],"action":op.session_action,"error":value["error"],"cursor":value["cursor"]})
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
        input: Some(capture(op)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn mcp_queries_and_failed_reads_record_inputs_and_outputs() {
        use crate::{
            model::Server,
            state::{self, AppState},
        };
        let dir = tempfile::tempdir().unwrap();
        let app = AppState::open(dir.path().to_path_buf()).unwrap();
        app.config.lock().unwrap().servers.push(Server {
            id: "s".into(),
            mcp_permissions: Some(vec!["exec_session".into(), "transfer".into()]),
            ..Default::default()
        });
        for kind in ["exec_session", "transfer"] {
            let op = Operation {
                kind: kind.into(),
                server_id: "s".into(),
                session_action: "list".into(),
                transfer_action: "list".into(),
                ..Default::default()
            };
            state::execute(app.clone(), op, "mcp").await.unwrap();
        }
        let op = Operation {
            kind: "exec_session".into(),
            server_id: "s".into(),
            session_action: "read".into(),
            session_id: "session_missing".into(),
            cursor: 123,
            ..Default::default()
        };
        assert!(state::execute(app.clone(), op, "mcp").await.is_err());
        let audits = app.audit.lock().unwrap();
        assert_eq!(audits.len(), 3);
        assert!(audits[0].response.as_ref().unwrap().data["sessions"].is_array());
        assert!(audits[1].response.as_ref().unwrap().data["transfers"].is_array());
        let response = audits[2].response.as_ref().unwrap();
        assert_eq!(
            response.input.as_ref().unwrap().data["arguments"]["cursor"],
            123
        );
        assert_eq!(response.data["code"], "SESSION_NOT_FOUND");
        assert!(response.data["message"].is_string());
        assert!(response.data.get("error").is_none());
    }
    #[test]
    fn request_and_response_round_trip_sqlite_and_export() {
        use crate::{model::Server, state::AppState};
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::open(dir.path().to_path_buf()).unwrap();
        let op = Operation {
            kind: "exec".into(),
            server_id: "s".into(),
            command: format!("echo {}", "x".repeat(1200)),
            workdir: "/srv/app".into(),
            ..Default::default()
        };
        let server = Server {
            id: "s".into(),
            ..Default::default()
        };
        state
            .log(
                &server,
                "mcp",
                &op,
                &Ok(json!({"output":"test output","exit_code":0})),
                10,
            )
            .unwrap();
        let id = state.audit.lock().unwrap()[0].id.clone();
        let entry = state.audit_details(&id).unwrap();
        let response = entry.response.unwrap();
        assert_eq!(
            response.input.unwrap().data["arguments"]["command"],
            op.command
        );
        assert_eq!(response.data["output"], "test output");
        let db = crate::database::Database::open_reader(dir.path()).unwrap();
        let page = db.audit_page(&Default::default()).unwrap();
        assert!(page.entries[0].response.is_none());
        let mut output = Vec::new();
        db.export_audits(&Default::default(), &mut output).unwrap();
        let entries: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(
            entries[0]["response"]["input"]["data"]["arguments"]["workdir"],
            "/srv/app"
        );
        let legacy: crate::model::AuditResponse =
            serde_json::from_value(json!({"data":{"stdout":"old"},"truncated":false})).unwrap();
        assert!(legacy.input.is_none());
    }
    #[test]
    fn captures_long_commands_and_marks_utf8_safe_truncation() {
        let mut op = Operation {
            kind: "exec".into(),
            command: "echo hello".into(),
            workdir: "/srv/app".into(),
            ..Default::default()
        };
        let input = capture(&op);
        assert_eq!(input.data["arguments"]["command"], "echo hello");
        assert_eq!(input.data["arguments"]["workdir"], "/srv/app");
        assert!(!input.truncated);
        op.command = "中".repeat(10000);
        let input = capture(&op);
        assert!(input.truncated);
        assert!(input.data["arguments"]["command"].as_str().unwrap().len() <= 16384);
    }
    #[test]
    fn server_notes_input_never_contains_the_notes_body() {
        let op = Operation {
            kind: "server_notes".into(),
            server_id: "s".into(),
            content: "SECRET BODY".into(),
            ..Default::default()
        };
        let input = capture(&op);
        assert_eq!(input.data["arguments"]["server_id"], "s");
        assert!(!input.data.to_string().contains("SECRET"));
    }

    #[test]
    fn file_parameters_are_recorded_without_file_bodies() {
        let op = Operation {
            kind: "write_file".into(),
            content: "DO_NOT_STORE".into(),
            path: "/tmp/test".into(),
            file_request: Some(FileRequest::Write {
                mode: Default::default(),
                create_parents: false,
            }),
            ..Default::default()
        };
        let input = capture(&op);
        assert_eq!(input.data["arguments"]["mode"], "overwrite");
        assert_eq!(input.data["arguments"]["content_bytes"], 12);
        assert!(!input.data.to_string().contains("DO_NOT_STORE"));
    }
}
