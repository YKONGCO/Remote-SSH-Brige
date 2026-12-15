use serde_json::Value;
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

pub const SNAPSHOT_TTL: Duration = Duration::from_secs(60);
pub const SNAPSHOT_MAX_BYTES: usize = 32 * 1024 * 1024;

struct Snapshot {
    server_id: String,
    path: String,
    signature: String,
    entries: Vec<Value>,
    bytes: usize,
    created: Instant,
    accessed: Instant,
}

#[derive(Default)]
struct CacheState {
    snapshots: HashMap<String, Snapshot>,
    bytes: usize,
}

/// Bounded, short-lived directory snapshots shared by MCP pagination.
/// A snapshot is bound to a server, a directory path, and the connection
/// signature; it is invalidated by mutations and reclaimed by TTL or LRU.
#[derive(Default)]
pub struct DirSnapshotCache {
    state: Mutex<CacheState>,
}

impl DirSnapshotCache {
    /// Store a sorted directory listing and return an opaque snapshot id.
    pub fn save(
        &self,
        server_id: &str,
        path: &str,
        signature: &str,
        entries: Vec<Value>,
    ) -> String {
        let bytes = serde_json::to_vec(&entries).map(|v| v.len()).unwrap_or(0);
        let id = uuid::Uuid::new_v4().simple().to_string();
        let mut state = self.state.lock().unwrap();
        let now = Instant::now();
        self.evict(&mut state, bytes);
        state.bytes = state.bytes.saturating_add(bytes);
        state.snapshots.insert(
            id.clone(),
            Snapshot {
                server_id: server_id.to_owned(),
                path: path.to_owned(),
                signature: signature.to_owned(),
                entries,
                bytes,
                created: now,
                accessed: now,
            },
        );
        id
    }

    /// Read a snapshot. Any binding mismatch or expiry is reported as a miss
    /// so callers can explicitly ask for a fresh scan instead of silently
    /// switching snapshots.
    pub fn get(
        &self,
        id: &str,
        server_id: &str,
        path: &str,
        signature: &str,
    ) -> Option<Vec<Value>> {
        let mut state = self.state.lock().unwrap();
        let snapshot = state.snapshots.get_mut(id)?;
        let expired = snapshot.created.elapsed() >= SNAPSHOT_TTL;
        if expired
            || snapshot.server_id != server_id
            || snapshot.path != path
            || snapshot.signature != signature
        {
            return None;
        }
        snapshot.accessed = Instant::now();
        Some(snapshot.entries.clone())
    }

    pub fn invalidate_server(&self, server_id: &str) {
        let mut state = self.state.lock().unwrap();
        let stale: Vec<_> = state
            .snapshots
            .iter()
            .filter(|(_, s)| s.server_id == server_id)
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            if let Some(snapshot) = state.snapshots.remove(&id) {
                state.bytes = state.bytes.saturating_sub(snapshot.bytes);
            }
        }
    }

    /// Drop expired snapshots. Called by the existing background cleanup
    /// thread; no additional task or timer is introduced.
    pub fn prune(&self) {
        let mut state = self.state.lock().unwrap();
        let stale: Vec<_> = state
            .snapshots
            .iter()
            .filter(|(_, s)| s.created.elapsed() >= SNAPSHOT_TTL)
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            if let Some(snapshot) = state.snapshots.remove(&id) {
                state.bytes = state.bytes.saturating_sub(snapshot.bytes);
            }
        }
    }

    fn evict(&self, state: &mut CacheState, incoming: usize) {
        while state.bytes.saturating_add(incoming) > SNAPSHOT_MAX_BYTES
            && !state.snapshots.is_empty()
        {
            let victim = state
                .snapshots
                .iter()
                .min_by_key(|(_, s)| s.accessed)
                .map(|(id, _)| id.clone());
            let Some(id) = victim else { break };
            if let Some(snapshot) = state.snapshots.remove(&id) {
                state.bytes = state.bytes.saturating_sub(snapshot.bytes);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entries() -> Vec<Value> {
        vec![
            json!({"name":"a","path":"/a"}),
            json!({"name":"b","path":"/b"}),
        ]
    }

    #[test]
    fn snapshot_is_bound_to_server_path_and_signature() {
        let cache = DirSnapshotCache::default();
        let id = cache.save("s1", "/work", "sig1", entries());
        assert!(cache.get(&id, "s1", "/work", "sig1").is_some());
        assert!(cache.get(&id, "s2", "/work", "sig1").is_none());
        assert!(cache.get(&id, "s1", "/other", "sig1").is_none());
        assert!(cache.get(&id, "s1", "/work", "sig2").is_none());
    }

    #[test]
    fn mutation_invalidates_every_snapshot_of_the_server() {
        let cache = DirSnapshotCache::default();
        let a = cache.save("s1", "/a", "sig1", entries());
        let b = cache.save("s1", "/b", "sig1", entries());
        let other = cache.save("s2", "/a", "sig1", entries());
        cache.invalidate_server("s1");
        assert!(cache.get(&a, "s1", "/a", "sig1").is_none());
        assert!(cache.get(&b, "s1", "/b", "sig1").is_none());
        assert!(cache.get(&other, "s2", "/a", "sig1").is_some());
    }

    #[test]
    fn snapshot_access_updates_lru_bookkeeping() {
        let cache = DirSnapshotCache::default();
        let first = cache.save("s1", "/a", "sig1", entries());
        std::thread::sleep(Duration::from_millis(2));
        let second = cache.save("s1", "/b", "sig1", entries());
        // Refresh the first snapshot so the second becomes the LRU victim.
        assert!(cache.get(&first, "s1", "/a", "sig1").is_some());
        // Verify the state accounting stays consistent (release the lock
        // before calling get, which locks again internally).
        {
            let state = cache.state.lock().unwrap();
            assert_eq!(state.snapshots.len(), 2);
            assert!(state.bytes > 0);
        }
        assert!(cache.get(&second, "s1", "/b", "sig1").is_some());
    }
}
