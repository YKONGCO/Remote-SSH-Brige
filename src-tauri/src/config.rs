//! Server configuration ownership: validation, persistence, route resolution
//! and connection-version publication.

use crate::{
    model::{LoginPathUpdate, Server, MCP_OPERATIONS},
    state::AppState,
};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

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
    let jobs: usize = ids.iter().map(|id| state.jobs.active_count(id)).sum();
    let transfers: usize = ids.iter().map(|id| state.transfers.active_count(id)).sum();
    serde_json::json!({
        "server_id": server_id,
        "dependent_servers": dependents,
        "terminals": terminals,
        "tunnels": tunnels,
        "jobs": jobs,
        "transfers": transfers,
    })
}

pub fn save(state: &AppState, server: Server, secret: Option<String>) -> Result<Server> {
    save_with_login_path(state, server, secret, None)
}

pub fn save_with_login_path(
    state: &AppState,
    mut server: Server,
    secret: Option<String>,
    login_path_update: Option<LoginPathUpdate>,
) -> Result<Server> {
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
    if server.id.is_empty() {
        server.id = uuid::Uuid::new_v4().to_string();
    }
    let mut config = state.config.lock().unwrap();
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
        // A different upstream path may reach a different host behind the
        // same address; the user must re-verify the target fingerprint.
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
    let mut next = config.clone();
    if let Some(s) = next.servers.iter_mut().find(|s| s.id == server.id) {
        *s = server.clone();
    } else {
        next.servers.push(server.clone());
    }
    // Every server needs a shared version token from the moment it is added.
    // Without this, routes resolved for a new server would hold a private
    // revision that later saves or deletion could not invalidate.
    next.revisions.entry(server.id.clone()).or_default();
    // Validate the whole snapshot before persisting: the new jump path must
    // not leave this or any dependent server with an invalid route.
    crate::ssh::validate_config(&next.servers)?;
    let affected = {
        let mut ids = vec![server.id.clone()];
        ids.extend(crate::ssh::dependents(&config.servers, &server.id));
        ids
    };
    // The edited server's own connection attributes decide whether paths
    // change. Every dependent target shares this outcome and is bumped
    // together below; no need to rebuild each full path twice.
    let security_revoked = previous.as_ref().is_some_and(|old| {
        (old.enabled && !server.enabled)
            || (!old.fingerprint.is_empty() && server.fingerprint.is_empty())
    });
    let terminal_revoked = previous
        .as_ref()
        .is_some_and(|old| old.allow_terminal && !server.allow_terminal);
    let connection_changed = identity_changed
        || secret.as_deref().is_some_and(|secret| !secret.is_empty())
        || previous
            .as_ref()
            .is_some_and(|old| old.auth != server.auth || old.key_path != server.key_path);

    // Credentials are written only after the whole configuration passed
    // validation, so a rejected path change cannot replace a password.
    let new_secret = secret.filter(|secret| !secret.is_empty());
    let mut previous_secret = None;
    if let Some(ref secret) = new_secret {
        let entry = keyring::Entry::new("dev.remotedesk.ssh", &server.id)?;
        previous_secret = match entry.get_password() {
            Ok(password) => Some(password),
            Err(keyring::Error::NoEntry) => None,
            Err(error) => return Err(error.into()),
        };
        entry
            .set_password(secret)
            .context("Cannot save system credentials")?;
    }

    // Publish config first: validation, credentials and SQLite have all
    // succeeded by this point. Bumping afterwards avoids invalidating live
    // connections for a save that ultimately failed.
    if let Err(error) = state.database.lock().unwrap().save_server(&server) {
        // Keyring and SQLite cannot share a transaction. Restore the old
        // credential so the stored secret always matches the stored config.
        if new_secret.is_some() {
            if let Ok(entry) = keyring::Entry::new("dev.remotedesk.ssh", &server.id) {
                let restored = match &previous_secret {
                    Some(password) => entry.set_password(password),
                    None => entry.delete_credential(),
                };
                if let Err(restore_error) = restored {
                    eprintln!("Cannot restore previous credential: {restore_error:#}");
                }
            }
        }
        return Err(error);
    }
    if connection_changed || security_revoked || terminal_revoked {
        // Path and security changes invalidate the whole affected chain. A
        // terminal-only permission change stays local: downstream job and
        // transfer sessions must not be forced to reconnect.
        let invalidated: &[String] = if connection_changed || security_revoked {
            &affected
        } else {
            std::slice::from_ref(&server.id)
        };
        for id in invalidated {
            next.revisions.entry(id.clone()).or_default().bump();
        }
        // Idle eviction is cheap and stays under the config lock: no new
        // route can be resolved with the new version until the lock is
        // released, so a fresh idle session cannot be evicted here.
        state.sessions.invalidate(invalidated);
    }
    *config = next;
    drop(config);
    // Stopping tunnels/terminals/jobs/transfers may wait for task exit.
    // Never hold the global config lock while doing so. A terminal
    // permission change only closes this server's terminals: downstream
    // jobs and transfers must keep running.
    let mut tunnel_ids = Vec::new();
    let mut terminal_ids = Vec::new();
    if connection_changed || security_revoked {
        tunnel_ids.extend(affected.iter().cloned());
        terminal_ids.extend(affected.iter().cloned());
    } else if terminal_revoked {
        // Terminal permission is unrelated to port forwarding and to jobs on
        // dependent servers; only this server's terminals are closed.
        terminal_ids.push(server.id.clone());
    }
    let security_ids: Vec<String> = if security_revoked {
        affected.clone()
    } else {
        Vec::new()
    };
    state.invalidate_connections(&tunnel_ids, &terminal_ids, &security_ids);
    // Changing the upstream path changes which host `host:port` reaches.
    // The fingerprint must be re-verified explicitly by the user; obtaining
    // a candidate fingerprint and trusting it stay separate operations.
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
        serde_json::to_value(&*live)? == serde_json::to_value(expected)?,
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
    // Routes resolved earlier still hold a clone of this revision. Bump it
    // before removing the config entry so those routes become stale and a
    // late lease return cannot re-enter a pool for a deleted server.
    if let Some(revision) = next.revisions.get(id) {
        revision.bump();
    }
    next.revisions.remove(id);
    state.database.lock().unwrap().remove_server(id)?;
    *config = next;
    drop(config);
    state.sessions.remove(id);
    state.tunnels.stop_server(id);
    state.jobs.close_server(id);
    state.transfers.pause_server(id);
    crate::terminal::remove_server(&state.terminals, id);
    match keyring::Entry::new("dev.remotedesk.ssh", id)?.delete_credential() {
        Ok(_) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e.into()),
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
    fn terminal_permission_change_is_local_to_that_server() {
        let (guard, gateway, target) = jump_chain();
        let gateway_route = route(&guard.state, &gateway.id).unwrap();
        let target_route = route(&guard.state, &target.id).unwrap();
        let mut changed = gateway.clone();
        changed.mcp_permissions = Some(vec!["read_file".into()]);
        guard.state.save_server(changed, None).unwrap();
        assert!(!gateway_route.is_current());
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
