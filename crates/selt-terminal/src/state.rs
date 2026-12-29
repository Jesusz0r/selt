//! Multi-terminal tab manager owning PTY sessions, `TerminalEmulator` grids,
//! sidecar tailing, and structured agent activity reduction.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rune::TextEdit;
use selt_runtime::activity::ActivityReducer;
use selt_runtime::roster::{RosterTerminalType, TerminalRosterEntry};
use selt_runtime::sidecar::{SidecarEvent, SidecarEventKind, SidecarTailer};
use selt_runtime::terminal::{
    PtyEvent, PtySession, PtySpawnSpec, default_shell, interactive_shell_args,
};
use selt_shared::preferences::ThemeId;
use selt_shared::project_keys::GENERAL_WORKSPACE_KEY;
use selt_shared::session_meta::normalize_session_name;

use crate::emulator::{EmulatorEvent, TerminalEmulator};
use crate::find::TerminalFindState;

pub const DEFAULT_CELL_WIDTH: f32 = 7.8;
pub const DEFAULT_LINE_HEIGHT: f32 = 18.0;
const RESIZE_DEBOUNCE_MS: u128 = 50;
const MAX_POLL_BYTES_GLOBAL: usize = 256 * 1024;
const MAX_POLL_BYTES_BACKGROUND_TAB: usize = 64 * 1024;
const MAX_POLL_EVENTS_PER_TAB: usize = 16;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct CursorPrefixCacheKey {
    pub font_size: u8,
    pub font_family: String,
    pub font_epoch: u64,
    pub line_hash: u64,
    pub byte_offset: usize,
}

#[derive(Default)]
pub(crate) struct CursorPrefixCache {
    entries: Vec<(CursorPrefixCacheKey, f32)>,
}

impl CursorPrefixCache {
    pub fn get(
        &self,
        font_size: u8,
        font_family: &str,
        font_epoch: u64,
        line_hash: u64,
        byte_offset: usize,
    ) -> Option<f32> {
        self.entries.iter().find_map(|(k, v)| {
            (k.font_size == font_size
                && k.font_epoch == font_epoch
                && k.line_hash == line_hash
                && k.byte_offset == byte_offset
                && k.font_family == font_family)
                .then_some(*v)
        })
    }

    pub fn insert(&mut self, key: CursorPrefixCacheKey, width: f32) {
        if let Some(slot) = self.entries.iter_mut().find(|(k, _)| *k == key) {
            slot.1 = width;
            return;
        }
        if self.entries.len() >= 8 {
            self.entries.remove(0);
        }
        self.entries.push((key, width));
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

fn schedule_delayed_wake(
    armed: &Arc<AtomicBool>,
    waker: &Option<Arc<dyn Fn() + Send + Sync>>,
    delay: Duration,
) {
    let Some(wake) = waker.clone() else {
        return;
    };
    if armed
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let armed_thread = Arc::clone(armed);
    if std::thread::Builder::new()
        .name("selt-term-wake".into())
        .spawn(move || {
            std::thread::sleep(delay);
            armed_thread.store(false, Ordering::Release);
            wake();
        })
        .is_err()
    {
        armed.store(false, Ordering::Release);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TerminalLayout {
    #[default]
    Left,
    Right,
    Top,
    Bottom,
}

impl TerminalLayout {
    pub fn label(self) -> &'static str {
        match self {
            Self::Left => "Left",
            Self::Right => "Right",
            Self::Top => "Top",
            Self::Bottom => "Bottom",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalTabKind {
    Agent {
        session_id: Option<String>,
        session_file: Option<PathBuf>,
    },
    ExternalCli {
        id: String,
        label: String,
        program: String,
        session_id: Option<String>,
    },
    Shell {
        program: String,
    },
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ActiveSelectionDrag {
    pub start_x: f32,
    pub start_y: f32,
    pub x: f32,
    pub y: f32,
    pub edge_delta: i32,
    pub did_scroll: bool,
    pub started_in_composer: bool,
    pub had_selection_at_down: bool,
}

#[derive(Clone, Debug)]
pub struct TerminalTabRenameState {
    pub target_tab_id: Option<String>,
    pub edit: TextEdit,
}

impl Default for TerminalTabRenameState {
    fn default() -> Self {
        Self {
            target_tab_id: None,
            edit: TextEdit::new(""),
        }
    }
}

impl TerminalTabRenameState {
    pub fn is_open(&self) -> bool {
        self.target_tab_id.is_some()
    }

    pub fn cancel(&mut self) {
        self.target_tab_id = None;
        self.edit = TextEdit::new("");
    }
}

pub const MAX_SETTLE_WAITERS_PER_TAB: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalHandoffParent {
    pub terminal_id: String,
    pub session_id: Option<String>,
    pub notify_on_settle: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExternalSubagentMeta {
    pub agent_type: Option<String>,
    pub description: Option<String>,
    pub transcript_path: Option<PathBuf>,
}

pub struct TerminalTab {
    pub id: String,
    pub title: String,
    pub custom_title: bool,
    pub cwd: PathBuf,
    pub generation: u64,
    pub project_key: String,
    pub kind: TerminalTabKind,
    pub emulator: TerminalEmulator,
    pub pty: Option<PtySession>,
    pub exited_code: Option<i32>,
    pub cols: u16,
    pub rows: u16,
    pub agent_selection_active: bool,
    pub handoff_parent: Option<TerminalHandoffParent>,
    pub settle_waiters: Vec<TerminalHandoffParent>,
    pub hooks_installed: bool,
    pub hooks_seen: bool,
    pub suppress_initial_idle: bool,
    pub session_ending: bool,
    pub last_user_input_at: Option<Instant>,
    pub user_input_dirty: bool,
    pub last_injected_at: Option<Instant>,
    pub transcript_path: Option<PathBuf>,
    pub active_subagent_ids: HashSet<String>,
    pub active_subagent_meta: HashMap<String, ExternalSubagentMeta>,
}

impl TerminalTab {
    pub fn add_settle_waiter(&mut self, waiter: TerminalHandoffParent) -> bool {
        if !waiter.notify_on_settle {
            return false;
        }
        if self
            .handoff_parent
            .as_ref()
            .is_some_and(|p| p.terminal_id == waiter.terminal_id && p.notify_on_settle)
        {
            return true;
        }
        if let Some(existing) = self
            .settle_waiters
            .iter_mut()
            .find(|w| w.terminal_id == waiter.terminal_id)
        {
            existing.notify_on_settle = true;
            if existing.session_id.is_none() {
                existing.session_id = waiter.session_id;
            }
            return true;
        }
        if self.settle_waiters.len() >= MAX_SETTLE_WAITERS_PER_TAB {
            return false;
        }
        self.settle_waiters.push(waiter);
        true
    }

    pub fn rearm_or_add_settle_waiter(&mut self, waiter: TerminalHandoffParent) -> (bool, bool) {
        if !waiter.notify_on_settle {
            return (false, false);
        }
        if let Some(hp) = self.handoff_parent.as_mut()
            && hp.terminal_id == waiter.terminal_id
        {
            hp.notify_on_settle = true;
            if hp.session_id.is_none() {
                hp.session_id = waiter.session_id;
            }
            return (true, true);
        }
        let added = self.add_settle_waiter(waiter);
        (added, false)
    }
}

pub struct TerminalManager {
    pub tabs: Vec<TerminalTab>,
    pub active: Option<usize>,
    pub active_project_key: String,
    pub layout: TerminalLayout,
    pub font_size: u8,
    pub font_family: String,
    theme_id: ThemeId,
    pub(crate) cached_cell_width: RefCell<Option<(u8, String, u64, f32)>>,
    pub(crate) cached_cursor_prefix: RefCell<CursorPrefixCache>,
    pub find: TerminalFindState,
    pub tab_rename: TerminalTabRenameState,
    pub ime_preedit: Option<String>,
    pub(crate) ime_pending_commit: bool,
    pub sidecar: SidecarTailer,
    pub activity: ActivityReducer,
    last_active_by_project: HashMap<String, String>,
    restored_projects: HashSet<String>,
    pending_edited_paths: Vec<(String, PathBuf)>,
    pending_sidecar_events: Vec<SidecarEvent>,
    pending_bell_terminals: Vec<String>,
    pending_clipboard_copy: Option<String>,
    pub(crate) active_drag: Option<ActiveSelectionDrag>,
    pub(crate) last_autoscroll_at: Option<Instant>,
    pub(crate) last_viewport_px: Option<(f32, f32)>,
    pending_resize_px: Option<(f32, f32)>,
    last_pty_resize_at: Option<Instant>,
    resize_wake_armed: Arc<AtomicBool>,
    sync_wake_armed: Arc<AtomicBool>,
    pub(crate) wheel_accum_px: f32,
    pub(crate) wheel_last_at: Option<Instant>,
    next_seq: u64,
    generation_base: u64,
    events_dir: Option<PathBuf>,
    waker: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Default for TerminalManager {
    fn default() -> Self {
        Self::new(None)
    }
}

impl TerminalManager {
    pub fn new(events_dir: Option<PathBuf>) -> Self {
        Self {
            tabs: Vec::new(),
            active: None,
            active_project_key: GENERAL_WORKSPACE_KEY.to_string(),
            layout: TerminalLayout::Left,
            font_size: 13,
            font_family: String::new(),
            theme_id: ThemeId::Dark,
            cached_cell_width: RefCell::new(None),
            cached_cursor_prefix: RefCell::new(CursorPrefixCache::default()),
            find: TerminalFindState::default(),
            tab_rename: TerminalTabRenameState::default(),
            ime_preedit: None,
            ime_pending_commit: false,
            sidecar: SidecarTailer::new(events_dir.clone()),
            activity: ActivityReducer::new(),
            last_active_by_project: HashMap::new(),
            restored_projects: HashSet::new(),
            pending_edited_paths: Vec::new(),
            pending_sidecar_events: Vec::new(),
            pending_bell_terminals: Vec::new(),
            pending_clipboard_copy: None,
            active_drag: None,
            last_autoscroll_at: None,
            last_viewport_px: None,
            pending_resize_px: None,
            last_pty_resize_at: None,
            resize_wake_armed: Arc::new(AtomicBool::new(false)),
            sync_wake_armed: Arc::new(AtomicBool::new(false)),
            wheel_accum_px: 0.0,
            wheel_last_at: None,
            next_seq: 1,
            generation_base: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| (d.as_secs() & 0xFFFF_FFFF) << 16)
                .unwrap_or(0),
            events_dir,
            waker: None,
        }
    }

    pub fn set_waker(&mut self, waker: Arc<dyn Fn() + Send + Sync>) {
        self.waker = Some(waker);
    }

    pub fn set_theme_id(&mut self, theme_id: ThemeId) {
        self.theme_id = theme_id;
        for tab in &self.tabs {
            let is_core_agent = matches!(tab.kind, TerminalTabKind::Agent { .. });
            tab.emulator.set_theme_context(theme_id, is_core_agent);
        }
    }

    pub fn events_dir(&self) -> Option<&PathBuf> {
        self.events_dir.as_ref()
    }

    pub fn active_tab(&self) -> Option<&TerminalTab> {
        self.active.and_then(|idx| self.tabs.get(idx))
    }

    pub fn active_tab_mut(&mut self) -> Option<&mut TerminalTab> {
        self.active.and_then(|idx| self.tabs.get_mut(idx))
    }

    pub fn next_tab_meta(&self) -> (String, u64) {
        (
            format!("term-{}", self.next_seq),
            self.generation_base + self.next_seq,
        )
    }

    fn alloc_tab_meta(&mut self) -> (String, u64) {
        let seq = self.next_seq;
        self.next_seq += 1;
        (format!("term-{seq}"), self.generation_base + seq)
    }

    pub fn spawn_command(
        &mut self,
        title: String,
        program: String,
        args: Vec<String>,
        cwd: PathBuf,
    ) -> Result<String, String> {
        self.spawn_command_with_env(title, program, args, cwd, Vec::new())
    }

    pub fn spawn_command_with_env(
        &mut self,
        title: String,
        program: String,
        args: Vec<String>,
        cwd: PathBuf,
        extra_env: Vec<(String, String)>,
    ) -> Result<String, String> {
        self.spawn_command_inner(title, program, args, cwd, extra_env, false)
    }

    fn spawn_command_inner(
        &mut self,
        title: String,
        program: String,
        args: Vec<String>,
        cwd: PathBuf,
        extra_env: Vec<(String, String)>,
        login_shell: bool,
    ) -> Result<String, String> {
        let (id, generation) = self.alloc_tab_meta();
        let (cols, rows) = self.initial_grid_size();
        self.sidecar.prepare_terminal_file(&id);

        let pty = PtySession::spawn(
            PtySpawnSpec {
                terminal_id: id.clone(),
                generation,
                program: program.clone(),
                args,
                cwd: cwd.clone(),
                cols,
                rows,
                events_dir: self.events_dir.clone(),
                extra_env,
                login_shell,
            },
            self.waker.clone(),
        )?;

        self.sidecar.register_terminal(&id, generation);
        self.activity.ensure_terminal(&id);

        let emulator =
            TerminalEmulator::new_with_osc52(usize::from(cols), usize::from(rows), false);
        emulator.set_theme_context(self.theme_id, false);
        self.tabs.push(TerminalTab {
            id: id.clone(),
            title,
            custom_title: false,
            cwd,
            generation,
            project_key: self.active_project_key.clone(),
            kind: TerminalTabKind::Shell { program },
            emulator,
            pty: Some(pty),
            exited_code: None,
            cols,
            rows,
            agent_selection_active: false,
            handoff_parent: None,
            settle_waiters: Vec::new(),
            hooks_installed: false,
            hooks_seen: false,
            suppress_initial_idle: false,
            session_ending: false,
            last_user_input_at: None,
            user_input_dirty: false,
            last_injected_at: None,
            transcript_path: None,
            active_subagent_ids: HashSet::new(),
            active_subagent_meta: HashMap::new(),
        });
        self.active = Some(self.tabs.len() - 1);
        Ok(id)
    }

    pub fn spawn_agent(
        &mut self,
        cwd: PathBuf,
        program: String,
        args: Vec<String>,
        extra_env: Vec<(String, String)>,
        session_id: Option<String>,
        session_file: Option<PathBuf>,
    ) -> Result<String, String> {
        let title = self.next_default_session_title(&self.active_project_key, None);
        let id = self.spawn_command_with_env(title, program, args, cwd, extra_env)?;
        if let Some(tab) = self.tabs.last_mut() {
            tab.kind = TerminalTabKind::Agent {
                session_id,
                session_file,
            };
            let emulator = TerminalEmulator::new_with_osc52(
                usize::from(tab.cols),
                usize::from(tab.rows),
                true,
            );
            emulator.set_theme_context(self.theme_id, true);
            tab.emulator = emulator;
        }
        Ok(id)
    }

    pub fn take_edited_paths(&mut self) -> Vec<(String, PathBuf)> {
        std::mem::take(&mut self.pending_edited_paths)
    }

    pub fn take_bell_terminals(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_bell_terminals)
    }

    pub fn queue_edited_path(&mut self, path: PathBuf) {
        let tid = self.active_tab().map(|t| t.id.clone()).unwrap_or_default();
        self.queue_edited_path_for(tid, path);
    }

    pub fn queue_edited_path_for(&mut self, terminal_id: String, path: PathBuf) {
        let entry = (terminal_id, path);
        if !self.pending_edited_paths.contains(&entry) {
            self.pending_edited_paths.push(entry);
        }
    }

    pub fn spawn_shell(&mut self, cwd: PathBuf) -> Result<String, String> {
        self.spawn_shell_path(cwd, default_shell())
    }

    pub fn spawn_shell_path(&mut self, cwd: PathBuf, shell_path: String) -> Result<String, String> {
        self.spawn_shell_path_with_env(cwd, shell_path, Vec::new())
    }

    pub fn spawn_shell_path_with_env(
        &mut self,
        cwd: PathBuf,
        shell_path: String,
        extra_env: Vec<(String, String)>,
    ) -> Result<String, String> {
        let title = cwd
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                PathBuf::from(&shell_path)
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "shell".to_string())
            });
        let shell_args = interactive_shell_args(&shell_path);
        let is_login = !shell_args.is_empty();
        self.spawn_command_inner(title, shell_path, shell_args, cwd, extra_env, is_login)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn spawn_external_cli(
        &mut self,
        cwd: PathBuf,
        cli_id: &str,
        label: &str,
        program: String,
        args: Vec<String>,
        extra_env: Vec<(String, String)>,
        session_id: Option<String>,
    ) -> Result<String, String> {
        let id =
            self.spawn_command_with_env(label.to_string(), program.clone(), args, cwd, extra_env)?;
        if let Some(tab) = self.tabs.last_mut() {
            tab.kind = TerminalTabKind::ExternalCli {
                id: cli_id.to_string(),
                label: label.to_string(),
                program,
                session_id,
            };
        }
        Ok(id)
    }

    pub fn visible_tab_indices(&self) -> Vec<usize> {
        self.tabs
            .iter()
            .enumerate()
            .filter_map(|(i, t)| (t.project_key == self.active_project_key).then_some(i))
            .collect()
    }

    pub fn remaining_handoff_siblings(
        &self,
        parent_terminal_id: &str,
        exclude_terminal_id: &str,
    ) -> usize {
        self.tabs
            .iter()
            .filter(|t| {
                t.id != exclude_terminal_id
                    && t.exited_code.is_none()
                    && t.handoff_parent
                        .as_ref()
                        .is_some_and(|p| p.terminal_id == parent_terminal_id && p.notify_on_settle)
            })
            .count()
    }

    pub fn set_active_project(&mut self, project_key: impl Into<String>) {
        let next_key = project_key.into();
        if self.active_project_key == next_key {
            return;
        }
        self.active_drag = None;
        self.last_autoscroll_at = None;
        self.tab_rename.cancel();
        if let Some(tab) = self.active_tab()
            && tab.project_key == self.active_project_key
        {
            self.last_active_by_project
                .insert(self.active_project_key.clone(), tab.id.clone());
        }
        self.active_project_key = next_key.clone();
        let remembered = self.last_active_by_project.get(&next_key).cloned();
        let next_idx = remembered
            .and_then(|id| {
                self.tabs
                    .iter()
                    .position(|t| t.project_key == next_key && t.id == id)
            })
            .or_else(|| self.tabs.iter().position(|t| t.project_key == next_key));
        self.active = next_idx;
        if let Some((w, h)) = self.last_viewport_px {
            self.apply_resize_now(w, h);
        }
    }

    pub fn mark_project_restored(&mut self, key: &str) -> bool {
        self.restored_projects.insert(key.to_string())
    }

    pub fn is_project_restored(&self, key: &str) -> bool {
        self.restored_projects.contains(key)
    }

    fn unregister_tab(&mut self, id: &str) {
        self.sidecar.unregister_terminal(id);
        self.activity.remove_terminal(id);
    }

    pub fn close_project_tabs(&mut self, project_key: &str) {
        self.active_drag = None;
        self.last_autoscroll_at = None;
        if self.active_project_key == project_key {
            self.tab_rename.cancel();
        }
        self.last_active_by_project.remove(project_key);
        self.restored_projects.remove(project_key);
        let active_id = self.active_tab().map(|t| t.id.clone());
        let mut i = 0;
        while i < self.tabs.len() {
            if self.tabs[i].project_key == project_key {
                let removed = self.tabs.remove(i);
                self.unregister_tab(&removed.id);
            } else {
                i += 1;
            }
        }
        self.active = active_id
            .and_then(|id| {
                self.tabs
                    .iter()
                    .position(|t| t.id == id && t.project_key == self.active_project_key)
            })
            .or_else(|| self.visible_tab_indices().first().copied());
    }

    pub fn to_roster_entries(&self) -> Vec<TerminalRosterEntry> {
        self.to_roster_entries_for_project(&self.active_project_key)
    }

    pub fn to_roster_entries_for_project(&self, project_key: &str) -> Vec<TerminalRosterEntry> {
        self.tabs
            .iter()
            .filter(|tab| tab.pty.is_some() && tab.project_key == project_key)
            .map(|tab| {
                let cwd = (!tab.cwd.as_os_str().is_empty())
                    .then(|| tab.cwd.to_string_lossy().into_owned());
                let is_agent = matches!(tab.kind, TerminalTabKind::Agent { .. });
                let (shell, cli, session_id, cli_session, session_file) = match &tab.kind {
                    TerminalTabKind::Agent {
                        session_id,
                        session_file,
                    } => (
                        None,
                        None,
                        session_id.clone(),
                        None,
                        session_file
                            .as_ref()
                            .map(|p| p.to_string_lossy().into_owned()),
                    ),
                    TerminalTabKind::ExternalCli { id, session_id, .. } => (
                        None,
                        Some(id.clone()),
                        session_id.clone(),
                        session_id.clone(),
                        None,
                    ),
                    TerminalTabKind::Shell { program } => (
                        (!program.is_empty()).then(|| program.clone()),
                        None,
                        None,
                        None,
                        None,
                    ),
                };
                TerminalRosterEntry {
                    id: tab.id.clone(),
                    kind: if is_agent {
                        RosterTerminalType::Agent
                    } else {
                        RosterTerminalType::Shell
                    },
                    engine: is_agent.then(|| "core".to_string()),
                    shell,
                    cli,
                    cwd,
                    session_id,
                    cli_session,
                    model: is_agent
                        .then(|| {
                            self.activity
                                .activity_for(&tab.id)
                                .and_then(|a| a.model.clone())
                        })
                        .flatten(),
                    session_file,
                    title: Some(tab.title.clone()),
                    custom_title: tab.custom_title,
                }
            })
            .collect()
    }

    /// Creates an offline/deterministic terminal tab without spawning an OS child process
    /// (for headless `--scene` snapshots and `Runtime` UI tests).
    pub fn seed_demo_tab(&mut self, title: &str, vt_bytes: &[u8]) -> String {
        let (id, generation) = self.alloc_tab_meta();
        let mut emulator = TerminalEmulator::new(80, 24);
        emulator.set_theme_context(self.theme_id, false);
        emulator.feed_bytes(vt_bytes);
        self.sidecar.register_terminal(&id, generation);
        self.activity.ensure_terminal(&id);
        self.tabs.push(TerminalTab {
            id: id.clone(),
            title: title.to_string(),
            custom_title: false,
            cwd: PathBuf::new(),
            generation,
            project_key: self.active_project_key.clone(),
            kind: TerminalTabKind::Shell {
                program: String::new(),
            },
            emulator,
            pty: None,
            exited_code: None,
            cols: 80,
            rows: 24,
            agent_selection_active: false,
            handoff_parent: None,
            settle_waiters: Vec::new(),
            hooks_installed: false,
            hooks_seen: false,
            suppress_initial_idle: false,
            session_ending: false,
            last_user_input_at: None,
            user_input_dirty: false,
            last_injected_at: None,
            transcript_path: None,
            active_subagent_ids: HashSet::new(),
            active_subagent_meta: HashMap::new(),
        });
        self.active = Some(self.tabs.len() - 1);
        id
    }

    pub fn activate_tab(&mut self, index: usize) {
        if index < self.tabs.len() {
            if self.active != Some(index) {
                self.ime_preedit = None;
                self.ime_pending_commit = false;
                self.active_drag = None;
            }
            let target_id = self.tabs[index].id.as_str();
            if self.tab_rename.is_open()
                && self.tab_rename.target_tab_id.as_deref() != Some(target_id)
            {
                self.tab_rename.cancel();
            }
            self.active = Some(index);
            if let Some((w, h)) = self.last_viewport_px {
                self.apply_resize_now(w, h);
            }
            self.refresh_find();
        }
    }

    pub fn activate_by_id(&mut self, terminal_id: &str) -> bool {
        if let Some(idx) = self.tabs.iter().position(|t| t.id == terminal_id) {
            self.activate_tab(idx);
            true
        } else {
            false
        }
    }

    pub fn move_tab(&mut self, from: usize, to: usize) {
        if from >= self.tabs.len() || to >= self.tabs.len() || from == to {
            return;
        }
        let item = self.tabs.remove(from);
        self.tabs.insert(to, item);
        self.activate_tab(to);
    }

    pub fn set_font_size(&mut self, size: u8) {
        let next = size.clamp(10, 20);
        if self.font_size == next {
            return;
        }
        self.font_size = next;
        *self.cached_cell_width.borrow_mut() = None;
        self.cached_cursor_prefix.borrow_mut().clear();
        if let Some((w, h)) = self.last_viewport_px {
            self.apply_resize_now(w, h);
        }
    }

    pub fn set_font_family(&mut self, family: String) {
        if self.font_family == family {
            return;
        }
        self.font_family = family;
        *self.cached_cell_width.borrow_mut() = None;
        self.cached_cursor_prefix.borrow_mut().clear();
        if let Some((w, h)) = self.last_viewport_px {
            self.apply_resize_now(w, h);
        }
    }

    pub fn next_tab(&mut self) {
        let vis = self.visible_tab_indices();
        if vis.is_empty() {
            return;
        }
        let pos = self
            .active
            .and_then(|a| vis.iter().position(|&idx| idx == a))
            .map(|p| (p + 1) % vis.len())
            .unwrap_or(0);
        self.activate_tab(vis[pos]);
    }

    pub fn prev_tab(&mut self) {
        let vis = self.visible_tab_indices();
        if vis.is_empty() {
            return;
        }
        let pos = self
            .active
            .and_then(|a| vis.iter().position(|&idx| idx == a))
            .map(|p| if p == 0 { vis.len() - 1 } else { p - 1 })
            .unwrap_or(vis.len() - 1);
        self.activate_tab(vis[pos]);
    }

    pub fn next_default_session_title(
        &self,
        project_key: &str,
        exclude_tab_id: Option<&str>,
    ) -> String {
        let mut n = 1usize;
        loop {
            let candidate = format!("Session {n}");
            let used = self.tabs.iter().any(|t| {
                t.project_key == project_key
                    && exclude_tab_id != Some(t.id.as_str())
                    && t.title == candidate
            });
            if !used {
                return candidate;
            }
            n += 1;
        }
    }

    pub fn start_tab_rename(&mut self, index: usize) -> bool {
        let Some(tab) = self.tabs.get(index) else {
            return false;
        };
        let id = tab.id.clone();
        let current = tab.title.clone();
        self.activate_tab(index);
        let mut edit = TextEdit::new(&current);
        edit.set_selection(0, current.len());
        self.tab_rename.target_tab_id = Some(id);
        self.tab_rename.edit = edit;
        true
    }

    pub fn cancel_tab_rename(&mut self) {
        self.tab_rename.cancel();
    }

    pub fn commit_tab_rename(&mut self) -> Option<(usize, String)> {
        let target_id = self.tab_rename.target_tab_id.clone()?;
        let raw = self.tab_rename.edit.text.clone();
        self.tab_rename.cancel();
        let clean = normalize_session_name(&raw)?;
        let idx = self.tabs.iter().position(|t| t.id == target_id)?;
        if self.tabs[idx].title == clean {
            return None;
        }
        self.tabs[idx].title = clean.clone();
        self.tabs[idx].custom_title = true;
        Some((idx, clean))
    }

    /// Apply a live sidecar session title update while respecting explicit custom
    /// names. Returns the updated tab's `project_key` when the title changed.
    pub fn apply_tab_title(
        &mut self,
        terminal_id: &str,
        generation: u64,
        title: &str,
        custom: bool,
    ) -> Option<String> {
        let idx = self
            .tabs
            .iter()
            .position(|t| t.id == terminal_id && t.generation == generation)?;
        if !custom && self.tabs[idx].custom_title {
            return None;
        }
        let proj_key = self.tabs[idx].project_key.clone();
        let next_title = if let Some(clean) = normalize_session_name(title) {
            clean
        } else if title.trim().is_empty() && !custom && !self.tabs[idx].custom_title {
            self.next_default_session_title(&proj_key, Some(terminal_id))
        } else {
            return None;
        };
        let tab = &mut self.tabs[idx];
        let next_custom = tab.custom_title || custom;
        if tab.title == next_title && tab.custom_title == next_custom {
            return None;
        }
        tab.title = next_title;
        tab.custom_title = next_custom;
        Some(proj_key)
    }

    pub fn close_tab(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        self.ime_preedit = None;
        self.ime_pending_commit = false;
        self.active_drag = None;
        let removed = self.tabs.remove(index);
        if self.tab_rename.target_tab_id.as_deref() == Some(removed.id.as_str()) {
            self.tab_rename.cancel();
        }
        self.unregister_tab(&removed.id);
        let vis = self.visible_tab_indices();
        self.active = if vis.is_empty() {
            self.close_find();
            None
        } else {
            match self.active {
                Some(a) if a == index => Some(
                    *vis.iter()
                        .find(|&&i| i >= index)
                        .unwrap_or(&vis[vis.len() - 1]),
                ),
                Some(a) if a > index => Some(a - 1),
                other => other,
            }
        };
        if let Some((w, h)) = self.last_viewport_px {
            self.resize_active_to_pixels(w, h);
        }
    }

    pub fn take_sidecar_events(&mut self) -> Vec<SidecarEvent> {
        std::mem::take(&mut self.pending_sidecar_events)
    }

    pub fn take_clipboard_copy(&mut self) -> Option<String> {
        self.pending_clipboard_copy.take()
    }

    pub fn is_selection_autoscrolling(&self) -> bool {
        self.active_drag.is_some_and(|d| d.edge_delta != 0)
    }

    pub fn grid_size_for_pixels(&self, width_px: f32, height_px: f32) -> (u16, u16) {
        let (cell_w, line_h) = self.cell_metrics();
        let cols = ((width_px - 24.0).max(16.0) / cell_w).floor() as u16;
        let rows = ((height_px - 20.0).max(18.0) / line_h).floor() as u16;
        (cols.clamp(10, 1024), rows.clamp(4, 1024))
    }

    fn initial_grid_size(&self) -> (u16, u16) {
        self.last_viewport_px
            .map(|(w, h)| self.grid_size_for_pixels(w, h))
            .unwrap_or((80, 24))
    }

    pub fn has_pending_resize(&self) -> bool {
        self.pending_resize_px.is_some()
    }

    pub fn resize_active_to_pixels(&mut self, width_px: f32, height_px: f32) -> bool {
        if width_px < 40.0 || height_px < 24.0 {
            return false;
        }
        self.last_viewport_px = Some((width_px, height_px));
        let now = Instant::now();
        if let Some(prev) = self.last_pty_resize_at
            && now.duration_since(prev).as_millis() < RESIZE_DEBOUNCE_MS
        {
            self.pending_resize_px = Some((width_px, height_px));
            let remaining = Duration::from_millis(RESIZE_DEBOUNCE_MS as u64)
                .saturating_sub(now.duration_since(prev))
                .max(Duration::from_millis(2));
            schedule_delayed_wake(&self.resize_wake_armed, &self.waker, remaining);
            return false;
        }
        self.apply_resize_now(width_px, height_px)
    }

    fn apply_resize_now(&mut self, width_px: f32, height_px: f32) -> bool {
        self.pending_resize_px = None;
        let (cols, rows) = self.grid_size_for_pixels(width_px, height_px);
        let Some(tab) = self.active_tab_mut() else {
            return false;
        };
        if tab.cols == cols && tab.rows == rows {
            return false;
        }
        let prev_offset = tab.emulator.display_offset();
        if tab.cols != cols {
            tab.agent_selection_active = false;
        }
        tab.cols = cols;
        tab.rows = rows;
        tab.emulator.resize(usize::from(cols), usize::from(rows));
        if prev_offset == 0 {
            tab.emulator.scroll_to_bottom();
        } else {
            let diff = prev_offset as i32 - tab.emulator.display_offset() as i32;
            if diff != 0 {
                tab.emulator.scroll_lines(diff);
            }
        }
        if let Some(pty) = tab.pty.as_mut() {
            let _ = pty.resize(cols, rows);
        }
        self.last_pty_resize_at = Some(Instant::now());
        true
    }

    /// Drains bounded PTY output, emulator DSR/DA/OSC responses, and sidecar activity events.
    ///
    /// Enforces a global per-tick byte budget (prioritizing the active tab) and suppresses UI
    /// redraw signals for inert background tab output that does not change visible UI state.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        if let Some((w, h)) = self.pending_resize_px {
            let ready = self
                .last_pty_resize_at
                .is_none_or(|t| t.elapsed().as_millis() >= RESIZE_DEBOUNCE_MS);
            if ready {
                if self.apply_resize_now(w, h) {
                    changed = true;
                }
            } else if let Some(prev) = self.last_pty_resize_at {
                let remaining = Duration::from_millis(RESIZE_DEBOUNCE_MS as u64)
                    .saturating_sub(prev.elapsed())
                    .max(Duration::from_millis(2));
                schedule_delayed_wake(&self.resize_wake_armed, &self.waker, remaining);
            }
        }

        let active_idx = self.active;
        let active_project = self.active_project_key.clone();
        let tab_count = self.tabs.len();
        let mut order = Vec::with_capacity(tab_count);
        if let Some(a) = active_idx
            && a < tab_count
        {
            order.push(a);
        }
        for i in 0..tab_count {
            if active_idx != Some(i) {
                order.push(i);
            }
        }

        let mut remaining_budget = MAX_POLL_BYTES_GLOBAL;
        let mut more_pending = false;
        let mut earliest_sync_deadline: Option<Instant> = None;

        for tab_idx in order {
            let is_active = active_idx == Some(tab_idx);
            let tab = &mut self.tabs[tab_idx];

            let flushed_sync = tab.emulator.flush_expired_sync();
            if flushed_sync && is_active {
                changed = true;
            }

            let mut drained_pty_events = false;
            if let Some(pty) = tab.pty.as_mut() {
                if remaining_budget == 0 {
                    more_pending = true;
                } else {
                    let tab_budget = if is_active {
                        remaining_budget
                    } else {
                        remaining_budget.min(MAX_POLL_BYTES_BACKGROUND_TAB)
                    };
                    let (events, has_more) =
                        pty.drain_events_bounded(tab_budget, MAX_POLL_EVENTS_PER_TAB);
                    if has_more {
                        more_pending = true;
                    }
                    if !events.is_empty() {
                        drained_pty_events = true;
                        let gen_before = tab.emulator.generation();
                        let mut drained_bytes = 0usize;
                        let mut tab_exited = false;
                        for ev in events {
                            match ev {
                                PtyEvent::Output(bytes) => {
                                    drained_bytes += bytes.len();
                                    tab.emulator.feed_bytes(&bytes);
                                }
                                PtyEvent::Exited(code) => {
                                    tab.emulator.stop_sync();
                                    tab.exited_code = Some(code.unwrap_or(0));
                                    tab.active_subagent_ids.clear();
                                    tab.active_subagent_meta.clear();
                                    self.activity.on_process_exit(&tab.id, code);
                                    tab_exited = true;
                                }
                            }
                        }
                        remaining_budget = remaining_budget.saturating_sub(drained_bytes);
                        if tab_exited || (is_active && tab.emulator.generation() != gen_before) {
                            changed = true;
                        }
                    }
                }
            }

            if flushed_sync || drained_pty_events {
                for emu_ev in tab.emulator.drain_events() {
                    match emu_ev {
                        EmulatorEvent::Title(title) if !title.trim().is_empty() => {
                            if !tab.custom_title && tab.title != title {
                                tab.title = title;
                                if tab.project_key == active_project {
                                    changed = true;
                                }
                            }
                        }
                        EmulatorEvent::PtyWrite(reply) => {
                            if let Some(pty) = tab.pty.as_mut() {
                                let _ = pty.write_bytes(reply.as_bytes());
                            }
                        }
                        EmulatorEvent::ClipboardStore(text) => {
                            if is_active
                                && matches!(tab.kind, TerminalTabKind::Agent { .. })
                                && !text.is_empty()
                                && text.len() <= crate::emulator::MAX_CLIPBOARD_BYTES
                            {
                                self.pending_clipboard_copy = Some(text);
                                changed = true;
                            }
                        }
                        EmulatorEvent::Bell => {
                            if !self.pending_bell_terminals.contains(&tab.id) {
                                self.pending_bell_terminals.push(tab.id.clone());
                            }
                            changed = true;
                        }
                        EmulatorEvent::Exit | EmulatorEvent::Title(_) => {}
                    }
                }
            }

            if let Some(deadline) = tab.emulator.sync_deadline() {
                earliest_sync_deadline = Some(match earliest_sync_deadline {
                    Some(prev) => prev.min(deadline),
                    None => deadline,
                });
            }
        }

        if more_pending && let Some(wake) = &self.waker {
            wake();
        }
        if let Some(deadline) = earliest_sync_deadline {
            let delay = deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(5));
            schedule_delayed_wake(&self.sync_wake_armed, &self.waker, delay);
        }

        if self.find.open
            && let Some(tab) = self.active_tab()
            && self.find.needs_refresh(
                &tab.id,
                tab.emulator.content_revision(),
                tab.emulator.display_offset(),
            )
        {
            self.refresh_find();
            changed = true;
        }

        let sidecar_events = self.sidecar.poll();
        if !sidecar_events.is_empty() {
            changed = true;
            for ev in sidecar_events {
                let Some(tab) = self
                    .tabs
                    .iter()
                    .find(|t| t.id == ev.terminal_id && t.generation == ev.generation)
                else {
                    continue;
                };
                let exited = tab.exited_code.is_some();
                if exited && !matches!(ev.kind, SidecarEventKind::AgentSettled { .. }) {
                    continue;
                }
                if let SidecarEventKind::ToolEnd {
                    ref name,
                    ok: true,
                    path: Some(ref p),
                } = ev.kind
                    && matches!(name.as_str(), "edit" | "edit_file" | "write_file")
                {
                    let pb = PathBuf::from(p);
                    self.queue_edited_path_for(ev.terminal_id.clone(), pb);
                }
                self.activity.apply_sidecar_event(&ev);
                self.pending_sidecar_events.push(ev);
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remaining_handoff_siblings_filters_self_exited_disarmed_and_other_parents() {
        let mut mgr = TerminalManager::new(None);
        let self_id = mgr.seed_demo_tab("self", b"");
        let sibling_active_id = mgr.seed_demo_tab("sibling-active", b"");
        let sibling_exited_id = mgr.seed_demo_tab("sibling-exited", b"");
        let sibling_disarmed_id = mgr.seed_demo_tab("sibling-disarmed", b"");
        let other_parent_id = mgr.seed_demo_tab("other-parent", b"");
        let _unlinked_id = mgr.seed_demo_tab("unlinked", b"");

        let make_parent = |terminal_id: &str, notify_on_settle: bool| {
            Some(TerminalHandoffParent {
                terminal_id: terminal_id.to_string(),
                session_id: Some("sess-1".to_string()),
                notify_on_settle,
            })
        };

        for tab in &mut mgr.tabs {
            if tab.id == self_id || tab.id == sibling_active_id {
                tab.handoff_parent = make_parent("parent-a", true);
            } else if tab.id == sibling_exited_id {
                tab.handoff_parent = make_parent("parent-a", true);
                tab.exited_code = Some(0);
            } else if tab.id == sibling_disarmed_id {
                tab.handoff_parent = make_parent("parent-a", false);
            } else if tab.id == other_parent_id {
                tab.handoff_parent = make_parent("parent-b", true);
            }
        }

        assert_eq!(mgr.remaining_handoff_siblings("parent-a", &self_id), 1);
        assert_eq!(
            mgr.remaining_handoff_siblings("parent-a", &sibling_active_id),
            1
        );
        assert_eq!(mgr.remaining_handoff_siblings("parent-b", &self_id), 1);
        assert_eq!(
            mgr.remaining_handoff_siblings("parent-b", &other_parent_id),
            0
        );
        assert_eq!(mgr.remaining_handoff_siblings("parent-c", &self_id), 0);
    }

    #[test]
    fn add_settle_waiter_deduplicates_rearms_backfills_and_caps() {
        let mut mgr = TerminalManager::new(None);
        mgr.seed_demo_tab("worker", b"");
        let tab = &mut mgr.tabs[0];

        let parent = TerminalHandoffParent {
            terminal_id: "term-parent".to_string(),
            session_id: Some("sess-parent".to_string()),
            notify_on_settle: true,
        };
        tab.handoff_parent = Some(parent.clone());

        // Deduplicates against armed handoff_parent without modifying it or pushing.
        assert!(tab.add_settle_waiter(TerminalHandoffParent {
            terminal_id: "term-parent".to_string(),
            session_id: Some("sess-other".to_string()),
            notify_on_settle: true,
        }));
        assert!(tab.settle_waiters.is_empty());
        assert_eq!(tab.handoff_parent.as_ref(), Some(&parent));

        // Rejects notify_on_settle: false without consuming a slot or mutating handoff_parent.
        let disarmed_parent = TerminalHandoffParent {
            terminal_id: "term-parent".to_string(),
            session_id: Some("sess-parent".to_string()),
            notify_on_settle: false,
        };
        tab.handoff_parent = Some(disarmed_parent.clone());
        assert!(!tab.add_settle_waiter(TerminalHandoffParent {
            terminal_id: "term-unarmed".to_string(),
            session_id: Some("sess-unarmed".to_string()),
            notify_on_settle: false,
        }));
        assert!(tab.settle_waiters.is_empty());
        assert_eq!(tab.handoff_parent.as_ref(), Some(&disarmed_parent));

        // Disarmed handoff_parent is not clobbered; armed waiter is tracked in settle_waiters.
        tab.settle_waiters.push(TerminalHandoffParent {
            terminal_id: "term-parent".to_string(),
            session_id: None,
            notify_on_settle: false,
        });
        assert!(tab.add_settle_waiter(TerminalHandoffParent {
            terminal_id: "term-parent".to_string(),
            session_id: Some("sess-backfilled".to_string()),
            notify_on_settle: true,
        }));
        assert_eq!(tab.handoff_parent.as_ref(), Some(&disarmed_parent));
        assert_eq!(tab.settle_waiters.len(), 1);
        assert!(tab.settle_waiters[0].notify_on_settle);
        assert_eq!(
            tab.settle_waiters[0].session_id.as_deref(),
            Some("sess-backfilled")
        );

        // Existing session_id is preserved when subsequent waiter carries a different one.
        assert!(tab.add_settle_waiter(TerminalHandoffParent {
            terminal_id: "term-parent".to_string(),
            session_id: Some("sess-ignored".to_string()),
            notify_on_settle: true,
        }));
        assert_eq!(
            tab.settle_waiters[0].session_id.as_deref(),
            Some("sess-backfilled")
        );

        // Cap enforced at MAX_SETTLE_WAITERS_PER_TAB.
        for i in 1..MAX_SETTLE_WAITERS_PER_TAB {
            assert!(tab.add_settle_waiter(TerminalHandoffParent {
                terminal_id: format!("term-waiter-{i}"),
                session_id: None,
                notify_on_settle: true,
            }));
        }
        assert_eq!(tab.settle_waiters.len(), MAX_SETTLE_WAITERS_PER_TAB);
        assert!(!tab.add_settle_waiter(TerminalHandoffParent {
            terminal_id: "term-overflow".to_string(),
            session_id: None,
            notify_on_settle: true,
        }));
        assert_eq!(tab.settle_waiters.len(), MAX_SETTLE_WAITERS_PER_TAB);
        assert_eq!(tab.handoff_parent.as_ref(), Some(&disarmed_parent));
    }

    #[test]
    fn rearm_or_add_settle_waiter_rearms_primary_and_preserves_for_peers() {
        let mut mgr = TerminalManager::new(None);
        mgr.seed_demo_tab("worker", b"");
        let tab = &mut mgr.tabs[0];

        // When handoff_parent is None, a non-matching peer goes to settle_waiters.
        assert_eq!(
            tab.rearm_or_add_settle_waiter(TerminalHandoffParent {
                terminal_id: "term-peer-1".to_string(),
                session_id: Some("sess-peer-1".to_string()),
                notify_on_settle: true,
            }),
            (true, false)
        );
        assert!(tab.handoff_parent.is_none());
        assert_eq!(tab.settle_waiters.len(), 1);
        assert_eq!(tab.settle_waiters[0].terminal_id, "term-peer-1");

        // Rejects notify_on_settle: false without mutating primary or waiters.
        let primary = TerminalHandoffParent {
            terminal_id: "term-primary".to_string(),
            session_id: None,
            notify_on_settle: false,
        };
        tab.handoff_parent = Some(primary.clone());
        assert_eq!(
            tab.rearm_or_add_settle_waiter(TerminalHandoffParent {
                terminal_id: "term-primary".to_string(),
                session_id: Some("sess-ignored".to_string()),
                notify_on_settle: false,
            }),
            (false, false)
        );
        assert_eq!(tab.handoff_parent.as_ref(), Some(&primary));
        assert_eq!(tab.settle_waiters.len(), 1);

        // Matching handoff_parent is re-armed and backfills missing session_id.
        assert_eq!(
            tab.rearm_or_add_settle_waiter(TerminalHandoffParent {
                terminal_id: "term-primary".to_string(),
                session_id: Some("sess-primary".to_string()),
                notify_on_settle: true,
            }),
            (true, true)
        );
        assert_eq!(
            tab.handoff_parent.as_ref(),
            Some(&TerminalHandoffParent {
                terminal_id: "term-primary".to_string(),
                session_id: Some("sess-primary".to_string()),
                notify_on_settle: true,
            })
        );
        assert_eq!(tab.settle_waiters.len(), 1);

        // When handoff_parent is Some(other), peer goes to settle_waiters without overwriting.
        let expected_primary = tab.handoff_parent.clone();
        assert_eq!(
            tab.rearm_or_add_settle_waiter(TerminalHandoffParent {
                terminal_id: "term-peer-2".to_string(),
                session_id: Some("sess-peer-2".to_string()),
                notify_on_settle: true,
            }),
            (true, false)
        );
        assert_eq!(tab.handoff_parent, expected_primary);
        assert_eq!(tab.settle_waiters.len(), 2);
        assert_eq!(tab.settle_waiters[1].terminal_id, "term-peer-2");
    }
}
