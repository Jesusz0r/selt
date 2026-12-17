//! Git tree merge, materialize, read, and prune ops: three-way merge,
//! destructive state materialization, tree paths, symlink targets, bounded
//! blob reads, unref with unreachable pruning.
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use git2::{ObjectFormat, Odb, Oid, Repository};
use serde_json::{Value, json};

use crate::capture::TreeLookupKind;
use crate::promote_fs::open_promotion_bound_root;
use crate::recover_store_transaction;
use crate::util::{
    has_git_segment, is_safe_relative, now_ms, object_oid, oid_ext, require_utf8_path_bytes, s,
};
use crate::{
    BUDGET_MAX_FILE_BYTES, BUDGET_MAX_PATHS, FlatEntry, GitTreeBudget,
    PROMOTION_DIRECTORY_MAX_DEPTH, PROMOTION_PATH_MAX_BYTES, READ_BLOB_MAX_BYTES,
    StoreMutationLock, StoreObjectTransaction, collect_tree_map_cached, git_blob_bytes_bounded,
    git_blob_bytes_bounded_with_odb, git_tree_entry_path, git_tree_object_bounded_with_odb,
    materialize_state_bound, nested_from_flat, open_store, pause_at_hook, publish_transaction_ref,
    resolve_tree, state_entries, tree_lookup, write_nested_tree_for_ref,
    write_transaction_object_with_oid,
};

/// A burst of unrefs shares one prune: the walk does not rerun inside this
/// many seconds.
pub(crate) const PRUNE_MIN_INTERVAL_SECS: u64 = 60;
/// Unref prunes loose objects only past this many files. Small stores skip
/// the reachability walk.
pub(crate) const PRUNE_LOOSE_THRESHOLD: u64 = 20_000;

pub(crate) fn op_merge3(req: &Value) -> Result<Value, String> {
    let store_dir = PathBuf::from(s(req, "storeDir")?);
    let max_paths = req
        .pointer("/budget/maxPaths")
        .and_then(Value::as_u64)
        .unwrap_or(BUDGET_MAX_PATHS as u64) as usize;
    let max_file_bytes = req
        .pointer("/budget/maxFileBytes")
        .and_then(Value::as_u64)
        .unwrap_or(BUDGET_MAX_FILE_BYTES);
    // Input resolution, tree publication, and the protective merge ref are
    // one store mutation. Unref/prune cannot race any part of it.
    let _mutation_lock = StoreMutationLock::acquire(&store_dir, req)?;
    let store = open_store(&store_dir, req)?;
    recover_store_transaction(&store_dir, &store)?;
    let mut object_transaction = StoreObjectTransaction::new(&store_dir, req);
    let ours = oid_ext(&store, &s(req, "ours")?)?;
    let theirs = oid_ext(&store, &s(req, "theirs")?)?;
    // The commit graph provides the base: every state chains from the root
    // primary state, so its LCA is that root.
    let base = store
        .merge_base(ours, theirs)
        .map_err(|e| format!("merge base failed: {e}"))?;
    let base_tree = store
        .find_commit(base)
        .map_err(|e| e.to_string())?
        .tree()
        .map_err(|e| e.to_string())?;
    let ours_tree = store
        .find_commit(ours)
        .map_err(|e| e.to_string())?
        .tree()
        .map_err(|e| e.to_string())?;
    let theirs_tree = store
        .find_commit(theirs)
        .map_err(|e| e.to_string())?
        .tree()
        .map_err(|e| e.to_string())?;

    // Track every blob oid already present in the input trees so newly
    // synthesized auto-merged blobs are explicitly staged and fsynced through
    // StoreObjectTransaction.
    let mut known_oids: HashSet<Oid> = HashSet::new();
    for tree_id in [base_tree.id(), ours_tree.id(), theirs_tree.id()] {
        let map = collect_tree_map_cached(&store, tree_id)?;
        for (_, oid) in map.values() {
            known_oids.insert(*oid);
        }
    }

    // Intercept libgit2's internal ODB writes during merge_trees in a high-
    // priority in-memory mempack so auto-merged blobs never bypass
    // StoreObjectTransaction onto disk without staging, fsync, or rollback.
    let odb = store
        .odb()
        .map_err(|e| format!("open Git object database failed: {e}"))?;
    let _mempack = odb
        .add_new_mempack_backend(1_000)
        .map_err(|e| format!("attach merge mempack failed: {e}"))?;

    let index = store
        .merge_trees(&base_tree, &ours_tree, &theirs_tree, None)
        .map_err(|e| format!("merge failed: {e}"))?;
    let mut conflicts: Vec<String> = Vec::new();
    for conflict in index.conflicts().map_err(|e| e.to_string())? {
        let conflict = conflict.map_err(|e| format!("merge conflict entry is unreadable: {e}"))?;
        let entry = conflict
            .our
            .or(conflict.their)
            .or(conflict.ancestor)
            .ok_or_else(|| "merge conflict entry has no path".to_string())?;
        conflicts.push(require_utf8_path_bytes(entry.path, "merge conflict")?);
    }
    if index.has_conflicts() {
        return Ok(json!({ "result": { "ok": false, "tree": null, "conflicts": conflicts } }));
    }
    if index.len() > max_paths {
        return Err(format!(
            "merge exceeds the {max_paths} path budget ({} paths)",
            index.len()
        ));
    }
    let mut flat: HashMap<String, FlatEntry> = HashMap::with_capacity(index.len());
    let mut staged_merged_blobs: HashSet<Oid> = HashSet::new();
    for entry in index.iter() {
        let path = String::from_utf8(entry.path)
            .map_err(|_| "merge produced a non-UTF-8 path".to_string())?;
        if !is_safe_relative(&path) || has_git_segment(&path) {
            return Err(format!("merge produced an unsafe path: {path}"));
        }
        if flat.len() >= max_paths {
            return Err(format!("merge exceeds the {max_paths} path budget"));
        }
        if !known_oids.contains(&entry.id) && staged_merged_blobs.insert(entry.id) {
            let max_blob = match entry.mode {
                0o120000 => PROMOTION_PATH_MAX_BYTES as u64,
                0o100644 | 0o100755 => max_file_bytes,
                _ => return Err(format!("merge produced an unsupported mode for {path}")),
            };
            let bytes = git_blob_bytes_bounded_with_odb(
                &store,
                &odb,
                entry.id,
                max_blob,
                &format!("merged blob {path}"),
            )?;
            let computed = object_oid(&store, "blob", &bytes);
            if computed != entry.id {
                return Err(format!(
                    "merged blob oid mismatch for {path}: expected {}, computed {computed}",
                    entry.id
                ));
            }
            let (written, _) = write_transaction_object_with_oid(
                &mut object_transaction,
                &store,
                "blob",
                &bytes,
                entry.id,
            )?;
            if written != entry.id {
                return Err(format!("merged blob oid changed while staged for {path}"));
            }
        }
        flat.insert(path, (entry.mode, entry.id));
    }
    let tree = write_nested_tree_for_ref(
        &mut object_transaction,
        &store,
        &mut nested_from_flat(&flat)?,
        "refs/selt/merge",
    )?;
    object_transaction.flush(&store)?;
    pause_at_hook(req, "pauseBeforeMergeRef")?;
    // Pin the merged tree: a concurrent unref prune must not delete it
    // before the caller materializes it. Store-create clears these refs
    // with the next session.
    publish_transaction_ref(
        &mut object_transaction,
        &store,
        &format!("refs/selt/merge/{tree}"),
        tree,
        req,
        "failMergeRefAfterWrite",
        "failMergeRefDurability",
        "injected merge ref durability failure",
        "merge pin",
    )?;
    pause_at_hook(req, "pauseAfterMergeRef")?;
    object_transaction.commit()?;
    Ok(json!({ "result": { "ok": true, "tree": tree.to_string(), "conflicts": [] } }))
}

// ------------------------------------------------------------- diff-tree ----

struct DiffEntry {
    name: String,
    mode: u32,
    oid: Oid,
    kind: git2::ObjectType,
}

fn read_diff_tree_entries(
    repo: &Repository,
    odb: &Odb<'_>,
    tree_oid: Oid,
    prefix: &str,
    depth: usize,
    budget: &mut GitTreeBudget,
) -> Result<Vec<DiffEntry>, String> {
    let tree = git_tree_object_bounded_with_odb(repo, odb, tree_oid, budget)?;
    let mut entries = Vec::with_capacity(tree.len());
    for entry in tree.iter() {
        budget.charge_entry()?;
        let name = entry.name().map_err(|error| error.to_string())?;
        let kind = entry
            .kind()
            .ok_or("Git state tree entry has no object type")?;
        if kind == git2::ObjectType::Tree && depth >= PROMOTION_DIRECTORY_MAX_DEPTH {
            return Err("Git state exceeds its depth bound".to_string());
        }
        let path = git_tree_entry_path(prefix, name)?;
        let path_work = u64::try_from(path.len())
            .and_then(|path_len| {
                u64::try_from(name.len()).map(|name_len| path_len.saturating_add(name_len))
            })
            .map_err(|_| "Git state path work accounting overflow")?;
        budget.charge_work(path_work)?;
        let mode = entry.filemode() as u32;
        match kind {
            git2::ObjectType::Tree => {
                if mode != 0o040000 {
                    return Err(format!("Git state tree entry {path} has an invalid mode"));
                }
            }
            git2::ObjectType::Blob => match mode {
                0o100644 | 0o100755 | 0o120000 => {}
                _ => return Err(format!("Git state entry {path} has an unsupported mode")),
            },
            _ => {
                return Err(format!(
                    "Git state entry {path} has an unsupported object type"
                ));
            }
        }
        entries.push(DiffEntry {
            name: name.to_string(),
            mode,
            oid: entry.id(),
            kind,
        });
    }
    // Sort by raw entry name (without Git's trailing-slash directory rule) so
    // lockstep merge pairs entries of the same name even across file<->dir
    // type flips.
    entries.sort_unstable_by(|left, right| left.name.as_bytes().cmp(right.name.as_bytes()));
    Ok(entries)
}

enum DiffTask {
    Both {
        a: Oid,
        b: Oid,
        prefix: String,
        depth: usize,
    },
    Only {
        oid: Oid,
        status: &'static str,
        prefix: String,
        depth: usize,
    },
}

fn diff_trees_lockstep(
    repo: &Repository,
    tree_a: Oid,
    tree_b: Oid,
) -> Result<Vec<(String, &'static str)>, String> {
    if tree_a == tree_b {
        return Ok(Vec::new());
    }
    let odb = repo
        .odb()
        .map_err(|error| format!("open Git object database failed: {error}"))?;
    let mut budget_a = GitTreeBudget::new();
    let mut budget_b = GitTreeBudget::new();
    let mut changes: Vec<(String, &'static str)> = Vec::new();
    let mut stack: Vec<DiffTask> = Vec::with_capacity(PROMOTION_DIRECTORY_MAX_DEPTH + 1);
    stack.push(DiffTask::Both {
        a: tree_a,
        b: tree_b,
        prefix: String::new(),
        depth: 0,
    });
    while let Some(task) = stack.pop() {
        match task {
            DiffTask::Only {
                oid,
                status,
                prefix,
                depth,
            } => {
                let budget = if status == "deleted" {
                    &mut budget_a
                } else {
                    &mut budget_b
                };
                let entries = read_diff_tree_entries(repo, &odb, oid, &prefix, depth, budget)?;
                for entry in entries {
                    let child_path = git_tree_entry_path(&prefix, &entry.name)?;
                    match entry.kind {
                        git2::ObjectType::Tree => stack.push(DiffTask::Only {
                            oid: entry.oid,
                            status,
                            prefix: child_path,
                            depth: depth + 1,
                        }),
                        git2::ObjectType::Blob => changes.push((child_path, status)),
                        _ => unreachable!("validated by read_diff_tree_entries"),
                    }
                }
            }
            DiffTask::Both {
                a,
                b,
                prefix,
                depth,
            } => {
                if a == b {
                    continue;
                }
                let entries_a =
                    read_diff_tree_entries(repo, &odb, a, &prefix, depth, &mut budget_a)?;
                let entries_b =
                    read_diff_tree_entries(repo, &odb, b, &prefix, depth, &mut budget_b)?;
                let mut ia = 0usize;
                let mut ib = 0usize;
                while ia < entries_a.len() || ib < entries_b.len() {
                    let cmp = match (entries_a.get(ia), entries_b.get(ib)) {
                        (Some(ea), Some(eb)) => ea.name.as_bytes().cmp(eb.name.as_bytes()),
                        (Some(_), None) => std::cmp::Ordering::Less,
                        (None, Some(_)) => std::cmp::Ordering::Greater,
                        (None, None) => break,
                    };
                    match cmp {
                        std::cmp::Ordering::Less => {
                            let ea = &entries_a[ia];
                            let child_path = git_tree_entry_path(&prefix, &ea.name)?;
                            match ea.kind {
                                git2::ObjectType::Tree => stack.push(DiffTask::Only {
                                    oid: ea.oid,
                                    status: "deleted",
                                    prefix: child_path,
                                    depth: depth + 1,
                                }),
                                git2::ObjectType::Blob => changes.push((child_path, "deleted")),
                                _ => unreachable!("validated by read_diff_tree_entries"),
                            }
                            ia += 1;
                        }
                        std::cmp::Ordering::Greater => {
                            let eb = &entries_b[ib];
                            let child_path = git_tree_entry_path(&prefix, &eb.name)?;
                            match eb.kind {
                                git2::ObjectType::Tree => stack.push(DiffTask::Only {
                                    oid: eb.oid,
                                    status: "created",
                                    prefix: child_path,
                                    depth: depth + 1,
                                }),
                                git2::ObjectType::Blob => changes.push((child_path, "created")),
                                _ => unreachable!("validated by read_diff_tree_entries"),
                            }
                            ib += 1;
                        }
                        std::cmp::Ordering::Equal => {
                            let ea = &entries_a[ia];
                            let eb = &entries_b[ib];
                            let child_path = git_tree_entry_path(&prefix, &ea.name)?;
                            match (ea.kind, eb.kind) {
                                (git2::ObjectType::Tree, git2::ObjectType::Tree) => {
                                    if ea.oid != eb.oid {
                                        stack.push(DiffTask::Both {
                                            a: ea.oid,
                                            b: eb.oid,
                                            prefix: child_path,
                                            depth: depth + 1,
                                        });
                                    }
                                }
                                (git2::ObjectType::Blob, git2::ObjectType::Blob) => {
                                    if ea.oid != eb.oid || ea.mode != eb.mode {
                                        changes.push((child_path, "modified"));
                                    }
                                }
                                (git2::ObjectType::Tree, git2::ObjectType::Blob) => {
                                    stack.push(DiffTask::Only {
                                        oid: ea.oid,
                                        status: "deleted",
                                        prefix: child_path.clone(),
                                        depth: depth + 1,
                                    });
                                    changes.push((child_path, "created"));
                                }
                                (git2::ObjectType::Blob, git2::ObjectType::Tree) => {
                                    changes.push((child_path.clone(), "deleted"));
                                    stack.push(DiffTask::Only {
                                        oid: eb.oid,
                                        status: "created",
                                        prefix: child_path,
                                        depth: depth + 1,
                                    });
                                }
                                _ => unreachable!("validated by read_diff_tree_entries"),
                            }
                            ia += 1;
                            ib += 1;
                        }
                    }
                }
            }
        }
    }
    changes.sort_unstable_by(|x, y| x.0.cmp(&y.0));
    Ok(changes)
}

pub(crate) fn op_diff_tree(req: &Value) -> Result<Value, String> {
    let store = open_store(&PathBuf::from(s(req, "storeDir")?), req)?;
    let tree_a = resolve_tree(&store, oid_ext(&store, &s(req, "stateA")?)?)?;
    let tree_b = resolve_tree(&store, oid_ext(&store, &s(req, "stateB")?)?)?;
    let changes: Vec<Value> = diff_trees_lockstep(&store, tree_a, tree_b)?
        .into_iter()
        .map(|(rel_path, status)| json!({ "relPath": rel_path, "status": status }))
        .collect();
    Ok(json!({ "changes": changes }))
}

// ------------------------------------------------------------ materialize ----

pub(crate) fn op_materialize(req: &Value) -> Result<Value, String> {
    // Materialization is a destructive tree operation.  It has one canonical
    // descriptor-bound implementation; pathname-only writes are not a valid
    // store protocol anymore.
    // Authenticate the store lifecycle before opening or mutating the target.
    // This keeps a waited request from doing any target-side work after the
    // store pathname has been destroyed and rebound.
    let store = open_store(&PathBuf::from(s(req, "storeDir")?), req)?;
    let (target, target_identity, _target_capability) =
        open_promotion_bound_root(req, "targetDir", "boundRootIdentity", "boundRootCapability")?;
    let state_commit = s(req, "stateId")?;
    let target_path = s(req, "targetDir")?;
    if target_path.len() > PROMOTION_PATH_MAX_BYTES {
        return Err("materialize target path exceeds its bounded path budget".to_string());
    }
    let preserve_top: Vec<String> = req
        .get("preserveTopLevel")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let flat = state_entries(&store, &state_commit)?;
    materialize_state_bound(
        &store,
        &flat,
        &target_path,
        &target,
        target_identity,
        &preserve_top,
        &[],
        req,
    )?;
    Ok(json!({}))
}

pub(crate) fn op_tree_paths(req: &Value) -> Result<Value, String> {
    let store = open_store(&PathBuf::from(s(req, "storeDir")?), req)?;
    let flat = state_entries(&store, &s(req, "stateId")?)?;
    let mut paths: Vec<&String> = flat.keys().collect();
    paths.sort();
    Ok(json!({ "paths": paths }))
}

pub(crate) fn op_symlink_target(req: &Value) -> Result<Value, String> {
    let store = open_store(&PathBuf::from(s(req, "storeDir")?), req)?;
    let state_commit = s(req, "stateId")?;
    let rel = s(req, "relPath")?;
    let tree = resolve_tree(&store, oid_ext(&store, &state_commit)?)?;
    let target = match tree_lookup(&store, tree, &rel, TreeLookupKind::Blob)? {
        Some((0o120000, oid)) => {
            let bytes = git_blob_bytes_bounded(
                &store,
                oid,
                PROMOTION_PATH_MAX_BYTES as u64,
                "symlink blob",
            )?;
            Some(
                String::from_utf8(bytes)
                    .map_err(|e| format!("symlink blob is not valid UTF-8: {e}"))?,
            )
        }
        _ => None,
    };
    Ok(json!({ "target": target }))
}

pub(crate) fn op_read_blob(req: &Value) -> Result<Value, String> {
    let store = open_store(&PathBuf::from(s(req, "storeDir")?), req)?;
    let state_commit = s(req, "stateId")?;
    let rel = s(req, "relPath")?;
    let tree = resolve_tree(&store, oid_ext(&store, &state_commit)?)?;
    let content = match tree_lookup(&store, tree, &rel, TreeLookupKind::Blob)? {
        Some((_, oid)) => {
            let bytes =
                git_blob_bytes_bounded(&store, oid, READ_BLOB_MAX_BYTES, &format!("blob {rel}"))?;
            Some(base64::engine::general_purpose::STANDARD.encode(bytes))
        }
        None => None,
    };
    Ok(json!({ "content": content }))
}

pub(crate) fn op_unref(req: &Value) -> Result<Value, String> {
    let store_dir = PathBuf::from(s(req, "storeDir")?);
    let _mutation_lock = StoreMutationLock::acquire(&store_dir, req)?;
    let store = open_store(&store_dir, req)?;
    recover_store_transaction(&store_dir, &store)?;
    let commit = oid_ext(&store, &s(req, "commit")?)?;
    let name = format!("refs/selt/state/{commit}");
    if let Ok(reference) = store.find_reference(&name) {
        let mut reference = reference;
        reference.delete().map_err(|e| e.to_string())?;
    }
    // The ref deletion makes objects unreachable. Prune them past the
    // threshold so a long session does not grow the store without bound.
    prune_unreachable(&store)?;
    Ok(json!({}))
}

/// Count the loose objects of the store. Stops at the prune threshold.
/// A listing failure is not "zero objects": unref must not skip prune
/// because the store looked small.
fn loose_object_count(git_dir: &Path) -> Result<u64, String> {
    let mut count = 0u64;
    let objects = git_dir.join("objects");
    let entries = fs::read_dir(&objects).map_err(|e| format!("count loose objects failed: {e}"))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("count loose objects failed: {e}"))?;
        if count >= PRUNE_LOOSE_THRESHOLD {
            return Ok(count);
        }
        let path = entry.path();
        let is_two_hex = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.len() == 2);
        if !is_two_hex {
            continue;
        }
        let meta =
            fs::symlink_metadata(&path).map_err(|e| format!("count loose objects failed: {e}"))?;
        if !meta.is_dir() {
            continue;
        }
        let inner = fs::read_dir(&path)
            .map_err(|e| format!("count loose objects failed for {}: {e}", path.display()))?;
        for file in inner {
            file.map_err(|e| format!("count loose objects failed for {}: {e}", path.display()))?;
            count += 1;
            if count >= PRUNE_LOOSE_THRESHOLD {
                return Ok(count);
            }
        }
    }
    Ok(count)
}

/// Collect every object a ref reaches: commits, trees, and blobs. The tree
/// walk is iterative: deep trees must not overflow the stack.
fn collect_reachable(repo: &Repository) -> Result<HashSet<Oid>, String> {
    let mut reachable = HashSet::new();
    let mut commits: Vec<Oid> = Vec::new();
    let mut trees: Vec<Oid> = Vec::new();
    for reference in repo.references().map_err(|e| e.to_string())? {
        let reference = reference.map_err(|e| e.to_string())?;
        if let Ok(commit) = reference.peel_to_commit() {
            commits.push(commit.id());
        } else if let Some(target) = reference.target() {
            // A ref can pin a tree (the merge pin). Walk it like a commit tree.
            trees.push(target);
        }
    }
    let mut visited = HashSet::new();
    while let Some(commit_oid) = commits.pop() {
        if !visited.insert(commit_oid) {
            continue;
        }
        reachable.insert(commit_oid);
        let commit = repo
            .find_commit(commit_oid)
            .map_err(|e| format!("prune cannot walk missing commit {commit_oid}: {e}"))?;
        for parent in commit.parent_ids() {
            commits.push(parent);
        }
        trees.push(commit.tree_id());
    }
    // Iterative tree walk: deep trees must not overflow the stack.
    while let Some(tree_oid) = trees.pop() {
        if !reachable.insert(tree_oid) {
            continue;
        }
        let tree = repo
            .find_tree(tree_oid)
            .map_err(|e| format!("prune cannot walk missing tree {tree_oid}: {e}"))?;
        for entry in tree.iter() {
            match entry.kind() {
                Some(git2::ObjectType::Tree) => trees.push(entry.id()),
                _ => {
                    reachable.insert(entry.id());
                }
            }
        }
    }
    Ok(reachable)
}

/// Delete loose objects that no ref reaches. Runs after an unref, past the
/// threshold. Packed objects stay: the store does not pack its own objects.
fn prune_unreachable(repo: &Repository) -> Result<(), String> {
    let git_dir = repo.path().to_path_buf();
    if loose_object_count(&git_dir)? < PRUNE_LOOSE_THRESHOLD {
        return Ok(());
    }
    // Throttle: a burst of unrefs must not repeat the full walk. One prune
    // per minute is enough. The marker lives in the git dir, which Git
    // ignores.
    let marker = git_dir.join("prune-marker");
    if let Ok(text) = fs::read_to_string(&marker)
        && let Ok(last) = text.trim().parse::<u64>()
        && (now_ms() / 1000).saturating_sub(last) < PRUNE_MIN_INTERVAL_SECS
    {
        return Ok(());
    }
    let reachable = collect_reachable(repo)?;
    delete_unreachable_loose(&git_dir, repo.object_format(), &reachable)?;
    fs::write(&marker, format!("{}", now_ms() / 1000))
        .map_err(|e| format!("write prune marker failed: {e}"))?;
    Ok(())
}

fn delete_unreachable_loose(
    git_dir: &Path,
    format: ObjectFormat,
    reachable: &HashSet<Oid>,
) -> Result<(), String> {
    let expected_hex_len = match format {
        ObjectFormat::Sha1 => 40,
        ObjectFormat::Sha256 => 64,
    };
    let objects = git_dir.join("objects");
    let entries = fs::read_dir(&objects).map_err(|e| format!("prune objects walk failed: {e}"))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("prune objects walk failed: {e}"))?;
        let path = entry.path();
        let Some(dir_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if dir_name.len() != 2 {
            continue;
        }
        let meta =
            fs::symlink_metadata(&path).map_err(|e| format!("prune objects walk failed: {e}"))?;
        if !meta.is_dir() {
            continue;
        }
        let inner = fs::read_dir(&path)
            .map_err(|e| format!("prune objects walk failed for {dir_name}: {e}"))?;
        for file in inner {
            let file =
                file.map_err(|e| format!("prune objects walk failed for {dir_name}: {e}"))?;
            let file_path = file.path();
            let Some(file_name) = file_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let hex = format!("{dir_name}{file_name}");
            if hex.len() != expected_hex_len {
                continue; // pack, index, or non-canonical files stay
            }
            let Ok(oid) = Oid::from_str_ext(&hex, format) else {
                continue; // pack and index files stay
            };
            if reachable.contains(&oid) {
                continue;
            }
            match fs::remove_file(&file_path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!("prune unlink failed for {hex}: {error}"));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        collect_reachable, delete_unreachable_loose, loose_object_count, prune_unreachable,
    };
    use crate::test_fixture::TestTempDir;
    use crate::util::require_utf8_path_bytes;
    use git2::{Repository, Signature};
    use std::collections::HashSet;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    struct RepoFixture {
        path: PathBuf,
        _dir: TestTempDir,
    }

    impl RepoFixture {
        fn new() -> Self {
            let dir = TestTempDir::new("prune");
            let path = dir.path().to_path_buf();
            Repository::init(&path).expect("init prune fixture");
            Self { path, _dir: dir }
        }

        fn open(&self) -> Repository {
            Repository::open(&self.path).expect("open prune fixture")
        }
    }

    fn write_commit(repo: &Repository, message: &str, parent: Option<git2::Oid>) -> git2::Oid {
        let mut index = repo.index().expect("index");
        let tree = index.write_tree().expect("write-tree");
        let tree = repo.find_tree(tree).expect("find tree");
        let sig = Signature::now("selt", "dev@selt.local").expect("signature");
        let parents: Vec<git2::Commit> = parent
            .map(|oid| repo.find_commit(oid).expect("parent commit"))
            .into_iter()
            .collect();
        let parent_refs: Vec<&git2::Commit> = parents.iter().collect();
        repo.commit(Some("HEAD"), &sig, &sig, message, &tree, &parent_refs)
            .expect("commit")
    }

    #[test]
    fn collect_reachable_fails_on_missing_parent_commit() {
        let fixture = RepoFixture::new();
        let repo = fixture.open();
        fs::write(fixture.path.join("a.txt"), "a\n").expect("write a");
        let mut index = repo.index().expect("index");
        index
            .add_path(std::path::Path::new("a.txt"))
            .expect("add a");
        index.write().expect("write index");
        let parent = write_commit(&repo, "parent", None);

        fs::write(fixture.path.join("a.txt"), "b\n").expect("write b");
        let mut index = repo.index().expect("index");
        index
            .add_path(std::path::Path::new("a.txt"))
            .expect("add b");
        index.write().expect("write index");
        write_commit(&repo, "child", Some(parent));

        let hex = parent.to_string();
        let object = repo.path().join("objects").join(&hex[0..2]).join(&hex[2..]);
        drop(repo);
        fs::remove_file(&object).expect("delete parent object");
        let repo = fixture.open();

        let err = collect_reachable(&repo).expect_err("missing parent must fail closed");
        assert!(
            err.contains("missing commit"),
            "expected missing-commit prune error, got {err}"
        );
    }

    #[test]
    fn collect_reachable_fails_on_dangling_tree_ref() {
        let fixture = RepoFixture::new();
        let repo = fixture.open();
        let refs = repo.path().join("refs").join("selt").join("merge");
        fs::create_dir_all(&refs).expect("create merge ref dir");
        fs::write(
            refs.join("dead"),
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
        )
        .expect("write dangling tree pin");

        let err = collect_reachable(&repo).expect_err("dangling tree pin must fail closed");
        assert!(
            err.contains("missing tree"),
            "expected missing-tree prune error, got {err}"
        );
    }

    struct ModeRestore {
        path: PathBuf,
        mode: u32,
    }

    impl Drop for ModeRestore {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.mode));
        }
    }

    fn chmod(path: &std::path::Path, mode: u32) -> ModeRestore {
        let previous = fs::metadata(path)
            .expect("stat chmod target")
            .permissions()
            .mode();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod");
        ModeRestore {
            path: path.to_path_buf(),
            mode: previous,
        }
    }

    #[test]
    fn loose_object_count_fails_when_objects_cannot_be_listed() {
        let fixture = RepoFixture::new();
        let git_dir = fixture.open().path().to_path_buf();
        let objects = git_dir.join("objects");
        fs::remove_dir_all(&objects).expect("remove objects");
        fs::write(&objects, b"not a directory").expect("replace objects with a file");
        let err = loose_object_count(&git_dir).expect_err("unlistable objects must fail closed");
        assert!(
            err.contains("count loose objects failed"),
            "expected listing error, got {err}"
        );
    }

    #[test]
    fn prune_fails_when_objects_cannot_be_counted() {
        let fixture = RepoFixture::new();
        let repo = fixture.open();
        let objects = repo.path().join("objects");
        let _restore = chmod(&objects, 0o000);
        let err = prune_unreachable(&repo).expect_err("unreadable objects must fail unref prune");
        assert!(
            err.contains("count loose objects failed"),
            "expected count error, got {err}"
        );
    }

    #[test]
    fn prune_unlink_failure_fails_closed() {
        let fixture = RepoFixture::new();
        let git_dir = fixture.open().path().to_path_buf();
        let shard = git_dir.join("objects").join("aa");
        fs::create_dir_all(&shard).expect("create shard");
        let file = shard.join("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        fs::write(&file, b"x").expect("write unreachable loose object");
        let _restore = chmod(&shard, 0o555);
        let err = delete_unreachable_loose(&git_dir, git2::ObjectFormat::Sha1, &HashSet::new())
            .expect_err("unlink failure must fail closed");
        assert!(
            err.contains("prune unlink failed"),
            "expected unlink error, got {err}"
        );
    }

    #[test]
    fn sha256_loose_object_pruning_deletes_unreachable_and_keeps_reachable() {
        let dir = TestTempDir::new("prune-sha256");
        let mut opts = git2::RepositoryInitOptions::new();
        opts.bare(true).object_format(git2::ObjectFormat::Sha256);
        let repo = Repository::init_opts(dir.path(), &opts).expect("init sha256 bare");
        let keep_oid = repo.blob(b"keep-sha256\n").expect("keep blob");
        let drop_oid = repo.blob(b"drop-sha256\n").expect("drop blob");
        let keep_path = crate::util::loose_path(&repo, keep_oid).expect("keep loose path");
        let drop_path = crate::util::loose_path(&repo, drop_oid).expect("drop loose path");
        assert!(keep_path.exists());
        assert!(drop_path.exists());

        let reachable = HashSet::from([keep_oid]);
        delete_unreachable_loose(repo.path(), git2::ObjectFormat::Sha256, &reachable)
            .expect("sha256 prune");
        assert!(keep_path.exists(), "reachable sha256 blob must survive");
        assert!(
            !drop_path.exists(),
            "unreachable sha256 blob must be pruned"
        );
    }

    #[test]
    fn diff_trees_lockstep_skips_identical_subtrees_and_handles_type_flips() {
        let fixture = RepoFixture::new();
        let repo = fixture.open();

        // Build tree A with: same/x.txt, foo (blob), foo-bar (blob), old/del.txt
        let b1 = repo.blob(b"one").expect("b1");
        let b2 = repo.blob(b"two").expect("b2");
        let mut same_tb = repo.treebuilder(None).expect("same tb");
        same_tb.insert("x.txt", b1, 0o100644).expect("insert x");
        let same_tree = same_tb.write().expect("write same");

        let mut old_tb = repo.treebuilder(None).expect("old tb");
        old_tb.insert("del.txt", b1, 0o100644).expect("insert del");
        let old_tree = old_tb.write().expect("write old");

        let mut root_a = repo.treebuilder(None).expect("root a");
        root_a.insert("same", same_tree, 0o040000).unwrap();
        root_a.insert("foo", b1, 0o100644).unwrap();
        root_a.insert("foo-bar", b1, 0o100644).unwrap();
        root_a.insert("old", old_tree, 0o040000).unwrap();
        let tree_a = root_a.write().expect("write root a");

        // Build tree B with: same (identical oid), foo/child.txt (type flip!),
        // foo-bar (modified), new/add.txt
        let mut foo_tb = repo.treebuilder(None).expect("foo tb");
        foo_tb.insert("child.txt", b2, 0o100644).unwrap();
        let foo_tree = foo_tb.write().expect("write foo");

        let mut new_tb = repo.treebuilder(None).expect("new tb");
        new_tb.insert("add.txt", b2, 0o100644).unwrap();
        let new_tree = new_tb.write().expect("write new");

        let mut root_b = repo.treebuilder(None).expect("root b");
        root_b.insert("same", same_tree, 0o040000).unwrap();
        root_b.insert("foo", foo_tree, 0o040000).unwrap();
        root_b.insert("foo-bar", b2, 0o100644).unwrap();
        root_b.insert("new", new_tree, 0o040000).unwrap();
        let tree_b = root_b.write().expect("write root b");

        let changes = super::diff_trees_lockstep(&repo, tree_a, tree_b).expect("diff");
        assert_eq!(
            changes,
            vec![
                ("foo".to_string(), "deleted"),
                ("foo-bar".to_string(), "modified"),
                ("foo/child.txt".to_string(), "created"),
                ("new/add.txt".to_string(), "created"),
                ("old/del.txt".to_string(), "deleted"),
            ]
        );
        assert!(
            super::diff_trees_lockstep(&repo, tree_a, tree_a)
                .expect("identical diff")
                .is_empty()
        );
    }

    #[test]
    fn diff_trees_lockstep_uses_independent_per_tree_budgets() {
        let dir = TestTempDir::new("diff-tree-budgets");
        let repo = Repository::init_bare(dir.path()).expect("init bare repo");
        let b1 = repo.blob(b"one").expect("blob 1");
        let b2 = repo.blob(b"two").expect("blob 2");

        // Build two 1,000-entry subtrees reused across 60 directories each:
        // 60 + 60 * 1,000 = 60,060 entries per tree (below 100,000 individually,
        // but 120,120 combined so a shared GitTreeBudget would reject).
        let mut sub_a_tb = repo.treebuilder(None).expect("sub_a tb");
        let mut sub_b_tb = repo.treebuilder(None).expect("sub_b tb");
        for i in 0..1_000usize {
            let name = format!("f{i:04}");
            sub_a_tb.insert(&name, b1, 0o100644).unwrap();
            sub_b_tb.insert(&name, b2, 0o100644).unwrap();
        }
        let sub_a = sub_a_tb.write().expect("write sub_a");
        let sub_b = sub_b_tb.write().expect("write sub_b");

        // 1. DiffTask::Both path: 60,060 entries in tree A vs 60,060 entries in tree B.
        let mut root_both_a = repo.treebuilder(None).expect("root_both_a");
        let mut root_both_b = repo.treebuilder(None).expect("root_both_b");
        for i in 0..60usize {
            let d = format!("d{i:02}");
            root_both_a.insert(&d, sub_a, 0o040000).unwrap();
            root_both_b.insert(&d, sub_b, 0o040000).unwrap();
        }
        let tree_both_a = root_both_a.write().expect("write root_both_a");
        let tree_both_b = root_both_b.write().expect("write root_both_b");
        let both_changes = super::diff_trees_lockstep(&repo, tree_both_a, tree_both_b)
            .expect("independent per-tree budgets must allow 60,060 entries on each side");
        assert_eq!(both_changes.len(), 60_000);
        assert!(both_changes.iter().all(|(_, status)| *status == "modified"));

        // 2. DiffTask::Only path: 60,060 deleted entries (tree A) + 60,060 created entries (tree B).
        let mut root_only_a = repo.treebuilder(None).expect("root_only_a");
        let mut root_only_b = repo.treebuilder(None).expect("root_only_b");
        for i in 0..60usize {
            root_only_a
                .insert(format!("a{i:02}"), sub_a, 0o040000)
                .unwrap();
            root_only_b
                .insert(format!("b{i:02}"), sub_b, 0o040000)
                .unwrap();
        }
        let tree_only_a = root_only_a.write().expect("write root_only_a");
        let tree_only_b = root_only_b.write().expect("write root_only_b");
        let only_changes = super::diff_trees_lockstep(&repo, tree_only_a, tree_only_b)
            .expect("independent per-tree budgets must allow disjoint 60,060-entry trees");
        assert_eq!(only_changes.len(), 120_000);

        // 3. A single tree over the 100,000-entry bound must still be rejected.
        let mut root_over = repo.treebuilder(None).expect("root_over");
        for i in 0..101usize {
            root_over
                .insert(format!("o{i:03}"), sub_a, 0o040000)
                .unwrap();
        }
        let tree_over = root_over.write().expect("write root_over");
        let err = super::diff_trees_lockstep(&repo, tree_over, tree_only_b)
            .expect_err("single tree exceeding 100,000 entries must still fail");
        assert!(err.contains("100000-entry bound"), "{err}");
    }

    #[test]
    fn merge3_stages_auto_merged_blobs_in_transaction_and_rolls_back_on_failure() {
        let _env = crate::test_hooks::test_env::TestEnvGuard::set();
        for (format_name, format) in [
            ("sha1", git2::ObjectFormat::Sha1),
            ("sha256", git2::ObjectFormat::Sha256),
        ] {
            let dir = TestTempDir::new(&format!("merge3-tx-{format_name}"));
            let source_dir = dir.join("source");
            let mut src_opts = git2::RepositoryInitOptions::new();
            src_opts.object_format(format);
            Repository::init_opts(&source_dir, &src_opts).expect("init source");

            let store_dir = dir.join("store");
            let lifecycle = crate::store_ops::op_store_create(&serde_json::json!({
                "storeDir": store_dir,
                "sourceGitDir": source_dir.join(".git"),
                "objectFormat": format_name,
            }))
            .expect("store-create");

            let store = Repository::open_bare(store_dir.join("git")).expect("open bare store");
            let sig = Signature::now("selt", "dev@selt.local").expect("sig");
            let make_commit = |files: &[(&str, &[u8])], parent: Option<git2::Oid>| -> git2::Oid {
                let mut tb = store.treebuilder(None).expect("tb");
                for (name, content) in files {
                    let blob = store.blob(content).expect("blob");
                    tb.insert(name, blob, 0o100644).expect("insert");
                }
                let tree = store
                    .find_tree(tb.write().expect("tree"))
                    .expect("find tree");
                let parents: Vec<git2::Commit> = parent
                    .map(|p| store.find_commit(p).expect("parent"))
                    .into_iter()
                    .collect();
                let parent_refs: Vec<&git2::Commit> = parents.iter().collect();
                store
                    .commit(None, &sig, &sig, "c", &tree, &parent_refs)
                    .expect("commit")
            };
            let base = make_commit(
                &[
                    ("a.txt", b"1\n2\n3\n4\n5\n"),
                    ("b.txt", b"line1\nline2\nline3\nline4\nline5\n"),
                ],
                None,
            );
            let ours = make_commit(
                &[
                    ("a.txt", b"A\n2\n3\n4\n5\n"),
                    ("b.txt", b"OURS1\nline2\nline3\nline4\nline5\n"),
                ],
                Some(base),
            );
            let theirs = make_commit(
                &[
                    ("a.txt", b"1\n2\n3\n4\nZ\n"),
                    ("b.txt", b"line1\nline2\nline3\nline4\nTHEIRS5\n"),
                ],
                Some(base),
            );
            let merged_a = b"A\n2\n3\n4\nZ\n";
            let merged_b = b"OURS1\nline2\nline3\nline4\nTHEIRS5\n";
            let oid_a = crate::util::object_oid(&store, "blob", merged_a);
            let oid_b = crate::util::object_oid(&store, "blob", merged_b);
            let loose_a = crate::util::loose_path(&store, oid_a).expect("loose a");
            let loose_b = crate::util::loose_path(&store, oid_b).expect("loose b");
            assert!(!loose_a.exists() && !loose_b.exists());

            // 1. maxPaths budget rejects before publishing any merged blob.
            let mut max_paths_req = lifecycle.clone();
            max_paths_req["storeDir"] = serde_json::json!(store_dir);
            max_paths_req["objectFormat"] = serde_json::json!(format_name);
            max_paths_req["ours"] = serde_json::json!(ours.to_string());
            max_paths_req["theirs"] = serde_json::json!(theirs.to_string());
            max_paths_req["budget"] = serde_json::json!({ "maxPaths": 1 });
            let err = super::op_merge3(&max_paths_req).expect_err("maxPaths must fail");
            assert!(err.contains("path budget"), "{err}");
            assert!(!loose_a.exists() && !loose_b.exists());

            // 2. Failing mid-merge on b.txt (after a.txt was staged in
            //    StoreObjectTransaction) must roll back a.txt's staged blob.
            let mut budget_req = lifecycle.clone();
            budget_req["storeDir"] = serde_json::json!(store_dir);
            budget_req["objectFormat"] = serde_json::json!(format_name);
            budget_req["ours"] = serde_json::json!(ours.to_string());
            budget_req["theirs"] = serde_json::json!(theirs.to_string());
            budget_req["budget"] = serde_json::json!({ "maxFileBytes": 12 });
            let err = super::op_merge3(&budget_req).expect_err("oversized merged blob must fail");
            assert!(err.contains("exceeds its 12-byte bound"), "{err}");
            assert!(
                !loose_a.exists() && !loose_b.exists(),
                "staged auto-merged blobs must not leak on failure ({format_name})"
            );

            // 3. Successful merge3 durably publishes auto-merged blobs via StoreObjectTransaction.
            let metrics_path = dir.join("merge-metrics.json");
            let mut ok_req = lifecycle.clone();
            ok_req["storeDir"] = serde_json::json!(store_dir);
            ok_req["objectFormat"] = serde_json::json!(format_name);
            ok_req["ours"] = serde_json::json!(ours.to_string());
            ok_req["theirs"] = serde_json::json!(theirs.to_string());
            ok_req["hooks"] = serde_json::json!({
                "transactionMetricsPath": metrics_path.to_str().unwrap()
            });
            let res = super::op_merge3(&ok_req).expect("merge3 succeeds");
            assert_eq!(res["result"]["ok"], serde_json::json!(true));
            assert!(
                loose_a.exists() && loose_b.exists(),
                "auto-merged blobs must be published on disk ({format_name})"
            );
            let metrics: serde_json::Value =
                serde_json::from_slice(&fs::read(&metrics_path).expect("read merge metrics"))
                    .expect("parse merge metrics");
            // 2 auto-merged blobs + 1 root tree = 3 staged/published objects.
            assert_eq!(metrics["publishedObjects"], serde_json::json!(3));
            assert_eq!(metrics["stagedFileSyncs"], serde_json::json!(3));
            let merged_tree_oid =
                crate::util::oid_ext(&store, res["result"]["tree"].as_str().expect("merged tree"))
                    .expect("oid");
            let merged_tree = store.find_tree(merged_tree_oid).expect("find merged tree");
            assert_eq!(merged_tree.get_name("a.txt").expect("a.txt").id(), oid_a);
            assert_eq!(merged_tree.get_name("b.txt").expect("b.txt").id(), oid_b);
        }
    }

    #[test]
    fn merge_conflict_path_rejects_non_utf8() {
        let err = require_utf8_path_bytes(vec![0xff], "merge conflict")
            .expect_err("lossy conflict paths must not be forged");
        assert_eq!(err, "a merge conflict path is not valid UTF-8");
    }
}
