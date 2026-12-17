//! Workdir materialization: stale removal and entry writes.
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, RawFd};

use crate::FileIdentity;
use crate::promote_fs::{
    PromotionDirectoryStream, PromotionIdentity, open_or_create_promotion_parent,
    promotion_add_work, promotion_bound_path_matches, promotion_child_relative,
    promotion_component, promotion_directory_identity_matches, promotion_path_work_bytes,
    promotion_set_mode, promotion_symlink_at, promotion_test_pause, promotion_unlink_at_field,
    promotion_write_all,
};
use crate::promotion_files::promotion_cleanup_same_namespace_identity;
use crate::promotion_remove::promotion_remove_tree_contents;
use crate::util::{
    has_git_segment, is_safe_relative, missing_path, open_at, open_at_mode, read_link_at, stat_at,
    stat_file,
};
use crate::{
    BUDGET_MAX_FILE_BYTES, PROMOTION_COMPONENT_MAX_BYTES, PROMOTION_COPY_TREE_MAX_BYTES,
    PROMOTION_DIRECTORY_MAX_DEPTH, PROMOTION_DIRECTORY_MAX_ENTRIES,
    PROMOTION_DIRECTORY_MAX_NAME_BYTES, PROMOTION_PATH_MAX_BYTES, PROMOTION_QUARANTINE_MAX_BYTES,
    PROMOTION_QUARANTINE_MAX_ENTRIES,
};
use git2::{ObjectFormat, Odb, Oid, Repository};
use serde_json::Value;
use sha1::Sha1;
use sha2::{Digest, Sha256};

use super::trees::FlatEntry;
use super::walk::{git_blob_bytes_bounded_with_odb, git_blob_size_bounded_with_odb};

/// Every parent directory of the desired paths.
fn desired_directories<'a>(
    desired: impl IntoIterator<Item = &'a String>,
) -> Result<HashSet<String>, String> {
    let mut directories = HashSet::new();
    let mut work_bytes = 0u64;
    for path in desired {
        if !is_safe_relative(path) || has_git_segment(path) {
            return Err(format!("unsafe materialize path: {path}"));
        }
        if path.len() > PROMOTION_PATH_MAX_BYTES {
            return Err("materialize path exceeds its bounded path budget".to_string());
        }
        let mut current = String::with_capacity(path.len());
        let mut parts = path.split('/').peekable();
        while let Some(part) = parts.next() {
            // The final component is a file/symlink leaf, not a directory.
            if parts.peek().is_none() {
                break;
            }
            if part.is_empty()
                || part == "."
                || part == ".."
                || part.len() > PROMOTION_COMPONENT_MAX_BYTES
            {
                return Err(format!("invalid materialize path component in {path}"));
            }
            if current.is_empty() {
                current.push_str(part);
            } else {
                current.push('/');
                current.push_str(part);
            }
            if current.len() > PROMOTION_PATH_MAX_BYTES {
                return Err(
                    "materialize directory path exceeds its bounded path budget".to_string()
                );
            }
            work_bytes = work_bytes
                .checked_add(current.len() as u64)
                .ok_or("materialize directory work accounting overflow")?;
            if work_bytes > PROMOTION_DIRECTORY_MAX_NAME_BYTES {
                return Err("materialize directory work exceeds its bound".to_string());
            }
            if !directories.contains(&current) {
                if directories.len() >= PROMOTION_DIRECTORY_MAX_ENTRIES {
                    return Err("materialize contains too many directories".to_string());
                }
                directories.insert(current.clone());
            }
        }
    }
    Ok(directories)
}

/// Remove a complete stale entry through an already-open parent descriptor.
/// The recursive walk never re-resolves an ancestor by pathname.  A second
/// identity check immediately before each unlink closes the deterministic
/// replacement/type-flip seam; if a hostile writer wins the final kernel
/// interval, the operation can only remove the name in this bound parent.
fn promotion_remove_tree_entry(
    parent: RawFd,
    name: &CStr,
    expected: FileIdentity,
    req: &Value,
    relative: &str,
) -> Result<(), String> {
    let current = stat_at(parent, name)
        .map_err(|error| format!("stat stale promotion entry {relative} failed: {error}"))?;
    if !promotion_cleanup_same_namespace_identity(current, expected) {
        return Err(format!(
            "stale promotion entry {relative} changed before removal; evidence retained"
        ));
    }
    if current.is_dir() && !current.is_symlink() {
        let child = open_at(
            parent,
            name,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
        .map_err(|error| format!("open stale promotion directory {relative} failed: {error}"))?;
        let child_identity = stat_file(&child).map_err(|error| {
            format!("fstat stale promotion directory {relative} failed: {error}")
        })?;
        if !promotion_cleanup_same_namespace_identity(child_identity, current) {
            return Err(format!(
                "stale promotion directory {relative} changed while opening; evidence retained"
            ));
        }
        promotion_remove_tree_contents(&child, req, relative)?;
        let before_unlink = stat_at(parent, name).map_err(|error| {
            format!("stat stale promotion directory {relative} failed: {error}")
        })?;
        if !promotion_cleanup_same_namespace_identity(before_unlink, current) {
            return Err(format!(
                "stale promotion directory {relative} changed before removal; evidence retained"
            ));
        }
        promotion_unlink_at_field(parent, name, true, relative)?;
    } else {
        promotion_test_pause(req, "promotion-materialize-leaf-validated")?;
        let before_unlink = stat_at(parent, name)
            .map_err(|error| format!("stat stale promotion entry {relative} failed: {error}"))?;
        if !promotion_cleanup_same_namespace_identity(before_unlink, current) {
            return Err(format!(
                "stale promotion entry {relative} changed before removal; evidence retained"
            ));
        }
        promotion_unlink_at_field(parent, name, false, relative)?;
    }
    Ok(())
}

/// Remove stale entries while preserving `.git`, the caller's runtime
/// allowlist, desired directories, and desired regular files / symlinks of the
/// expected file type so unchanged entries are not unlinked and rewritten.
#[allow(clippy::too_many_arguments)]
fn promotion_remove_stale_paths(
    directory: &fs::File,
    relative: &str,
    flat: &HashMap<String, FlatEntry>,
    keep_directories: &HashSet<String>,
    preserve_top: &HashSet<String>,
    preserve_rel: &HashSet<String>,
    dirty_directories: &mut HashSet<String>,
    req: &Value,
) -> Result<(), String> {
    struct StaleFrame {
        directory: fs::File,
        stream: PromotionDirectoryStream,
        relative: String,
    }
    let mut stack = Vec::with_capacity(PROMOTION_DIRECTORY_MAX_DEPTH);
    stack.push(StaleFrame {
        directory: directory
            .try_clone()
            .map_err(|error| format!("clone promotion directory failed: {error}"))?,
        stream: PromotionDirectoryStream::open(directory.as_raw_fd())?,
        relative: relative.to_string(),
    });
    let mut entries = 0usize;
    let mut bytes = 0u64;
    let mut work_bytes = u64::try_from(relative.len())
        .map_err(|_| "promotion stale-path work accounting overflow")?;
    promotion_add_work(
        &mut work_bytes,
        std::mem::size_of::<FileIdentity>() as u64,
        PROMOTION_DIRECTORY_MAX_NAME_BYTES,
        "promotion stale-path scan",
    )?;
    // Invariant: last/pop see a frame while the stack is non-empty.
    while !stack.is_empty() {
        let next = stack
            .last_mut()
            .expect("stale-path stack is not empty")
            .stream
            .next_entry()?;
        let Some((name, c_name)) = next else {
            stack.pop();
            continue;
        };
        // Bounded relative path (PROMOTION_PATH_MAX_BYTES). Clone keeps this
        // frame's walk identity while later last()/push() reborrow the stack.
        let current_relative = stack
            .last()
            .expect("stale-path frame exists")
            .relative
            .clone();
        if current_relative.is_empty() && preserve_top.contains(&name) {
            continue;
        }
        let child_relative = promotion_child_relative(&current_relative, &name)?;
        if preserve_rel.contains(&child_relative) {
            continue;
        }
        entries = entries
            .checked_add(1)
            .ok_or("promotion stale-path entry count overflow")?;
        if entries > PROMOTION_QUARANTINE_MAX_ENTRIES {
            return Err("promotion stale-path scan exceeds its entry bound".to_string());
        }
        let path_work = promotion_path_work_bytes(&current_relative, &name)?;
        promotion_add_work(
            &mut work_bytes,
            path_work,
            PROMOTION_DIRECTORY_MAX_NAME_BYTES,
            "promotion stale-path scan",
        )?;
        let directory_fd = stack
            .last()
            .expect("stale-path frame exists")
            .directory
            .as_raw_fd();
        let identity = match stat_at(directory_fd, &c_name) {
            Ok(identity) => identity,
            Err(error) if missing_path(&error) => continue,
            Err(error) => {
                return Err(format!(
                    "stat promotion entry {child_relative} failed: {error}"
                ));
            }
        };
        let logical_bytes = if identity.is_file() {
            identity.len
        } else if identity.is_symlink() {
            u64::try_from(
                read_link_at(directory_fd, &c_name)
                    .map_err(|error| {
                        format!("read promotion stale symlink {child_relative} failed: {error}")
                    })?
                    .len(),
            )
            .map_err(|_| "promotion stale symlink byte accounting overflow")?
        } else {
            0
        };
        bytes = bytes
            .checked_add(logical_bytes)
            .ok_or("promotion stale-path byte accounting overflow")?;
        if bytes > PROMOTION_QUARANTINE_MAX_BYTES {
            return Err("promotion stale-path scan exceeds its byte bound".to_string());
        }
        if identity.is_dir() && !identity.is_symlink() && keep_directories.contains(&child_relative)
        {
            if stack.len() >= PROMOTION_DIRECTORY_MAX_DEPTH {
                return Err("promotion stale-path scan exceeds its depth bound".to_string());
            }
            let child = open_at(
                directory_fd,
                &c_name,
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
            .map_err(|error| {
                format!("open promotion directory {child_relative} failed: {error}")
            })?;
            let child_identity = stat_file(&child).map_err(|error| {
                format!("fstat promotion directory {child_relative} failed: {error}")
            })?;
            if !promotion_cleanup_same_namespace_identity(child_identity, identity) {
                return Err(format!(
                    "promotion directory {child_relative} changed while opening"
                ));
            }
            let child_stream = PromotionDirectoryStream::open(child.as_raw_fd())?;
            stack.push(StaleFrame {
                directory: child,
                stream: child_stream,
                relative: child_relative,
            });
        } else {
            let keep_existing_leaf = match flat.get(&child_relative) {
                Some((0o120000, _)) => identity.is_symlink(),
                Some((0o100644 | 0o100755, _)) => identity.is_file(),
                _ => false,
            };
            if !keep_existing_leaf {
                promotion_remove_tree_entry(directory_fd, &c_name, identity, req, &child_relative)?;
                if !current_relative.is_empty() {
                    dirty_directories.insert(current_relative);
                }
            }
        }
    }
    Ok(())
}

/// Stream-hash an existing descriptor-anchored regular file to check whether
/// its bytes already match the expected Git blob oid without allocating the
/// full file or rewriting it on disk.
fn existing_regular_file_matches_oid(
    format: ObjectFormat,
    parent_fd: RawFd,
    leaf: &CStr,
    expected_identity: FileIdentity,
    expected_size: u64,
    expected_oid: Oid,
) -> bool {
    let Ok(mut file) = open_at(
        parent_fd,
        leaf,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
    ) else {
        return false;
    };
    let Ok(before) = stat_file(&file) else {
        return false;
    };
    if before != expected_identity || !before.is_file() || before.len != expected_size {
        return false;
    }
    let mut header_buf = [0u8; 64];
    let header_len = {
        let mut cursor = std::io::Cursor::new(&mut header_buf[..]);
        let _ = write!(&mut cursor, "blob {expected_size}\0");
        cursor.position() as usize
    };
    let header = &header_buf[..header_len];
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    let computed_oid = match format {
        ObjectFormat::Sha1 => {
            let mut hasher = Sha1::new();
            hasher.update(header);
            loop {
                let Ok(n) = file.read(&mut buf) else {
                    return false;
                };
                if n == 0 {
                    break;
                }
                total = total.saturating_add(n as u64);
                if total > expected_size {
                    return false;
                }
                hasher.update(&buf[..n]);
            }
            if total != expected_size {
                return false;
            }
            let digest = hasher.finalize();
            let Ok(oid) = Oid::from_bytes(&digest) else {
                return false;
            };
            oid
        }
        ObjectFormat::Sha256 => {
            let mut hasher = Sha256::new();
            hasher.update(header);
            loop {
                let Ok(n) = file.read(&mut buf) else {
                    return false;
                };
                if n == 0 {
                    break;
                }
                total = total.saturating_add(n as u64);
                if total > expected_size {
                    return false;
                }
                hasher.update(&buf[..n]);
            }
            if total != expected_size {
                return false;
            }
            let digest = hasher.finalize();
            let Ok(oid) = Oid::from_bytes(&digest) else {
                return false;
            };
            oid
        }
    };
    if computed_oid != expected_oid {
        return false;
    }
    let Ok(after) = stat_file(&file) else {
        return false;
    };
    let Ok(path_after) = stat_at(parent_fd, leaf) else {
        return false;
    };
    after == before && path_after == after
}

/// Write or preserve one materialized entry beneath an already-open parent
/// descriptor. Returns `(modified, logical_bytes)`.
#[allow(clippy::too_many_arguments)]
fn promotion_write_entry(
    repo: &Repository,
    odb: &Odb<'_>,
    parent: &fs::File,
    leaf: &CStr,
    rel_path: &str,
    mode: u32,
    oid: Oid,
    req: &Value,
) -> Result<(bool, u64), String> {
    let existing = stat_at(parent.as_raw_fd(), leaf).ok();
    match mode {
        0o120000 => {
            let blob_bytes = git_blob_bytes_bounded_with_odb(
                repo,
                odb,
                oid,
                PROMOTION_PATH_MAX_BYTES as u64,
                &format!("symlink blob {rel_path}"),
            )?;
            let logical_bytes =
                u64::try_from(blob_bytes.len()).map_err(|_| "materialize symlink size overflow")?;
            let target_text = String::from_utf8(blob_bytes)
                .map_err(|error| format!("symlink blob is not valid UTF-8: {error}"))?;
            if target_text.contains('\0') || target_text.len() > PROMOTION_PATH_MAX_BYTES {
                return Err(format!("symlink target is too long: {rel_path}"));
            }
            let desired_target = target_text.clone();
            if let Some(current) = existing {
                let same = current.is_symlink()
                    && read_link_at(parent.as_raw_fd(), leaf)
                        .ok()
                        .and_then(|bytes| String::from_utf8(bytes).ok())
                        .is_some_and(|value| value == desired_target);
                if same {
                    return Ok((false, logical_bytes));
                }
                promotion_remove_tree_entry(parent.as_raw_fd(), leaf, current, req, rel_path)?;
            }
            let target_text = CString::new(target_text)
                .map_err(|_| format!("symlink target contains NUL: {rel_path}"))?;
            promotion_symlink_at(&target_text, parent.as_raw_fd(), leaf)
                .map_err(|error| format!("symlink failed for {rel_path}: {error}"))?;
            let created = stat_at(parent.as_raw_fd(), leaf)
                .map_err(|error| format!("stat created symlink {rel_path} failed: {error}"))?;
            let created_target = read_link_at(parent.as_raw_fd(), leaf)
                .map_err(|error| format!("read created symlink {rel_path} failed: {error}"))?;
            if !created.is_symlink() || created_target != desired_target.as_bytes() {
                return Err(format!(
                    "promotion symlink changed after creation: {rel_path}"
                ));
            }
            Ok((true, logical_bytes))
        }
        0o100644 | 0o100755 => {
            let desired_unix_mode = if mode == 0o100755 { 0o755 } else { 0o644 };
            let expected_size = git_blob_size_bounded_with_odb(
                odb,
                oid,
                BUDGET_MAX_FILE_BYTES,
                &format!("materialized blob {rel_path}"),
            )?;
            if let Some(current) = existing
                && current.is_file()
                && !current.is_symlink()
                && (current.mode & 0o7777) == desired_unix_mode
                && current.len == expected_size
                && existing_regular_file_matches_oid(
                    repo.object_format(),
                    parent.as_raw_fd(),
                    leaf,
                    current,
                    expected_size,
                    oid,
                )
            {
                return Ok((false, expected_size));
            }
            let blob_bytes = git_blob_bytes_bounded_with_odb(
                repo,
                odb,
                oid,
                BUDGET_MAX_FILE_BYTES,
                &format!("materialized blob {rel_path}"),
            )?;
            if let Some(current) = existing {
                promotion_remove_tree_entry(parent.as_raw_fd(), leaf, current, req, rel_path)?;
            }
            let mut file = open_at_mode(
                parent.as_raw_fd(),
                leaf,
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600,
            )
            .map_err(|error| format!("open materialized file failed for {rel_path}: {error}"))?;
            let opened = stat_file(&file).map_err(|error| {
                format!("fstat materialized file failed for {rel_path}: {error}")
            })?;
            if !opened.is_file() || opened.is_symlink() {
                return Err(format!("materialized file changed type: {rel_path}"));
            }
            promotion_write_all(&mut file, &blob_bytes, rel_path)?;
            promotion_set_mode(&file, desired_unix_mode, rel_path)?;
            file.sync_all().map_err(|error| {
                format!("sync materialized file failed for {rel_path}: {error}")
            })?;
            let after = stat_file(&file).map_err(|error| {
                format!("fstat materialized file failed for {rel_path}: {error}")
            })?;
            let path_after = stat_at(parent.as_raw_fd(), leaf).map_err(|error| {
                format!("stat materialized file failed for {rel_path}: {error}")
            })?;
            if !promotion_cleanup_same_namespace_identity(after, path_after)
                || after.len != blob_bytes.len() as u64
            {
                return Err(format!(
                    "materialized file changed while writing: {rel_path}"
                ));
            }
            Ok((true, blob_bytes.len() as u64))
        }
        _ => Err(format!("unsupported materialized mode for {rel_path}")),
    }
}

fn mark_dir_and_ancestors_dirty(dir_rel: &str, dirty: &mut HashSet<String>) {
    let mut rest = dir_rel;
    while !rest.is_empty() {
        if !dirty.insert(rest.to_string()) {
            break;
        }
        match rest.rsplit_once('/') {
            Some((parent, _)) => rest = parent,
            None => break,
        }
    }
}

/// Materialize into a directory already opened and authenticated by the
/// native promotion boundary.  Both empty staging directories (template and
/// merged materialization) and existing candidate repositories use this one
/// implementation; no caller can select a separate pathname-based writer.
#[allow(clippy::too_many_arguments)]
pub(crate) fn materialize_state_bound(
    repo: &Repository,
    flat: &HashMap<String, FlatEntry>,
    target_path: &str,
    target: &fs::File,
    target_identity: PromotionIdentity,
    preserve_top: &[String],
    preserve_rel: &[String],
    req: &Value,
) -> Result<(), String> {
    promotion_directory_identity_matches(target, target_identity, "materialize target")?;
    promotion_test_pause(req, "promotion-materialize-root-open")?;
    promotion_test_pause(req, "promotion-target-root-open")?;
    let materialized_directories = desired_directories(flat.keys())?;
    let mut preserve: HashSet<String> = HashSet::from([".git".to_string()]);
    preserve.extend(preserve_top.iter().cloned());
    let preserve_rel_set: HashSet<String> = preserve_rel.iter().cloned().collect();
    let mut keep_directories = materialized_directories;
    if !preserve_rel_set.is_empty() {
        keep_directories.extend(desired_directories(&preserve_rel_set)?);
    }
    let mut dirty_directories: HashSet<String> = HashSet::new();
    promotion_remove_stale_paths(
        target,
        "",
        flat,
        &keep_directories,
        &preserve,
        &preserve_rel_set,
        &mut dirty_directories,
        req,
    )?;
    let odb = repo
        .odb()
        .map_err(|error| format!("open Git object database failed: {error}"))?;
    let mut paths: Vec<(&String, &(u32, Oid))> = flat.iter().collect();
    paths.sort_by_key(|(left, _)| *left);
    let mut cached_parent: Option<(&str, fs::File)> = None;
    let mut total_bytes = 0u64;
    for (rel_path, (mode, oid)) in paths {
        if !is_safe_relative(rel_path) || has_git_segment(rel_path) {
            return Err(format!("unsafe promotion materialize path: {rel_path}"));
        }
        if rel_path.len() > PROMOTION_PATH_MAX_BYTES {
            return Err(format!(
                "promotion materialize path exceeds its bounded path budget: {rel_path}"
            ));
        }
        let component_count = rel_path.split('/').count();
        if component_count > PROMOTION_DIRECTORY_MAX_DEPTH {
            return Err(format!(
                "promotion materialize path exceeds its depth bound: {rel_path}"
            ));
        }
        let (dir_rel, leaf_str) = match rel_path.rsplit_once('/') {
            Some((dir, leaf)) => (dir, leaf),
            None => ("", rel_path.as_str()),
        };
        let (_, leaf_c) = promotion_component(
            &Value::String(leaf_str.to_string()),
            &format!("materialize path component {}", component_count - 1),
        )?;
        let parent_ref: &fs::File = if dir_rel.is_empty() {
            target
        } else {
            let needs_open = cached_parent
                .as_ref()
                .is_none_or(|(cached_dir, _)| *cached_dir != dir_rel);
            if needs_open {
                let mut parent_names = Vec::with_capacity(component_count - 1);
                for (index, name) in dir_rel.split('/').enumerate() {
                    parent_names.push(promotion_component(
                        &Value::String(name.to_string()),
                        &format!("materialize path component {index}"),
                    )?);
                }
                let opened_parent = open_or_create_promotion_parent(
                    target,
                    &parent_names,
                    "materialize parent",
                    0o700,
                )?;
                cached_parent = Some((dir_rel, opened_parent));
            }
            &cached_parent.as_ref().expect("cached parent populated").1
        };
        let (modified, entry_bytes) =
            promotion_write_entry(repo, &odb, parent_ref, &leaf_c, rel_path, *mode, *oid, req)?;
        total_bytes = total_bytes
            .checked_add(entry_bytes)
            .ok_or("materialize byte accounting overflow")?;
        if total_bytes > PROMOTION_COPY_TREE_MAX_BYTES {
            return Err("Git state exceeds its byte bound".to_string());
        }
        if modified && !dir_rel.is_empty() {
            mark_dir_and_ancestors_dirty(dir_rel, &mut dirty_directories);
        }
    }
    drop(cached_parent);
    // One parent sync per modified or created directory covers every entry
    // written or unlinked above. The target-root sync below covers top-level
    // entries.
    let mut directories: Vec<&String> = dirty_directories.iter().collect();
    directories.sort();
    for dir in directories {
        let path = std::path::Path::new(dir);
        let dir_file = crate::util::open_relative_directory(target, path, "materialize parent")
            .map_err(|error| format!("sync materialized parent failed for {dir}: {error}"))?;
        dir_file
            .sync_all()
            .map_err(|error| format!("sync materialized parent failed for {dir}: {error}"))?;
    }
    target
        .sync_all()
        .map_err(|error| format!("sync materialize target failed: {error}"))?;
    // A swapped configured path must never be accepted as the successful
    // destination.  All actual writes above used the original descriptor;
    // this final check only authenticates the public name before returning.
    promotion_bound_path_matches(target_path, target_identity, "materialize target")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixture::TestTempDir;
    use crate::util::open_absolute_directory_nofollow;
    use serde_json::json;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn materialize_preserves_unchanged_regular_files_and_updates_changed_ones() {
        let dir = TestTempDir::new("materialize-preserve");
        let repo_dir = dir.join("store");
        let repo = Repository::init_bare(&repo_dir).expect("init bare store");
        let keep_oid = repo.blob(b"unchanged content\n").expect("keep blob");
        let change_v1 = repo.blob(b"version 1\n").expect("v1 blob");
        let change_v2 = repo.blob(b"version 2\n").expect("v2 blob");

        let target_dir = dir.join("target");
        fs::create_dir_all(&target_dir).expect("create target");
        let target_file =
            open_absolute_directory_nofollow(&target_dir, "test target").expect("open target");
        let meta = target_file.metadata().expect("stat target");
        let identity = PromotionIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
        };
        let target_str = target_dir.to_string_lossy().into_owned();

        let flat_v1 = HashMap::from([
            ("sub/keep.txt".to_string(), (0o100644, keep_oid)),
            ("sub/change.txt".to_string(), (0o100644, change_v1)),
            ("stale.txt".to_string(), (0o100644, change_v1)),
        ]);
        materialize_state_bound(
            &repo,
            &flat_v1,
            &target_str,
            &target_file,
            identity,
            &[],
            &[],
            &json!({}),
        )
        .expect("initial materialize");

        let keep_path = target_dir.join("sub/keep.txt");
        let before_keep = fs::metadata(&keep_path).expect("stat keep before");

        let flat_v2 = HashMap::from([
            ("sub/keep.txt".to_string(), (0o100644, keep_oid)),
            ("sub/change.txt".to_string(), (0o100644, change_v2)),
        ]);
        materialize_state_bound(
            &repo,
            &flat_v2,
            &target_str,
            &target_file,
            identity,
            &[],
            &[],
            &json!({}),
        )
        .expect("second materialize");

        let after_keep = fs::metadata(&keep_path).expect("stat keep after");
        assert_eq!(
            before_keep.ino(),
            after_keep.ino(),
            "unchanged regular file must not be unlinked and recreated"
        );
        assert_eq!(
            (before_keep.mtime(), before_keep.mtime_nsec()),
            (after_keep.mtime(), after_keep.mtime_nsec()),
            "unchanged regular file mtime must stay untouched"
        );
        assert_eq!(
            fs::read(target_dir.join("sub/change.txt")).expect("read changed"),
            b"version 2\n"
        );
        assert!(
            !target_dir.join("stale.txt").exists(),
            "stale file must be removed"
        );
    }

    #[test]
    fn materialize_replaces_hard_linked_and_special_mode_files_without_mutating_external_links() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TestTempDir::new("materialize-hardlink-setuid");
        let repo_dir = dir.join("store");
        let repo = Repository::init_bare(&repo_dir).expect("init bare store");
        let linked_v1 = repo.blob(b"original linked content\n").expect("v1 blob");
        let linked_v2 = repo.blob(b"updated linked content\n").expect("v2 blob");
        let script_oid = repo.blob(b"#!/bin/sh\necho hi\n").expect("script blob");

        let target_dir = dir.join("target");
        fs::create_dir_all(&target_dir).expect("create target");
        let target_file =
            open_absolute_directory_nofollow(&target_dir, "test target").expect("open target");
        let meta = target_file.metadata().expect("stat target");
        let identity = PromotionIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
        };
        let target_str = target_dir.to_string_lossy().into_owned();

        let flat_v1 = HashMap::from([
            ("sub/linked.txt".to_string(), (0o100644, linked_v1)),
            ("sub/setuid.sh".to_string(), (0o100755, script_oid)),
        ]);
        materialize_state_bound(
            &repo,
            &flat_v1,
            &target_str,
            &target_file,
            identity,
            &[],
            &[],
            &json!({}),
        )
        .expect("initial materialize");

        let linked_path = target_dir.join("sub/linked.txt");
        let external_link = dir.join("external-hardlink.txt");
        fs::hard_link(&linked_path, &external_link).expect("create external hard link");
        let external_before = fs::metadata(&external_link).expect("stat external before");

        let setuid_path = target_dir.join("sub/setuid.sh");
        fs::set_permissions(&setuid_path, fs::Permissions::from_mode(0o4755))
            .expect("set setuid mode 0o4755");
        // Keep the old inode open across rematerialization so Linux ext4/tmpfs cannot
        // recycle the freed inode number immediately after unlink + O_CREAT.
        let pinned_setuid_inode = fs::File::open(&setuid_path).expect("pin old setuid inode");
        let setuid_before = pinned_setuid_inode.metadata().expect("stat setuid before");
        assert_eq!(
            setuid_before.mode() & 0o7777,
            0o4755,
            "fixture file must carry setuid bit before rematerialization"
        );

        let flat_v2 = HashMap::from([
            ("sub/linked.txt".to_string(), (0o100644, linked_v2)),
            ("sub/setuid.sh".to_string(), (0o100755, script_oid)),
        ]);
        materialize_state_bound(
            &repo,
            &flat_v2,
            &target_str,
            &target_file,
            identity,
            &[],
            &[],
            &json!({}),
        )
        .expect("second materialize");

        assert_eq!(
            fs::read(&linked_path).expect("read updated materialized file"),
            b"updated linked content\n"
        );
        assert_eq!(
            fs::read(&external_link).expect("read external hard link"),
            b"original linked content\n",
            "materialization must unlink and replace rather than mutating external hard links in place"
        );
        let linked_after = fs::metadata(&linked_path).expect("stat linked after");
        assert_ne!(
            linked_after.ino(),
            external_before.ino(),
            "replacement file must use a fresh inode"
        );

        let setuid_after = fs::metadata(&setuid_path).expect("stat setuid after");
        assert_eq!(
            setuid_after.mode() & 0o7777,
            0o755,
            "special mode bits must not take the unchanged fast-path"
        );
        assert_ne!(
            setuid_after.ino(),
            setuid_before.ino(),
            "0o4755 file must be replaced with a fresh 0o755 inode"
        );
        assert_eq!(
            pinned_setuid_inode
                .metadata()
                .expect("stat pinned old inode")
                .mode()
                & 0o7777,
            0o4755,
            "old unlinked inode must remain untouched"
        );
    }
}
