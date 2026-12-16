//! Filesystem watcher for open project roots.
//!
//! Runs `notify::recommended_watcher` on a background thread and exposes
//! non-blocking `drain_events()` for the UI loop.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};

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

fn is_ignored_watch_path(path: &Path, kind: FsEventKind) -> bool {
    if path
        .components()
        .any(|c| is_ignored_watch_component(c.as_os_str()))
    {
        return true;
    }
    if path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".tmp"))
    {
        return true;
    }
    kind != FsEventKind::Removed && path.is_dir()
}

pub struct ProjectWatcher {
    watcher: RecommendedWatcher,
    rx: Receiver<(PathBuf, FsEventKind)>,
    watched_roots: HashSet<PathBuf>,
}

impl ProjectWatcher {
    pub fn new(wake: Option<WakeCallback>) -> notify::Result<Self> {
        let (tx, rx) = mpsc::channel();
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
            let mut sent = false;
            for path in event.paths {
                if is_ignored_watch_path(&path, kind) {
                    continue;
                }
                if tx.send((path, kind)).is_ok() {
                    sent = true;
                }
            }
            if sent && let Some(cb) = &wake {
                cb();
            }
        })?;

        Ok(Self {
            watcher,
            rx,
            watched_roots: HashSet::new(),
        })
    }

    pub fn watch(&mut self, root: &Path) -> notify::Result<()> {
        let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        if self.watched_roots.insert(canonical.clone()) {
            self.watcher.watch(&canonical, RecursiveMode::Recursive)?;
        }
        Ok(())
    }

    pub fn unwatch(&mut self, root: &Path) -> notify::Result<()> {
        let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        if self.watched_roots.remove(&canonical) {
            self.watcher.unwatch(&canonical)?;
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
        let mut dedup: HashMap<(PathBuf, String), FsEventKind> = HashMap::new();
        while let Ok((path, kind)) = self.rx.try_recv() {
            let Some(root) = self
                .watched_roots
                .iter()
                .filter(|r| path.starts_with(r))
                .max_by_key(|r| r.as_os_str().len())
            else {
                continue;
            };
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
    use std::sync::atomic::{AtomicBool, Ordering};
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
}
