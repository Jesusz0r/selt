//! Project management, safe relative file operations, `.gitignore`-aware
//! file tree scanning, and preferences persistence.

use std::collections::{BTreeSet, HashSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use ignore::WalkBuilder;
use selt_shared::durable_write::durable_atomic_write;
use selt_shared::preferences::{AppPreferences, MAX_OPEN_PROJECTS, default_app_preferences};
use selt_shared::project_keys::ProjectKeyRegistry;

use crate::workspace_layout::{load_preferences_checked, save_preferences_to};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectEntry {
    pub id: String,
    pub name: String,
    pub root: PathBuf,
    pub storage_key: String,
    pub mine_paths: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeNode {
    pub rel_path: String,
    pub name: String,
    pub is_dir: bool,
    pub depth: usize,
    pub is_mine: bool,
}

#[derive(Debug)]
pub enum WorkspaceError {
    NotADirectory(PathBuf),
    TooManyProjects(usize),
    InvalidRelativePath(String),
    Io(io::Error),
}

impl fmt::Display for WorkspaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotADirectory(p) => write!(f, "not a directory: {}", p.display()),
            Self::TooManyProjects(max) => write!(f, "maximum of {max} open projects reached"),
            Self::InvalidRelativePath(p) => write!(f, "unsafe relative path: {p}"),
            Self::Io(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for WorkspaceError {}

impl From<io::Error> for WorkspaceError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Validates a project-relative path (no leading slash, no `..`, no NUL, no `.git` segment).
pub fn validate_rel_path(rel_path: &str) -> Result<PathBuf, WorkspaceError> {
    if rel_path.is_empty() || rel_path.contains('\0') || rel_path.starts_with(['/', '\\']) {
        return Err(WorkspaceError::InvalidRelativePath(rel_path.to_string()));
    }
    let path = Path::new(rel_path);
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                let Some(s) = seg.to_str() else {
                    return Err(WorkspaceError::InvalidRelativePath(rel_path.to_string()));
                };
                if s.is_empty() || s == ".git" || s.contains('\\') {
                    return Err(WorkspaceError::InvalidRelativePath(rel_path.to_string()));
                }
                clean.push(seg);
            }
            Component::CurDir
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => {
                return Err(WorkspaceError::InvalidRelativePath(rel_path.to_string()));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(WorkspaceError::InvalidRelativePath(rel_path.to_string()));
    }
    Ok(clean)
}

fn verify_nearest_existing_ancestor(
    canonical_root: &Path,
    target: &Path,
    rel_path: &str,
) -> Result<(), WorkspaceError> {
    let mut probe = target.parent();
    while let Some(dir) = probe {
        if let Ok(meta) = fs::symlink_metadata(dir) {
            if !meta.is_dir() && !meta.file_type().is_symlink() {
                return Err(WorkspaceError::InvalidRelativePath(rel_path.to_string()));
            }
            let canon = fs::canonicalize(dir)
                .map_err(|_| WorkspaceError::InvalidRelativePath(rel_path.to_string()))?;
            if !canon.starts_with(canonical_root) {
                return Err(WorkspaceError::InvalidRelativePath(rel_path.to_string()));
            }
            return Ok(());
        }
        if dir == canonical_root {
            break;
        }
        probe = dir.parent();
    }
    Err(WorkspaceError::InvalidRelativePath(rel_path.to_string()))
}

fn resolve_under_root(root: &Path, rel_path: &str) -> Result<PathBuf, WorkspaceError> {
    let clean = validate_rel_path(rel_path)?;
    let canonical_root = fs::canonicalize(root)?;
    let target = canonical_root.join(&clean);
    verify_nearest_existing_ancestor(&canonical_root, &target, rel_path)?;
    if let Ok(meta) = fs::symlink_metadata(&target) {
        match fs::canonicalize(&target) {
            Ok(canon_target) => {
                if !canon_target.starts_with(&canonical_root) {
                    return Err(WorkspaceError::InvalidRelativePath(rel_path.to_string()));
                }
            }
            Err(_) if meta.file_type().is_symlink() => {
                return Err(WorkspaceError::InvalidRelativePath(rel_path.to_string()));
            }
            Err(_) => {}
        }
    }
    Ok(target)
}

fn resolve_for_delete(root: &Path, rel_path: &str) -> Result<PathBuf, WorkspaceError> {
    let clean = validate_rel_path(rel_path)?;
    let canonical_root = fs::canonicalize(root)?;
    let target = canonical_root.join(&clean);
    verify_nearest_existing_ancestor(&canonical_root, &target, rel_path)?;
    Ok(target)
}

pub struct WorkspaceManager {
    data_dir: PathBuf,
    key_registry: ProjectKeyRegistry,
    projects: Vec<ProjectEntry>,
    active_index: Option<usize>,
}

impl WorkspaceManager {
    pub fn new(data_dir: PathBuf) -> Self {
        selt_shared::durable_write::reap_write_temps(&data_dir.join("preferences.json"));
        selt_shared::durable_write::reap_write_temps(&data_dir.join("project-keys.json"));
        let key_registry = ProjectKeyRegistry::new(data_dir.join("project-keys.json"));
        Self {
            data_dir,
            key_registry,
            projects: Vec::new(),
            active_index: None,
        }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn projects(&self) -> &[ProjectEntry] {
        &self.projects
    }

    pub fn active_index(&self) -> Option<usize> {
        self.active_index
    }

    pub fn active_project(&self) -> Option<&ProjectEntry> {
        self.active_index.and_then(|idx| self.projects.get(idx))
    }

    pub fn active_project_mut(&mut self) -> Option<&mut ProjectEntry> {
        self.active_index.and_then(|idx| self.projects.get_mut(idx))
    }

    pub fn load_preferences(&self) -> AppPreferences {
        self.load_preferences_checked()
            .unwrap_or_else(|_| default_app_preferences())
    }

    pub fn load_preferences_checked(&self) -> Result<AppPreferences, String> {
        load_preferences_checked(&self.data_dir)
    }

    pub fn save_preferences(&self, prefs: &AppPreferences) -> io::Result<()> {
        let open = self
            .projects
            .iter()
            .map(|p| p.root.to_string_lossy().to_string())
            .collect();
        let active = self
            .active_project()
            .map(|p| p.root.to_string_lossy().to_string());
        save_preferences_to(&self.data_dir, prefs, open, active)
    }

    pub fn open_project(&mut self, dir: &Path) -> Result<usize, WorkspaceError> {
        let canonical =
            fs::canonicalize(dir).map_err(|_| WorkspaceError::NotADirectory(dir.to_path_buf()))?;
        if !canonical.is_dir() {
            return Err(WorkspaceError::NotADirectory(canonical));
        }

        if let Some(existing_idx) = self.projects.iter().position(|p| p.root == canonical) {
            self.active_index = Some(existing_idx);
            return Ok(existing_idx);
        }

        if self.projects.len() >= MAX_OPEN_PROJECTS {
            return Err(WorkspaceError::TooManyProjects(MAX_OPEN_PROJECTS));
        }

        let canonical_str = canonical.to_string_lossy().to_string();
        let storage_key = self.key_registry.key_for(&canonical_str)?;
        let name = canonical
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| canonical_str.clone());

        let mine_paths = self.load_mine_paths(&storage_key);
        let entry = ProjectEntry {
            id: storage_key.clone(),
            name,
            root: canonical,
            storage_key,
            mine_paths,
        };
        self.projects.push(entry);
        let idx = self.projects.len() - 1;
        self.active_index = Some(idx);
        Ok(idx)
    }

    pub fn set_active(&mut self, index: usize) -> bool {
        if index < self.projects.len() {
            self.active_index = Some(index);
            true
        } else {
            false
        }
    }

    pub fn clear_active(&mut self) {
        self.active_index = None;
    }

    pub fn reorder_project(&mut self, from: usize, to: usize) -> bool {
        if from >= self.projects.len() || to >= self.projects.len() || from == to {
            return false;
        }
        let item = self.projects.remove(from);
        self.projects.insert(to, item);
        self.active_index = self.active_index.map(|active| {
            if active == from {
                to
            } else if from < to && active > from && active <= to {
                active - 1
            } else if to < from && active >= to && active < from {
                active + 1
            } else {
                active
            }
        });
        true
    }

    pub fn seed_demo_project(&mut self, name: &str, root: PathBuf) {
        if !self.projects.is_empty() {
            return;
        }
        self.projects.push(ProjectEntry {
            id: "demo-project".to_string(),
            name: name.to_string(),
            root,
            storage_key: "--demo--".to_string(),
            mine_paths: BTreeSet::new(),
        });
        self.active_index = Some(0);
    }

    pub fn close_project(&mut self, index: usize) -> Option<ProjectEntry> {
        if index >= self.projects.len() {
            return None;
        }
        let removed = self.projects.remove(index);
        self.active_index = if self.projects.is_empty() {
            None
        } else {
            match self.active_index {
                Some(active) if active == index => Some(index.min(self.projects.len() - 1)),
                Some(active) if active > index => Some(active - 1),
                other => other,
            }
        };
        Some(removed)
    }

    fn mine_paths_file(&self, storage_key: &str) -> PathBuf {
        self.data_dir
            .join("projects")
            .join(storage_key)
            .join("mine-paths.json")
    }

    fn load_mine_paths(&self, storage_key: &str) -> BTreeSet<String> {
        let path = self.mine_paths_file(storage_key);
        fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
            .map(|items| items.into_iter().collect())
            .unwrap_or_default()
    }

    pub fn persist_active_mine_paths(&self) {
        let Some(project) = self.active_project() else {
            return;
        };
        let path = self.mine_paths_file(&project.storage_key);
        let items: Vec<&String> = project.mine_paths.iter().collect();
        if let Ok(bytes) = serde_json::to_vec_pretty(&items) {
            let _ = selt_shared::durable_write::durable_atomic_write(&path, &bytes);
        }
    }

    pub fn toggle_mine(&mut self, rel_path: &str) -> Result<bool, WorkspaceError> {
        validate_rel_path(rel_path)?;
        let marked = {
            let Some(project) = self.active_project_mut() else {
                return Ok(false);
            };
            if project.mine_paths.contains(rel_path) {
                project.mine_paths.remove(rel_path);
                false
            } else {
                project.mine_paths.insert(rel_path.to_string());
                true
            }
        };
        self.persist_active_mine_paths();
        Ok(marked)
    }

    pub fn read_text_file(root: &Path, rel_path: &str) -> Result<String, WorkspaceError> {
        let target = resolve_under_root(root, rel_path)?;
        Ok(fs::read_to_string(target)?)
    }

    pub fn git_branch(root: &Path) -> Option<String> {
        let val = selt_core::dispatch("git-branch", &serde_json::json!({ "root": root })).ok()?;
        val.get("branch")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from)
    }

    pub fn read_bytes(root: &Path, rel_path: &str) -> Result<Vec<u8>, WorkspaceError> {
        let target = resolve_under_root(root, rel_path)?;
        Ok(fs::read(target)?)
    }

    pub fn write_text_file(
        root: &Path,
        rel_path: &str,
        content: &str,
    ) -> Result<(), WorkspaceError> {
        let target = resolve_under_root(root, rel_path)?;
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        durable_atomic_write(&target, content.as_bytes()).map_err(|e| WorkspaceError::Io(e.source))
    }

    pub fn create_file(root: &Path, rel_path: &str) -> Result<(), WorkspaceError> {
        let target = resolve_under_root(root, rel_path)?;
        if target.exists() {
            return Err(WorkspaceError::Io(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "file already exists",
            )));
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(target)?;
        Ok(())
    }

    pub fn create_folder(root: &Path, rel_path: &str) -> Result<(), WorkspaceError> {
        let target = resolve_under_root(root, rel_path)?;
        fs::create_dir_all(target)?;
        Ok(())
    }

    pub fn rename_entry(root: &Path, from_rel: &str, to_rel: &str) -> Result<(), WorkspaceError> {
        let from = resolve_under_root(root, from_rel)?;
        let to = resolve_under_root(root, to_rel)?;
        let meta = fs::symlink_metadata(&from)?;
        if meta.is_dir() && (to == from || to.starts_with(&from)) {
            return Err(WorkspaceError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot move a folder into itself",
            )));
        }
        if to.exists() {
            return Err(WorkspaceError::Io(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "destination already exists",
            )));
        }
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(from, to)?;
        Ok(())
    }

    pub fn delete_entry(root: &Path, rel_path: &str) -> Result<(), WorkspaceError> {
        let target = resolve_for_delete(root, rel_path)?;
        let meta = fs::symlink_metadata(&target)?;
        if meta.is_dir() {
            fs::remove_dir_all(target)?;
        } else {
            fs::remove_file(target)?;
        }
        Ok(())
    }

    pub fn copy_entry(root: &Path, from_rel: &str, to_rel: &str) -> Result<(), WorkspaceError> {
        let from = resolve_under_root(root, from_rel)?;
        let to = resolve_under_root(root, to_rel)?;
        let meta = fs::symlink_metadata(&from)?;
        if meta.file_type().is_symlink() {
            return Err(WorkspaceError::InvalidRelativePath(from_rel.to_string()));
        }
        if to.exists() || fs::symlink_metadata(&to).is_ok() {
            return Err(WorkspaceError::Io(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "destination already exists",
            )));
        }
        if meta.is_dir() && (to == from || to.starts_with(&from)) {
            return Err(WorkspaceError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot copy a folder into itself",
            )));
        }
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        copy_recursive(&from, &to)?;
        Ok(())
    }

    pub fn next_available_copy_name(
        root: &Path,
        dest_dir_rel: &str,
        base_name: &str,
    ) -> Result<String, WorkspaceError> {
        let (stem, ext) = split_copy_stem_ext(base_name);
        for attempt in 0usize..10_000 {
            let name = match attempt {
                0 => base_name.to_string(),
                1 => format!("{stem} copy{ext}"),
                n => format!("{stem} copy {n}{ext}"),
            };
            let candidate = if dest_dir_rel.is_empty() {
                name
            } else {
                format!("{dest_dir_rel}/{name}")
            };
            let target = resolve_under_root(root, &candidate)?;
            if !target.exists() && fs::symlink_metadata(&target).is_err() {
                return Ok(candidate);
            }
        }
        Err(WorkspaceError::Io(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "too many duplicate copies",
        )))
    }
}

fn split_copy_stem_ext(name: &str) -> (&str, &str) {
    if let Some(dot) = name.rfind('.')
        && dot > 0
        && dot + 1 < name.len()
    {
        (&name[..dot], &name[dot..])
    } else {
        (name, "")
    }
}

fn copy_recursive(src: &Path, dst: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cannot copy symlink",
        ));
    }
    if meta.is_dir() {
        fs::create_dir_all(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let child_src = entry.path();
            let child_dst = dst.join(entry.file_name());
            copy_recursive(&child_src, &child_dst)?;
        }
        Ok(())
    } else {
        fs::copy(src, dst)?;
        Ok(())
    }
}

/// Scans a project directory respecting `.gitignore`, hiding `.git`, and
/// sorting directories before files alphabetically.
///
/// When `filter` is empty, only expands directories in `expanded_dirs`.
/// When `filter` is non-empty, returns matching files/dirs flattened by substring.
pub fn scan_tree(
    root: &Path,
    filter: &str,
    expanded_dirs: &HashSet<String>,
    mine_paths: &BTreeSet<String>,
    max_entries: usize,
) -> Vec<TreeNode> {
    if max_entries == 0 {
        return Vec::new();
    }
    let filter_lower = filter.trim().to_ascii_lowercase();

    if !filter_lower.is_empty() {
        let mut matched: Vec<TreeNode> = Vec::new();
        let walker = WalkBuilder::new(root)
            .hidden(false)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .filter_entry(|e| e.file_name() != ".git")
            .build();

        for dent in walker.flatten() {
            if dent.depth() == 0 {
                continue;
            }
            let Ok(rel) = dent.path().strip_prefix(root) else {
                continue;
            };
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if rel_str.is_empty() || !rel_str.to_ascii_lowercase().contains(&filter_lower) {
                continue;
            }
            let is_dir = dent.file_type().is_some_and(|ft| ft.is_dir());
            let name = dent.file_name().to_string_lossy().to_string();
            matched.push(TreeNode {
                is_mine: mine_paths.contains(&rel_str),
                rel_path: rel_str,
                name,
                is_dir,
                depth: 0,
            });
        }
        matched.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        matched.truncate(max_entries);
        return matched;
    }

    // Prune collapsed directories completely: only read immediate children of `root`
    // and directories that are actively expanded along an expanded ancestor chain.
    fn scan_expanded_dir(
        root: &Path,
        dir_abs: &Path,
        depth: usize,
        expanded_dirs: &HashSet<String>,
        mine_paths: &BTreeSet<String>,
        max_entries: usize,
        out: &mut Vec<TreeNode>,
    ) {
        if out.len() >= max_entries {
            return;
        }
        let walker = WalkBuilder::new(dir_abs)
            .max_depth(Some(1))
            .hidden(false)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .filter_entry(|e| e.depth() == 0 || e.file_name() != ".git")
            .build();

        // Precompute lowercase sort key once per entry to avoid O(N log N) allocations.
        let mut children: Vec<(String, String, String, bool, PathBuf)> = Vec::new();
        for dent in walker.flatten() {
            if dent.depth() == 0 {
                continue;
            }
            let Ok(rel) = dent.path().strip_prefix(root) else {
                continue;
            };
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if rel_str.is_empty() {
                continue;
            }
            let is_dir = dent.file_type().is_some_and(|ft| ft.is_dir());
            let name = dent.file_name().to_string_lossy().to_string();
            let sort_key = name.to_ascii_lowercase();
            children.push((rel_str, name, sort_key, is_dir, dent.into_path()));
        }

        children.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| a.2.cmp(&b.2)));

        for (rel_path, name, _, is_dir, child_abs) in children {
            if out.len() >= max_entries {
                return;
            }
            let is_mine = mine_paths.contains(&rel_path);
            let should_expand = is_dir && expanded_dirs.contains(&rel_path);
            out.push(TreeNode {
                rel_path,
                name,
                is_dir,
                depth,
                is_mine,
            });
            if should_expand {
                scan_expanded_dir(
                    root,
                    &child_abs,
                    depth + 1,
                    expanded_dirs,
                    mine_paths,
                    max_entries,
                    out,
                );
            }
        }
    }

    let mut out = Vec::new();
    scan_expanded_dir(
        root,
        root,
        0,
        expanded_dirs,
        mine_paths,
        max_entries,
        &mut out,
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn make_temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("selt-{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(&dir).unwrap()
    }

    #[test]
    fn open_project_enforces_cap_12_and_dedupes() {
        let data_dir = make_temp_dir("ws-data");
        let roots_base = make_temp_dir("ws-roots");
        let mut mgr = WorkspaceManager::new(data_dir.clone());

        let mut dirs = Vec::new();
        for i in 0..13 {
            let p = roots_base.join(format!("proj-{i}"));
            fs::create_dir_all(&p).unwrap();
            dirs.push(p);
        }

        for p in &dirs[..12] {
            mgr.open_project(p).unwrap();
        }
        assert_eq!(mgr.projects().len(), 12);
        // Opening existing project returns its index without exceeding cap.
        assert_eq!(mgr.open_project(&dirs[2]).unwrap(), 2);
        assert_eq!(mgr.active_index(), Some(2));
        // Opening 13th project fails.
        assert!(matches!(
            mgr.open_project(&dirs[12]),
            Err(WorkspaceError::TooManyProjects(12))
        ));

        mgr.close_project(2);
        assert_eq!(mgr.projects().len(), 11);
        mgr.open_project(&dirs[12]).unwrap();
        assert_eq!(mgr.projects().len(), 12);

        let _ = fs::remove_dir_all(&data_dir);
        let _ = fs::remove_dir_all(&roots_base);
    }

    #[test]
    fn scan_tree_respects_gitignore_expansion_and_filter() {
        let root = make_temp_dir("ws-tree");
        // Initialize `.git` marker so `ignore` honors `.gitignore`.
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".gitignore"), "ignored_dir/\n*.log\n").unwrap();
        fs::create_dir_all(root.join("ignored_dir")).unwrap();
        fs::write(root.join("ignored_dir/secret.txt"), "x").unwrap();
        fs::write(root.join("debug.log"), "x").unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(root.join("README.md"), "# Hi\n").unwrap();

        let mut expanded = HashSet::new();
        let mine = BTreeSet::from(["README.md".to_string()]);
        let collapsed = scan_tree(&root, "", &expanded, &mine, 500);
        let paths: Vec<_> = collapsed.iter().map(|n| n.rel_path.as_str()).collect();
        assert!(paths.contains(&"src"));
        assert!(paths.contains(&"README.md"));
        assert!(!paths.contains(&"src/main.rs"));
        assert!(!paths.contains(&"ignored_dir"));
        assert!(!paths.contains(&"debug.log"));
        assert!(
            collapsed
                .iter()
                .find(|n| n.rel_path == "README.md")
                .unwrap()
                .is_mine
        );

        expanded.insert("src".to_string());
        let with_src = scan_tree(&root, "", &expanded, &mine, 500);
        assert!(
            with_src
                .iter()
                .any(|n| n.rel_path == "src/main.rs" && n.depth == 1)
        );

        let filtered = scan_tree(&root, "main", &HashSet::new(), &mine, 500);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].rel_path, "src/main.rs");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn file_crud_and_path_traversal_guards() {
        let root = make_temp_dir("ws-crud");
        assert!(WorkspaceManager::create_file(&root, "../escape.txt").is_err());
        assert!(WorkspaceManager::create_file(&root, "/etc/passwd").is_err());
        assert!(WorkspaceManager::create_file(&root, ".git/config").is_err());

        WorkspaceManager::create_folder(&root, "src").unwrap();
        WorkspaceManager::create_file(&root, "src/lib.rs").unwrap();
        WorkspaceManager::write_text_file(&root, "src/lib.rs", "pub fn ok() {}\n").unwrap();
        assert_eq!(
            WorkspaceManager::read_text_file(&root, "src/lib.rs").unwrap(),
            "pub fn ok() {}\n"
        );
        WorkspaceManager::rename_entry(&root, "src/lib.rs", "src/mod.rs").unwrap();
        assert!(!root.join("src/lib.rs").exists());
        assert!(root.join("src/mod.rs").exists());
        WorkspaceManager::delete_entry(&root, "src").unwrap();
        assert!(!root.join("src").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_through_nested_missing_dirs_and_dangling_links_is_rejected() {
        use std::os::unix::fs::symlink;

        let root = make_temp_dir("ws-sym-root");
        let outside = make_temp_dir("ws-sym-outside");

        symlink(&outside, root.join("escape")).unwrap();
        symlink(outside.join("ghost.txt"), root.join("dangling")).unwrap();

        assert!(matches!(
            WorkspaceManager::create_file(&root, "escape/nested/sub/evil.txt"),
            Err(WorkspaceError::InvalidRelativePath(_))
        ));
        assert!(matches!(
            WorkspaceManager::create_folder(&root, "escape/nested/sub"),
            Err(WorkspaceError::InvalidRelativePath(_))
        ));
        assert!(matches!(
            WorkspaceManager::write_text_file(&root, "escape/nested/sub/evil.txt", "pwn"),
            Err(WorkspaceError::InvalidRelativePath(_))
        ));
        assert!(matches!(
            WorkspaceManager::read_text_file(&root, "escape/nested/sub/evil.txt"),
            Err(WorkspaceError::InvalidRelativePath(_))
        ));
        assert!(matches!(
            WorkspaceManager::write_text_file(&root, "dangling", "pwn"),
            Err(WorkspaceError::InvalidRelativePath(_))
        ));
        assert!(!outside.join("nested").exists());
        assert!(!outside.join("ghost.txt").exists());

        // Deleting the symlink itself unlinks only the link inside the workspace.
        WorkspaceManager::delete_entry(&root, "escape").unwrap();
        assert!(!root.join("escape").exists());
        assert!(outside.is_dir());

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn workspace_manager_reaps_preferences_json_crash_temps() {
        let data_dir = make_temp_dir("ws-reap-prefs");
        let stale_tmp = data_dir.join(format!("preferences.json.9999999.{}.tmp", Uuid::new_v4()));
        fs::write(&stale_tmp, b"partial").unwrap();
        assert!(stale_tmp.exists());

        let _mgr = WorkspaceManager::new(data_dir.clone());
        assert!(
            !stale_tmp.exists(),
            "WorkspaceManager::new must reap preferences.json crash temp files"
        );
        let _ = fs::remove_dir_all(&data_dir);
    }
}
