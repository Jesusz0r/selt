//! Multi-terminal tab manager owning PTY sessions, `TerminalEmulator` grids,
//! sidecar tailing, and structured agent activity reduction.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use selt_runtime::activity::ActivityReducer;
use selt_runtime::roster::{RosterTerminalType, TerminalRosterEntry};
use selt_runtime::sidecar::{SidecarEvent, SidecarEventKind, SidecarTailer};
use selt_runtime::terminal::{PtyEvent, PtySession, PtySpawnSpec, default_shell};
use selt_shared::project_keys::GENERAL_WORKSPACE_KEY;

use crate::emulator::{EmulatorEvent, TerminalEmulator};
use crate::find::TerminalFindState;

pub const DEFAULT_CELL_WIDTH: f32 = 7.8;
pub const DEFAULT_LINE_HEIGHT: f32 = 18.0;
const RESIZE_DEBOUNCE_MS: u128 = 50;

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

pub struct TerminalTab {
    pub id: String,
    pub title: String,
    pub cwd: PathBuf,
    pub generation: u64,
    pub project_key: String,
    pub kind: TerminalTabKind,
    pub emulator: TerminalEmulator,
    pub pty: Option<PtySession>,
    pub exited_code: Option<i32>,
    pub cols: u16,
    pub rows: u16,
}

pub struct TerminalManager {
    pub tabs: Vec<TerminalTab>,
    pub active: Option<usize>,
    pub active_project_key: String,
    pub layout: TerminalLayout,
    pub font_size: u8,
    pub font_family: String,
    pub find: TerminalFindState,
    pub ime_preedit: Option<String>,
    pub sidecar: SidecarTailer,
    pub activity: ActivityReducer,
    last_active_by_project: HashMap<String, String>,
    restored_projects: HashSet<String>,
    pending_edited_paths: Vec<(String, PathBuf)>,
    pending_sidecar_events: Vec<SidecarEvent>,
    pub(crate) last_viewport_px: Option<(f32, f32)>,
    pending_resize_px: Option<(f32, f32)>,
    last_pty_resize_at: Option<Instant>,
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
            find: TerminalFindState::default(),
            ime_preedit: None,
            sidecar: SidecarTailer::new(events_dir.clone()),
            activity: ActivityReducer::new(),
            last_active_by_project: HashMap::new(),
            restored_projects: HashSet::new(),
            pending_edited_paths: Vec::new(),
            pending_sidecar_events: Vec::new(),
            last_viewport_px: None,
            pending_resize_px: None,
            last_pty_resize_at: None,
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
            },
            self.waker.clone(),
        )?;

        self.sidecar.register_terminal(&id, generation);
        self.activity.ensure_terminal(&id);

        self.tabs.push(TerminalTab {
            id: id.clone(),
            title,
            cwd,
            generation,
            project_key: self.active_project_key.clone(),
            kind: TerminalTabKind::Shell { program },
            emulator: TerminalEmulator::new(usize::from(cols), usize::from(rows)),
            pty: Some(pty),
            exited_code: None,
            cols,
            rows,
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
        let title = cwd
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "General".to_string());
        let id = self.spawn_command_with_env(title, program, args, cwd, extra_env)?;
        if let Some(tab) = self.tabs.last_mut() {
            tab.kind = TerminalTabKind::Agent {
                session_id,
                session_file,
            };
        }
        Ok(id)
    }

    pub fn take_edited_paths(&mut self) -> Vec<(String, PathBuf)> {
        std::mem::take(&mut self.pending_edited_paths)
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
        self.spawn_command_with_env(title, shell_path, Vec::new(), cwd, extra_env)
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

    pub fn set_active_project(&mut self, project_key: impl Into<String>) {
        let next_key = project_key.into();
        if self.active_project_key == next_key {
            return;
        }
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

    fn unregister_tab(&mut self, id: &str) {
        self.sidecar.unregister_terminal(id);
        self.activity.remove_terminal(id);
    }

    pub fn close_project_tabs(&mut self, project_key: &str) {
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
        self.tabs
            .iter()
            .filter(|tab| tab.pty.is_some() && tab.project_key == self.active_project_key)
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
                }
            })
            .collect()
    }

    /// Creates an offline/deterministic terminal tab without spawning an OS child process
    /// (for headless `--scene` snapshots and `Runtime` UI tests).
    pub fn seed_demo_tab(&mut self, title: &str, vt_bytes: &[u8]) -> String {
        let (id, generation) = self.alloc_tab_meta();
        let mut emulator = TerminalEmulator::new(80, 24);
        emulator.feed_bytes(vt_bytes);
        self.sidecar.register_terminal(&id, generation);
        self.activity.ensure_terminal(&id);
        self.tabs.push(TerminalTab {
            id: id.clone(),
            title: title.to_string(),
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
        });
        self.active = Some(self.tabs.len() - 1);
        id
    }

    pub fn activate_tab(&mut self, index: usize) {
        if index < self.tabs.len() {
            if self.active != Some(index) {
                self.ime_preedit = None;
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
        self.font_size = size.clamp(10, 20);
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

    pub fn close_tab(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        self.ime_preedit = None;
        let removed = self.tabs.remove(index);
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

    /// Drains bounded PTY output, emulator DSR/DA responses, and sidecar activity events.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        if let Some((w, h)) = self.pending_resize_px
            && self
                .last_pty_resize_at
                .is_none_or(|t| t.elapsed().as_millis() >= RESIZE_DEBOUNCE_MS)
            && self.apply_resize_now(w, h)
        {
            changed = true;
        }

        let mut more_pending = false;
        for tab in &mut self.tabs {
            let Some(pty) = tab.pty.as_mut() else {
                continue;
            };
            let (events, has_more) = pty.drain_events_bounded(256 * 1024, 16);
            if has_more {
                more_pending = true;
            }
            if events.is_empty() {
                continue;
            }
            changed = true;
            for ev in events {
                match ev {
                    PtyEvent::Output(bytes) => {
                        tab.emulator.feed_bytes(&bytes);
                    }
                    PtyEvent::Exited(code) => {
                        tab.exited_code = Some(code.unwrap_or(0));
                        self.activity.on_process_exit(&tab.id, code);
                    }
                }
            }
            for emu_ev in tab.emulator.drain_events() {
                match emu_ev {
                    EmulatorEvent::Title(title) if !title.trim().is_empty() => {
                        tab.title = title;
                    }
                    EmulatorEvent::PtyWrite(reply) => {
                        let _ = pty.write_bytes(reply.as_bytes());
                    }
                    EmulatorEvent::Bell | EmulatorEvent::Exit | EmulatorEvent::Title(_) => {}
                }
            }
        }
        if more_pending && let Some(wake) = &self.waker {
            wake();
        }
        if self.find.open {
            self.refresh_find();
        }

        let sidecar_events = self.sidecar.poll();
        if !sidecar_events.is_empty() {
            changed = true;
            for ev in sidecar_events {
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
