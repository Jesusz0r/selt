//! Filesystem watcher for open project roots.
//!
//! Runs `notify::recommended_watcher` on a background thread and exposes
//! non-blocking `drain_events()` for the UI loop.

#[cfg(any(not(target_os = "macos"), test))]
use std::collections::VecDeque;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(not(target_os = "macos"))]
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, RwLock};

use notify::event::ModifyKind;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsEventKind {
    Created,
    Modified,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceFsEvent {
    pub project_root: PathBuf,
    pub rel_path: String,
    pub kind: FsEventKind,
}

pub type WakeCallback = Arc<dyn Fn() + Send + Sync>;

fn is_ignored_watch_component(comp: &std::ffi::OsStr) -> bool {
    matches!(
        comp.to_str(),
        Some(
            ".git"
                | ".selt"
                | "target"
                | "node_modules"
                | "dist"
                | "build"
                | ".next"
                | ".nuxt"
                | ".astro"
                | ".svelte-kit"
                | ".output"
                | ".vercel"
                | ".vite"
                | ".turbo"
                | ".wrangler"
                | ".open-next"
                | ".cloudflare"
                | ".playwright"
                | ".parcel-cache"
                | ".pnpm-store"
                | ".expo"
                | ".gradle"
                | "__pycache__"
                | ".pytest_cache"
                | ".mypy_cache"
                | ".ruff_cache"
                | "coverage"
                | ".venv"
                | ".cache"
                | ".DS_Store"
        )
    )
}

fn is_ignored_watch_path(rel_path: &Path) -> bool {
    if rel_path
        .components()
        .any(|c| is_ignored_watch_component(c.as_os_str()))
    {
        return true;
    }
    rel_path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| {
            n == ".eslintcache"
                || n.ends_with(".tmp")
                || n.ends_with(".sqlite-wal")
                || n.ends_with(".sqlite-shm")
                || n.ends_with(".db-wal")
                || n.ends_with(".db-shm")
                || n.ends_with(".pyc")
                || n.ends_with(".pyo")
                || n.ends_with(".tsbuildinfo")
                || n.ends_with(".swp")
                || n.ends_with(".swo")
        })
}

fn is_ignored_watch_rel_path(rel_path: &Path, full_path: &Path, kind: FsEventKind) -> bool {
    is_ignored_watch_path(rel_path) || (kind != FsEventKind::Removed && full_path.is_dir())
}

fn find_matching_root<'a>(roots: &'a [PathBuf], path: &Path) -> Option<&'a PathBuf> {
    roots
        .iter()
        .filter(|r| path.starts_with(r))
        .max_by_key(|r| r.as_os_str().len())
}

#[cfg(any(not(target_os = "macos"), test))]
fn collect_non_ignored_dirs(root: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![root.to_path_buf()];
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_dir() || ft.is_symlink() {
                continue;
            }
            if is_ignored_watch_component(&entry.file_name()) {
                continue;
            }
            let p = entry.path();
            dirs.push(p.clone());
            stack.push(p);
        }
    }
    dirs
}

#[cfg(any(not(target_os = "macos"), test))]
fn register_created_dir_tree<F>(
    root: &Path,
    new_dir: &Path,
    watched_subpaths: &mut Vec<PathBuf>,
    dedup: &mut HashMap<(PathBuf, String), FsEventKind>,
    mut watch_dir: F,
) where
    F: FnMut(&Path) -> bool,
{
    let Ok(rel_dir) = new_dir.strip_prefix(root) else {
        return;
    };
    if rel_dir.as_os_str().is_empty() || is_ignored_watch_path(rel_dir) {
        return;
    }
    let mut tracked: HashSet<PathBuf> = watched_subpaths.iter().cloned().collect();
    let mut queue: VecDeque<PathBuf> = collect_non_ignored_dirs(new_dir).into_iter().collect();
    while let Some(dir) = queue.pop_front() {
        if tracked.contains(&dir) {
            continue;
        }
        let Ok(rel) = dir.strip_prefix(root) else {
            continue;
        };
        if !rel.as_os_str().is_empty() && is_ignored_watch_path(rel) {
            continue;
        }
        if !watch_dir(&dir) {
            continue;
        }
        tracked.insert(dir.clone());
        watched_subpaths.push(dir.clone());

        // Scan after installing the watch so files or nested subdirs created during
        // the `mkdir -p` race window are either captured here or by the active watch.
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let child = entry.path();
            let Ok(child_rel) = child.strip_prefix(root) else {
                continue;
            };
            if child_rel.as_os_str().is_empty() || is_ignored_watch_path(child_rel) {
                continue;
            }
            if ft.is_dir() {
                if !tracked.contains(&child) {
                    queue.push_back(child);
                }
            } else {
                let rel_str = child_rel.to_string_lossy().replace('\\', "/");
                if !rel_str.is_empty() {
                    dedup.insert((root.to_path_buf(), rel_str), FsEventKind::Created);
                }
            }
        }
    }
}

#[cfg(any(not(target_os = "macos"), test))]
fn prune_removed_dir_watches<F>(
    root: &Path,
    removed_path: &Path,
    watched_subpaths: &mut Vec<PathBuf>,
    mut unwatch_dir: F,
) where
    F: FnMut(&Path),
{
    let mut i = 0;
    while i < watched_subpaths.len() {
        let p = &watched_subpaths[i];
        if p != root && (p == removed_path || p.starts_with(removed_path)) {
            let stale = watched_subpaths.swap_remove(i);
            unwatch_dir(&stale);
        } else {
            i += 1;
        }
    }
}

pub struct ProjectWatcher {
    watcher: RecommendedWatcher,
    rx: Receiver<(PathBuf, FsEventKind)>,
    watched_roots: HashSet<PathBuf>,
    shared_roots: Arc<RwLock<Vec<PathBuf>>>,
    #[cfg(not(target_os = "macos"))]
    watched_subpaths: HashMap<PathBuf, Vec<PathBuf>>,
    #[cfg(not(target_os = "macos"))]
    pending_created_dirs: Arc<Mutex<Vec<PathBuf>>>,
    wake_pending: Arc<AtomicBool>,
}

impl ProjectWatcher {
    pub fn new(wake: Option<WakeCallback>) -> notify::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let shared_roots: Arc<RwLock<Vec<PathBuf>>> = Arc::new(RwLock::new(Vec::new()));
        let roots_cb = Arc::clone(&shared_roots);
        #[cfg(not(target_os = "macos"))]
        let pending_created_dirs: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
        #[cfg(not(target_os = "macos"))]
        let pending_created_dirs_cb = Arc::clone(&pending_created_dirs);
        let wake_pending = Arc::new(AtomicBool::new(false));
        let wake_pending_cb = Arc::clone(&wake_pending);

        let watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            let Ok(event) = res else {
                return;
            };
            let kind = match event.kind {
                EventKind::Create(_) => FsEventKind::Created,
                EventKind::Modify(ModifyKind::Metadata(_)) => return,
                EventKind::Modify(_) => FsEventKind::Modified,
                EventKind::Remove(_) => FsEventKind::Removed,
                _ => return,
            };
            #[cfg(not(target_os = "macos"))]
            let is_dir_create = kind == FsEventKind::Created
                || matches!(event.kind, EventKind::Modify(ModifyKind::Name(_)));
            let roots_guard = roots_cb.read().unwrap_or_else(|e| e.into_inner());
            let mut sent = false;
            for path in event.paths {
                let Some(root) = find_matching_root(&roots_guard, &path) else {
                    continue;
                };
                let Ok(rel) = path.strip_prefix(root) else {
                    continue;
                };
                if rel.as_os_str().is_empty() {
                    continue;
                }
                #[cfg(not(target_os = "macos"))]
                if is_dir_create
                    && !is_ignored_watch_path(rel)
                    && fs::symlink_metadata(&path)
                        .map(|m| m.is_dir() && !m.file_type().is_symlink())
                        .unwrap_or(false)
                {
                    let mut dirs = pending_created_dirs_cb
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    dirs.push(path);
                    sent = true;
                    continue;
                }
                if is_ignored_watch_rel_path(rel, &path, kind) {
                    continue;
                }
                if tx.send((path, kind)).is_ok() {
                    sent = true;
                }
            }
            drop(roots_guard);
            if sent
                && !wake_pending_cb.swap(true, Ordering::SeqCst)
                && let Some(cb) = &wake
            {
                cb();
            }
        })?;

        Ok(Self {
            watcher,
            rx,
            watched_roots: HashSet::new(),
            shared_roots,
            #[cfg(not(target_os = "macos"))]
            watched_subpaths: HashMap::new(),
            #[cfg(not(target_os = "macos"))]
            pending_created_dirs,
            wake_pending,
        })
    }

    pub fn watch(&mut self, root: &Path) -> notify::Result<()> {
        let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        if self.watched_roots.contains(&canonical) {
            return Ok(());
        }
        {
            let mut roots = self.shared_roots.write().unwrap_or_else(|e| e.into_inner());
            roots.push(canonical.clone());
        }
        #[cfg(target_os = "macos")]
        let res = self.watcher.watch(&canonical, RecursiveMode::Recursive);
        #[cfg(not(target_os = "macos"))]
        let res = {
            let dirs = collect_non_ignored_dirs(&canonical);
            let mut registered = Vec::with_capacity(dirs.len());
            let mut first_err = None;
            for dir in dirs {
                match self.watcher.watch(&dir, RecursiveMode::NonRecursive) {
                    Ok(()) => registered.push(dir),
                    Err(e) if registered.is_empty() => {
                        first_err = Some(e);
                        break;
                    }
                    Err(_) => {}
                }
            }
            if let Some(e) = first_err {
                Err(e)
            } else {
                self.watched_subpaths.insert(canonical.clone(), registered);
                Ok(())
            }
        };
        if let Err(err) = res {
            let mut roots = self.shared_roots.write().unwrap_or_else(|e| e.into_inner());
            roots.retain(|r| r != &canonical);
            return Err(err);
        }
        self.watched_roots.insert(canonical);
        Ok(())
    }

    pub fn unwatch(&mut self, root: &Path) -> notify::Result<()> {
        let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        if !self.watched_roots.remove(&canonical) {
            return Ok(());
        }
        {
            let mut roots = self.shared_roots.write().unwrap_or_else(|e| e.into_inner());
            roots.retain(|r| r != &canonical);
        }
        #[cfg(target_os = "macos")]
        {
            self.watcher.unwatch(&canonical)?;
        }
        #[cfg(not(target_os = "macos"))]
        {
            if let Some(paths) = self.watched_subpaths.remove(&canonical) {
                for p in paths {
                    let _ = self.watcher.unwatch(&p);
                }
            } else {
                let _ = self.watcher.unwatch(&canonical);
            }
        }
        Ok(())
    }

    pub fn sync_roots(&mut self, desired_roots: &[PathBuf]) -> notify::Result<()> {
        let desired: HashSet<PathBuf> = desired_roots
            .iter()
            .map(|r| fs::canonicalize(r).unwrap_or_else(|_| r.clone()))
            .collect();
        let to_remove: Vec<PathBuf> = self.watched_roots.difference(&desired).cloned().collect();
        for root in to_remove {
            let _ = self.unwatch(&root);
        }
        for root in desired {
            let _ = self.watch(&root);
        }
        Ok(())
    }

    /// Non-blocking drain of pending filesystem events mapped to watched project roots.
    pub fn drain_events(&mut self) -> Vec<WorkspaceFsEvent> {
        self.wake_pending.swap(false, Ordering::SeqCst);
        let mut dedup: HashMap<(PathBuf, String), FsEventKind> = HashMap::new();
        #[cfg(not(target_os = "macos"))]
        {
            let created_dirs = {
                let mut g = self
                    .pending_created_dirs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                std::mem::take(&mut *g)
            };
            for new_dir in created_dirs {
                let Some(root) = self
                    .watched_roots
                    .iter()
                    .filter(|r| new_dir.starts_with(r))
                    .max_by_key(|r| r.as_os_str().len())
                    .cloned()
                else {
                    continue;
                };
                let subpaths = self.watched_subpaths.entry(root.clone()).or_default();
                let watcher = &mut self.watcher;
                register_created_dir_tree(&root, &new_dir, subpaths, &mut dedup, |dir| {
                    watcher.watch(dir, RecursiveMode::NonRecursive).is_ok()
                });
            }
        }
        while let Ok((path, kind)) = self.rx.try_recv() {
            let Some(root) = self
                .watched_roots
                .iter()
                .filter(|r| path.starts_with(r))
                .max_by_key(|r| r.as_os_str().len())
            else {
                continue;
            };
            #[cfg(not(target_os = "macos"))]
            if kind == FsEventKind::Removed
                && let Some(subpaths) = self.watched_subpaths.get_mut(root)
            {
                let watcher = &mut self.watcher;
                prune_removed_dir_watches(root, &path, subpaths, |stale| {
                    let _ = watcher.unwatch(stale);
                });
            }
            let Ok(rel) = path.strip_prefix(root) else {
                continue;
            };
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if rel_str.is_empty() {
                continue;
            }
            dedup.insert((root.clone(), rel_str), kind);
        }
        dedup
            .into_iter()
            .map(|((project_root, rel_path), kind)| WorkspaceFsEvent {
                project_root,
                rel_path,
                kind,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    use uuid::Uuid;

    #[test]
    fn watcher_receives_create_and_modify_events() {
        let root = std::env::temp_dir().join(format!("selt-watch-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let canonical = fs::canonicalize(&root).unwrap();

        let woken = Arc::new(AtomicBool::new(false));
        let woken_clone = woken.clone();
        let mut watcher = ProjectWatcher::new(Some(Arc::new(move || {
            woken_clone.store(true, Ordering::SeqCst);
        })))
        .unwrap();
        watcher.watch(&canonical).unwrap();

        let target = canonical.join("hello.txt");
        fs::write(&target, "v1\n").unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_hello = false;
        while Instant::now() < deadline {
            let events = watcher.drain_events();
            if events.iter().any(|e| e.rel_path == "hello.txt") {
                saw_hello = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }

        assert!(saw_hello, "expected watcher event for hello.txt");
        assert!(woken.load(Ordering::SeqCst));

        let _ = fs::remove_dir_all(&canonical);
    }

    #[test]
    fn watcher_receives_events_when_repo_lives_under_ignored_ancestor_dir() {
        let parent = std::env::temp_dir()
            .join(format!("selt-watch-anc-{}", Uuid::new_v4()))
            .join("build")
            .join("my-repo");
        fs::create_dir_all(&parent).unwrap();
        let canonical = fs::canonicalize(&parent).unwrap();

        let wake_count = Arc::new(AtomicUsize::new(0));
        let wake_clone = Arc::clone(&wake_count);
        let mut watcher = ProjectWatcher::new(Some(Arc::new(move || {
            wake_clone.fetch_add(1, Ordering::SeqCst);
        })))
        .unwrap();
        watcher.watch(&canonical).unwrap();

        // Write a valid file inside the repo (must NOT be ignored despite `/build/` ancestor)
        // and an ignored file inside `target/` (MUST be ignored).
        fs::create_dir_all(canonical.join("target")).unwrap();
        fs::write(canonical.join("target/ignored.txt"), "nope\n").unwrap();
        fs::write(canonical.join("src.rs"), "fn main() {}\n").unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_src = false;
        let mut saw_ignored = false;
        while Instant::now() < deadline {
            for ev in watcher.drain_events() {
                if ev.rel_path == "src.rs" {
                    saw_src = true;
                }
                if ev.rel_path.starts_with("target/") {
                    saw_ignored = true;
                }
            }
            if saw_src {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }

        assert!(saw_src, "expected event for repo under /build/ ancestor");
        assert!(!saw_ignored, "target/ inside repo must still be ignored");
        assert!(wake_count.load(Ordering::SeqCst) >= 1);

        let _ = fs::remove_dir_all(parent.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn watcher_does_not_record_root_when_watch_fails() {
        let mut watcher = ProjectWatcher::new(None).unwrap();
        let missing = std::env::temp_dir().join(format!("selt-missing-{}", Uuid::new_v4()));
        assert!(watcher.watch(&missing).is_err());
        assert!(!watcher.watched_roots.contains(&missing));
        assert!(watcher.shared_roots.read().unwrap().is_empty());
    }

    #[test]
    fn non_recursive_subdir_registration_watches_nested_dirs_emits_race_files_and_prunes() {
        let root = std::env::temp_dir().join(format!("selt-watch-sub-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let canonical = fs::canonicalize(&root).unwrap();

        // Simulate `mkdir -p src/nested` + immediate file creation + ignored subdir creation.
        let new_dir = canonical.join("src");
        let nested_dir = new_dir.join("nested");
        let ignored_dir = new_dir.join("node_modules");
        fs::create_dir_all(&nested_dir).unwrap();
        fs::create_dir_all(&ignored_dir).unwrap();
        fs::write(new_dir.join("lib.rs"), "pub mod nested;\n").unwrap();
        fs::write(nested_dir.join("mod.rs"), "pub fn ok() {}\n").unwrap();
        fs::write(nested_dir.join("scratch.tmp"), "ignore\n").unwrap();
        fs::write(ignored_dir.join("pkg.js"), "ignore\n").unwrap();

        let mut watched_subpaths = vec![canonical.clone()];
        let mut dedup: HashMap<(PathBuf, String), FsEventKind> = HashMap::new();
        let mut registered_calls = Vec::new();

        register_created_dir_tree(
            &canonical,
            &new_dir,
            &mut watched_subpaths,
            &mut dedup,
            |dir| {
                registered_calls.push(dir.to_path_buf());
                true
            },
        );

        assert!(registered_calls.contains(&new_dir));
        assert!(registered_calls.contains(&nested_dir));
        assert!(!registered_calls.contains(&ignored_dir));
        assert!(watched_subpaths.contains(&new_dir));
        assert!(watched_subpaths.contains(&nested_dir));
        assert_eq!(
            dedup.get(&(canonical.clone(), "src/lib.rs".to_string())),
            Some(&FsEventKind::Created)
        );
        assert_eq!(
            dedup.get(&(canonical.clone(), "src/nested/mod.rs".to_string())),
            Some(&FsEventKind::Created)
        );
        assert!(!dedup.contains_key(&(canonical.clone(), "src/nested/scratch.tmp".to_string())));
        assert!(!dedup.contains_key(&(canonical.clone(), "src/node_modules/pkg.js".to_string())));

        // Pruning `src` unwatches both `src` and `src/nested`, while preserving `canonical` root.
        let mut unwatched = Vec::new();
        prune_removed_dir_watches(&canonical, &new_dir, &mut watched_subpaths, |stale| {
            unwatched.push(stale.to_path_buf());
        });
        assert!(unwatched.contains(&new_dir));
        assert!(unwatched.contains(&nested_dir));
        assert_eq!(watched_subpaths, vec![canonical.clone()]);

        let _ = fs::remove_dir_all(&canonical);
    }

    #[test]
    fn watcher_detects_files_inside_newly_created_nested_subdirectory() {
        let root = std::env::temp_dir().join(format!("selt-watch-nested-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let canonical = fs::canonicalize(&root).unwrap();

        let mut watcher = ProjectWatcher::new(None).unwrap();
        watcher.watch(&canonical).unwrap();

        let nested = canonical.join("pkg").join("sub");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("entry.rs"), "pub fn run() {}\n").unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_entry = false;
        while Instant::now() < deadline {
            if watcher
                .drain_events()
                .iter()
                .any(|e| e.rel_path == "pkg/sub/entry.rs")
            {
                saw_entry = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }

        assert!(saw_entry, "expected watcher event for pkg/sub/entry.rs");
        let _ = fs::remove_dir_all(&canonical);
    }

    #[test]
    fn watcher_ignores_noisy_build_cache_dirs_and_ephemeral_files() {
        assert!(is_ignored_watch_path(Path::new(".wrangler/state/v3/cache")));
        assert!(is_ignored_watch_path(Path::new(".playwright/trace.zip")));
        assert!(is_ignored_watch_path(Path::new("data/app.sqlite-wal")));
        assert!(is_ignored_watch_path(Path::new("tsconfig.tsbuildinfo")));
        assert!(is_ignored_watch_path(Path::new(".eslintcache")));
        assert!(!is_ignored_watch_path(Path::new("src/main.rs")));
    }
}
