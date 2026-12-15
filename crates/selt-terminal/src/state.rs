//! Multi-terminal tab manager owning PTY sessions, `TerminalEmulator` grids,
//! sidecar tailing, and structured agent activity reduction.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use rune::{KeyEvent, TextEdit};
use selt_runtime::activity::ActivityReducer;
use selt_runtime::roster::{RosterTerminalType, TerminalRosterEntry};
use selt_runtime::sidecar::{SidecarEventKind, SidecarTailer};
use selt_runtime::terminal::{PtyEvent, PtySession, PtySpawnSpec, default_shell};

use crate::emulator::{EmulatorEvent, TerminalEmulator};
use crate::input::{encode_key_event, encode_paste};
use crate::links::{TerminalLinkTarget, link_at_col};

pub const DEFAULT_CELL_WIDTH: f32 = 7.8;
pub const DEFAULT_LINE_HEIGHT: f32 = 18.0;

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
    pub find_open: bool,
    pub find_query: TextEdit,
    pub sidecar: SidecarTailer,
    pub activity: ActivityReducer,
    last_active_by_project: HashMap<String, String>,
    restored_projects: HashSet<String>,
    pending_edited_paths: Vec<PathBuf>,
    last_viewport_px: Option<(f32, f32)>,
    next_seq: u64,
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
            active_project_key: "standalone".to_string(),
            layout: TerminalLayout::Left,
            font_size: 13,
            font_family: String::new(),
            find_open: false,
            find_query: TextEdit::new(""),
            sidecar: SidecarTailer::new(events_dir.clone()),
            activity: ActivityReducer::new(),
            last_active_by_project: HashMap::new(),
            restored_projects: HashSet::new(),
            pending_edited_paths: Vec::new(),
            last_viewport_px: None,
            next_seq: 1,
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
        (format!("term-{}", self.next_seq), self.next_seq)
    }

    fn alloc_tab_meta(&mut self) -> (String, u64) {
        let seq = self.next_seq;
        self.next_seq += 1;
        (format!("term-{seq}"), seq)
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
        let id =
            self.spawn_command_with_env("Agent (core)".to_string(), program, args, cwd, extra_env)?;
        if let Some(tab) = self.tabs.last_mut() {
            tab.title = format!("Agent (core) · {}", tab.id);
            tab.kind = TerminalTabKind::Agent {
                session_id,
                session_file,
            };
        }
        Ok(id)
    }

    pub fn take_edited_paths(&mut self) -> Vec<PathBuf> {
        std::mem::take(&mut self.pending_edited_paths)
    }

    pub fn spawn_shell(&mut self, cwd: PathBuf) -> Result<String, String> {
        self.spawn_shell_path(cwd, default_shell())
    }

    pub fn spawn_shell_path(&mut self, cwd: PathBuf, shell_path: String) -> Result<String, String> {
        let name = PathBuf::from(&shell_path)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "shell".to_string());
        let id = self.spawn_command(name, shell_path, Vec::new(), cwd)?;
        if let Some(tab) = self.tabs.last_mut() {
            tab.title = format!("{} · {}", tab.title, tab.id);
        }
        Ok(id)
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
            tab.title = format!("{label} · {}", tab.id);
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
            self.resize_active_to_pixels(w, h);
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
                let (shell, cli, session_id, session_file) = match &tab.kind {
                    TerminalTabKind::Agent {
                        session_id,
                        session_file,
                    } => (
                        None,
                        None,
                        session_id.clone(),
                        session_file
                            .as_ref()
                            .map(|p| p.to_string_lossy().into_owned()),
                    ),
                    TerminalTabKind::ExternalCli { id, session_id, .. } => {
                        (None, Some(id.clone()), session_id.clone(), None)
                    }
                    TerminalTabKind::Shell { program } => (
                        (!program.is_empty()).then(|| program.clone()),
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
            self.active = Some(index);
            if let Some((w, h)) = self.last_viewport_px {
                self.resize_active_to_pixels(w, h);
            }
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
            self.resize_active_to_pixels(w, h);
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
        let removed = self.tabs.remove(index);
        self.unregister_tab(&removed.id);
        let vis = self.visible_tab_indices();
        self.active = if vis.is_empty() {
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

    pub fn send_key(&mut self, event: &KeyEvent) -> bool {
        let Some(tab) = self.active_tab_mut() else {
            return false;
        };
        let mode = tab.emulator.mode_flags();
        let Some(bytes) = encode_key_event(event, mode) else {
            return false;
        };
        if let Some(pty) = tab.pty.as_mut()
            && pty.write_bytes(&bytes).is_ok()
        {
            tab.emulator.clear_selection();
            tab.emulator.scroll_to_bottom();
            return true;
        }
        false
    }

    pub fn cell_metrics(&self) -> (f32, f32) {
        if self.font_size == 13 {
            (DEFAULT_CELL_WIDTH, DEFAULT_LINE_HEIGHT)
        } else {
            let f = f32::from(self.font_size.clamp(10, 20));
            (f * 0.60, (f * 1.38).round().max(12.0))
        }
    }

    pub fn pixel_to_cell(&self, x: f32, y: f32) -> (usize, usize, bool) {
        let (cell_w, line_h) = self.cell_metrics();
        let px = (x - 12.0).max(0.0);
        let py = (y - 12.0).max(0.0);
        let col_f = px / cell_w;
        let col = col_f.floor() as usize;
        let row = (py / line_h).floor() as usize;
        let right_half = col_f.fract() >= 0.5;
        (row, col, right_half)
    }

    pub fn start_selection(&mut self, x: f32, y: f32, clicks: u32) {
        let (row, col, right_half) = self.pixel_to_cell(x, y);
        if let Some(tab) = self.active_tab_mut() {
            tab.emulator.start_selection(row, col, right_half, clicks);
        }
    }

    pub fn update_selection(&mut self, x: f32, y: f32) {
        let (row, col, right_half) = self.pixel_to_cell(x, y);
        if let Some(tab) = self.active_tab_mut() {
            tab.emulator.update_selection(row, col, right_half);
        }
    }

    pub fn clear_selection(&mut self) {
        if let Some(tab) = self.active_tab_mut() {
            tab.emulator.clear_selection();
        }
    }

    pub fn select_all(&mut self) {
        if let Some(tab) = self.active_tab_mut() {
            tab.emulator.select_all();
        }
    }

    pub fn selected_text(&self) -> Option<String> {
        self.active_tab()?.emulator.selected_text()
    }

    pub fn link_at_pixel(&self, x: f32, y: f32) -> Option<TerminalLinkTarget> {
        let (row, col, _) = self.pixel_to_cell(x, y);
        let line = self.active_tab()?.emulator.visible_line_text(row);
        link_at_col(&line, col)
    }

    pub fn clear_active_screen(&mut self) {
        if let Some(tab) = self.active_tab_mut() {
            tab.emulator.clear_screen();
        }
    }

    pub fn send_paste(&mut self, text: &str) {
        let Some(tab) = self.active_tab_mut() else {
            return;
        };
        let bracketed = tab
            .emulator
            .mode_flags()
            .contains(alacritty_terminal::term::TermMode::BRACKETED_PASTE);
        let bytes = encode_paste(text, bracketed);
        if let Some(pty) = tab.pty.as_mut() {
            let _ = pty.write_bytes(&bytes);
            tab.emulator.scroll_to_bottom();
        }
    }

    pub fn send_interrupt(&mut self) {
        if let Some(tab) = self.active_tab_mut()
            && let Some(pty) = tab.pty.as_mut()
        {
            let _ = pty.send_interrupt();
        }
    }

    pub fn scroll_active(&mut self, delta_lines: i32) {
        if let Some(tab) = self.active_tab_mut() {
            tab.emulator.scroll_lines(delta_lines);
        }
    }

    pub fn scroll_active_to_bottom(&mut self) {
        if let Some(tab) = self.active_tab_mut() {
            tab.emulator.scroll_to_bottom();
        }
    }

    pub fn grid_size_for_pixels(&self, width_px: f32, height_px: f32) -> (u16, u16) {
        let (cell_w, line_h) = self.cell_metrics();
        let cols = ((width_px - 24.0).max(16.0) / cell_w).floor() as u16;
        let rows = ((height_px - 24.0).max(18.0) / line_h).floor() as u16;
        (cols.max(10), rows.max(4))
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
        let (cols, rows) = self.grid_size_for_pixels(width_px, height_px);

        let Some(tab) = self.active_tab_mut() else {
            return false;
        };
        if tab.cols == cols && tab.rows == rows {
            return false;
        }
        tab.cols = cols;
        tab.rows = rows;
        tab.emulator.resize(usize::from(cols), usize::from(rows));
        if let Some(pty) = tab.pty.as_mut() {
            let _ = pty.resize(cols, rows);
        }
        true
    }

    /// Drains all PTY output, emulator DSR/DA responses, and sidecar activity events.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        for tab in &mut self.tabs {
            let Some(pty) = tab.pty.as_mut() else {
                continue;
            };
            let events = pty.drain_events();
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
                    if !self.pending_edited_paths.contains(&pb) {
                        self.pending_edited_paths.push(pb);
                    }
                }
                self.activity.apply_sidecar_event(&ev);
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use selt_editor::kit::palette;
    use selt_shared::preferences::ThemeId;
    use std::thread;
    use std::time::{Duration, Instant};

    #[test]
    fn manager_spawns_real_pty_and_drains_output_into_emulator() {
        let mut mgr = TerminalManager::new(None);
        let id = mgr
            .spawn_command(
                "echo".into(),
                "/bin/sh".into(),
                vec!["-c".into(), "printf 'phase2-mgr-ok\\n'; exit 0".into()],
                std::env::temp_dir(),
            )
            .expect("spawn command");

        assert_eq!(id, "term-1");
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            mgr.poll();
            if mgr.active_tab().and_then(|t| t.exited_code).is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }

        let tab = mgr.active_tab().unwrap();
        assert_eq!(tab.exited_code, Some(0));
        let snap = tab.emulator.snapshot(palette(ThemeId::Dark));
        assert!(snap.lines.iter().any(|l| l.text.contains("phase2-mgr-ok")));
    }

    #[test]
    fn set_font_size_resizes_active_tab_from_last_viewport() {
        let mut mgr = TerminalManager::new(None);
        mgr.seed_demo_tab("term", b"hello\r\n");
        assert!(mgr.resize_active_to_pixels(648.0, 384.0));
        let (cols_13, rows_13) = (mgr.tabs[0].cols, mgr.tabs[0].rows);
        mgr.set_font_size(18);
        let tab = mgr.active_tab().unwrap();
        assert_eq!(mgr.font_size, 18);
        assert!(tab.cols < cols_13 && tab.rows < rows_13);
    }

    #[test]
    fn spawn_and_tab_switch_inherit_last_viewport_dimensions() {
        let mut mgr = TerminalManager::new(None);
        mgr.seed_demo_tab("seed", b"hello\r\n");
        assert!(mgr.resize_active_to_pixels(640.0, 800.0));
        let expected = mgr.grid_size_for_pixels(640.0, 800.0);
        assert!(expected.1 >= 40, "expected >= 40 rows, got {}", expected.1);
        mgr.spawn_shell_path(std::env::temp_dir(), "/bin/sh".into())
            .unwrap();
        assert_eq!((mgr.tabs[1].cols, mgr.tabs[1].rows), expected);
        mgr.tabs[0].cols = 80;
        mgr.tabs[0].rows = 24;
        mgr.next_tab();
        assert_eq!(mgr.active, Some(0));
        assert_eq!((mgr.tabs[0].cols, mgr.tabs[0].rows), expected);
    }

    #[test]
    fn per_project_isolation_keeps_tabs_independent_and_scopes_roster() {
        let mut mgr = TerminalManager::new(None);
        mgr.set_active_project("proj-a");
        let a1 = mgr.seed_demo_tab("a1", b"alpha");
        let _a2 = mgr.seed_demo_tab("a2", b"alpha2");
        assert_eq!(mgr.visible_tab_indices(), vec![0, 1]);

        mgr.set_active_project("proj-b");
        assert!(mgr.visible_tab_indices().is_empty());
        assert!(mgr.active_tab().is_none());

        mgr.spawn_shell_path(std::env::temp_dir(), "/bin/sh".to_string())
            .expect("spawn in proj-b");
        assert_eq!(mgr.visible_tab_indices(), vec![2]);
        assert_eq!(mgr.to_roster_entries().len(), 1);

        mgr.next_tab();
        assert_eq!(mgr.active, Some(2));

        mgr.set_active_project("proj-a");
        assert_eq!(mgr.visible_tab_indices(), vec![0, 1]);
        assert!(mgr.to_roster_entries().is_empty());
        mgr.next_tab();
        assert_eq!(mgr.active_tab().map(|t| t.id.as_str()), Some(a1.as_str()));
    }
}
