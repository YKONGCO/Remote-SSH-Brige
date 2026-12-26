use super::*;
use std::sync::Arc;
use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Manager,
};
fn show_main(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}
type Shared<'a> = tauri::State<'a, Arc<state::AppState>>;
#[tauri::command]
async fn mcp_clients(state: Shared<'_>) -> Result<Vec<clients::ClientConnection>, String> {
    let status = state.mcp.lock().unwrap().clone();
    tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        Ok(clients::list(&clients::targets()?, &status))
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}
#[tauri::command]
async fn configure_mcp_client(
    state: Shared<'_>,
    id: String,
) -> Result<Vec<clients::ClientConnection>, String> {
    let _guard = state.service_lock.lock().await;
    let status = state.mcp.lock().unwrap().clone();
    tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let targets = clients::targets()?;
        let target = targets
            .iter()
            .find(|t| t.id == id)
            .ok_or_else(|| anyhow::anyhow!("不支持的客户端"))?;
        clients::install(target, &status)?;
        Ok(clients::list(&targets, &status))
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}
#[tauri::command]
fn snapshot(state: Shared<'_>) -> serde_json::Value {
    state.snapshot_with_audits(false)
}
#[tauri::command]
async fn audit_page(
    state: Shared<'_>,
    query: database::AuditQuery,
) -> Result<database::AuditPage, String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || state.audit_page(&query))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}

async fn save_destination(
    window: tauri::WebviewWindow,
    name: String,
) -> Result<Option<std::path::PathBuf>, String> {
    use tauri_plugin_dialog::DialogExt;
    tokio::task::spawn_blocking(move || {
        window
            .dialog()
            .file()
            .set_parent(&window)
            .set_file_name(name)
            .blocking_save_file()
            .map(|path| path.into_path().map_err(|e| e.to_string()))
            .transpose()
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn pick_local_directories(window: tauri::WebviewWindow) -> Result<Vec<String>, String> {
    use tauri_plugin_dialog::DialogExt;
    tokio::task::spawn_blocking(move || {
        window
            .dialog()
            .file()
            .set_parent(&window)
            .set_title("选择本地授权目录")
            .blocking_pick_folders()
            .unwrap_or_default()
            .into_iter()
            .map(|path| {
                path.into_path()
                    .map_err(|e| e.to_string())?
                    .into_os_string()
                    .into_string()
                    .map_err(|_| "所选目录路径不是有效的 UTF-8".to_string())
            })
            .collect()
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn export_audits(
    state: Shared<'_>,
    window: tauri::WebviewWindow,
    query: database::AuditQuery,
) -> Result<bool, String> {
    let Some(path) = save_destination(window, "操作记录.json".into()).await? else {
        return Ok(false);
    };
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || state.export_audits(&query, &path))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))?;
    Ok(true)
}

#[tauri::command]
async fn download_file(
    state: Shared<'_>,
    window: tauri::WebviewWindow,
    server_id: String,
    path: String,
    name: String,
) -> Result<Option<serde_json::Value>, String> {
    let Some(destination) = save_destination(window, name).await? else {
        return Ok(None);
    };
    let spec = transfer::TransferSpec {
        local_path: destination.to_string_lossy().into_owned(),
        remote_path: path,
        overwrite: true,
        size: None,
        sha256: None,
        create_parents: false,
        skip_existing: false,
        directory: false,
    };
    transfer::start(
        state.inner().clone(),
        model::Operation {
            kind: "download_file".into(),
            server_id,
            transfer_request: Some(spec),
            ..Default::default()
        },
        "desktop",
    )
    .await
    .map(Some)
    .map_err(|e| format!("{e:#}"))
}
#[tauri::command]
async fn upload_file(
    state: Shared<'_>,
    window: tauri::WebviewWindow,
    server_id: String,
    remote_dir: String,
) -> Result<Option<serde_json::Value>, String> {
    use tauri_plugin_dialog::DialogExt;
    let selected = tokio::task::spawn_blocking(move || {
        window
            .dialog()
            .file()
            .set_parent(&window)
            .blocking_pick_file()
            .map(|p| p.into_path())
            .transpose()
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    let Some(local) = selected else {
        return Ok(None);
    };
    let name = local
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "Invalid local file name".to_string())?;
    if name.contains(['/', '\\', '\0']) {
        return Err("Invalid file name".into());
    }
    let spec = transfer::TransferSpec {
        local_path: local.to_string_lossy().into_owned(),
        remote_path: format!("{}/{}", remote_dir.trim_end_matches('/'), name),
        overwrite: false,
        size: None,
        sha256: None,
        create_parents: false,
        skip_existing: false,
        directory: false,
    };
    transfer::start(
        state.inner().clone(),
        model::Operation {
            kind: "upload_file".into(),
            server_id,
            transfer_request: Some(spec),
            ..Default::default()
        },
        "desktop",
    )
    .await
    .map(Some)
    .map_err(|e| format!("{e:#}"))
}
fn batch_result(result: serde_json::Value) -> serde_json::Value {
    if result.get("group_id").is_some() {
        result
    } else {
        serde_json::json!({"tasks":[result],"queued":1,"rejected":0,"group":null})
    }
}
#[tauri::command]
async fn upload_paths(
    state: Shared<'_>,
    server_id: String,
    remote_dir: String,
    paths: Vec<String>,
) -> Result<serde_json::Value, String> {
    let server = state.server(&server_id).map_err(|e| format!("{e:#}"))?;
    let items = transfer::planner::upload_items(&server.root, &remote_dir, paths)
        .map_err(|e| format!("{e:#}"))?;
    let request = transfer::planner::TransferRequest {
        server_id,
        items,
        recursive: true,
        overwrite: false,
        skip_existing: true,
    };
    let result = transfer::planner::start(
        state.inner().clone(),
        transfer::planner::Direction::Upload,
        request,
        transfer::planner::StartOptions::default(),
        "desktop",
    )
    .await
    .map_err(|e| format!("{e:#}"))?;
    Ok(batch_result(result))
}
#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn transfer(
    state: Shared<'_>,
    server_id: String,
    action: String,
    transfer_id: Option<String>,
    version: Option<u64>,
    wait_secs: Option<u64>,
    priority: Option<i32>,
    bandwidth_kib: Option<u64>,
) -> Result<serde_json::Value, String> {
    state
        .transfers
        .operate(
            &state,
            &model::Operation {
                kind: "transfer".into(),
                server_id,
                transfer_action: action,
                transfer_id: transfer_id.unwrap_or_default(),
                version,
                wait_secs: wait_secs.unwrap_or(0),
                priority,
                bandwidth_kib,
                ..Default::default()
            },
            "desktop",
        )
        .await
        .map_err(|e| format!("{e:#}"))
}
#[tauri::command]
async fn pick_transfer_batch(
    state: Shared<'_>,
    window: tauri::WebviewWindow,
    server_id: String,
    remote_path: String,
    direction: String,
    directory: bool,
) -> Result<Option<serde_json::Value>, String> {
    use tauri_plugin_dialog::DialogExt;
    let upload = direction == "upload";
    if !upload && direction != "download" {
        return Err("Invalid transfer direction".into());
    }
    let selected =
        tokio::task::spawn_blocking(move || -> Result<Vec<std::path::PathBuf>, String> {
            let dialog = window.dialog().file().set_parent(&window);
            let paths = if directory || !upload {
                dialog.blocking_pick_folder().map(|p| vec![p])
            } else {
                dialog.blocking_pick_files()
            };
            paths
                .unwrap_or_default()
                .into_iter()
                .map(|p| p.into_path().map_err(|e| e.to_string()))
                .collect()
        })
        .await
        .map_err(|e| e.to_string())??;
    if selected.is_empty() {
        return Ok(None);
    }
    let mut items = Vec::new();
    for path in selected {
        let name = if upload {
            path.file_name()
                .and_then(|n| n.to_str())
                .ok_or("Invalid filename")?
                .to_owned()
        } else {
            remote_path
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty() && *s != "." && *s != "..")
                .ok_or("Invalid remote directory name")?
                .to_owned()
        };
        if name.contains(['\\', '/', '\0']) {
            return Err("Invalid filename".into());
        }
        items.push(transfer::planner::TransferItem {
            local_path: if upload {
                path.to_string_lossy().into_owned()
            } else {
                path.join(&name).to_string_lossy().into_owned()
            },
            remote_path: if upload {
                format!("{}/{}", remote_path.trim_end_matches('/'), name)
            } else {
                remote_path.clone()
            },
        });
    }
    let request = transfer::planner::TransferRequest {
        server_id,
        items,
        recursive: directory,
        overwrite: false,
        skip_existing: true,
    };
    let result = transfer::planner::start(
        state.inner().clone(),
        if upload {
            transfer::planner::Direction::Upload
        } else {
            transfer::planner::Direction::Download
        },
        request,
        transfer::planner::StartOptions::default(),
        "desktop",
    )
    .await
    .map_err(|e| format!("{e:#}"))?;
    Ok(Some(batch_result(result)))
}
#[tauri::command]
fn reveal_transfer(
    state: Shared<'_>,
    server_id: String,
    transfer_id: String,
) -> Result<(), String> {
    let file = state
        .transfers
        .completed_local_file(&server_id, &transfer_id)
        .map_err(|e| format!("{e:#}"))?;
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut command = std::process::Command::new("explorer.exe");
        command.arg("/select,").arg(&file);
        command
    };
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = std::process::Command::new("open");
        command.arg("-R").arg(&file);
        command
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = {
        let mut command = std::process::Command::new("xdg-open");
        command.arg(file.parent().ok_or("文件没有所在目录")?);
        command
    };
    command
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("无法打开文件所在目录：{e}"))
}
#[tauri::command]
async fn gpu_status(state: Shared<'_>, id: String) -> Result<gpu::GpuStatus, String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || gpu::query(&state, &id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}
#[tauri::command]
fn runtime_settings(state: Shared<'_>) -> model::RuntimeSettings {
    state.settings.lock().unwrap().clone()
}
#[tauri::command]
fn protected_rules() -> serde_json::Value {
    let rules: Vec<serde_json::Value> = security::policy::BUILTIN_RULES
        .iter()
        .map(|rule| {
            serde_json::json!({
                "id": rule.id,
                "command": rule.command,
                "arguments": rule.arguments,
                "reason": rule.reason,
            })
        })
        .chain(std::iter::once(serde_json::json!({
            "id": security::policy::MKFS_RULE_ID,
            "command": "mkfs.*",
            "arguments": [],
            "reason": "Formats a filesystem; existing data is destroyed",
        })))
        .collect();
    serde_json::json!({ "builtin": rules })
}
#[tauri::command]
fn ai_approval_key_configured() -> bool {
    matches!(config::read_ai_api_key(), Ok(Some(_)))
}
#[tauri::command]
async fn save_ai_approval(
    state: Shared<'_>,
    settings: model::AiApprovalSettings,
    api_key: Option<String>,
) -> Result<model::RuntimeSettings, String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || state.save_ai_approval(settings, api_key))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}
#[tauri::command]
async fn test_ai_approval(
    mut settings: model::AiApprovalSettings,
    api_key: Option<String>,
) -> Result<String, String> {
    settings.base_url = settings.base_url.trim().to_string();
    settings.model = settings.model.trim().to_string();
    let key = match api_key
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty())
    {
        Some(key) => key,
        None => tokio::task::spawn_blocking(config::read_ai_api_key)
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("{e:#}"))?
            .ok_or_else(|| "请填写 API Key".to_string())?,
    };
    settings.enabled = true;
    security::ai_approval::validate_settings(&settings, &key).map_err(|e| format!("{e:#}"))?;
    security::ai_approval::test_connection(&settings, &key)
        .await
        .map_err(|e| format!("{e:#}"))
}
#[tauri::command]
fn list_exec_sessions(state: Shared<'_>) -> serde_json::Value {
    serde_json::json!({"sessions":state.exec_sessions.list()})
}
#[tauri::command]
async fn list_port_forwards(state: Shared<'_>) -> Result<serde_json::Value, String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || state.tunnels.history(&state))
        .await
        .map_err(|e| e.to_string())?
        .map(|items| serde_json::json!({"tunnels":items}))
        .map_err(|e| format!("{e:#}"))
}
#[tauri::command]
async fn delete_port_forward(state: Shared<'_>, id: String) -> Result<(), String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || state.tunnels.delete(&state, &id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}
#[tauri::command]
async fn delete_audits(
    state: Shared<'_>,
    range: database::AuditDeleteRange,
) -> Result<usize, String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || state.delete_audits(&range))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}
#[tauri::command]
async fn port_forward(
    state: Shared<'_>,
    args: mcp::args::PortForwardArgs,
) -> Result<serde_json::Value, String> {
    state::execute(state.inner().clone(), args.into(), "desktop")
        .await
        .map_err(|e| format!("{e:#}"))
}
#[tauri::command]
async fn exec_session(
    state: Shared<'_>,
    server_id: String,
    session_id: String,
    action: String,
    cursor: Option<u64>,
) -> Result<serde_json::Value, String> {
    let shared = state.inner().clone();
    tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let op = model::Operation {
            kind: "exec_session".into(),
            server_id: server_id.clone(),
            session_id,
            session_action: action,
            cursor: cursor.unwrap_or(0),
            ..Default::default()
        };
        let result = shared.exec_sessions.operate_desktop(&op);
        if op.session_action == "close" {
            let server = shared.server(&server_id).unwrap_or_else(|_| model::Server {
                id: server_id.clone(),
                name: server_id,
                ..Default::default()
            });
            if let Err(error) = shared.log(&server, "desktop", &op, &result, 0) {
                eprintln!("Audit write failed after closing an execution session: {error:#}");
            }
        }
        result
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("{e:#}"))
}
#[tauri::command]
fn pending_approvals(state: Shared<'_>) -> Vec<security::ApprovalView> {
    state.approvals.list()
}
#[tauri::command]
fn resolve_approval(state: Shared<'_>, id: String, approved: bool) -> Result<(), String> {
    state
        .resolve_approval(&id, approved)
        .map_err(|e| format!("{e:#}"))
}
#[tauri::command]
fn save_runtime_settings(
    state: Shared<'_>,
    settings: model::RuntimeSettings,
) -> Result<model::RuntimeSettings, String> {
    let previous_auto_sync = state.settings.lock().unwrap().mcp_auto_sync_clients;
    let saved = state
        .save_settings(settings)
        .map_err(|e| format!("{e:#}"))?;
    if !previous_auto_sync && saved.mcp_auto_sync_clients {
        sync_clients_silently(&state);
    }
    Ok(saved)
}

fn sync_clients_silently(state: &std::sync::Arc<state::AppState>) {
    let result = clients::targets().and_then(|targets| clients::sync_enabled(state, &targets));
    if let Err(error) = result {
        state.mcp.lock().unwrap().error = Some(format!("同步客户端配置：{error:#}"));
    }
}

#[tauri::command]
async fn rotate_mcp_token(state: Shared<'_>) -> Result<model::McpStatus, String> {
    let state = state.inner().clone();
    let _guard = state.service_lock.lock().await;
    let shared = state.clone();
    let result: anyhow::Result<()> = tokio::task::spawn_blocking(move || {
        mcp::rotate_token(&shared)?;
        if let Err(error) = clients::sync_enabled(&shared, &clients::targets()?) {
            shared.mcp.lock().unwrap().error = Some(format!("同步客户端配置：{error:#}"));
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?;
    result.map_err(|e| format!("{e:#}"))?;
    let status = state.mcp.lock().unwrap().clone();
    Ok(status)
}
#[tauri::command]
fn audit_details(state: Shared<'_>, id: String) -> Result<model::Audit, String> {
    state
        .audit_details(&id)
        .map_err(|error| format!("{error:#}"))
}
#[tauri::command]
fn route_impact(state: Shared<'_>, id: String) -> serde_json::Value {
    state.route_impact(&id)
}
#[tauri::command]
async fn save_server(
    state: Shared<'_>,
    server: model::Server,
    secret: Option<String>,
    login_path_update: Option<model::LoginPathUpdate>,
    notes_update: Option<String>,
) -> Result<model::Server, String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || {
        state.save_server_with_notes(server, secret, login_path_update, notes_update)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("{e:#}"))
}
#[tauri::command]
async fn sync_login_path(state: Shared<'_>, id: String) -> Result<model::Server, String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || state.sync_login_path(&id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}
#[tauri::command]
async fn remove_server(state: Shared<'_>, id: String) -> Result<(), String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || state.remove_server(&id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}
#[tauri::command]
async fn probe_host(state: Shared<'_>, id: String) -> Result<String, String> {
    let route = state.route(&id).map_err(|e| e.to_string())?;
    let settings = state.settings.lock().unwrap().clone();
    tokio::task::spawn_blocking(move || ssh::probe_fingerprint(&route, &settings))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}
#[tauri::command]
async fn operate(state: Shared<'_>, op: model::Operation) -> Result<serde_json::Value, String> {
    if matches!(op.kind.as_str(), "upload" | "download") {
        return Err("请使用 upload_file / download_file 文件流传输接口".into());
    }
    state::execute(state.inner().clone(), op, "desktop")
        .await
        .map_err(|e| format!("{e:#}"))
}
#[tauri::command]
fn mcp_status(state: Shared<'_>) -> model::McpStatus {
    state.mcp.lock().unwrap().clone()
}
#[tauri::command]
async fn start_mcp(
    state: Shared<'_>,
    port: u16,
    host: Option<String>,
) -> Result<model::McpStatus, String> {
    if *state.update.lock().unwrap() != model::UpdaterPhase::Idle {
        return Err("UPDATE_IN_PROGRESS: MCP cannot start during an update".into());
    }
    let status = mcp::start_on(
        state.inner().clone(),
        port,
        host.as_deref().unwrap_or("127.0.0.1"),
    )
    .await
    .map_err(|e| format!("{e:#}"))?;
    let shared = state.inner().clone();
    let _ = tokio::task::spawn_blocking(move || sync_clients_silently(&shared)).await;
    Ok(status)
}
#[tauri::command]
async fn stop_mcp(state: Shared<'_>) -> Result<(), String> {
    mcp::stop(state.inner().clone())
        .await
        .map_err(|e| format!("{e:#}"))
}
#[tauri::command]
fn update_status(state: Shared<'_>) -> model::UpdateStatus {
    state.update_status()
}
#[tauri::command]
fn update_prepare(state: Shared<'_>) -> Result<model::UpdateStatus, String> {
    state.begin_update().map_err(|e| format!("{e:#}"))
}
#[tauri::command]
async fn update_begin_install(state: Shared<'_>) -> Result<model::UpdateStatus, String> {
    let mut phase = state.update.lock().unwrap();
    if !matches!(
        *phase,
        model::UpdaterPhase::Preparing | model::UpdaterPhase::StoppingMcp
    ) {
        return Err("UPDATE_NOT_PREPARED: Check for updates first".into());
    }
    *phase = model::UpdaterPhase::Updating;
    drop(phase);
    Ok(state.update_status())
}
#[tauri::command]
async fn update_stop_mcp(state: Shared<'_>) -> Result<model::UpdateStatus, String> {
    {
        let mut phase = state.update.lock().unwrap();
        if !matches!(
            *phase,
            model::UpdaterPhase::Preparing | model::UpdaterPhase::StoppingMcp
        ) {
            return Err("UPDATE_NOT_PREPARED: Check for updates first".into());
        }
        *phase = model::UpdaterPhase::StoppingMcp;
    }
    for _ in 0..50 {
        if state.mcp_active.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    if state.mcp_active.load(std::sync::atomic::Ordering::SeqCst) != 0 {
        state.set_update_phase(model::UpdaterPhase::Idle);
        return Err("MCP 仍有正在执行的请求，更新未开始。请稍后重试。".into());
    }
    if state.mcp.lock().unwrap().running {
        if let Err(error) = mcp::stop(state.inner().clone()).await {
            state.set_update_phase(model::UpdaterPhase::Idle);
            return Err(format!("无法关闭 MCP 服务，更新未执行：{error:#}"));
        }
    }
    if state.mcp.lock().unwrap().running {
        state.set_update_phase(model::UpdaterPhase::Idle);
        return Err("MCP 服务仍在运行，更新未执行。".into());
    }
    state.set_update_phase(model::UpdaterPhase::Updating);
    Ok(state.update_status())
}
#[tauri::command]
fn update_cancel(state: Shared<'_>) -> Result<model::UpdateStatus, String> {
    let mut phase = state.update.lock().unwrap();
    if *phase == model::UpdaterPhase::Updating {
        return Err("UPDATE_ALREADY_STARTED: The update is already being installed".into());
    }
    *phase = model::UpdaterPhase::Idle;
    drop(phase);
    Ok(state.update_status())
}
#[tauri::command]
async fn update_failed(
    state: Shared<'_>,
    restore_mcp: bool,
) -> Result<model::UpdateStatus, String> {
    let restore = restore_mcp
        && state.update_status().phase == model::UpdaterPhase::Updating
        && !state.mcp.lock().unwrap().running;
    let restored = if restore {
        let settings = state.settings.lock().unwrap().clone();
        Some(mcp::start_on(state.inner().clone(), settings.mcp_port, &settings.mcp_host).await)
    } else {
        None
    };
    state.set_update_phase(model::UpdaterPhase::Idle);
    if let Some(Err(error)) = restored {
        return Err(format!("MCP 服务恢复失败，请手动启动：{error:#}"));
    }
    Ok(state.update_status())
}
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main(app);
        }))
        .setup(|app| {
            let shared = state::AppState::open(app.path().app_data_dir()?)?;
            if let Err(error) = mcp::init_token(&shared) {
                shared.mcp.lock().unwrap().error = Some(format!("{error:#}"));
            }
            tauri::async_runtime::block_on(mcp::startup::run(shared.clone()));
            let approval_app = app.handle().clone();
            *shared.approvals.notify.lock().unwrap() =
                Some(Arc::new(move || show_main(&approval_app)));
            app.manage(shared);
            let show = MenuItem::with_id(app, "show", "显示窗口", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "退出应用", true, None::<&str>)?;
            let separator = PredefinedMenuItem::separator(app)?;
            let menu = Menu::with_items(app, &[&show, &separator, &quit])?;
            let icon = app.default_window_icon().cloned().ok_or("缺少托盘图标")?;
            TrayIconBuilder::with_id("main-tray")
                .icon(icon)
                .tooltip(model::MCP_SERVER_TITLE)
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => show_main(app),
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if matches!(
                        event,
                        TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        }
                    ) {
                        show_main(tray.app_handle());
                    }
                })
                .build(app)?;
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let close_to_tray = window
                    .state::<Arc<state::AppState>>()
                    .settings
                    .lock()
                    .unwrap()
                    .close_to_tray;
                api.prevent_close();
                if close_to_tray {
                    let _ = window.hide();
                } else {
                    window.app_handle().exit(0);
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            snapshot,
            audit_page,
            export_audits,
            download_file,
            upload_file,
            upload_paths,
            pick_local_directories,
            transfer,
            pick_transfer_batch,
            reveal_transfer,
            mcp_clients,
            configure_mcp_client,
            runtime_settings,
            gpu_status,
            protected_rules,
            ai_approval_key_configured,
            save_ai_approval,
            test_ai_approval,
            list_exec_sessions,
            list_port_forwards,
            delete_port_forward,
            delete_audits,
            port_forward,
            exec_session,
            pending_approvals,
            resolve_approval,
            save_runtime_settings,
            audit_details,
            route_impact,
            save_server,
            sync_login_path,
            remove_server,
            probe_host,
            operate,
            mcp_status,
            start_mcp,
            stop_mcp,
            rotate_mcp_token,
            update_status,
            update_prepare,
            update_begin_install,
            update_stop_mcp,
            update_cancel,
            update_failed
        ])
        .build(tauri::generate_context!())
        .expect("启动 Remote SSH Brige 失败")
        .run(|app, event| {
            if matches!(event, tauri::RunEvent::Exit) {
                app.state::<Arc<state::AppState>>()
                    .exec_sessions
                    .close_all();
                app.state::<Arc<state::AppState>>().transfers.pause_all();
                app.state::<Arc<state::AppState>>().tunnels.stop_all();
            }
        });
}
