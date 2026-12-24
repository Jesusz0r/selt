//! Unified Omnibar, Quick Open, Command Palette, and Content Search state.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rune::TextEdit;
use selt_runtime::search::{
    ContentMatch, QuickOpenMatch, content_search, list_project_files, score_project_files,
};
use selt_runtime::session_search::{SessionHit, search_sessions};
use selt_shared::commands::{COMMAND_DEFINITIONS, CommandCategory, CommandDefinition};
use selt_shared::github_ref::{GithubOmnibarRef, detect_github_omnibar_ref};

use crate::bg_ops::{AsyncSearchHub, BgSearchResult};
pub(crate) use crate::palette_view::{PaletteHooks, palette_overlay};

pub(crate) const MAX_PALETTE_RESULTS: usize = 40;
const MAX_INDEXED_FILES: usize = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteMode {
    All,
    Commands,
    QuickOpen,
    ContentSearch,
    Sessions,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteNav {
    Next,
    Prev,
    First,
    Last,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteItem {
    Github(GithubOmnibarRef),
    File(QuickOpenMatch),
    Command(&'static CommandDefinition),
    Project {
        index: usize,
        name: String,
        root: String,
    },
    Content(ContentMatch),
    Session(SessionHit),
}

impl PaletteItem {
    pub fn row_key(&self, idx: usize) -> String {
        match self {
            Self::Github(_) => "palette-github-0".to_string(),
            Self::File(_) => format!("palette-file-{idx}"),
            Self::Command(def) => format!("palette-cmd-{}", def.command),
            Self::Project { index, .. } => format!("palette-project-{index}"),
            Self::Content(_) => format!("palette-grep-{idx}"),
            Self::Session(_) => format!("palette-session-{idx}"),
        }
    }

    fn same_target(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Github(a), Self::Github(b)) => a.raw_ref == b.raw_ref,
            (Self::File(a), Self::File(b)) => a.rel_path == b.rel_path,
            (Self::Command(a), Self::Command(b)) => a.command == b.command,
            (Self::Project { index: a, .. }, Self::Project { index: b, .. }) => a == b,
            (Self::Content(a), Self::Content(b)) => {
                a.rel_path == b.rel_path && a.line == b.line && a.col == b.col
            }
            (Self::Session(a), Self::Session(b)) => a.session_id == b.session_id,
            _ => false,
        }
    }
}

struct PaletteItemsCache {
    mode: PaletteMode,
    source_version: u64,
    query: String,
    items: Vec<PaletteItem>,
}

pub struct PaletteState {
    pub open: bool,
    pub mode: PaletteMode,
    pub query: TextEdit,
    pub selected: usize,
    pub projects: Vec<(String, String)>,
    pub cached_files: Vec<String>,
    pub cached_files_root: Option<PathBuf>,
    pub file_matches: Vec<QuickOpenMatch>,
    pub external_file_match: Option<QuickOpenMatch>,
    pub content_matches: Vec<ContentMatch>,
    pub sessions_root: Option<PathBuf>,
    pub session_matches: Vec<SessionHit>,
    pub file_truncated: bool,
    pub content_truncated: bool,
    pub search_error: Option<String>,
    pub(crate) bg_search: AsyncSearchHub,
    source_version: u64,
    items_cache: RefCell<Option<PaletteItemsCache>>,
}

impl Default for PaletteState {
    fn default() -> Self {
        Self {
            open: false,
            mode: PaletteMode::All,
            query: TextEdit::new(""),
            selected: 0,
            projects: Vec::new(),
            cached_files: Vec::new(),
            cached_files_root: None,
            file_matches: Vec::new(),
            external_file_match: None,
            content_matches: Vec::new(),
            sessions_root: None,
            session_matches: Vec::new(),
            file_truncated: false,
            content_truncated: false,
            search_error: None,
            bg_search: AsyncSearchHub::default(),
            source_version: 0,
            items_cache: RefCell::new(None),
        }
    }
}

pub(crate) fn category_label(cat: CommandCategory) -> &'static str {
    match cat {
        CommandCategory::File => "File",
        CommandCategory::Edit => "Edit",
        CommandCategory::Terminal => "Terminal",
        CommandCategory::View => "View",
        CommandCategory::Settings => "Settings",
    }
}

fn matches_all_terms(haystack: &str, terms: &[String]) -> bool {
    if terms.is_empty() {
        return true;
    }
    let lower = haystack.to_ascii_lowercase();
    terms.iter().all(|t| lower.contains(t.as_str()))
}

impl PaletteState {
    fn bump_source_version(&mut self) {
        self.source_version = self.source_version.wrapping_add(1);
    }

    pub fn set_sessions_root(&mut self, root: Option<PathBuf>) {
        self.sessions_root = root;
    }

    pub fn open_with(
        &mut self,
        mode: PaletteMode,
        project_root: Option<&Path>,
        projects: Vec<(String, String)>,
    ) {
        self.open_with_waker(mode, project_root, projects, None);
    }

    pub fn open_with_waker(
        &mut self,
        mode: PaletteMode,
        project_root: Option<&Path>,
        projects: Vec<(String, String)>,
        waker: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        self.open = true;
        self.mode = mode;
        self.query = TextEdit::new("");
        self.selected = 0;
        self.projects = projects;
        self.search_error = None;
        self.external_file_match = None;
        self.bg_search.cancel();
        let root_changed = self.cached_files_root.as_deref() != project_root;
        if root_changed {
            self.cached_files.clear();
            self.cached_files_root = project_root.map(Path::to_path_buf);
        }
        if let Some(wake) = waker {
            match mode {
                PaletteMode::All | PaletteMode::QuickOpen => {
                    if let Some(root) = project_root {
                        self.bg_search.dispatch_project_files(
                            root.to_path_buf(),
                            MAX_INDEXED_FILES,
                            wake,
                        );
                    }
                    // Score whatever is already cached (empty on fresh root) immediately,
                    // then update seamlessly when the background file listing finishes.
                    self.score_cached_files("");
                    self.bump_source_version();
                    return;
                }
                PaletteMode::Sessions => {
                    if let Some(sroot) = self.sessions_root.clone() {
                        self.bg_search
                            .dispatch_session_search(sroot, String::new(), wake);
                    } else {
                        self.session_matches.clear();
                    }
                    self.bump_source_version();
                    return;
                }
                PaletteMode::ContentSearch => {
                    self.content_matches.clear();
                    self.content_truncated = false;
                    self.bump_source_version();
                    return;
                }
                PaletteMode::Commands => {
                    self.bump_source_version();
                    return;
                }
            }
        }
        self.cached_files = project_root
            .map(|root| list_project_files(root, MAX_INDEXED_FILES))
            .unwrap_or_default();
        self.refresh_results(project_root);
    }

    fn score_cached_files(&mut self, query: &str) {
        self.file_truncated = false;
        if detect_github_omnibar_ref(query).is_some_and(|g| g.is_url) {
            self.file_matches.clear();
            return;
        }
        let mut hits = score_project_files(&self.cached_files, query, MAX_PALETTE_RESULTS + 1);
        if hits.len() > MAX_PALETTE_RESULTS {
            hits.truncate(MAX_PALETTE_RESULTS);
            self.file_truncated = true;
        }
        self.file_matches = hits;
    }

    pub fn switch_mode(
        &mut self,
        mode: PaletteMode,
        project_root: Option<&Path>,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        if self.mode == mode {
            return;
        }
        self.bg_search.cancel();
        self.mode = mode;
        self.selected = 0;
        self.bump_source_version();
        self.refresh_results_with_waker(project_root, wake);
    }

    pub fn close(&mut self) {
        self.open = false;
        self.query.focused = false;
        self.external_file_match = None;
        self.bg_search.cancel();
    }

    pub fn refresh_results_with_waker(
        &mut self,
        project_root: Option<&Path>,
        waker: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        if let Some(wake) = waker {
            let prev_selected = self.selected_item();
            let query = self.query.text.clone();
            match self.mode {
                PaletteMode::All | PaletteMode::QuickOpen => {
                    if detect_github_omnibar_ref(&query).is_some_and(|g| g.is_url) {
                        self.file_matches.clear();
                        self.external_file_match = None;
                    } else {
                        if self.cached_files.is_empty()
                            && let Some(root) = project_root
                        {
                            if !self.bg_search.searching {
                                self.bg_search.dispatch_project_files(
                                    root.to_path_buf(),
                                    MAX_INDEXED_FILES,
                                    wake,
                                );
                            }
                        } else {
                            self.score_cached_files(&query);
                        }
                        self.external_file_match =
                            self.detect_external_file_match(&query, project_root);
                    }
                }
                PaletteMode::ContentSearch => {
                    self.external_file_match = None;
                    self.search_error = None;
                    self.content_truncated = false;
                    if query.trim().is_empty() {
                        self.bg_search.cancel();
                        self.content_matches.clear();
                    } else if let Some(root) = project_root {
                        self.bg_search.dispatch_content_search(
                            root.to_path_buf(),
                            query,
                            MAX_PALETTE_RESULTS + 1,
                            wake,
                        );
                    } else {
                        self.content_matches.clear();
                    }
                }
                PaletteMode::Sessions => {
                    self.external_file_match = None;
                    if let Some(sroot) = self.sessions_root.clone() {
                        self.bg_search.dispatch_session_search(sroot, query, wake);
                    } else {
                        self.session_matches.clear();
                    }
                }
                PaletteMode::Commands => {
                    self.external_file_match = None;
                }
            }
            self.bump_source_version();
            self.reconcile_selection(prev_selected);
            return;
        }
        self.refresh_results(project_root);
    }

    fn reconcile_selection(&mut self, prev_selected: Option<PaletteItem>) {
        self.selected = self.with_items(|items| {
            prev_selected
                .as_ref()
                .and_then(|prev| items.iter().position(|cur| cur.same_target(prev)))
                .unwrap_or(0)
        });
    }

    pub fn poll_bg_search(&mut self) -> bool {
        let msgs = self.bg_search.poll();
        if msgs.is_empty() {
            return false;
        }
        for msg in msgs {
            match msg {
                BgSearchResult::ProjectFiles { root, files, .. } => {
                    self.cached_files_root = Some(root);
                    self.cached_files = files;
                    let query = self.query.text.clone();
                    self.score_cached_files(&query);
                    if matches!(self.mode, PaletteMode::All | PaletteMode::QuickOpen)
                        && !detect_github_omnibar_ref(&query).is_some_and(|g| g.is_url)
                    {
                        self.external_file_match = self.detect_external_file_match(&query, None);
                    }
                }
                BgSearchResult::Content { result, .. } => match result {
                    Ok(mut hits) => {
                        self.search_error = None;
                        self.content_truncated = hits.len() > MAX_PALETTE_RESULTS;
                        hits.truncate(MAX_PALETTE_RESULTS);
                        self.content_matches = hits;
                    }
                    Err(err) => {
                        self.content_matches.clear();
                        self.content_truncated = false;
                        self.search_error = Some(err);
                    }
                },
                BgSearchResult::Sessions { hits, .. } => {
                    self.session_matches = hits;
                }
                BgSearchResult::Retention(_) => {}
            }
        }
        self.bump_source_version();
        let len = self.with_items(|items| items.len());
        if self.selected >= len {
            self.selected = len.saturating_sub(1);
        }
        true
    }

    pub fn refresh_results(&mut self, project_root: Option<&Path>) {
        let prev_selected = self.selected_item();
        self.search_error = None;
        self.file_truncated = false;
        self.content_truncated = false;
        let query = self.query.text.clone();
        match self.mode {
            PaletteMode::Commands => {
                self.external_file_match = None;
            }
            PaletteMode::All | PaletteMode::QuickOpen => {
                if detect_github_omnibar_ref(&query).is_some_and(|g| g.is_url) {
                    self.file_matches.clear();
                    self.external_file_match = None;
                } else {
                    if self.cached_files.is_empty()
                        && let Some(root) = project_root
                    {
                        self.cached_files = list_project_files(root, MAX_INDEXED_FILES);
                        self.cached_files_root = Some(root.to_path_buf());
                    }
                    self.score_cached_files(&query);
                    self.external_file_match =
                        self.detect_external_file_match(&query, project_root);
                }
            }
            PaletteMode::ContentSearch => {
                self.external_file_match = None;
                if query.trim().is_empty() {
                    self.content_matches.clear();
                } else if let Some(root) = project_root {
                    match content_search(root, &query, true, MAX_PALETTE_RESULTS + 1) {
                        Ok(mut hits) => {
                            if hits.len() > MAX_PALETTE_RESULTS {
                                hits.truncate(MAX_PALETTE_RESULTS);
                                self.content_truncated = true;
                            }
                            self.content_matches = hits;
                        }
                        Err(err) => {
                            self.content_matches.clear();
                            self.search_error = Some(err);
                        }
                    }
                } else {
                    self.content_matches.clear();
                }
            }
            PaletteMode::Sessions => {
                self.external_file_match = None;
                self.session_matches = self
                    .sessions_root
                    .as_deref()
                    .map(|root| search_sessions(root, &query))
                    .unwrap_or_default();
            }
        }
        self.bump_source_version();
        self.reconcile_selection(prev_selected);
    }

    fn matching_commands(&self, terms: &[String]) -> Vec<&'static CommandDefinition> {
        COMMAND_DEFINITIONS
            .iter()
            .filter(|def| {
                let hay = format!(
                    "{} {} {} {}",
                    def.label,
                    def.command,
                    category_label(def.category),
                    def.description
                );
                matches_all_terms(&hay, terms)
            })
            .collect()
    }

    fn detect_external_file_match(
        &self,
        raw: &str,
        project_root: Option<&Path>,
    ) -> Option<QuickOpenMatch> {
        let q = raw.trim();
        if q.is_empty() || (!q.starts_with("~/") && !Path::new(q).is_absolute()) {
            return None;
        }
        let candidate = selt_shared::expand_tilde_path(q);
        if !candidate.is_absolute() || !std::fs::metadata(&candidate).is_ok_and(|m| m.is_file()) {
            return None;
        }
        let canon = std::fs::canonicalize(&candidate).unwrap_or(candidate);
        let effective_root = project_root.or(self.cached_files_root.as_deref());
        if let Some(root) = effective_root {
            let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
            if let Ok(rel) = canon
                .strip_prefix(&canon_root)
                .or_else(|_| canon.strip_prefix(root))
            {
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                if self.file_matches.iter().any(|m| m.rel_path == rel_str) {
                    return None;
                }
                return Some(QuickOpenMatch {
                    rel_path: rel_str,
                    score: i32::MAX,
                });
            }
        }
        Some(QuickOpenMatch {
            rel_path: canon.to_string_lossy().replace('\\', "/"),
            score: i32::MAX,
        })
    }

    fn matching_projects(&self, terms: &[String]) -> Vec<(usize, String, String)> {
        self.projects
            .iter()
            .enumerate()
            .filter(|(_, (name, root))| {
                let hay = format!("{name}\n{root}");
                matches_all_terms(&hay, terms)
            })
            .map(|(index, (name, root))| (index, name.clone(), root.clone()))
            .collect()
    }

    fn compute_items(&self) -> Vec<PaletteItem> {
        let q = self.query.text.trim();
        let terms: Vec<String> = q
            .to_ascii_lowercase()
            .split_whitespace()
            .map(str::to_string)
            .collect();
        let gh = detect_github_omnibar_ref(q).map(PaletteItem::Github);
        let ext_file = self.external_file_match.clone().map(PaletteItem::File);

        match self.mode {
            PaletteMode::All => {
                let cmds = self.matching_commands(&terms);
                let projs = self.matching_projects(&terms);
                let mut out = Vec::new();
                if !q.is_empty() {
                    if let Some(g) = gh {
                        out.push(g);
                    }
                    if let Some(ext) = ext_file {
                        out.push(ext);
                    }
                    out.extend(
                        self.file_matches
                            .iter()
                            .take(6)
                            .cloned()
                            .map(PaletteItem::File),
                    );
                    out.extend(cmds.into_iter().take(10).map(PaletteItem::Command));
                    out.extend(
                        projs
                            .into_iter()
                            .take(10)
                            .map(|(index, name, root)| PaletteItem::Project { index, name, root }),
                    );
                    out.extend(
                        self.file_matches
                            .iter()
                            .skip(6)
                            .take(14)
                            .cloned()
                            .map(PaletteItem::File),
                    );
                } else {
                    out.extend(
                        self.file_matches
                            .iter()
                            .take(8)
                            .cloned()
                            .map(PaletteItem::File),
                    );
                    out.extend(
                        cmds.into_iter()
                            .take(MAX_PALETTE_RESULTS)
                            .map(PaletteItem::Command),
                    );
                    out.extend(
                        projs
                            .into_iter()
                            .map(|(index, name, root)| PaletteItem::Project { index, name, root }),
                    );
                }
                out
            }
            PaletteMode::QuickOpen => {
                let mut out = Vec::new();
                if let Some(g) = gh {
                    out.push(g);
                }
                if let Some(ext) = ext_file {
                    out.push(ext);
                }
                if !detect_github_omnibar_ref(q).is_some_and(|g| g.is_url) {
                    out.extend(self.file_matches.iter().cloned().map(PaletteItem::File));
                }
                out
            }
            PaletteMode::Commands => {
                let cmds = self.matching_commands(&terms);
                let projs = self.matching_projects(&terms);
                let mut out = Vec::new();
                if !q.is_empty() {
                    if let Some(g) = gh {
                        out.push(g);
                    }
                    out.extend(
                        projs
                            .into_iter()
                            .map(|(index, name, root)| PaletteItem::Project { index, name, root }),
                    );
                    out.extend(
                        cmds.into_iter()
                            .take(MAX_PALETTE_RESULTS)
                            .map(PaletteItem::Command),
                    );
                } else {
                    out.extend(
                        cmds.into_iter()
                            .take(MAX_PALETTE_RESULTS)
                            .map(PaletteItem::Command),
                    );
                    out.extend(
                        projs
                            .into_iter()
                            .map(|(index, name, root)| PaletteItem::Project { index, name, root }),
                    );
                }
                out
            }
            PaletteMode::ContentSearch => self
                .content_matches
                .iter()
                .cloned()
                .map(PaletteItem::Content)
                .collect(),
            PaletteMode::Sessions => self
                .session_matches
                .iter()
                .cloned()
                .map(PaletteItem::Session)
                .collect(),
        }
    }

    /// Borrow the cached palette items slice (recomputed only when `(mode, source_version, query)` changes).
    pub fn with_items<R>(&self, f: impl FnOnce(&[PaletteItem]) -> R) -> R {
        let mut cache = self.items_cache.borrow_mut();
        let hit = cache.as_ref().is_some_and(|c| {
            c.mode == self.mode
                && c.source_version == self.source_version
                && c.query == self.query.text
        });
        if !hit {
            let items = self.compute_items();
            *cache = Some(PaletteItemsCache {
                mode: self.mode,
                source_version: self.source_version,
                query: self.query.text.clone(),
                items,
            });
        }
        let items = &cache.as_ref().expect("palette cache populated").items;
        f(items)
    }

    #[cfg(test)]
    pub fn items(&self) -> Vec<PaletteItem> {
        self.with_items(|items| items.to_vec())
    }

    pub fn navigate(&mut self, nav: PaletteNav) {
        let len = self.with_items(|items| items.len());
        if len == 0 {
            self.selected = 0;
            return;
        }
        let cur = self.selected.min(len - 1);
        self.selected = match nav {
            PaletteNav::Next => (cur + 1) % len,
            PaletteNav::Prev => (cur + len - 1) % len,
            PaletteNav::First => 0,
            PaletteNav::Last => len - 1,
        };
    }

    pub fn selected_item(&self) -> Option<PaletteItem> {
        self.with_items(|items| {
            if items.is_empty() {
                return None;
            }
            items.get(self.selected.min(items.len() - 1)).cloned()
        })
    }

    pub fn selected_row_key(&self) -> Option<String> {
        self.with_items(|items| {
            if items.is_empty() {
                return None;
            }
            let idx = self.selected.min(items.len() - 1);
            Some(items[idx].row_key(idx))
        })
    }
}
