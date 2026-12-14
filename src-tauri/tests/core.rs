use remote_ssh_brige_lib::{
    model::{Operation, Server},
    state::{execute, AppState},
};
fn workspace() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("remote-ssh-brige-test-{}", uuid::Uuid::new_v4()))
}

fn cleanup(dir: std::path::PathBuf) {
    let target = dir.canonicalize().unwrap();
    let temp = std::env::temp_dir().canonicalize().unwrap();
    assert!(target.starts_with(&temp));
    assert!(target
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("remote-ssh-brige-test-"));
    std::fs::remove_dir_all(target).unwrap();
}

fn persisted_audits(dir: &std::path::Path) -> Vec<remote_ssh_brige_lib::model::Audit> {
    remote_ssh_brige_lib::database::Database::open(dir)
        .unwrap()
        .recent_audits(10000)
        .unwrap()
}

fn server() -> Server {
    Server {
        name: "Integration host".into(),
        host: "127.0.0.1".into(),
        auth: "agent".into(),
        ..Default::default()
    }
}

#[test]
fn audit_recognizes_successful_port_forward_close_without_hiding_failures() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::open(dir.path().into()).unwrap();
    let saved = state.save_server(server(), None).unwrap();
    for (kind, status, success) in [
        ("port_forward_close", "closing", true),
        ("port_forward_close", "closed", true),
        ("port_forward_close", "failed", false),
        ("port_forward_close", "disconnected", false),
        ("port_forward_close", "cancelled", false),
        ("port_forward_open", "closed", false),
        ("exec_session", "failed", false),
        ("transfer", "cancelled", false),
    ] {
        let op = Operation {
            kind: kind.into(),
            tunnel_id: "closed-tunnel".into(),
            ..Default::default()
        };
        state
            .log(
                &saved,
                "mcp",
                &op,
                &Ok(serde_json::json!({"status":status,"error":null})),
                0,
            )
            .unwrap();
        let entry = state.audit.lock().unwrap().last().unwrap().clone();
        assert_eq!(entry.success, success, "{kind} {status}");
        assert_eq!(state.audit_details(&entry.id).unwrap().success, success);
    }
    let op = Operation {
        kind: "port_forward_close".into(),
        tunnel_id: "missing-tunnel".into(),
        ..Default::default()
    };
    state
        .log(
            &saved,
            "mcp",
            &op,
            &Err(anyhow::anyhow!("NOT_FOUND: Tunnel does not exist")),
            0,
        )
        .unwrap();
    assert!(!state.audit.lock().unwrap().last().unwrap().success);
}

#[test]
fn session_queries_succeed_independently_of_the_remote_task_outcome() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::open(dir.path().into()).unwrap();
    let saved = state.save_server(server(), None).unwrap();
    for (action, value, success, summary) in [
        (
            "read",
            serde_json::json!({"status":"exited","exit_code":1}),
            true,
            "已读取",
        ),
        (
            "read",
            serde_json::json!({"status":"disconnected","exit_code":null}),
            true,
            "已读取",
        ),
        (
            "close",
            serde_json::json!({"status":"closed","closed":true}),
            true,
            "已关闭",
        ),
        (
            "finish",
            serde_json::json!({"status":"exited","exit_code":1}),
            false,
            "非零退出",
        ),
        (
            "finish",
            serde_json::json!({"status":"exited","exit_code":0}),
            true,
            "正常结束",
        ),
        (
            "finish",
            serde_json::json!({"status":"disconnected","exit_code":null}),
            false,
            "结果未知",
        ),
    ] {
        let op = Operation {
            kind: "exec_session".into(),
            session_action: action.into(),
            session_id: "session_1".into(),
            ..Default::default()
        };
        state.log(&saved, "mcp", &op, &Ok(value), 5).unwrap();
        let entry = state.audit.lock().unwrap().last().unwrap().clone();
        assert_eq!(entry.success, success, "{action}");
        assert!(entry.summary.contains(summary), "{}", entry.summary);
        assert_eq!(entry.duration_ms, 5);
    }
    let op = Operation {
        kind: "exec_session".into(),
        session_action: "read".into(),
        session_id: "missing".into(),
        ..Default::default()
    };
    state
        .log(
            &saved,
            "mcp",
            &op,
            &Err(anyhow::anyhow!(
                "SESSION_NOT_FOUND: ExecSession does not exist"
            )),
            5,
        )
        .unwrap();
    assert!(!state.audit.lock().unwrap().last().unwrap().success);
}

#[test]
fn audit_outcome_filters_separate_failures_from_nonzero_exits_and_rejections() {
    use remote_ssh_brige_lib::database::AuditQuery;
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::open(dir.path().into()).unwrap();
    let saved = state.save_server(server(), None).unwrap();
    let exec = |command: &str| Operation {
        kind: "exec".into(),
        command: command.into(),
        ..Default::default()
    };
    state
        .log(
            &saved,
            "mcp",
            &exec("ok"),
            &Ok(serde_json::json!({"status":"exited","exit_code":0})),
            1,
        )
        .unwrap();
    state
        .log(
            &saved,
            "mcp",
            &exec("nonzero"),
            &Ok(serde_json::json!({"status":"exited","exit_code":1})),
            1,
        )
        .unwrap();
    state
        .log(
            &saved,
            "mcp",
            &exec("failed"),
            &Err(remote_ssh_brige_lib::error::error(
                "SSH_CONNECT_FAILED",
                "connection failed",
            )),
            1,
        )
        .unwrap();
    state
        .log(
            &saved,
            "mcp",
            &Operation {
                kind: "security_reject".into(),
                ..Default::default()
            },
            &Ok(serde_json::json!({})),
            0,
        )
        .unwrap();
    state
        .log(
            &saved,
            "mcp",
            &exec("partial"),
            &Err(remote_ssh_brige_lib::error::error_with_details(
                "IO_ERROR",
                "partial delete",
                serde_json::json!({"partial":true,"removed_entries":1}),
            )),
            1,
        )
        .unwrap();
    state
        .log(
            &saved,
            "mcp",
            &exec("unknown"),
            &Err(remote_ssh_brige_lib::error::error_with_details(
                "IO_ERROR",
                "write outcome unknown",
                serde_json::json!({"outcome_unknown":true}),
            )),
            1,
        )
        .unwrap();
    state
        .log_event(
            &saved,
            "mcp",
            &Operation {
                kind: "exec_session".into(),
                session_action: "finish".into(),
                session_id: "session_1".into(),
                ..Default::default()
            },
            &Ok(serde_json::json!({"status":"exited","exit_code":2})),
            10,
            remote_ssh_brige_lib::model::AuditEventKind::ExecSessionFinished,
        )
        .unwrap();
    let entries = state.audit.lock().unwrap().clone();
    let outcome = |detail: &str| {
        entries
            .iter()
            .find(|entry| entry.detail == detail)
            .map(|entry| entry.outcome)
            .unwrap()
    };
    assert_eq!(
        outcome("nonzero"),
        remote_ssh_brige_lib::model::AuditOutcome::NonzeroExit
    );
    assert_eq!(
        outcome("partial"),
        remote_ssh_brige_lib::model::AuditOutcome::Partial
    );
    assert_eq!(
        outcome("unknown"),
        remote_ssh_brige_lib::model::AuditOutcome::Unknown
    );
    assert_eq!(
        outcome("session_1"),
        remote_ssh_brige_lib::model::AuditOutcome::NonzeroExit
    );
    let total = |category: &str| {
        state
            .audit_page(&AuditQuery {
                category: category.into(),
                limit: 20,
                ..Default::default()
            })
            .unwrap()
            .total
    };
    assert_eq!(total("all"), 7);
    assert_eq!(total("failed"), 1);
    assert_eq!(total("nonzero"), 2);
    assert_eq!(total("security"), 1);
}

#[test]
fn update_flow_is_single_flight_and_reports_backend_mcp_state() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::open(dir.path().into()).unwrap();
    assert_eq!(
        state.update_status().phase,
        remote_ssh_brige_lib::model::UpdaterPhase::Idle
    );
    let status = state.begin_update().unwrap();
    assert_eq!(
        status.phase,
        remote_ssh_brige_lib::model::UpdaterPhase::Preparing
    );
    assert_eq!(status.mcp_active_requests, 0);
    assert!(state.begin_update().is_err());
    state.set_update_phase(remote_ssh_brige_lib::model::UpdaterPhase::Idle);
    assert_eq!(
        state.update_status().phase,
        remote_ssh_brige_lib::model::UpdaterPhase::Idle
    );
}

#[test]
fn audit_batch_delete_is_atomic_and_updates_pages_details_cache_and_restart() {
    use remote_ssh_brige_lib::database::{AuditDeleteRange, AuditQuery, DATABASE_FILE};
    let dir = workspace();
    let state = AppState::open(dir.clone()).unwrap();
    let saved = state.save_server(server(), None).unwrap();
    for index in 0..3 {
        state
            .log(
                &saved,
                "mcp",
                &Operation {
                    kind: "exec".into(),
                    command: format!("echo {index}"),
                    ..Default::default()
                },
                &Ok(serde_json::json!({"exit_code":0})),
                0,
            )
            .unwrap();
    }
    let ids: Vec<_> = state
        .audit
        .lock()
        .unwrap()
        .iter()
        .map(|entry| entry.id.clone())
        .collect();
    let connection = rusqlite::Connection::open(dir.join(DATABASE_FILE)).unwrap();
    connection
        .execute(
            "UPDATE audit_entries SET time='2026-11-01T12:00:00+08:00' WHERE id!=?1",
            [&ids[2]],
        )
        .unwrap();
    connection
        .execute(
            "UPDATE audit_entries SET time='2026-11-03T00:00:00+08:00' WHERE id=?1",
            [&ids[2]],
        )
        .unwrap();
    let range = AuditDeleteRange {
        start_time: "2026-11-01T00:00:00+08:00".into(),
        end_time: "2026-11-03T00:00:00+08:00".into(),
        upper: i64::MAX,
    };
    connection.execute_batch("CREATE TRIGGER reject_batch BEFORE DELETE ON audit_entries WHEN old.detail='echo 1' BEGIN SELECT RAISE(ABORT, 'locked'); END;").unwrap();
    assert!(state.delete_audits(&range).is_err());
    assert_eq!(state.audit.lock().unwrap().len(), 3);
    assert!(state.audit_details(&ids[0]).is_ok());
    connection
        .execute_batch("DROP TRIGGER reject_batch")
        .unwrap();
    assert_eq!(state.delete_audits(&range).unwrap(), 2);
    assert!(state
        .delete_audits(&AuditDeleteRange {
            start_time: String::new(),
            end_time: String::new(),
            upper: 0,
        })
        .is_err());
    assert_eq!(state.audit.lock().unwrap().len(), 1);
    assert!(state.audit_details(&ids[0]).is_err());
    assert_eq!(
        state
            .audit_page(&AuditQuery {
                limit: 50,
                ..Default::default()
            })
            .unwrap()
            .total,
        1
    );
    drop(connection);
    drop(state);
    let restored = AppState::open(dir.clone()).unwrap();
    assert_eq!(restored.audit.lock().unwrap().len(), 1);
    assert_eq!(restored.audit.lock().unwrap()[0].id, ids[2]);
    drop(restored);
    cleanup(dir);
}

#[test]
fn manual_path_updates_persist_and_clear_without_stale_server_values_overwriting_them() {
    use remote_ssh_brige_lib::model::LoginPathUpdate;
    let dir = workspace();
    let state = AppState::open(dir.clone()).unwrap();
    let saved = state
        .save_server_with_login_path(
            server(),
            None,
            Some(LoginPathUpdate {
                value: Some("/manual/bin:/usr/bin".into()),
            }),
        )
        .unwrap();
    assert_eq!(saved.login_path.as_deref(), Some("/manual/bin:/usr/bin"));
    assert!(saved.login_path_synced_at.is_none());
    let synced = state.store_login_path(&saved, "/synced".into()).unwrap();
    let edited = state
        .save_server_with_login_path(
            synced,
            None,
            Some(LoginPathUpdate {
                value: Some("/edited/a'b:$HOME/bin".into()),
            }),
        )
        .unwrap();
    assert!(edited.login_path_synced_at.is_none());
    assert_eq!(
        state.save_server(saved.clone(), None).unwrap().login_path,
        edited.login_path
    );
    for invalid in ["bad\0path".to_string(), "x".repeat(65537)] {
        assert!(state
            .save_server_with_login_path(
                saved.clone(),
                None,
                Some(LoginPathUpdate {
                    value: Some(invalid)
                })
            )
            .is_err());
        assert_eq!(
            state.server(&saved.id).unwrap().login_path,
            edited.login_path
        );
    }
    drop(state);
    let state = AppState::open(dir.clone()).unwrap();
    assert_eq!(
        state.server(&saved.id).unwrap().login_path,
        edited.login_path
    );
    let cleared = state
        .save_server_with_login_path(saved.clone(), None, Some(LoginPathUpdate { value: None }))
        .unwrap();
    assert!(cleared.login_path.is_none());
    assert!(cleared.login_path_synced_at.is_none());
    let mut moved = saved;
    moved.username = "other".into();
    let moved = state
        .save_server_with_login_path(
            moved,
            None,
            Some(LoginPathUpdate {
                value: Some("/old-host".into()),
            }),
        )
        .unwrap();
    assert!(moved.login_path.is_none());
    drop(state);
    cleanup(dir);
}

#[test]
fn login_path_persists_and_only_connection_identity_changes_clear_it() {
    let dir = workspace();
    let state = AppState::open(dir.clone()).unwrap();
    let saved = state.save_server(server(), None).unwrap();
    let synced = state
        .store_login_path(&saved, "/opt/venv/bin:/usr/bin".into())
        .unwrap();
    assert!(synced.login_path_synced_at.is_some());
    assert!(state.store_login_path(&saved, "/stale".into()).is_err());
    assert!(state.sync_login_path("missing").is_err());
    drop(state);
    let state = AppState::open(dir.clone()).unwrap();
    let loaded = state.server(&saved.id).unwrap();
    assert_eq!(loaded.login_path, synced.login_path);
    assert_eq!(loaded.login_path_synced_at, synced.login_path_synced_at);
    let mut renamed = loaded.clone();
    renamed.name = "Renamed".into();
    renamed.login_path = Some("/forged".into());
    assert_eq!(
        state.save_server(renamed, None).unwrap().login_path,
        synced.login_path
    );
    for field in ["host", "port", "username"] {
        let old = state.server(&saved.id).unwrap();
        let cached = if old.login_path.is_none() {
            state.store_login_path(&old, "/cached".into()).unwrap()
        } else {
            old
        };
        let mut changed = cached.clone();
        match field {
            "host" => changed.host = "localhost".into(),
            "port" => changed.port = 2222,
            _ => changed.username = "other".into(),
        }
        let result = state.save_server(changed, None).unwrap();
        assert!(result.login_path.is_none());
        assert!(result.login_path_synced_at.is_none());
        assert!(state.store_login_path(&cached, "/stale".into()).is_err());
    }
    drop(state);
    cleanup(dir);
}

#[test]
fn sqlite_v2_upgrades_and_supports_path_cache() {
    let dir = workspace();
    std::fs::create_dir_all(&dir).unwrap();
    let connection = rusqlite::Connection::open(dir.join("remote-desk.sqlite3")).unwrap();
    let schema = include_str!("../src/schema.sql")
        .replace("\r\n", "\n")
        .replace(
            "mcp_permissions_json TEXT,\n    login_path TEXT, login_path_synced_at TEXT",
            "mcp_permissions_json TEXT",
        );
    connection.execute_batch(&schema).unwrap();
    connection.pragma_update(None, "user_version", 2).unwrap();
    drop(connection);
    let state = AppState::open(dir.clone()).unwrap();
    let saved = state.save_server(server(), None).unwrap();
    assert!(saved.login_path.is_none());
    state.store_login_path(&saved, "/bin".into()).unwrap();
    drop(state);
    let state = AppState::open(dir.clone()).unwrap();
    assert_eq!(
        state.server(&saved.id).unwrap().login_path.as_deref(),
        Some("/bin")
    );
    drop(state);
    cleanup(dir);
}

#[test]
fn retired_preview_grant_is_removed_on_load_without_granting_text_reads() {
    let dir = workspace();
    let state = AppState::open(dir.clone()).unwrap();
    let saved = state.save_server(server(), None).unwrap();
    drop(state);
    let connection = rusqlite::Connection::open(dir.join("remote-desk.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE servers SET mcp_permissions_json=?1 WHERE id=?2",
            rusqlite::params![r#"["preview_file","terminal_read"]"#, saved.id],
        )
        .unwrap();
    drop(connection);
    let state = AppState::open(dir.clone()).unwrap();
    let loaded = state.server(&saved.id).unwrap();
    assert_eq!(loaded.mcp_permissions.as_ref().unwrap(), &["terminal_read"]);
    assert!(!loaded.permits_mcp("preview_file"));
    assert!(!loaded.permits_mcp("read_file"));
    assert!(loaded.permits_mcp("terminal_read"));
    state.save_server(loaded, None).unwrap();
    drop(state);
    cleanup(dir);
}

#[test]
fn granular_permissions_persist_and_invalid_grants_are_rejected() {
    let dir = workspace();
    let state = AppState::open(dir.clone()).unwrap();
    let saved = state.save_server(server(), None).unwrap();
    drop(state);
    let state = AppState::open(dir.clone()).unwrap();
    let mut updated = state.server(&saved.id).unwrap();
    updated.mcp_permissions = Some(vec!["read_file".into(), "terminal_read".into()]);
    state.save_server(updated, None).unwrap();
    drop(state);
    let state = AppState::open(dir.clone()).unwrap();
    let saved = state.server(&saved.id).unwrap();
    assert!(!saved.permits_mcp("upload"));
    assert!(!saved
        .mcp_permissions
        .as_ref()
        .unwrap()
        .iter()
        .any(|op| op == "upload"));
    assert!(saved.permits_mcp("read_file"));
    assert!(!saved.permits_mcp("exec"));
    assert!(saved.permits_mcp("terminal_read"));
    for denied in [
        "write_file",
        "remove_path",
        "download",
        "terminal_write",
        "terminal_open",
    ] {
        assert!(!saved.permits_mcp(denied));
    }
    for grant in ["invalid", "upload", "remove", "download", "mkdir", "rename"] {
        let mut invalid = saved.clone();
        invalid.mcp_permissions = Some(vec![grant.into()]);
        assert!(state.save_server(invalid, None).is_err());
    }
    let mut saved = state.server(&saved.id).unwrap();
    saved.mcp_enabled = false;
    let saved = state.save_server(saved, None).unwrap();
    drop(state);
    let state = AppState::open(dir.clone()).unwrap();
    assert!(state
        .server(&saved.id)
        .unwrap()
        .effective_mcp_permissions()
        .is_empty());
    drop(state);
    cleanup(dir);
}

#[tokio::test]
async fn granular_denials_are_enforced_before_network_and_survive_live_updates() {
    use remote_ssh_brige_lib::model::MCP_OPERATIONS;
    let dir = workspace();
    let state = AppState::open(dir.clone()).unwrap();
    let mut saved = state
        .save_server(
            Server {
                allow_write: true,
                allow_exec: true,
                allow_terminal: true,
                mcp_permissions: Some(vec![]),
                ..server()
            },
            None,
        )
        .unwrap();
    for operation in MCP_OPERATIONS
        .iter()
        .filter(|kind| **kind != "list_terminals")
    {
        let error = execute(
            state.clone(),
            Operation {
                server_id: saved.id.clone(),
                kind: (*operation).into(),
                ..Default::default()
            },
            "mcp",
        )
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains("not authorized"),
            "{operation}: {error}"
        );
    }
    saved.mcp_permissions = Some(vec!["read_file".into()]);
    state.save_server(saved.clone(), None).unwrap();
    saved.mcp_enabled = false;
    state.save_server(saved.clone(), None).unwrap();
    let error = execute(
        state.clone(),
        Operation {
            server_id: saved.id,
            kind: "read_file".into(),
            ..Default::default()
        },
        "mcp",
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("not authorized"));
    let audits = state.audit.lock().unwrap();
    assert!(audits.iter().all(|entry| !entry.success));
    assert!(audits.iter().any(|entry| entry.kind == "terminal_write"));
    drop(audits);
    drop(state);
    cleanup(dir);
}
#[test]
fn runtime_settings_persist_and_reject_invalid_updates() {
    use remote_ssh_brige_lib::model::RuntimeSettings;
    let dir = workspace();
    let maximum = RuntimeSettings {
        upload_limit_mib: 256,
        download_limit_mib: 256,
        ..Default::default()
    };
    assert!(maximum.validate().is_ok());
    assert_eq!(maximum.transfer_limit("upload"), 256 * 1024 * 1024);
    let state = AppState::open(dir.clone()).unwrap();
    assert_eq!(*state.settings.lock().unwrap(), RuntimeSettings::default());
    let settings = RuntimeSettings {
        close_to_tray: false,
        approval_timeout_secs: 15,
        command_policy: Some(remote_ssh_brige_lib::model::CommandPolicy {
            protected_commands: vec!["curl".into()],
            ..Default::default()
        }),
        upload_limit_mib: 123,
        download_limit_mib: 237,
        connect_timeout_secs: 12,
        io_timeout_secs: 60,
        command_wait_secs: 90,
        retain_exec_session: true,
        max_terminals: 4,
        ..Default::default()
    };
    let mut legacy_settings = serde_json::to_value(&settings).unwrap();
    legacy_settings
        .as_object_mut()
        .unwrap()
        .remove("approval_timeout_secs");
    assert_eq!(
        serde_json::from_value::<RuntimeSettings>(legacy_settings.clone())
            .unwrap()
            .approval_timeout_secs,
        120
    );
    legacy_settings
        .as_object_mut()
        .unwrap()
        .remove("retain_exec_session");
    assert!(
        !serde_json::from_value::<RuntimeSettings>(legacy_settings.clone())
            .unwrap()
            .retain_exec_session
    );
    legacy_settings
        .as_object_mut()
        .unwrap()
        .remove("close_to_tray");
    assert!(
        serde_json::from_value::<RuntimeSettings>(legacy_settings)
            .unwrap()
            .close_to_tray
    );
    state.save_settings(settings.clone()).unwrap();
    for invalid in [
        RuntimeSettings {
            approval_timeout_secs: 0,
            ..settings.clone()
        },
        RuntimeSettings {
            approval_timeout_secs: 121,
            ..settings.clone()
        },
        RuntimeSettings {
            upload_limit_mib: u64::MAX,
            ..settings.clone()
        },
        RuntimeSettings {
            download_limit_mib: u64::MAX,
            ..settings.clone()
        },
        RuntimeSettings {
            upload_limit_mib: remote_ssh_brige_lib::model::MAX_TRANSFER_MIB + 1,
            ..settings.clone()
        },
        RuntimeSettings {
            connect_timeout_secs: 121,
            ..settings.clone()
        },
        RuntimeSettings {
            io_timeout_secs: 0,
            ..settings.clone()
        },
        RuntimeSettings {
            command_wait_secs: 301,
            ..settings.clone()
        },
        RuntimeSettings {
            max_terminals: 0,
            ..settings.clone()
        },
    ] {
        assert!(state.save_settings(invalid).is_err());
    }
    assert_eq!(*state.settings.lock().unwrap(), settings);
    drop(state);
    let state = AppState::open(dir.clone()).unwrap();
    assert_eq!(*state.settings.lock().unwrap(), settings);
    drop(state);
    cleanup(dir);
}

#[tokio::test]
async fn transfer_limits_apply_to_desktop_and_mcp_before_network_access() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use remote_ssh_brige_lib::model::RuntimeSettings;
    let dir = workspace();
    let state = AppState::open(dir.clone()).unwrap();
    let saved = state
        .save_server(
            Server {
                allow_write: true,
                ..server()
            },
            None,
        )
        .unwrap();
    state
        .save_settings(RuntimeSettings {
            upload_limit_mib: 1,
            ..Default::default()
        })
        .unwrap();
    for source in ["desktop", "mcp"] {
        for kind in ["upload", "write_file"] {
            if source == "mcp" && kind == "upload" {
                continue;
            }
            let bytes = vec![b'x'; 1024 * 1024 + 1];
            let content = if kind == "upload" {
                STANDARD.encode(bytes)
            } else {
                String::from_utf8(bytes).unwrap()
            };
            let error = execute(
                state.clone(),
                Operation {
                    kind: kind.into(),
                    server_id: saved.id.clone(),
                    content,
                    path: "/oversize".into(),
                    ..Default::default()
                },
                source,
            )
            .await
            .unwrap_err();
            assert!(error.to_string().contains("1 MiB"), "{error}");
        }
    }
    drop(state);
    cleanup(dir);
}
#[test]
fn config_survives_restart_and_host_change_invalidates_trust() {
    let dir = workspace();
    let state = AppState::open(dir.clone()).unwrap();
    let saved = state.save_server(server(), None).unwrap();
    let mut trusted = saved.clone();
    trusted.fingerprint = "SHA256:known-host".into();
    state.save_server(trusted, None).unwrap();
    drop(state);
    let state = AppState::open(dir.clone()).unwrap();
    assert_eq!(
        state.server(&saved.id).unwrap().fingerprint,
        "SHA256:known-host"
    );
    let mut changed = state.server(&saved.id).unwrap();
    changed.port = 2222;
    assert!(state
        .save_server(changed, None)
        .unwrap()
        .fingerprint
        .is_empty());
    drop(state);
    cleanup(dir);
}
#[test]
fn corrupted_configuration_is_never_silently_replaced() {
    let dir = workspace();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("servers.json"), "invalid json").unwrap();
    assert!(AppState::open(dir.clone()).is_err());
    assert_eq!(
        std::fs::read_to_string(dir.join("servers.json")).unwrap(),
        "invalid json"
    );
    cleanup(dir);
}
#[tokio::test]
async fn mcp_permissions_are_denied_before_connecting_and_audited() {
    let dir = workspace();
    let state = AppState::open(dir.clone()).unwrap();
    let saved = state.save_server(server(), None).unwrap();
    for kind in [
        "exec",
        "write_file",
        "terminal_open",
        "terminal_read",
        "remove_path",
    ] {
        let result = execute(
            state.clone(),
            Operation {
                server_id: saved.id.clone(),
                kind: kind.into(),
                ..Default::default()
            },
            "mcp",
        )
        .await;
        assert!(result.unwrap_err().to_string().contains("not authorized"));
    }
    let logs = state.audit.lock().unwrap();
    assert_eq!(logs.len(), 5);
    assert!(logs.iter().all(|a| !a.success));
    drop(logs);
    drop(state);
    cleanup(dir);
}
#[tokio::test]
async fn disabled_host_is_blocked_and_sensitive_content_is_not_logged() {
    let dir = workspace();
    let state = AppState::open(dir.clone()).unwrap();
    let mut s = server();
    s.enabled = false;
    let saved = state.save_server(s, None).unwrap();
    let result = execute(
        state.clone(),
        Operation {
            server_id: saved.id,
            kind: "write_file".into(),
            path: "/secret".into(),
            content: "sensitive-file-content".into(),
            ..Default::default()
        },
        "mcp",
    )
    .await;
    assert!(result.is_err());
    let logs = serde_json::to_string(&persisted_audits(&dir)).unwrap();
    assert!(!logs.contains("sensitive-file-content"));
    assert!(logs.contains("/secret"));
    drop(state);
    cleanup(dir);
}

#[tokio::test]
async fn mcp_start_stop_and_restart_releases_listener() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = workspace();
    let state = AppState::open(dir.clone()).unwrap();
    remote_ssh_brige_lib::mcp::init_token(&state).unwrap();
    let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = reservation.local_addr().unwrap().port();
    drop(reservation);
    let first = remote_ssh_brige_lib::mcp::start(state.clone(), port)
        .await
        .unwrap();
    assert!(first.running);
    assert_eq!(first.host, "127.0.0.1");
    assert_eq!(first.token.len(), 64);
    assert!(remote_ssh_brige_lib::mcp::start(state.clone(), port)
        .await
        .is_err());
    let mut client = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    client.write_all(b"POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").await.unwrap();
    let mut response = String::new();
    client.read_to_string(&mut response).await.unwrap();
    assert!(response.starts_with("HTTP/1.1 401"));
    assert!(response.ends_with("Missing or invalid MCP bearer token"));
    drop(client);
    remote_ssh_brige_lib::mcp::stop(state.clone())
        .await
        .unwrap();
    assert!(!state.mcp.lock().unwrap().running);
    assert!(
        remote_ssh_brige_lib::mcp::start_on(state.clone(), port, "not-an-ip")
            .await
            .is_err()
    );
    assert!(!state.mcp.lock().unwrap().running);
    let second = remote_ssh_brige_lib::mcp::start_on(state.clone(), port, "0.0.0.0")
        .await
        .unwrap();
    assert_eq!(second.host, "0.0.0.0");
    // 重启 MCP 服务沿用应用级 Token，不再随服务启动重新生成。
    assert_eq!(first.token, second.token);
    for (credential, request_host, expected) in [
        ("invalid", "192.168.1.10", "HTTP/1.1 401"),
        (second.token.as_str(), "untrusted.example", "HTTP/1.1 403"),
        (second.token.as_str(), "192.168.1.10", "HTTP/1.1 200"),
    ] {
        let mut client = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#;
        let request = format!("POST /mcp HTTP/1.1\r\nHost: {request_host}:{port}\r\nAuthorization: Bearer {credential}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        client.write_all(request.as_bytes()).await.unwrap();
        let mut response = vec![0; 4096];
        let count = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.read(&mut response),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            String::from_utf8_lossy(&response[..count]).starts_with(expected),
            "{}",
            String::from_utf8_lossy(&response[..count])
        );
    }

    remote_ssh_brige_lib::mcp::stop(state.clone())
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while std::sync::Arc::strong_count(&state) > 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(state);
    cleanup(dir);
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
#[test]
fn password_is_stored_in_system_keyring_and_removed_with_host() {
    let dir = workspace();
    let state = AppState::open(dir.clone()).unwrap();
    let mut s = server();
    s.auth = "password".into();
    let secret = format!("fixture-{}", uuid::Uuid::new_v4());
    let saved = state.save_server(s, Some(secret.clone())).unwrap();
    let entry = keyring::Entry::new("dev.remotedesk.ssh", &saved.id).unwrap();
    assert_eq!(entry.get_password().unwrap(), secret);
    assert!(!state.snapshot().to_string().contains(&secret));
    assert!(!dir.join("servers.json").exists());
    state.remove_server(&saved.id).unwrap();
    assert!(matches!(entry.get_password(), Err(keyring::Error::NoEntry)));
    drop(state);
    cleanup(dir);
}

#[test]
fn audit_persists_output_without_polling_payload() {
    use serde_json::json;
    let dir = workspace();
    let state = AppState::open(dir.clone()).unwrap();
    let saved = state.save_server(server(), None).unwrap();
    let op = Operation {
        kind: "exec".into(),
        command: "fixture command".into(),
        server_id: saved.id.clone(),
        ..Default::default()
    };
    state
        .log(
            &saved,
            "mcp",
            &op,
            &Ok(json!({"output":"返回结果 ✓\nwarning","exit_code":7})),
            12,
        )
        .unwrap();
    let snapshot = state.snapshot();
    assert!(snapshot["audits"][0].get("response").is_none());
    let entry = state.audit.lock().unwrap()[0].clone();
    assert!(!entry.success);
    let result = entry.response.as_ref().unwrap();
    assert_eq!(result.data["output"], "返回结果 ✓\nwarning");
    assert_eq!(result.data["exit_code"], 7);
    assert!(!result.truncated);
    assert_eq!(
        persisted_audits(&dir)[0].response.as_ref().unwrap().data["output"],
        "返回结果 ✓\nwarning"
    );
    assert_eq!(
        &std::fs::read(dir.join("remote-desk.sqlite3")).unwrap()[..16],
        b"SQLite format 3\0"
    );
    assert!(!dir.join("audit.jsonl").exists());
    drop(state);
    let reopened = AppState::open(dir.clone()).unwrap();
    let audits = reopened.audit.lock().unwrap();
    assert_eq!(audits.len(), 1);
    assert!(audits[0].response.is_some());
    drop(audits);
    drop(reopened);
    cleanup(dir);
}

#[test]
fn audit_caps_multibyte_output_and_omits_file_and_input_payloads() {
    use serde_json::json;
    let dir = workspace();
    let state = AppState::open(dir.clone()).unwrap();
    let saved = state.save_server(server(), None).unwrap();
    let mut op = Operation {
        kind: "exec".into(),
        server_id: saved.id.clone(),
        ..Default::default()
    };
    state
        .log(
            &saved,
            "mcp",
            &op,
            &Ok(json!({"output":"输出🙂".repeat(10000),"exit_code":0})),
            0,
        )
        .unwrap();
    let entry = state.audit.lock().unwrap()[0].clone();
    let response = entry.response.unwrap();
    assert!(response.truncated);
    assert!(response.data["output"].as_str().unwrap().len() <= 16384);
    op.kind = "read_file".into();
    state
        .log(
            &saved,
            "mcp",
            &op,
            &Ok(json!({"content":"private-file-body"})),
            0,
        )
        .unwrap();
    op.kind = "write_file".into();
    op.content = "private-file-body".into();
    state
        .log(&saved, "mcp", &op, &Ok(json!({"written":17})), 0)
        .unwrap();
    op.kind = "download".into();
    let mut edit_op = op.clone();
    edit_op.kind = "edit_file".into();
    state
        .log(
            &saved,
            "mcp",
            &edit_op,
            &Ok(json!({"diff":"private-file-body","applied_edits":1,"written_bytes":10})),
            0,
        )
        .unwrap();
    state
        .log(&saved, "mcp", &op, &Ok(json!({"base64":"cHJpdmF0ZQ=="})), 0)
        .unwrap();
    op.kind = "terminal_write".into();
    op.content = "secret keystrokes".into();
    state
        .log(&saved, "mcp", &op, &Ok(json!({"sent":true})), 0)
        .unwrap();
    let log = serde_json::to_string(&persisted_audits(&dir)).unwrap();
    assert!(!log.contains("private-file-body"));
    assert!(!log.contains("cHJpdmF0ZQ=="));
    assert!(!log.contains("secret keystrokes"));
    op.kind = "exec".into();
    state
        .log(
            &saved,
            "mcp",
            &op,
            &Err(anyhow::anyhow!("connection failed")),
            0,
        )
        .unwrap();
    assert_eq!(
        state
            .audit
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .response
            .as_ref()
            .unwrap()
            .data["message"],
        "connection failed"
    );
    drop(state);
    cleanup(dir);
}

#[test]
fn json_workspaces_are_rejected_without_creating_a_database_or_changing_files() {
    for filename in ["servers.json", "audit.previous.jsonl", "audit.jsonl"] {
        for existing_empty_database in [false, true] {
            let dir = workspace();
            std::fs::create_dir_all(&dir).unwrap();
            let database_path = dir.join("remote-desk.sqlite3");
            if existing_empty_database {
                std::fs::write(&database_path, []).unwrap();
            }
            let path = dir.join(filename);
            let bytes = b"retained old workspace";
            std::fs::write(&path, bytes).unwrap();
            let error = AppState::open(dir.clone()).err().unwrap();
            assert!(error.to_string().contains("JSON/JSONL"), "{error}");
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            if existing_empty_database {
                assert!(std::fs::read(&database_path).unwrap().is_empty());
            } else {
                assert!(!database_path.exists());
            }
            cleanup(dir);
        }
    }
}

#[test]
fn unsupported_database_versions_are_rejected_without_modifying_the_database() {
    for version in [1, 10] {
        let dir = workspace();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("remote-desk.sqlite3");
        let database = rusqlite::Connection::open(&path).unwrap();
        database
            .execute_batch(
                "CREATE TABLE retained (value TEXT); INSERT INTO retained VALUES ('keep');",
            )
            .unwrap();
        database
            .pragma_update(None, "user_version", version)
            .unwrap();
        drop(database);
        let bytes = std::fs::read(&path).unwrap();
        assert!(AppState::open(dir.clone()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        cleanup(dir);
    }
}

#[test]
fn legacy_audits_gain_outcomes_without_losing_readable_rows() {
    use remote_ssh_brige_lib::database::AuditQuery;
    let dir = workspace();
    std::fs::create_dir_all(&dir).unwrap();
    let connection = rusqlite::Connection::open(dir.join("remote-desk.sqlite3")).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE audit_entries (
                sequence INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT NOT NULL UNIQUE,
                time TEXT NOT NULL, server_id TEXT NOT NULL, server_name TEXT NOT NULL,
                source TEXT NOT NULL, kind TEXT NOT NULL, detail TEXT NOT NULL,
                success INTEGER NOT NULL, duration_ms INTEGER NOT NULL,
                summary TEXT NOT NULL, response_json TEXT
             );
             INSERT INTO audit_entries
                (id,time,server_id,server_name,source,kind,detail,success,duration_ms,summary,response_json)
             VALUES
                ('ok','2026-01-01T00:00:00Z','s','S','mcp','exec','ok',1,1,'完成','{\"data\":{\"exit_code\":0},\"truncated\":false}'),
                ('reject','2026-01-01T00:00:01Z','s','S','mcp','security_reject','reject',0,1,'已拒绝',NULL),
                ('nonzero','2026-01-01T00:00:02Z','s','S','mcp','exec','nonzero',0,1,'失败','{\"data\":{\"exit_code\":1},\"truncated\":false}'),
                ('unknown','2026-01-01T00:00:03Z','s','S','mcp','exec','unknown',0,1,'失败','{\"data\":{\"status\":\"disconnected\"},\"truncated\":false}');",
        )
        .unwrap();
    connection.pragma_update(None, "user_version", 5).unwrap();
    drop(connection);
    let state = AppState::open(dir.clone()).unwrap();
    let page = state
        .audit_page(&AuditQuery {
            category: "all".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    let outcome = |detail: &str| {
        page.entries
            .iter()
            .find(|entry| entry.detail == detail)
            .unwrap()
            .outcome
    };
    assert_eq!(
        outcome("ok"),
        remote_ssh_brige_lib::model::AuditOutcome::Success
    );
    assert_eq!(
        outcome("reject"),
        remote_ssh_brige_lib::model::AuditOutcome::Rejected
    );
    assert_eq!(
        outcome("nonzero"),
        remote_ssh_brige_lib::model::AuditOutcome::NonzeroExit
    );
    assert_eq!(
        outcome("unknown"),
        remote_ssh_brige_lib::model::AuditOutcome::Unknown
    );
    for (category, total) in [("nonzero", 1), ("security", 1), ("failed", 0)] {
        let page = state
            .audit_page(&AuditQuery {
                category: category.into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(page.total, total, "{category}");
    }
    drop(state);
    cleanup(dir);
}

#[test]
fn current_sqlite_workspace_ignores_retained_json_files() {
    let dir = workspace();
    let state = AppState::open(dir.clone()).unwrap();
    let saved = state.save_server(server(), None).unwrap();
    drop(state);
    for filename in ["servers.json", "audit.previous.jsonl", "audit.jsonl"] {
        std::fs::write(dir.join(filename), "unused backup").unwrap();
    }
    let state = AppState::open(dir.clone()).unwrap();
    assert_eq!(state.server(&saved.id).unwrap().host, saved.host);
    assert!(state.audit.lock().unwrap().is_empty());
    state.remove_server(&saved.id).unwrap();
    drop(state);
    let state = AppState::open(dir.clone()).unwrap();
    assert!(state.config.lock().unwrap().servers.is_empty());
    drop(state);
    cleanup(dir);
}

#[test]
fn sqlite_retains_audit_history_beyond_recent_list_and_after_server_removal() {
    let dir = workspace();
    let state = AppState::open(dir.clone()).unwrap();
    let saved = state.save_server(server(), None).unwrap();
    let op = Operation {
        kind: "test".into(),
        ..Default::default()
    };
    state
        .log(
            &saved,
            "mcp",
            &op,
            &Ok(serde_json::json!({"connected":true})),
            0,
        )
        .unwrap();
    let oldest = state.audit.lock().unwrap()[0].id.clone();
    for _ in 0..502 {
        state
            .log(
                &saved,
                "mcp",
                &op,
                &Ok(serde_json::json!({"connected":true})),
                0,
            )
            .unwrap();
    }
    assert_eq!(state.audit.lock().unwrap().len(), 500);
    state.remove_server(&saved.id).unwrap();
    drop(state);
    let state = AppState::open(dir.clone()).unwrap();
    assert!(state.config.lock().unwrap().servers.is_empty());
    assert_eq!(state.audit.lock().unwrap().len(), 500);
    assert!(state.audit_details(&oldest).unwrap().success);
    let all = persisted_audits(&dir);
    assert_eq!(all.len(), 503);
    use remote_ssh_brige_lib::database::AuditQuery;
    let mut query = AuditQuery {
        category: "all".into(),
        limit: 50,
        ..Default::default()
    };
    let first = state.audit_page(&query).unwrap();
    assert_eq!(first.total, 503);
    assert_eq!(first.entries.len(), 50);
    assert!(first.entries.iter().all(|entry| entry.response.is_none()));
    query.upper = Some(first.upper);
    query.offset = 500;
    let last = state.audit_page(&query).unwrap();
    assert_eq!(last.entries.len(), 3);
    assert_eq!(last.entries.last().unwrap().id, oldest);
    let output = dir.join("export.json");
    state.export_audits(&query, &output).unwrap();
    let exported: Vec<remote_ssh_brige_lib::model::Audit> =
        serde_json::from_slice(&std::fs::read(output).unwrap()).unwrap();
    assert_eq!(exported.len(), 503);
    assert!(exported.iter().all(|entry| entry.response.is_some()));
    assert!(state.snapshot_with_audits(false)["audits"]
        .as_array()
        .unwrap()
        .is_empty());
    drop(state);
    cleanup(dir);
}

#[test]
fn audit_pages_filter_globally_and_stay_stable_when_records_arrive() {
    use remote_ssh_brige_lib::database::AuditQuery;
    let dir = workspace();
    let state = AppState::open(dir.clone()).unwrap();
    let saved = state.save_server(server(), None).unwrap();
    for index in 0..120 {
        state
            .log(
                &saved,
                "mcp",
                &Operation {
                    kind: if index % 3 == 0 { "exec" } else { "download" }.into(),
                    command: format!("echo Needle_{index}"),
                    path: format!("/Needle_{index}"),
                    ..Default::default()
                },
                &Ok(serde_json::json!({"exit_code": if index % 4 == 0 { 1 } else { 0 }})),
                1,
            )
            .unwrap();
    }
    let mut query = AuditQuery {
        category: "all".into(),
        limit: 50,
        ..Default::default()
    };
    let first = state.audit_page(&query).unwrap();
    assert_eq!(first.total, 120);
    state
        .log(
            &saved,
            "mcp",
            &Operation {
                kind: "security_reject".into(),
                ..Default::default()
            },
            &Ok(serde_json::json!({})),
            0,
        )
        .unwrap();
    query.upper = Some(first.upper);
    query.offset = 50;
    let second = state.audit_page(&query).unwrap();
    assert_eq!(second.total, 120);
    assert!(second
        .entries
        .iter()
        .all(|entry| !first.entries.iter().any(|previous| previous.id == entry.id)));
    query.offset = 0;
    query.upper = None;
    query.category = "failed".into();
    assert_eq!(state.audit_page(&query).unwrap().total, 0);
    query.category = "nonzero".into();
    assert_eq!(state.audit_page(&query).unwrap().total, 30);
    query.category = "security".into();
    assert_eq!(state.audit_page(&query).unwrap().total, 1);
    query.category = "exec".into();
    assert_eq!(state.audit_page(&query).unwrap().total, 40);
    query.category = "files".into();
    assert_eq!(state.audit_page(&query).unwrap().total, 80);
    query.category = "mcp".into();
    assert_eq!(state.audit_page(&query).unwrap().total, 121);
    query.category = "all".into();
    query.search = "needle_119".into();
    assert_eq!(state.audit_page(&query).unwrap().total, 1);
    query.search = "%".into();
    assert_eq!(state.audit_page(&query).unwrap().total, 0);
    drop(state);
    cleanup(dir);
}

#[test]
fn database_failure_does_not_update_visible_configuration_or_audit_cache() {
    let dir = workspace();
    let state = AppState::open(dir.clone()).unwrap();
    let saved = state.save_server(server(), None).unwrap();
    let connection = rusqlite::Connection::open(dir.join("remote-desk.sqlite3")).unwrap();
    connection.execute_batch("CREATE TRIGGER reject_server_update BEFORE UPDATE ON servers BEGIN SELECT RAISE(ABORT,'fixture write failure'); END;
        CREATE TRIGGER reject_audit_insert BEFORE INSERT ON audit_entries BEGIN SELECT RAISE(ABORT,'fixture write failure'); END;").unwrap();
    let mut changed = saved.clone();
    changed.name = "must not appear".into();
    assert!(state.save_server(changed, None).is_err());
    assert_eq!(state.server(&saved.id).unwrap().name, saved.name);
    assert!(state
        .log(
            &saved,
            "mcp",
            &Operation {
                kind: "test".into(),
                ..Default::default()
            },
            &Ok(serde_json::json!({"connected":true})),
            0
        )
        .is_err());
    assert!(state.audit.lock().unwrap().is_empty());
    drop(connection);
    drop(state);
    let state = AppState::open(dir.clone()).unwrap();
    assert_eq!(state.server(&saved.id).unwrap().name, saved.name);
    assert!(state.audit.lock().unwrap().is_empty());
    drop(state);
    cleanup(dir);
}

#[test]
fn jump_routes_persist_and_dependency_deletion_is_blocked() {
    let dir = workspace();
    let state = AppState::open(dir.clone()).unwrap();
    let gateway = state
        .save_server(
            Server {
                name: "Gateway A".into(),
                host: "10.0.0.1".into(),
                auth: "agent".into(),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let target = state
        .save_server(
            Server {
                name: "GPU Server".into(),
                host: "10.0.1.9".into(),
                auth: "agent".into(),
                jump_server_id: Some(gateway.id.clone()),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let route = state.route(&target.id).unwrap();
    let ids: Vec<_> = route.servers().iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, [gateway.id.as_str(), target.id.as_str()]);
    assert_eq!(
        route.display_path(),
        [
            "\u{672c}\u{5730}\u{8bbe}\u{5907}",
            "Gateway A",
            "GPU Server"
        ]
    );
    let error = state.remove_server(&gateway.id).unwrap_err();
    assert!(error.to_string().contains("GPU Server"), "{error:#}");
    drop(state);
    let state = AppState::open(dir.clone()).unwrap();
    assert_eq!(
        state.server(&target.id).unwrap().jump_server_id.as_deref(),
        Some(gateway.id.as_str())
    );
    drop(state);
    cleanup(dir);
}

#[test]
fn save_rejects_cycles_and_excessive_jump_depth() {
    let dir = workspace();
    let state = AppState::open(dir.clone()).unwrap();
    let a = state
        .save_server(
            Server {
                name: "A".into(),
                host: "10.0.0.1".into(),
                auth: "agent".into(),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let b = state
        .save_server(
            Server {
                name: "B".into(),
                host: "10.0.0.2".into(),
                auth: "agent".into(),
                jump_server_id: Some(a.id.clone()),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let mut cycle = b.clone();
    cycle.jump_server_id = Some(b.id.clone());
    assert!(state.save_server(cycle, None).is_err());
    let mut back_edge = a.clone();
    back_edge.jump_server_id = Some(b.id.clone());
    let error = state.save_server(back_edge, None).unwrap_err();
    assert!(error.to_string().contains("cycle"), "{error:#}");
    let mut previous = b;
    for name in ["C", "D", "E"] {
        let candidate = Server {
            name: name.into(),
            host: format!("10.0.1.{}", name.len()),
            auth: "agent".into(),
            jump_server_id: Some(previous.id.clone()),
            ..Default::default()
        };
        let result = state.save_server(candidate, None);
        if name == "E" {
            let error = result.unwrap_err();
            assert!(error.to_string().contains("maximum"), "{error:#}");
        } else {
            previous = result.unwrap();
        }
    }
    drop(state);
    cleanup(dir);
}

#[test]
fn sqlite_v6_upgrades_with_jump_server_column() {
    let dir = workspace();
    std::fs::create_dir_all(&dir).unwrap();
    let connection = rusqlite::Connection::open(dir.join("remote-desk.sqlite3")).unwrap();
    let schema = include_str!("../src/schema.sql")
        .replace("\r\n", "\n")
        .replace(
            ",\n    jump_server_id TEXT REFERENCES servers(id) ON DELETE RESTRICT",
            "",
        );
    connection.execute_batch(&schema).unwrap();
    connection
        .execute(
            "INSERT INTO servers(id,name,host,port,username,auth,key_path,fingerprint,group_name,color,enabled,allow_exec,allow_write,allow_terminal,root,mcp_enabled)
             VALUES('legacy','Legacy','127.0.0.1',22,'root','agent','','','g','blue',1,0,0,0,'/',1)",
            [],
        )
        .unwrap();
    connection.pragma_update(None, "user_version", 6).unwrap();
    drop(connection);
    let state = AppState::open(dir.clone()).unwrap();
    let servers = state.config.lock().unwrap().servers.clone();
    assert_eq!(servers.len(), 1);
    let saved = &servers[0];
    assert!(remote_ssh_brige_lib::id::is_short_id(&saved.id));
    assert!(saved.jump_server_id.is_none());
    assert_eq!(saved.host, "127.0.0.1");
    drop(state);
    cleanup(dir);
}

#[test]
fn routes_resolved_after_restart_share_the_config_revision() {
    let dir = workspace();
    let state = AppState::open(dir.clone()).unwrap();
    let server = state
        .save_server(
            Server {
                name: "Host".into(),
                host: "10.0.0.1".into(),
                auth: "agent".into(),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    drop(state);

    let state = AppState::open(dir.clone()).unwrap();
    let route = state.route(&server.id).unwrap();
    assert!(route.is_current());
    let mut edited = state.server(&server.id).unwrap();
    edited.username = "deploy".into();
    state.save_server(edited, None).unwrap();
    assert!(
        !route.is_current(),
        "a route resolved from a restarted config must become stale"
    );
    assert!(state.route(&server.id).unwrap().is_current());
    drop(state);
    cleanup(dir);
}

#[test]
fn jump_path_change_requires_explicit_fingerprint_confirmation() {
    let dir = workspace();
    let state = AppState::open(dir.clone()).unwrap();
    let gateway = state
        .save_server(
            Server {
                name: "Gateway".into(),
                host: "10.0.0.1".into(),
                auth: "agent".into(),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let target = state
        .save_server(
            Server {
                name: "Target".into(),
                host: "10.0.1.9".into(),
                auth: "agent".into(),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let mut trusted = target.clone();
    trusted.fingerprint = "SHA256:old".into();
    state.save_server(trusted, None).unwrap();
    assert_eq!(state.server(&target.id).unwrap().fingerprint, "SHA256:old");

    let unrelated = state
        .save_server(
            Server {
                name: "Unrelated".into(),
                host: "10.0.9.1".into(),
                auth: "agent".into(),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let revision = |id: &str| {
        state
            .config
            .lock()
            .unwrap()
            .revisions
            .get(id)
            .map(|revision| revision.value())
            .unwrap_or(0)
    };
    let before_target = revision(&target.id);
    let before_unrelated = revision(&unrelated.id);

    let mut edited = state.server(&target.id).unwrap();
    edited.jump_server_id = Some(gateway.id.clone());
    let saved = state.save_server(edited, None).unwrap();
    assert!(
        saved.fingerprint.is_empty(),
        "a new path must not auto-trust a fingerprint"
    );
    assert!(state.server(&target.id).unwrap().fingerprint.is_empty());
    assert_eq!(revision(&target.id), before_target + 1);
    assert_eq!(revision(&unrelated.id), before_unrelated);

    let target_before = revision(&target.id);
    let mut gateway_edit = state.server(&gateway.id).unwrap();
    gateway_edit.username = "jumpuser".into();
    state.save_server(gateway_edit, None).unwrap();
    assert_eq!(revision(&target.id), target_before + 1);
    assert_eq!(revision(&unrelated.id), before_unrelated);
    drop(state);
    cleanup(dir);
}

fn legacy_workspace() -> (std::path::PathBuf, rusqlite::Connection) {
    use remote_ssh_brige_lib::database::DATABASE_FILE;
    let dir = workspace();
    std::fs::create_dir_all(&dir).unwrap();
    let connection = rusqlite::Connection::open(dir.join(DATABASE_FILE)).unwrap();
    connection
        .execute_batch(include_str!("../src/schema.sql"))
        .unwrap();
    connection
        .execute_batch(
            "INSERT INTO servers(id,name,host,port,username,auth,key_path,fingerprint,group_name,color,enabled,allow_exec,allow_write,allow_terminal,root,mcp_enabled,jump_server_id)
             VALUES('legacy-gateway','Gateway','10.0.0.1',22,'root','agent','','','g','blue',1,0,0,0,'/',1,NULL),
                   ('legacy-target','Target','10.0.0.2',22,'root','agent','','','g','blue',1,1,1,1,'/',1,'legacy-gateway');",
        )
        .unwrap();
    connection.pragma_update(None, "user_version", 7).unwrap();
    (dir, connection)
}

#[test]
fn sqlite_v8_migrates_business_ids_and_preserves_transfer_resume_state() {
    use remote_ssh_brige_lib::{database::DATABASE_FILE, id::is_short_id};
    let (dir, connection) = legacy_workspace();
    let identity = [
        "v1",
        "2",
        "legacy-target",
        "host",
        "22",
        "root",
        "agent",
        "",
        "",
        "",
        "legacy-gateway",
        "host2",
        "22",
        "root",
        "agent",
        "",
        "",
        "",
        "",
    ]
    .join("\0");
    let transfer = serde_json::json!({
        "snapshot": {
            "transfer_id":"legacy-transfer","server_id":"legacy-target","group_id":"legacy-group",
            "direction":"download","local_path":"/tmp/legacy","remote_path":"/remote/legacy",
            "overwrite":false,"status":"completed","phase":"done","transferred_bytes":1,
            "total_bytes":1,"bytes_per_second":0,"elapsed_ms":0,"version":1,
            "created_at":"2026-01-01T00:00:00Z","finished_at":null,"error":null,"audit_error":null
        },
        "operation": {"server_id":"legacy-target","transfer_id":"legacy-transfer","transfer_group":"legacy-group"},
        "origin": "mcp",
        "checkpoint": {"temp":"/tmp/.remote-ssh-brige-legacy-transfer.part"},
        "server": {"id":"legacy-target","jump_server_id":"legacy-gateway"},
        "route_identity": identity,
    });
    connection
        .execute(
            "INSERT INTO audit_entries(id,time,server_id,server_name,source,kind,detail,success,duration_ms,summary,response_json)
             VALUES('legacy-audit','2026-01-01T00:00:00Z','legacy-target','Target','mcp','exec','old',1,1,'old',NULL)",
            [],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO transfer_tasks(id,updated_at,record_json) VALUES('legacy-transfer','2026-01-01T00:00:00Z',?1)",
            [transfer.to_string()],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO port_forwards(id,created_at,record_json) VALUES('legacy-tunnel','2026-01-01T00:00:00Z',?1)",
            [r#"{"tunnel_id":"legacy-tunnel","server_id":"legacy-target","server_name":"Target","source":"mcp","local_host":"127.0.0.1","local_port":18080,"remote_host":"127.0.0.1","remote_port":80,"status":"closed","created_at":"2026-01-01T00:00:00Z","connections":0,"bytes_sent":0,"bytes_received":0,"error":null}"#],
        )
        .unwrap();
    drop(connection);

    let state = AppState::open(dir.clone()).unwrap();
    let servers = state.config.lock().unwrap().servers.clone();
    let gateway = servers.iter().find(|s| s.name == "Gateway").unwrap();
    let target = servers.iter().find(|s| s.name == "Target").unwrap();
    assert!(is_short_id(&gateway.id) && is_short_id(&target.id));
    assert_ne!(gateway.id, target.id);
    assert_eq!(target.jump_server_id.as_deref(), Some(gateway.id.as_str()));

    let read = rusqlite::Connection::open_with_flags(
        dir.join(DATABASE_FILE),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let version: i64 = read
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 9);
    assert!(dir.join("remote-desk.sqlite3.pre-v8.bak").exists());
    assert!(dir.join("remote-desk.sqlite3.pre-v9.bak").exists());

    let audit: (String, String) = read
        .query_row(
            "SELECT id,server_id FROM audit_entries WHERE id='legacy-audit'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(audit.0, "legacy-audit");
    assert_eq!(audit.1, target.id);

    let transfer_json: String = read
        .query_row("SELECT record_json FROM transfer_tasks", [], |row| {
            row.get(0)
        })
        .unwrap();
    let migrated: serde_json::Value = serde_json::from_str(&transfer_json).unwrap();
    let transfer_id: String = read
        .query_row("SELECT id FROM transfer_tasks", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        migrated["snapshot"]["transfer_id"].as_str(),
        Some(transfer_id.as_str())
    );
    assert_eq!(migrated["snapshot"]["server_id"], target.id);
    assert_eq!(migrated["snapshot"]["group_id"].as_str().unwrap().len(), 8);
    assert_eq!(migrated["operation"]["server_id"], target.id);
    assert_eq!(
        migrated["operation"]["transfer_group"],
        migrated["snapshot"]["group_id"]
    );
    assert_eq!(
        migrated["checkpoint"]["temp"],
        "/tmp/.remote-ssh-brige-legacy-transfer.part"
    );
    assert_eq!(migrated["checkpoint"]["temp_file_id"], "legacy-transfer");
    assert_eq!(migrated["server"]["id"], target.id);
    assert_eq!(migrated["server"]["jump_server_id"], gateway.id);
    let identity = migrated["route_identity"].as_str().unwrap();
    assert!(identity.contains(&target.id) && identity.contains(&gateway.id));
    assert!(!identity.contains("legacy-target") && !identity.contains("legacy-gateway"));
    drop(state);

    let tunnel: (String, String, String) = read
        .query_row(
            "SELECT id,record_json,created_at FROM port_forwards",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    let tunnel_record: serde_json::Value = serde_json::from_str(&tunnel.1).unwrap();
    assert_eq!(tunnel.0.len(), 8);
    assert_eq!(tunnel_record["tunnel_id"], tunnel.0);
    assert_eq!(tunnel_record["server_id"], target.id);
    assert_eq!(tunnel.2, "2026-01-01T00:00:00Z");
    drop(read);

    let state = AppState::open(dir.clone()).unwrap();
    let again = state.config.lock().unwrap().servers.clone();
    assert_eq!(again.len(), 2);
    assert!(again.iter().any(|server| server.id == target.id));
    drop(state);
    cleanup(dir);
}

#[test]
fn a_failed_id_migration_can_be_retried_without_changing_the_database() {
    use remote_ssh_brige_lib::database::DATABASE_FILE;
    let (dir, connection) = legacy_workspace();
    connection
        .execute(
            "INSERT INTO metadata(key,value) VALUES('short_id_migration','not json')",
            [],
        )
        .unwrap();
    drop(connection);
    assert!(AppState::open(dir.clone()).is_err());

    let connection = rusqlite::Connection::open(dir.join(DATABASE_FILE)).unwrap();
    let version: i64 = connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 7);
    let ids: Vec<String> = {
        let mut statement = connection.prepare("SELECT id FROM servers").unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    assert_eq!(ids, ["legacy-gateway", "legacy-target"]);
    connection
        .execute("DELETE FROM metadata WHERE key='short_id_migration'", [])
        .unwrap();
    drop(connection);
    let state = AppState::open(dir.clone()).unwrap();
    assert!(state
        .config
        .lock()
        .unwrap()
        .servers
        .iter()
        .all(|server| remote_ssh_brige_lib::id::is_short_id(&server.id)));
    drop(state);
    cleanup(dir);
}

#[test]
fn sqlite_v8_gains_notes_columns_and_keeps_existing_servers() {
    use remote_ssh_brige_lib::database::DATABASE_FILE;
    let dir = workspace();
    std::fs::create_dir_all(&dir).unwrap();
    let connection = rusqlite::Connection::open(dir.join(DATABASE_FILE)).unwrap();
    let schema = include_str!("../src/schema.sql")
        .replace("\r\n", "\n")
        .replace(
            "\n    notes TEXT NOT NULL DEFAULT '', notes_updated_at TEXT,",
            "",
        );
    connection.execute_batch(&schema).unwrap();
    connection
        .execute(
            "INSERT INTO servers(id,name,host,port,username,auth,key_path,fingerprint,group_name,color,enabled,allow_exec,allow_write,allow_terminal,root,mcp_enabled)
             VALUES('legacy','Legacy','127.0.0.1',22,'root','agent','','','g','blue',1,0,0,0,'/',1)",
            [],
        )
        .unwrap();
    connection.pragma_update(None, "user_version", 8).unwrap();
    drop(connection);

    let state = AppState::open(dir.clone()).unwrap();
    let loaded = state.server("legacy").unwrap();
    assert_eq!(loaded.notes, "");
    assert!(loaded.notes_updated_at.is_none());
    let reader = rusqlite::Connection::open(dir.join(DATABASE_FILE)).unwrap();
    let version: i64 = reader
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 9);
    drop(reader);
    assert!(dir.join("remote-desk.sqlite3.pre-v9.bak").exists());

    let updated = state
        .update_server_notes("legacy", "GPU 0: training".into())
        .unwrap();
    assert_eq!(updated.notes, "GPU 0: training");
    assert!(updated.notes_updated_at.is_some());
    drop(state);

    let state = AppState::open(dir.clone()).unwrap();
    assert_eq!(state.server("legacy").unwrap().notes, "GPU 0: training");
    drop(state);
    cleanup(dir);
}

#[test]
fn server_notes_are_validated_idempotent_and_isolated_from_connections() {
    let dir = workspace();
    let state = AppState::open(dir.clone()).unwrap();
    let saved = state.save_server(server(), None).unwrap();
    let route = state.route(&saved.id).unwrap();

    let notes = "中".repeat(500);
    let first = state.update_server_notes(&saved.id, notes.clone()).unwrap();
    assert_eq!(first.notes.chars().count(), 500);
    let stamp = first.notes_updated_at.clone().unwrap();
    let unchanged = state.update_server_notes(&saved.id, notes).unwrap();
    assert_eq!(unchanged.notes_updated_at, Some(stamp));
    assert!(route.is_current());

    assert!(state
        .update_server_notes(&saved.id, "x".repeat(501))
        .is_err());
    assert!(state
        .update_server_notes(&saved.id, "bad\0notes".into())
        .is_err());
    assert_eq!(state.server(&saved.id).unwrap().notes.chars().count(), 500);

    let mut disabled = saved.clone();
    disabled.enabled = false;
    state.save_server(disabled, None).unwrap();
    assert!(state
        .mcp_update_server_notes(&saved.id, "mcp write".into())
        .is_err());
    assert!(state
        .update_server_notes(&saved.id, "desktop write".into())
        .is_ok());
    drop(state);
    cleanup(dir);
}

#[test]
fn saving_a_server_preserves_latest_notes_unless_explicitly_edited() {
    let dir = workspace();
    let state = AppState::open(dir.clone()).unwrap();
    let saved = state.save_server(server(), None).unwrap();
    let ai_notes = state
        .update_server_notes(&saved.id, "AI notes".into())
        .unwrap();

    let mut stale = saved.clone();
    stale.notes = "old editor notes".into();
    let preserved = state
        .save_server_with_notes(stale, None, None, None)
        .unwrap();
    assert_eq!(preserved.notes, "AI notes");
    assert_eq!(preserved.notes_updated_at, ai_notes.notes_updated_at);

    let stale_editor = saved.clone();
    assert!(state
        .save_server_with_notes(stale_editor, None, None, Some("manual".into()))
        .is_err());

    let fresh = state.server(&saved.id).unwrap();
    let manual = state
        .save_server_with_notes(fresh.clone(), None, None, Some("manual".into()))
        .unwrap();
    assert_eq!(manual.notes, "manual");
    assert_ne!(manual.notes_updated_at, ai_notes.notes_updated_at);

    let mut moved = manual;
    moved.host = "10.0.0.9".into();
    let cleared = state
        .save_server_with_notes(moved, None, None, None)
        .unwrap();
    assert_eq!(cleared.notes, "");
    assert!(cleared.notes_updated_at.is_none());
    drop(state);
    cleanup(dir);
}

#[test]
fn notes_do_not_change_the_configuration_used_for_approvals() {
    let mut first = server();
    first.notes = "one".into();
    first.notes_updated_at = Some("2026-12-11T10:00:00Z".into());
    let mut second = first.clone();
    second.notes = "two".into();
    second.notes_updated_at = Some("2026-12-11T11:00:00Z".into());
    assert_eq!(
        serde_json::to_value(first.without_notes()).unwrap(),
        serde_json::to_value(second.without_notes()).unwrap()
    );
    assert!(!serde_json::to_value(&first).unwrap()["notes"].is_null());
}
