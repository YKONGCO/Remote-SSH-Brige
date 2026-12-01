use crate::model::{Server, MAX_JUMP_HOPS};
use anyhow::Result;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

#[derive(Clone, Debug, Default)]
pub struct ConnectionRevision {
    value: Arc<AtomicU64>,
}

impl ConnectionRevision {
    pub fn new() -> Self {
        Self {
            value: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn bump(&self) {
        self.value.fetch_add(1, Ordering::SeqCst);
    }

    pub fn value(&self) -> u64 {
        self.value.load(Ordering::SeqCst)
    }

    pub fn is_current(&self, snapshot: u64) -> bool {
        self.value() == snapshot
    }
}

#[derive(Clone, Debug)]
pub struct ConnectionRoute {
    servers: Vec<Server>,

    revision: ConnectionRevision,

    revision_value: u64,
}

impl ConnectionRoute {
    pub fn new(servers: Vec<Server>) -> Self {
        debug_assert!(!servers.is_empty());
        Self {
            servers,
            revision: ConnectionRevision::new(),
            revision_value: 0,
        }
    }

    pub fn with_config(mut self, revisions: &HashMap<String, ConnectionRevision>) -> Self {
        if let Some(revision) = revisions.get(&self.target().id) {
            self.revision_value = revision.value();
            self.revision = revision.clone();
        }
        self
    }

    pub fn revision(&self) -> &ConnectionRevision {
        &self.revision
    }

    pub fn revision_value(&self) -> u64 {
        self.revision_value
    }

    pub fn is_current(&self) -> bool {
        self.revision.is_current(self.revision_value)
    }

    pub fn signature(&self) -> String {
        format!("{}:{}", self.target().id, self.revision_value)
    }

    pub fn target(&self) -> &Server {
        self.servers
            .last()
            .expect("connection route always has a target")
    }

    pub fn hops(&self) -> &[Server] {
        &self.servers[..self.servers.len() - 1]
    }

    pub fn servers(&self) -> &[Server] {
        &self.servers
    }

    pub fn is_direct(&self) -> bool {
        self.servers.len() == 1
    }

    pub fn jump_count(&self) -> usize {
        self.servers.len() - 1
    }

    pub fn display_path(&self) -> Vec<String> {
        let mut path = Vec::with_capacity(self.servers.len() + 1);
        path.push("本地设备".to_owned());
        path.extend(self.servers.iter().map(|s| {
            if s.name.is_empty() {
                format!("{}:{}", s.host, s.port)
            } else {
                s.name.clone()
            }
        }));
        path
    }
}

pub(crate) fn jump_error(
    code: &'static str,
    message: &'static str,
    node: &Server,
    hop: usize,
    stage: &str,
    extra: Value,
) -> anyhow::Error {
    let mut details = json!({
        "server_id": node.id,
        "server_name": node.name,
        "hop": hop,
        "stage": stage,
    });
    if let (Some(object), Some(extra)) = (details.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            object.insert(key.clone(), value.clone());
        }
    }
    crate::error::error_with_details(code, message, details)
}

pub fn resolve_route(servers: &[Server], target_id: &str) -> Result<ConnectionRoute> {
    let mut chain: Vec<Server> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut current = Some(target_id.to_owned());

    while let Some(id) = current {
        if !seen.insert(id.clone()) {
            let node = chain.last().cloned().unwrap_or_else(|| Server {
                id: id.clone(),
                name: id.clone(),
                ..Default::default()
            });
            return Err(jump_error(
                "SSH_JUMP_CYCLE",
                "Jump server path contains a cycle; connection aborted",
                &node,
                chain.len(),
                "validation",
                json!({"cycle_server_id": id, "path": chain.iter().map(|s| s.id.clone()).collect::<Vec<_>>()}),
            ));
        }
        let Some(server) = servers.iter().find(|s| s.id == id).cloned() else {
            if chain.is_empty() {
                return Err(crate::error::error_with_details(
                    "SERVER_NOT_FOUND",
                    "Server not found; use a server_id from list_servers",
                    json!({"field":"server_id","server_id":id}),
                ));
            }
            let upstream = chain
                .last()
                .expect("chain is not empty when following a jump server");
            return Err(jump_error(
                "SSH_JUMP_NOT_FOUND",
                "Jump server referenced by this server does not exist",
                upstream,
                chain.len() - 1,
                "validation",
                json!({"jump_server_id": id}),
            ));
        };
        chain.push(server.clone());
        if server.jump_server_id.is_some() && chain.len() > MAX_JUMP_HOPS {
            return Err(jump_error(
                "SSH_JUMP_DEPTH_EXCEEDED",
                "Jump server path exceeds the maximum number of hops",
                &server,
                chain.len() - 1,
                "validation",
                json!({"max_jump_hops": MAX_JUMP_HOPS}),
            ));
        }
        current = server.jump_server_id.clone();
    }

    chain.reverse();
    Ok(ConnectionRoute::new(chain))
}

pub fn validate_config(servers: &[Server]) -> Result<()> {
    for server in servers {
        resolve_route(servers, &server.id)
            .map_err(|error| crate::error::with_stage(error, "validation"))?;
    }
    Ok(())
}

pub fn dependents(servers: &[Server], upstream_id: &str) -> Vec<String> {
    servers
        .iter()
        .filter(|server| server.id != upstream_id)
        .filter(|server| {
            resolve_route(servers, &server.id)
                .is_ok_and(|route| route.hops().iter().any(|s| s.id == upstream_id))
        })
        .map(|server| server.id.clone())
        .collect()
}

/// Whether two servers share the same SSH connection-relevant configuration.
/// Display-only fields (name, group, color, remarks) and permission/state
/// fields do not affect an existing connection.
pub fn connection_unchanged(left: &Server, right: &Server) -> bool {
    connection_identity(&ConnectionRoute::new(vec![left.clone()]))
        == connection_identity(&ConnectionRoute::new(vec![right.clone()]))
}

pub fn connection_identity(route: &ConnectionRoute) -> String {
    let mut identity = format!("v1\0{}\0", route.servers.len());
    for server in route.servers() {
        identity.push_str(&format!(
            "{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0",
            server.id,
            server.host,
            server.port,
            server.username,
            server.auth,
            server.key_path,
            server.fingerprint,
            server.jump_server_id.as_deref().unwrap_or(""),
        ));
    }
    identity
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(id: &str, jump: Option<&str>) -> Server {
        Server {
            id: id.into(),
            name: format!("server-{id}"),
            host: format!("{id}.internal"),
            port: 22,
            username: "root".into(),
            auth: "agent".into(),
            fingerprint: format!("SHA256:{id}"),
            jump_server_id: jump.map(str::to_owned),
            ..Default::default()
        }
    }

    #[test]
    fn direct_route_has_no_hops() {
        let servers = vec![server("target", None)];
        let route = resolve_route(&servers, "target").unwrap();
        assert!(route.is_direct());
        assert_eq!(route.jump_count(), 0);
        assert_eq!(route.target().id, "target");
        assert_eq!(route.display_path(), vec!["本地设备", "server-target"]);
    }

    #[test]
    fn single_and_multi_hop_routes_are_ordered_from_local() {
        let servers = vec![
            server("a", None),
            server("b", Some("a")),
            server("target", Some("b")),
        ];
        let route = resolve_route(&servers, "target").unwrap();
        let ids: Vec<_> = route.servers().iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "target"]);
        assert_eq!(route.jump_count(), 2);
        assert_eq!(route.display_path().len(), 4);
    }

    #[test]
    fn missing_jump_server_is_rejected() {
        let servers = vec![server("target", Some("missing"))];
        let error = resolve_route(&servers, "target").unwrap_err();
        assert_eq!(crate::error::error_code(&error), "SSH_JUMP_NOT_FOUND");
        let details = error
            .downcast_ref::<crate::error::OperationError>()
            .unwrap()
            .details
            .as_ref()
            .unwrap();
        assert_eq!(details["jump_server_id"], "missing");
    }

    #[test]
    fn self_reference_and_cycles_are_rejected() {
        let servers = vec![
            server("a", Some("a")),
            server("b", Some("c")),
            server("c", Some("b")),
        ];
        assert_eq!(
            crate::error::error_code(&resolve_route(&servers, "a").unwrap_err()),
            "SSH_JUMP_CYCLE"
        );
        assert_eq!(
            crate::error::error_code(&resolve_route(&servers, "b").unwrap_err()),
            "SSH_JUMP_CYCLE"
        );
    }

    #[test]
    fn depth_limit_is_enforced() {
        let servers = vec![
            server("a", None),
            server("b", Some("a")),
            server("c", Some("b")),
            server("d", Some("c")),
            server("target", Some("d")),
        ];
        let error = resolve_route(&servers, "target").unwrap_err();
        assert_eq!(crate::error::error_code(&error), "SSH_JUMP_DEPTH_EXCEEDED");
    }

    #[test]
    fn dependents_include_indirect_users() {
        let servers = vec![
            server("a", None),
            server("b", Some("a")),
            server("c", Some("b")),
            server("unrelated", None),
        ];
        let mut found = dependents(&servers, "a");
        found.sort();
        assert_eq!(found, ["b", "c"]);
        assert!(dependents(&servers, "c").is_empty());
    }

    #[test]
    fn connection_identity_covers_every_hop_without_version_data() {
        let servers = vec![server("a", None), server("target", Some("a"))];
        let original = connection_identity(&resolve_route(&servers, "target").unwrap());
        let mut changed = servers.clone();
        changed[0].host = "other.internal".into();
        assert_ne!(
            original,
            connection_identity(&resolve_route(&changed, "target").unwrap())
        );
        let mut changed = servers.clone();
        changed[1].username = "admin".into();
        assert_ne!(
            original,
            connection_identity(&resolve_route(&changed, "target").unwrap())
        );
        let mut renamed = servers;
        renamed[1].name = "renamed".into();
        assert_eq!(
            original,
            connection_identity(&resolve_route(&renamed, "target").unwrap())
        );
    }

    #[test]
    fn route_validity_follows_the_targets_shared_revision() {
        let servers = vec![
            server("a", None),
            server("b", Some("a")),
            server("independent", None),
        ];
        let revisions: HashMap<String, ConnectionRevision> = HashMap::from([
            ("a".to_owned(), ConnectionRevision::new()),
            ("b".to_owned(), ConnectionRevision::new()),
            ("independent".to_owned(), ConnectionRevision::new()),
        ]);
        let through_a = resolve_route(&servers, "b")
            .unwrap()
            .with_config(&revisions);
        let independent = resolve_route(&servers, "independent")
            .unwrap()
            .with_config(&revisions);
        assert!(through_a.is_current());
        assert!(independent.is_current());

        for id in std::iter::once("a").chain(dependents(&servers, "a").iter().map(String::as_str)) {
            revisions[id].bump();
        }
        assert!(!through_a.is_current());
        assert!(independent.is_current());
        let fresh = resolve_route(&servers, "b")
            .unwrap()
            .with_config(&revisions);
        assert_ne!(through_a.signature(), fresh.signature());
    }
}
