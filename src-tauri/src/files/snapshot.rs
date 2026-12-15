use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub const SNAPSHOT_TTL: Duration = Duration::from_secs(60);
pub const SNAPSHOT_MAX_BYTES: usize = 32 * 1024 * 1024;
const ENTRY_OVERHEAD_BYTES: usize = 64;

struct Snapshot {
    server_id: String,
    path: String,
    signature: String,
    entries: Arc<Vec<Value>>,
    bytes: usize,
    created: Instant,
    accessed: Instant,
}

#[derive(Default)]
struct CacheState {
    snapshots: HashMap<String, Snapshot>,
    bytes: usize,
}

pub struct DirSnapshotCache {
    max_bytes: usize,
    state: Mutex<CacheState>,
}

impl Default for DirSnapshotCache {
    fn default() -> Self {
        Self {
            max_bytes: SNAPSHOT_MAX_BYTES,
            state: Mutex::new(CacheState::default()),
        }
    }
}

fn estimate_bytes(entries: &[Value]) -> usize {
    let payload: usize = entries
        .iter()
        .map(|entry| serde_json::to_vec(entry).map(|v| v.len()).unwrap_or(0))
        .fold(0usize, |total, size| total.saturating_add(size));
    payload.saturating_add(entries.len().saturating_mul(ENTRY_OVERHEAD_BYTES))
}

fn normalized(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        "/"
    } else {
        trimmed
    }
}

fn is_ancestor_or_self(ancestor: &str, path: &str) -> bool {
    ancestor == path
        || ancestor == "/"
        || path
            .strip_prefix(ancestor)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn is_subtree(root: &str, path: &str) -> bool {
    root == path
        || root == "/"
        || path
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/'))
}

impl DirSnapshotCache {
    pub fn save(
        &self,
        server_id: &str,
        path: &str,
        signature: &str,
        entries: Vec<Value>,
    ) -> Option<String> {
        let bytes = estimate_bytes(&entries);
        if bytes > self.max_bytes {
            return None;
        }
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
                entries: Arc::new(entries),
                bytes,
                created: now,
                accessed: now,
            },
        );
        Some(id)
    }

    pub fn get(
        &self,
        id: &str,
        server_id: &str,
        path: &str,
        signature: &str,
    ) -> Option<Arc<Vec<Value>>> {
        let mut state = self.state.lock().unwrap();
        let expired = state
            .snapshots
            .get(id)
            .is_some_and(|snapshot| snapshot.created.elapsed() >= SNAPSHOT_TTL);
        if expired {
            if let Some(snapshot) = state.snapshots.remove(id) {
                state.bytes = state.bytes.saturating_sub(snapshot.bytes);
            }
            return None;
        }
        let snapshot = state.snapshots.get_mut(id)?;
        if snapshot.server_id != server_id
            || snapshot.path != path
            || snapshot.signature != signature
        {
            return None;
        }
        snapshot.accessed = Instant::now();
        Some(snapshot.entries.clone())
    }

    pub fn invalidate_ancestors(&self, server_id: &str, path: &str) {
        let target = normalized(path);
        self.retain_snapshots(|snapshot| {
            snapshot.server_id == server_id
                && is_ancestor_or_self(normalized(&snapshot.path), target)
        });
    }

    pub fn invalidate_subtree(&self, server_id: &str, path: &str) {
        let root = normalized(path);
        self.retain_snapshots(|snapshot| {
            snapshot.server_id == server_id && is_subtree(root, normalized(&snapshot.path))
        });
    }

    pub fn invalidate_server(&self, server_id: &str) {
        self.retain_snapshots(|snapshot| snapshot.server_id == server_id);
    }

    fn retain_snapshots(&self, remove: impl Fn(&Snapshot) -> bool) {
        let mut state = self.state.lock().unwrap();
        let stale: Vec<_> = state
            .snapshots
            .iter()
            .filter(|(_, snapshot)| remove(snapshot))
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            if let Some(snapshot) = state.snapshots.remove(&id) {
                state.bytes = state.bytes.saturating_sub(snapshot.bytes);
            }
        }
    }

    pub fn prune(&self) {
        self.retain_snapshots(|snapshot| snapshot.created.elapsed() >= SNAPSHOT_TTL);
    }

    fn evict(&self, state: &mut CacheState, incoming: usize) {
        while state.bytes.saturating_add(incoming) > self.max_bytes && !state.snapshots.is_empty() {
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

    fn small_cache(max_bytes: usize) -> DirSnapshotCache {
        DirSnapshotCache {
            max_bytes,
            state: Mutex::new(CacheState::default()),
        }
    }

    #[test]
    fn snapshot_is_bound_to_server_path_and_signature() {
        let cache = DirSnapshotCache::default();
        let id = cache
            .save("s1", "/work", "sig1", entries())
            .expect("small snapshot fits");
        assert!(cache.get(&id, "s1", "/work", "sig1").is_some());
        assert!(cache.get(&id, "s2", "/work", "sig1").is_none());
        assert!(cache.get(&id, "s1", "/other", "sig1").is_none());
        assert!(cache.get(&id, "s1", "/work", "sig2").is_none());
    }

    #[test]
    fn mutation_invalidates_every_snapshot_of_the_server() {
        let cache = DirSnapshotCache::default();
        let a = cache.save("s1", "/a", "sig1", entries()).unwrap();
        let b = cache.save("s1", "/b", "sig1", entries()).unwrap();
        let other = cache.save("s2", "/a", "sig1", entries()).unwrap();
        cache.invalidate_server("s1");
        assert!(cache.get(&a, "s1", "/a", "sig1").is_none());
        assert!(cache.get(&b, "s1", "/b", "sig1").is_none());
        assert!(cache.get(&other, "s2", "/a", "sig1").is_some());
    }

    #[test]
    fn targeted_invalidation_keeps_unrelated_directories() {
        let cache = DirSnapshotCache::default();
        let root = cache.save("s1", "/", "sig1", entries()).unwrap();
        let parent = cache.save("s1", "/work", "sig1", entries()).unwrap();
        let child = cache.save("s1", "/work/sub", "sig1", entries()).unwrap();
        let sibling = cache.save("s1", "/other", "sig1", entries()).unwrap();
        let other_server = cache.save("s2", "/work", "sig1", entries()).unwrap();

        cache.invalidate_ancestors("s1", "/work/sub/file.txt");
        assert!(cache.get(&root, "s1", "/", "sig1").is_none());
        assert!(cache.get(&parent, "s1", "/work", "sig1").is_none());
        assert!(cache.get(&child, "s1", "/work/sub", "sig1").is_none());
        assert!(cache.get(&sibling, "s1", "/other", "sig1").is_some());
        assert!(cache.get(&other_server, "s2", "/work", "sig1").is_some());

        let subtree = cache
            .save("s2", "/work/removed", "sig1", entries())
            .unwrap();
        cache.invalidate_subtree("s1", "/work");
        assert!(cache.get(&other_server, "s2", "/work", "sig1").is_some());
        assert!(cache.get(&subtree, "s2", "/work/removed", "sig1").is_some());
        cache.invalidate_subtree("s2", "/work");
        assert!(cache.get(&other_server, "s2", "/work", "sig1").is_none());
        assert!(cache.get(&subtree, "s2", "/work/removed", "sig1").is_none());
    }

    #[test]
    fn snapshots_share_entries_and_respect_the_hard_budget() {
        let cache = small_cache(300);
        let first = cache.save("s1", "/a", "sig1", entries()).unwrap();
        let shared = cache.get(&first, "s1", "/a", "sig1").unwrap();
        let again = cache.get(&first, "s1", "/a", "sig1").unwrap();
        assert!(Arc::ptr_eq(&shared, &again));

        let oversized = vec![json!({"name": "x".repeat(400)})];
        assert!(cache.save("s1", "/big", "sig1", oversized).is_none());
        assert!(cache.get(&first, "s1", "/a", "sig1").is_some());
        assert!(cache.state.lock().unwrap().bytes <= 300);
    }

    #[test]
    fn expired_snapshot_is_reclaimed_on_access() {
        let cache = DirSnapshotCache::default();
        let id = cache.save("s1", "/a", "sig1", entries()).unwrap();
        {
            let mut state = cache.state.lock().unwrap();
            state.snapshots.get_mut(&id).unwrap().created = Instant::now() - SNAPSHOT_TTL;
        }
        assert!(cache.get(&id, "s1", "/a", "sig1").is_none());
        let state = cache.state.lock().unwrap();
        assert!(state.snapshots.is_empty());
        assert_eq!(state.bytes, 0);
    }

    #[test]
    fn snapshot_access_updates_lru_bookkeeping() {
        let cache = DirSnapshotCache::default();
        let first = cache.save("s1", "/a", "sig1", entries()).unwrap();
        std::thread::sleep(Duration::from_millis(2));
        let second = cache.save("s1", "/b", "sig1", entries()).unwrap();
        assert!(cache.get(&first, "s1", "/a", "sig1").is_some());
        {
            let state = cache.state.lock().unwrap();
            assert_eq!(state.snapshots.len(), 2);
            assert!(state.bytes > 0);
        }
        assert!(cache.get(&second, "s1", "/b", "sig1").is_some());
    }
}
