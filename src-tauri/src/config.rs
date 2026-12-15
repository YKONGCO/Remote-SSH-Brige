use crate::{
    model::{LoginPathUpdate, Server, MAX_SERVER_NOTES_CHARS, MCP_OPERATIONS},
    state::AppState,
};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

pub(crate) const CREDENTIAL_SERVICE: &str = "dev.remotedesk.ssh";
pub(crate) const AI_API_KEY_ACCOUNT: &str = "ai_approval_api_key";

pub fn read_ai_api_key() -> Result<Option<String>> {
    match keyring::Entry::new(CREDENTIAL_SERVICE, AI_API_KEY_ACCOUNT)?.get_password() {
        Ok(password) if !password.is_empty() => Ok(Some(password)),
        Ok(_) | Err(keyring::Error::NoEntry) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub fn write_ai_api_key(key: &str) -> Result<()> {
    keyring::Entry::new(CREDENTIAL_SERVICE, AI_API_KEY_ACCOUNT)?
        .set_password(key)
        .context("Cannot save AI approval API key in system credential storage")
}

fn restore_ai_api_key(previous: Option<&str>) -> Option<String> {
    let entry = match keyring::Entry::new(CREDENTIAL_SERVICE, AI_API_KEY_ACCOUNT) {
        Ok(entry) => entry,
        Err(error) => return Some(format!("{error:#}")),
    };
    let result = match previous {
        Some(key) => entry.set_password(key),
        None => match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(error),
        },
    };
    result.err().map(|error| format!("{error:#}"))
}

pub(crate) fn restore_ai_api_key_value(previous: Option<&str>) -> std::result::Result<(), String> {
    restore_ai_api_key(previous).map_or(Ok(()), Err)
}

fn validate_notes(notes: &str) -> Result<()> {
    anyhow::ensure!(
        notes.chars().count() <= MAX_SERVER_NOTES_CHARS,
        "Server notes must be at most {MAX_SERVER_NOTES_CHARS} characters"
    );
    anyhow::ensure!(!notes.contains('\0'), "Server notes must not contain NUL");
    Ok(())
}

pub fn update_notes(state: &AppState, id: &str, notes: String) -> Result<Server> {
    update_notes_inner(state, id, notes, false)
}

pub fn update_notes_for_mcp(state: &AppState, id: &str, notes: String) -> Result<Server> {
    update_notes_inner(state, id, notes, true)
}

fn update_notes_inner(
    state: &AppState,
    id: &str,
    notes: String,
    mcp_access: bool,
) -> Result<Server> {
    validate_notes(&notes)?;
    let mut config = state.config.lock().unwrap();
    let live = config
        .servers
        .iter_mut()
        .find(|s| s.id == id)
        .ok_or_else(|| {
            crate::error::error_with_details(
                "SERVER_NOT_FOUND",
                "Server not found; use a server_id from list_servers",
                json!({"field":"server_id","server_id":id}),
            )
        })?;
    if mcp_access {
        anyhow::ensure!(live.enabled, "SERVER_DISABLED: Server is disabled");
        anyhow::ensure!(
            live.mcp_enabled,
            "PERMISSION_DENIED: Server is unavailable to MCP"
        );
    }
    if live.notes == notes {
        return Ok(live.clone());
    }
    let updated_at = (!notes.is_empty()).then(|| chrono::Utc::now().to_rfc3339());
    state.database.lock().unwrap().update_server_notes(
        id,
        &notes,
        updated_at.as_deref().unwrap_or(""),
    )?;
    live.notes = notes;
    live.notes_updated_at = updated_at;
    Ok(live.clone())
}

pub fn server(state: &AppState, id: &str) -> Result<Server> {
    state
        .config
        .lock()
        .unwrap()
        .servers
        .iter()
        .find(|s| s.id == id)
        .cloned()
        .ok_or_else(|| {
            crate::error::error_with_details(
                "SERVER_NOT_FOUND",
                "Server not found; use a server_id from list_servers",
                json!({"field":"server_id","server_id":id}),
            )
        })
}

pub fn route(state: &AppState, server_id: &str) -> Result<crate::ssh::ConnectionRoute> {
    let config = state.config.lock().unwrap();
    let route = crate::ssh::resolve_route(&config.servers, server_id)?;
    Ok(route.with_config(&config.revisions))
}

pub fn route_and_server(
    state: &AppState,
    server_id: &str,
) -> Result<(Server, crate::ssh::ConnectionRoute)> {
    let config = state.config.lock().unwrap();
    let server = config
        .servers
        .iter()
        .find(|s| s.id == server_id)
        .cloned()
        .ok_or_else(|| {
            crate::error::error_with_details(
                "SERVER_NOT_FOUND",
                "Server not found; use a server_id from list_servers",
                json!({"field":"server_id","server_id":server_id}),
            )
        })?;
    let route = crate::ssh::resolve_route(&config.servers, server_id)?;
    Ok((server, route.with_config(&config.revisions)))
}

pub fn route_impact(state: &AppState, server_id: &str) -> Value {
    let dependents = {
        let config = state.config.lock().unwrap();
        crate::ssh::dependents(&config.servers, server_id)
    };
    let mut ids = vec![server_id.to_owned()];
    ids.extend(dependents.clone());
    let terminals = state
        .terminals
        .lock()
        .unwrap()
        .values()
        .filter(|t| ids.contains(&t.info().server_id) && t.info().alive)
        .count();
    let tunnels = state
        .tunnels
        .list(None)
        .into_iter()
        .filter(|t| ids.contains(&t.server_id))
        .count();
    let sessions: usize = ids
        .iter()
        .map(|id| state.exec_sessions.active_count(id))
        .sum();
    let transfers: usize = ids.iter().map(|id| state.transfers.active_count(id)).sum();
    serde_json::json!({
        "server_id": server_id,
        "dependent_servers": dependents,
        "terminals": terminals,
        "tunnels": tunnels,
        "sessions": sessions,
        "transfers": transfers,
    })
}

pub fn save(state: &AppState, server: Server, secret: Option<String>) -> Result<Server> {
    save_with_login_path(state, server, secret, None, None)
}

pub fn save_with_login_path(
    state: &AppState,
    mut server: Server,
    secret: Option<String>,
    login_path_update: Option<LoginPathUpdate>,
    notes_update: Option<String>,
) -> Result<Server> {
    if let Some(notes) = &notes_update {
        validate_notes(notes)?;
    }
    if let Some(path) = login_path_update
        .as_ref()
        .and_then(|update| update.value.as_ref())
    {
        anyhow::ensure!(
            !path.contains('\0') && path.len() <= 65536,
            "Invalid PATH: must not contain NUL or exceed 65536 bytes"
        );
    }
    if let Some(permissions) = &mut server.mcp_permissions {
        permissions.retain(|kind| kind != "terminal_resize");
        anyhow::ensure!(
            permissions
                .iter()
                .all(|kind| MCP_OPERATIONS.contains(&kind.as_str())),
            "Unknown MCP permission"
        );
        permissions.sort();
        permissions.dedup();
        server.allow_exec = permissions.iter().any(|kind| kind == "exec");
        server.allow_write = permissions
            .iter()
            .any(|kind| matches!(kind.as_str(), "write_file" | "edit_file" | "remove_path"));
        server.allow_terminal = permissions
            .iter()
            .any(|kind| kind.starts_with("terminal_") || kind == "list_terminals");
    }
    server.name = server.name.trim().to_string();
    server.host = server.host.trim().to_string();
    if server.name.is_empty()
        || server.host.is_empty()
        || server.username.trim().is_empty()
        || server.port == 0
    {
        bail!("Server name, host, username and a valid port are required")
    }
    if !["password", "key", "agent"].contains(&server.auth.as_str()) {
        bail!("Unsupported authentication method")
    }
    if server.auth == "key" && server.key_path.is_empty() {
        bail!("Private key path must be absolute")
    }
    if !server.root.starts_with('/') || server.root.split('/').any(|p| p == "..") {
        bail!("File root must be absolute and must not contain ..")
    }
    let mut config = state.config.lock().unwrap();
    if server.id.is_empty() {
        server.id = crate::id::generate_unique(|candidate| {
            Ok(config.servers.iter().any(|s| s.id == candidate))
        })?;
    }
    let previous = config.servers.iter().find(|s| s.id == server.id).cloned();
    let identity_changed = config
        .servers
        .iter()
        .find(|s| s.id == server.id)
        .is_some_and(|old| {
            old.host != server.host
                || old.port != server.port
                || old.username != server.username
                || old.jump_server_id != server.jump_server_id
        });
    if let Some(old) = config.servers.iter().find(|s| s.id == server.id) {
        server.login_path = old.login_path.clone();
        server.login_path_synced_at = old.login_path_synced_at.clone();
        if old.host != server.host || old.port != server.port || old.username != server.username {
            server.login_path = None;
            server.login_path_synced_at = None;
        }
        if old.host != server.host || old.port != server.port {
            server.fingerprint.clear();
        }

        if old.jump_server_id != server.jump_server_id {
            server.fingerprint.clear();
            server.login_path = None;
            server.login_path_synced_at = None;
        }
    } else {
        server.login_path = None;
        server.login_path_synced_at = None;
        if !server.fingerprint.is_empty() {
            bail!("Leave the fingerprint empty for a new server, then verify the host")
        }
    }
    if let Some(update) = login_path_update.filter(|_| !identity_changed) {
        server.login_path = update.value;
        server.login_path_synced_at = None;
    }
    let notes_update = if identity_changed && notes_update.is_none() {
        Some(String::new())
    } else {
        notes_update
    };
    let (notes, notes_updated_at) = match notes_update {
        Some(notes) => {
            let has_notes = !notes.is_empty();
            if let Some(old) = &previous {
                anyhow::ensure!(
                    old.notes_updated_at == server.notes_updated_at,
                    "NOTES_CONFLICT: Server notes changed since the editor was opened; reload and retry"
                );
                if old.notes == notes {
                    (notes, old.notes_updated_at.clone())
                } else {
                    (notes, has_notes.then(|| chrono::Utc::now().to_rfc3339()))
                }
            } else {
                (notes, has_notes.then(|| chrono::Utc::now().to_rfc3339()))
            }
        }
        None => (
            previous
                .as_ref()
                .map(|old| old.notes.clone())
                .unwrap_or_default(),
            previous
                .as_ref()
                .and_then(|old| old.notes_updated_at.clone()),
        ),
    };
    server.notes = notes;
    server.notes_updated_at = notes_updated_at;
    let mut next = config.clone();
    if let Some(s) = next.servers.iter_mut().find(|s| s.id == server.id) {
        *s = server.clone();
    } else {
        next.servers.push(server.clone());
    }

    next.revisions.entry(server.id.clone()).or_default();

    crate::ssh::validate_config(&next.servers)?;
    let affected = {
        let mut ids = vec![server.id.clone()];
        ids.extend(crate::ssh::dependents(&config.servers, &server.id));
        ids
    };

    let fingerprint_changed = previous
        .as_ref()
        .is_some_and(|old| old.fingerprint != server.fingerprint);
    let security_revoked = previous.as_ref().is_some_and(|old| {
        (old.enabled && !server.enabled)
            || (!old.fingerprint.is_empty() && server.fingerprint.is_empty())
    });
    let terminal_revoked = previous
        .as_ref()
        .is_some_and(|old| terminal_access(old) && !terminal_access(&server));
    let forward_revoked = previous.as_ref().is_some_and(|old| {
        old.permits_mcp("port_forward_open") && !server.permits_mcp("port_forward_open")
    });
    let exec_revoked = previous
        .as_ref()
        .is_some_and(|old| old.permits_mcp("exec_session") && !server.permits_mcp("exec_session"));
    let connection_changed = identity_changed
        || fingerprint_changed
        || secret.as_deref().is_some_and(|secret| !secret.is_empty())
        || previous
            .as_ref()
            .is_some_and(|old| old.auth != server.auth || old.key_path != server.key_path);

    let new_secret = secret.filter(|secret| !secret.is_empty());
    let mut previous_secret = None;
    if let Some(ref secret) = new_secret {
        let entry = keyring::Entry::new(CREDENTIAL_SERVICE, &server.id)?;
        previous_secret = match entry.get_password() {
            Ok(password) => Some(password),
            Err(keyring::Error::NoEntry) => None,
            Err(error) => return Err(error.into()),
        };
        entry
            .set_password(secret)
            .context("Cannot save system credentials")?;
    }

    if let Err(error) = state.database.lock().unwrap().save_server(&server) {
        let restore_error = if new_secret.is_some() {
            restore_credentials(&server.id, previous_secret.as_deref())
        } else {
            None
        };
        return Err(match restore_error {
            Some(restore_error) => error.context(format!(
                "Saving server failed; additionally restoring previous credentials failed: {restore_error}"
            )),
            None => error,
        });
    }
    let invalidate_ssh = connection_changed || security_revoked;
    if invalidate_ssh {
        for id in &affected {
            next.revisions.entry(id.clone()).or_default().bump();
        }
        state.sessions.invalidate(&affected);
    }
    *config = next;
    drop(config);

    if security_revoked {
        for id in &affected {
            state.disconnect_server(id);
        }
    } else if invalidate_ssh {
        close_capabilities(state, &affected);
    } else {
        if terminal_revoked {
            crate::terminal::close_server(&state.terminals, &server.id);
        }
        if forward_revoked {
            state.tunnels.stop_mcp_server(&server.id);
        }
        if exec_revoked {
            state.exec_sessions.close_mcp_server(&server.id);
        }
    }

    Ok(server)
}

pub fn sync_login_path(state: &AppState, id: &str) -> Result<Server> {
    let server = server(state, id)?;
    anyhow::ensure!(server.enabled, "Server is disabled");
    let settings = state.settings.lock().unwrap().clone();
    let route = route(state, &server.id)?;
    let path = crate::execution::sync_login_path(&route, &settings)?;
    store_login_path(state, &server, path)
}

pub fn store_login_path(state: &AppState, expected: &Server, path: String) -> Result<Server> {
    anyhow::ensure!(
        !path.contains('\0') && path.len() <= 65536,
        "Invalid login PATH"
    );
    let mut config = state.config.lock().unwrap();
    let live = config
        .servers
        .iter_mut()
        .find(|s| s.id == expected.id)
        .context("Server was removed during PATH synchronization")?;
    anyhow::ensure!(
        serde_json::to_value(live.without_notes())?
            == serde_json::to_value(expected.without_notes())?,
        "Server configuration changed during PATH synchronization; retry"
    );
    let mut updated = live.clone();
    updated.login_path = Some(path);
    updated.login_path_synced_at = Some(chrono::Utc::now().to_rfc3339());
    state.database.lock().unwrap().save_server(&updated)?;
    *live = updated.clone();
    Ok(updated)
}

pub fn remove(state: &AppState, id: &str) -> Result<()> {
    if state
        .terminals
        .lock()
        .unwrap()
        .values()
        .any(|t| t.info().server_id == id && t.info().alive)
    {
        bail!("Close this server's terminal sessions first")
    }
    let mut config = state.config.lock().unwrap();
    let dependents = crate::ssh::dependents(&config.servers, id);
    if !dependents.is_empty() {
        let names: Vec<String> = config
            .servers
            .iter()
            .filter(|s| dependents.contains(&s.id))
            .map(|s| s.name.clone())
            .collect();
        bail!(
            "Cannot delete a jump server that is still in use by: {}",
            names.join(", ")
        );
    }
    let mut next = config.clone();
    next.servers.retain(|s| s.id != id);

    if let Some(revision) = next.revisions.get(id) {
        revision.bump();
    }
    next.revisions.remove(id);
    state.database.lock().unwrap().remove_server(id)?;
    *config = next;
    drop(config);
    state.disconnect_server(id);
    crate::terminal::remove_server(&state.terminals, id);
    match keyring::Entry::new(CREDENTIAL_SERVICE, id)?.delete_credential() {
        Ok(_) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn terminal_access(server: &Server) -> bool {
    server
        .effective_mcp_permissions()
        .iter()
        .any(|kind| kind.starts_with("terminal_") || *kind == "list_terminals")
}

fn close_capabilities(state: &AppState, server_ids: &[String]) {
    for id in server_ids {
        state.tunnels.stop_server(id);
        crate::terminal::close_server(&state.terminals, id);
        state.exec_sessions.close_server(id);
    }
}

fn restore_credentials(server_id: &str, previous_secret: Option<&str>) -> Option<String> {
    let entry = match keyring::Entry::new(CREDENTIAL_SERVICE, server_id) {
        Ok(entry) => entry,
        Err(error) => {
            let message = format!("Cannot restore previous credential: {error:#}");
            eprintln!("{message}");
            return Some(message);
        }
    };
    let restored = match previous_secret {
        Some(password) => entry.set_password(password),
        None => match entry.delete_credential() {
            Ok(()) => Ok(()),
            Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(error),
        },
    };
    match restored {
        Ok(()) => None,
        Err(error) => {
            let message = format!("Cannot restore previous credential: {error:#}");
            eprintln!("{message}");
            Some(message)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deleting_a_server_invalidates_routes_resolved_before_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::open(dir.path().join("data")).unwrap();
        let server = state
            .save_server(
                Server {
                    name: "fixture".into(),
                    host: "127.0.0.1".into(),
                    username: "root".into(),
                    auth: "agent".into(),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let snapshot_route = route(&state, &server.id).unwrap();
        assert!(snapshot_route.is_current());
        remove(&state, &server.id).unwrap();
        assert!(!snapshot_route.is_current());
        assert!(route(&state, &server.id).is_err());
    }

    fn jump_chain() -> (AppStateGuard, Server, Server) {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::open(dir.path().join("data")).unwrap();
        let gateway = state
            .save_server(
                Server {
                    name: "gateway".into(),
                    host: "127.0.0.1".into(),
                    username: "root".into(),
                    auth: "agent".into(),
                    mcp_permissions: Some(vec!["terminal_open".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let target = state
            .save_server(
                Server {
                    name: "target".into(),
                    host: "127.0.0.2".into(),
                    username: "root".into(),
                    auth: "agent".into(),
                    jump_server_id: Some(gateway.id.clone()),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        (AppStateGuard { state, _dir: dir }, gateway, target)
    }

    struct AppStateGuard {
        state: std::sync::Arc<AppState>,
        _dir: tempfile::TempDir,
    }

    #[test]
    fn permission_changes_do_not_invalidate_connections() {
        let (guard, gateway, target) = jump_chain();
        let gateway_route = route(&guard.state, &gateway.id).unwrap();
        let target_route = route(&guard.state, &target.id).unwrap();
        let mut changed = gateway.clone();
        changed.mcp_permissions = Some(vec!["read_file".into()]);
        guard.state.save_server(changed, None).unwrap();
        assert!(gateway_route.is_current());
        assert!(target_route.is_current());
    }

    #[test]
    fn disabling_a_jump_server_invalidates_dependent_routes() {
        let (guard, gateway, target) = jump_chain();
        let target_route = route(&guard.state, &target.id).unwrap();
        let mut changed = gateway.clone();
        changed.enabled = false;
        guard.state.save_server(changed, None).unwrap();
        assert!(!target_route.is_current());
    }
}
