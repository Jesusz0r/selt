//! Memoized flat tree maps across serial requests with bounded LRU eviction.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::TREE_MAP_CACHE_SIZE;
use git2::{Oid, Repository};

use super::trees::FlatEntry;
use super::walk::collect_tree_map;

type TreeMap = HashMap<String, FlatEntry>;
/// Small LRU ordered from least-recently-used (`index 0`) to
/// most-recently-used (`last`). For `TREE_MAP_CACHE_SIZE == 8`, scanning the
/// contiguous vec is faster than hashing and gives deterministic LRU eviction.
type TreeMapCache = Vec<(Oid, Arc<TreeMap>)>;

fn tree_map_cache() -> &'static Mutex<TreeMapCache> {
    static CACHE: std::sync::OnceLock<Mutex<TreeMapCache>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::with_capacity(TREE_MAP_CACHE_SIZE)))
}

fn lookup_lru(cache: &mut TreeMapCache, tree_oid: Oid) -> Option<Arc<TreeMap>> {
    let pos = cache.iter().position(|(oid, _)| *oid == tree_oid)?;
    let entry = cache.remove(pos);
    let hit = Arc::clone(&entry.1);
    cache.push(entry);
    Some(hit)
}

fn insert_lru(cache: &mut TreeMapCache, tree_oid: Oid, map: Arc<TreeMap>) {
    if let Some(pos) = cache.iter().position(|(oid, _)| *oid == tree_oid) {
        cache.remove(pos);
    } else if cache.len() >= TREE_MAP_CACHE_SIZE {
        cache.remove(0);
    }
    cache.push((tree_oid, map));
}

/// Cached flat map of a tree. The core process handles requests one at a
/// time, so the parent tree of the next capture is usually cached.
pub(crate) fn collect_tree_map_cached(
    repo: &Repository,
    tree_oid: Oid,
) -> Result<Arc<TreeMap>, String> {
    // Invariant: core serves one request at a time, so this mutex is never poisoned.
    if let Some(hit) = lookup_lru(
        &mut tree_map_cache()
            .lock()
            .expect("tree-map cache mutex is never poisoned: core handles requests one at a time"),
        tree_oid,
    ) {
        return Ok(hit);
    }
    let map = Arc::new(collect_tree_map(repo, tree_oid)?);
    let mut cache = tree_map_cache()
        .lock()
        .expect("tree-map cache mutex is never poisoned: core handles requests one at a time");
    insert_lru(&mut cache, tree_oid, Arc::clone(&map));
    Ok(map)
}

/// Remember the flat map of a freshly written tree.
pub(crate) fn cache_tree_map(tree_oid: Oid, map: Arc<TreeMap>) {
    let mut cache = tree_map_cache()
        .lock()
        .expect("tree-map cache mutex is never poisoned: core handles requests one at a time");
    insert_lru(&mut cache, tree_oid, map);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_oid(byte: u8) -> Oid {
        Oid::from_bytes(&[byte; 20]).expect("20-byte oid")
    }

    #[test]
    fn lru_evicts_least_recently_used_entry() {
        let mut cache = Vec::new();
        for i in 0..TREE_MAP_CACHE_SIZE {
            insert_lru(&mut cache, fake_oid(i as u8), Arc::new(HashMap::new()));
        }
        // Touch entry 0 so entry 1 becomes least recently used.
        assert!(lookup_lru(&mut cache, fake_oid(0)).is_some());
        insert_lru(&mut cache, fake_oid(99), Arc::new(HashMap::new()));
        assert!(lookup_lru(&mut cache, fake_oid(1)).is_none());
        assert!(lookup_lru(&mut cache, fake_oid(0)).is_some());
        assert!(lookup_lru(&mut cache, fake_oid(99)).is_some());
    }
}
