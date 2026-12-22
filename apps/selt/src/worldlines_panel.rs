//! Worldlines A/B comparison pane (`v0.1.80:src/worldlines.ts`).
//!
//! Displays isolated candidate A/B pairs with `Fork A/B`, `Refresh`, `Compare A ⇄ B`,
//! `Open Terminal`, 3-way merge `Promote A` / `Promote B` (under workspace write lease),
//! `Export Patch`, and `Discard`. Zero filesystem I/O inside `view()`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::PathBuf;
use std::sync::mpsc;

use rune::tok::{TextStyle, radius};
use rune::{Color, Cursor, El, ScrollSpec, TextEdit, col, el, row, spacer, text};
use selt_runtime::leases::WriteLeaseId;
use selt_runtime::terminal::default_shell;
use selt_runtime::workspace::WorkspaceManager;
use selt_runtime::worldline_evidence::{EvidenceProfile, EvidenceVerdict};
use selt_runtime::worldlines::{
    CandidateInfo, PromoteOutcome, WorldlineChangedFile, WorldlineComparison, WorldlineFileStatus,
    WorldlineLabel, WorldlineManager,
};
use selt_terminal::state::TerminalTabKind;

use crate::app::{ActivePane, AppState, RightPane, RightPaneTier};
use crate::review_panel::{
    ButtonStyle, action_pill, empty_card, hairline_container, panel_close_btn,
};
use crate::theme::SeltPalette;
use crate::worldlines_evidence_view::{
    composer_bar, evidence_profile_bar, evidence_verdict_card, file_diff_preview_box,
};

const WORLDLINE_PAIR_ROLES_LINE: &str = "A is the result · B is a retry";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorldlinesTab {
    Pairs,
    Compare,
    Evidence,
}

pub(crate) enum WorldlineBgOutcome {
    Fork {
        manager: WorldlineManager,
        result: Result<WorldlineComparison, String>,
    },
    Challenge {
        manager: WorldlineManager,
        prompt: String,
        result: Result<WorldlineComparison, String>,
    },
    Refresh {
        manager: WorldlineManager,
    },
    Promote {
        manager: WorldlineManager,
        root: PathBuf,
        cmp_id: String,
        label: WorldlineLabel,
        result: Result<PromoteOutcome, String>,
    },
    Discard {
        manager: WorldlineManager,
        cmp_id: String,
        result: Result<(), String>,
    },
    CompareAb {
        manager: WorldlineManager,
        cmp_id: String,
        result: Result<Vec<WorldlineChangedFile>, String>,
    },
    ExportPatch {
        manager: WorldlineManager,
        cmp_id: String,
        label: WorldlineLabel,
        result: Result<String, String>,
    },
    ExportBundle {
        manager: WorldlineManager,
        label: WorldlineLabel,
        result: Result<PathBuf, String>,
    },
    SuggestCommit {
        manager: WorldlineManager,
        title: String,
        files: Vec<selt_runtime::commit_message::CommitDiffFile>,
    },
}

pub(crate) struct WorldlinesUiState {
    pub(crate) active_tab: Option<WorldlinesTab>,
    pub(crate) composer_open: bool,
    pub(crate) expanded_more_cands: HashSet<String>,
    pub(crate) expanded_more_pairs: HashSet<String>,
    pub(crate) expanded_file_cands: HashSet<String>,
    pub(crate) ab_diff: Option<(String, Vec<WorldlineChangedFile>)>,
    pub(crate) patch_preview: Option<(String, String)>,
    pub(crate) file_diff_preview: Option<(String, String)>,
    pub(crate) challenge_input: TextEdit,
    pub(crate) evidence_profile: EvidenceProfile,
    pub(crate) evidence_by_cmp: BTreeMap<String, EvidenceVerdict>,
    pub(crate) pending_mine_override: Option<(String, WorldlineLabel)>,
    pub(crate) evaluating_cmp: Option<String>,
    pub(crate) busy_op: Option<String>,
    pub(crate) pending_promote_lease: Option<WriteLeaseId>,
    pub(crate) bg_op_rx: Option<mpsc::Receiver<WorldlineBgOutcome>>,
    pub(crate) bg_evidence_rx:
        Option<mpsc::Receiver<(WorldlineManager, Result<EvidenceVerdict, String>)>>,
    pub(crate) bg_retention_rx: Option<mpsc::Receiver<crate::bg_ops::BgSearchResult>>,
    pub(crate) recovery_notified: bool,
}

impl Default for WorldlinesUiState {
    fn default() -> Self {
        Self {
            active_tab: None,
            composer_open: false,
            expanded_more_cands: HashSet::new(),
            expanded_more_pairs: HashSet::new(),
            expanded_file_cands: HashSet::new(),
            ab_diff: None,
            patch_preview: None,
            file_diff_preview: None,
            challenge_input: TextEdit::new(""),
            evidence_profile: EvidenceProfile::default(),
            evidence_by_cmp: BTreeMap::new(),
            pending_mine_override: None,
            evaluating_cmp: None,
            busy_op: None,
            pending_promote_lease: None,
            bg_op_rx: None,
            bg_evidence_rx: None,
            bg_retention_rx: None,
            recovery_notified: false,
        }
    }
}

impl AppState {
    pub(crate) fn worldlines_data_dir(&self) -> PathBuf {
        self.worldlines
            .worlds_root()
            .parent()
            .unwrap_or_else(|| self.worldlines.worlds_root())
            .to_path_buf()
    }

    pub(crate) fn merge_worldlines_manager(&mut self, mut updated: WorldlineManager) {
        // Preserve live terminal-id associations owned by the UI thread.
        let term_links: Vec<(String, WorldlineLabel, String)> = self
            .worldlines
            .comparisons()
            .into_iter()
            .flat_map(|c| {
                let mut out = Vec::new();
                if let Some(tid) = &c.candidate_a.terminal_id {
                    out.push((c.id.clone(), WorldlineLabel::A, tid.clone()));
                }
                if let Some(tid) = &c.candidate_b.terminal_id {
                    out.push((c.id.clone(), WorldlineLabel::B, tid.clone()));
                }
                out
            })
            .collect();
        for (cid, label, tid) in term_links {
            updated.set_candidate_terminal(&cid, label, tid);
        }
        self.worldlines = updated;
    }

    pub(crate) fn open_worldlines_panel(&mut self) {
        self.set_right_pane(RightPane::Worldlines);
        self.terminal_fullscreen = false;
        self.active_pane = ActivePane::Editor;
    }

    pub(crate) fn close_worldlines_panel(&mut self) {
        self.close_right_pane_completely();
    }

    pub(crate) fn active_agent_session_bundle_dir(&self) -> Option<std::path::PathBuf> {
        self.terminals.active_tab().and_then(|t| match &t.kind {
            TerminalTabKind::Agent {
                session_file: Some(path),
                ..
            } => {
                if path
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                    == Some("current")
                {
                    path.parent()
                        .and_then(std::path::Path::parent)
                        .map(std::path::Path::to_path_buf)
                } else {
                    Some(path.clone())
                }
            }
            _ => None,
        })
    }

    pub(crate) fn fork_worldline_for_active_project(&mut self) {
        self.fork_worldline_for_active_project_through(None, std::collections::BTreeMap::new());
    }

    pub(crate) fn fork_worldline_for_active_project_through(
        &mut self,
        through_seq: Option<u64>,
        moment_files: std::collections::BTreeMap<String, Option<String>>,
    ) {
        if self.worldlines_ui.busy_op.is_some() {
            return;
        }
        let Some(root) = self.active_root() else {
            self.push_toast(
                crate::notifications::ToastTone::Warning,
                "Open a Git project folder before forking",
            );
            return;
        };
        let active_session = self.active_agent_session_bundle_dir();
        if let Some(wake) = self.bg_wake.clone() {
            let ddir = self.worldlines_data_dir();
            let (tx, rx) = mpsc::channel();
            self.worldlines_ui.busy_op = Some("Forking worldline pair…".into());
            self.worldlines_ui.bg_op_rx = Some(rx);
            std::thread::spawn(move || {
                let mut mgr = WorldlineManager::new(ddir);
                let result = mgr
                    .fork_comparison(&root, active_session.as_deref(), through_seq)
                    .and_then(|cmp| {
                        if moment_files.is_empty() {
                            return Ok(cmp);
                        }
                        apply_moment_files_to_comparison(&mut mgr, &cmp, &moment_files)?;
                        mgr.comparison(&cmp.id)
                            .cloned()
                            .ok_or_else(|| "forked worldline missing after refresh".to_string())
                    });
                let _ = tx.send(WorldlineBgOutcome::Fork {
                    manager: mgr,
                    result,
                });
                wake();
            });
            return;
        }
        let result = self
            .worldlines
            .fork_comparison(&root, active_session.as_deref(), through_seq)
            .and_then(|cmp| {
                if moment_files.is_empty() {
                    return Ok(cmp);
                }
                apply_moment_files_to_comparison(&mut self.worldlines, &cmp, &moment_files)?;
                self.worldlines
                    .comparison(&cmp.id)
                    .cloned()
                    .ok_or_else(|| "forked worldline missing after refresh".to_string())
            });
        match result {
            Ok(_cmp) => {
                self.worldlines_ui.composer_open = false;
                self.worldlines_ui.active_tab = Some(WorldlinesTab::Pairs);
                self.open_worldlines_panel();
            }
            Err(err) => {
                self.push_toast(crate::notifications::ToastTone::Error, err);
            }
        }
    }

    pub(crate) fn refresh_worldlines_for_active_project(&mut self) {
        if self.worldlines_ui.busy_op.is_some() {
            return;
        }
        let Some(root) = self.active_root() else {
            return;
        };
        let ids: Vec<String> = self
            .worldlines
            .comparisons_for_project(&root)
            .into_iter()
            .map(|c| c.id.clone())
            .collect();
        if let Some(wake) = self.bg_wake.clone() {
            let ddir = self.worldlines_data_dir();
            let (tx, rx) = mpsc::channel();
            self.worldlines_ui.busy_op = Some("Refreshing worldlines…".into());
            self.worldlines_ui.bg_op_rx = Some(rx);
            std::thread::spawn(move || {
                let mut mgr = WorldlineManager::new(ddir);
                for id in ids {
                    let _ = mgr.refresh_comparison(&id);
                }
                let _ = tx.send(WorldlineBgOutcome::Refresh { manager: mgr });
                wake();
            });
            return;
        }
        for id in ids {
            let _ = self.worldlines.refresh_comparison(&id);
        }
    }

    pub(crate) fn compare_worldline_ab(&mut self, cmp_id: &str) {
        if let Some(wake) = self.bg_wake.clone() {
            if self.worldlines_ui.busy_op.is_some() {
                return;
            }
            let ddir = self.worldlines_data_dir();
            let cid = cmp_id.to_string();
            let (tx, rx) = mpsc::channel();
            self.worldlines_ui.busy_op = Some("Comparing A ⇄ B…".into());
            self.worldlines_ui.bg_op_rx = Some(rx);
            std::thread::spawn(move || {
                let mut mgr = WorldlineManager::new(ddir);
                let result = mgr.diff_ab(&cid);
                let _ = tx.send(WorldlineBgOutcome::CompareAb {
                    manager: mgr,
                    cmp_id: cid,
                    result,
                });
                wake();
            });
            return;
        }
        match self.worldlines.diff_ab(cmp_id) {
            Ok(files) => {
                self.worldlines_ui.ab_diff = Some((cmp_id.to_string(), files));
                self.worldlines_ui.active_tab = Some(WorldlinesTab::Compare);
            }
            Err(err) => self.push_toast(
                crate::notifications::ToastTone::Error,
                format!("Compare A ⇄ B failed: {err}"),
            ),
        }
    }

    pub(crate) fn suggest_commit_for_worldline(
        &mut self,
        comparison_id: &str,
        label: WorldlineLabel,
    ) {
        if let Some(wake) = self.bg_wake.clone() {
            if self.worldlines_ui.busy_op.is_some() {
                return;
            }
            let ddir = self.worldlines_data_dir();
            let cid = comparison_id.to_string();
            let (tx, rx) = mpsc::channel();
            self.worldlines_ui.busy_op = Some("Preparing commit diff…".into());
            self.worldlines_ui.bg_op_rx = Some(rx);
            std::thread::spawn(move || {
                let mut mgr = WorldlineManager::new(ddir);
                let _ = mgr.refresh_comparison(&cid);
                let files = collect_commit_diff_files(&mgr, &cid, label);
                let _ = tx.send(WorldlineBgOutcome::SuggestCommit {
                    manager: mgr,
                    title: format!("Candidate {}", label.as_str()),
                    files,
                });
                wake();
            });
            return;
        }
        let _ = self.worldlines.refresh_comparison(comparison_id);
        let files = collect_commit_diff_files(&self.worldlines, comparison_id, label);
        if files.is_empty() && self.worldlines.comparison(comparison_id).is_none() {
            return;
        }
        self.open_commit_modal_for_files(format!("Candidate {}", label.as_str()), files);
    }

    pub(crate) fn export_worldline_patch(&mut self, cmp_id: &str, label: WorldlineLabel) {
        if let Some(wake) = self.bg_wake.clone() {
            if self.worldlines_ui.busy_op.is_some() {
                return;
            }
            let ddir = self.worldlines_data_dir();
            let cid = cmp_id.to_string();
            let (tx, rx) = mpsc::channel();
            self.worldlines_ui.busy_op = Some("Exporting patch…".into());
            self.worldlines_ui.bg_op_rx = Some(rx);
            std::thread::spawn(move || {
                let mut mgr = WorldlineManager::new(ddir);
                let result = mgr.export_patch(&cid, label);
                let _ = tx.send(WorldlineBgOutcome::ExportPatch {
                    manager: mgr,
                    cmp_id: cid,
                    label,
                    result,
                });
                wake();
            });
            return;
        }
        match self.worldlines.export_patch(cmp_id, label) {
            Ok(patch) => {
                let title = format!("{cmp_id} · Candidate {}", label.as_str());
                let body = if patch.trim().is_empty() {
                    "(no changes relative to fork base)".to_string()
                } else {
                    patch
                };
                self.worldlines_ui.patch_preview = Some((title, body));
                self.worldlines_ui.active_tab = Some(WorldlinesTab::Compare);
            }
            Err(err) => self.push_toast(
                crate::notifications::ToastTone::Error,
                format!("Export patch failed: {err}"),
            ),
        }
    }

    pub(crate) fn promote_worldline_candidate(&mut self, cmp_id: &str, label: WorldlineLabel) {
        if self.worldlines_ui.busy_op.is_some() {
            return;
        }
        let Some(root) = self.active_root() else {
            return;
        };
        let mine_paths: BTreeSet<String> = self
            .workspace
            .active_project()
            .map(|p| p.mine_paths.iter().cloned().collect())
            .unwrap_or_default();
        let allow_mine =
            self.worldlines_ui.pending_mine_override.as_ref() == Some(&(cmp_id.to_string(), label));
        let lease = match self.leases.acquire(&root, "worldline-promote") {
            Ok(l) => l,
            Err(err) => {
                self.push_toast(crate::notifications::ToastTone::Error, err.to_string());
                return;
            }
        };
        if let Some(wake) = self.bg_wake.clone() {
            let ddir = self.worldlines_data_dir();
            let cid = cmp_id.to_string();
            let (tx, rx) = mpsc::channel();
            self.worldlines_ui.pending_promote_lease = Some(lease);
            self.worldlines_ui.busy_op = Some(format!("Promoting Candidate {}…", label.as_str()));
            self.worldlines_ui.bg_op_rx = Some(rx);
            std::thread::spawn(move || {
                let mut mgr = WorldlineManager::new(ddir);
                let result = mgr.promote_candidate_checked(&cid, label, &mine_paths, allow_mine);
                let _ = tx.send(WorldlineBgOutcome::Promote {
                    manager: mgr,
                    root,
                    cmp_id: cid,
                    label,
                    result,
                });
                wake();
            });
            return;
        }
        let res = self
            .worldlines
            .promote_candidate_checked(cmp_id, label, &mine_paths, allow_mine);
        self.leases.release(&lease);
        self.apply_promote_worldline_result(&root, cmp_id, label, res);
    }

    pub(crate) fn apply_promote_worldline_result(
        &mut self,
        root: &std::path::Path,
        cmp_id: &str,
        label: WorldlineLabel,
        res: Result<PromoteOutcome, String>,
    ) {
        match res {
            Ok(outcome) => {
                self.worldlines_ui.pending_mine_override = None;
                let target_key = self
                    .workspace
                    .projects()
                    .iter()
                    .find(|p| p.root == root)
                    .map(|p| p.storage_key.clone());
                let updates: Vec<(String, Option<String>)> = outcome
                    .applied_files
                    .iter()
                    .map(|item| {
                        (
                            item.rel_path.clone(),
                            WorkspaceManager::read_text_file(root, &item.rel_path).ok(),
                        )
                    })
                    .collect();
                if let Some(key) = target_key {
                    let target_editor = if self.editor_project_key == key {
                        Some(&mut self.editor)
                    } else {
                        self.project_editors.get_mut(&key)
                    };
                    if let Some(editor) = target_editor {
                        for (rel_path, text) in &updates {
                            if let Some(body) = text {
                                editor.apply_disk_change(rel_path, body);
                            } else {
                                editor.apply_disk_deleted(rel_path);
                            }
                        }
                    }
                }
                self.refresh_tree();
                self.verify
                    .invalidate_all("Promoted worldline candidate into primary workspace.");
                self.push_success_toast(format!(
                    "Promoted Candidate {} ({} file(s) updated)",
                    outcome.label.as_str(),
                    outcome.applied_files.len()
                ));
            }
            Err(err) => {
                if err.contains("Mine-protected") {
                    self.worldlines_ui.pending_mine_override = Some((cmp_id.to_string(), label));
                    self.push_toast(crate::notifications::ToastTone::Warning, err);
                } else {
                    self.push_toast(crate::notifications::ToastTone::Error, err);
                }
            }
        }
    }

    pub(crate) fn discard_worldline(&mut self, cmp_id: &str) {
        if self.worldlines_ui.busy_op.is_some() {
            return;
        }
        if let Some(wake) = self.bg_wake.clone() {
            let ddir = self.worldlines_data_dir();
            let cid = cmp_id.to_string();
            let (tx, rx) = mpsc::channel();
            self.worldlines_ui.busy_op = Some(format!("Discarding worldline {cmp_id}…"));
            self.worldlines_ui.bg_op_rx = Some(rx);
            std::thread::spawn(move || {
                let mut mgr = WorldlineManager::new(ddir);
                let result = mgr.discard_comparison(&cid);
                let _ = tx.send(WorldlineBgOutcome::Discard {
                    manager: mgr,
                    cmp_id: cid,
                    result,
                });
                wake();
            });
            return;
        }
        let res = self.worldlines.discard_comparison(cmp_id);
        self.apply_discard_worldline_result(cmp_id, res);
    }

    pub(crate) fn apply_discard_worldline_result(&mut self, cmp_id: &str, res: Result<(), String>) {
        match res {
            Ok(()) => {
                if self
                    .worldlines_ui
                    .ab_diff
                    .as_ref()
                    .is_some_and(|(id, _)| id == cmp_id)
                {
                    self.worldlines_ui.ab_diff = None;
                }
                if self
                    .worldlines_ui
                    .pending_mine_override
                    .as_ref()
                    .is_some_and(|(id, _)| id == cmp_id)
                {
                    self.worldlines_ui.pending_mine_override = None;
                }
                self.worldlines_ui.evidence_by_cmp.remove(cmp_id);
                self.worldlines_ui.expanded_more_pairs.remove(cmp_id);
                let prefix = format!("{cmp_id}:");
                self.worldlines_ui
                    .expanded_more_cands
                    .retain(|k| !k.starts_with(&prefix));
                self.worldlines_ui
                    .expanded_file_cands
                    .retain(|k| !k.starts_with(&prefix));
                self.worldlines_ui.patch_preview = None;
                self.worldlines_ui.file_diff_preview = None;
            }
            Err(err) => self.push_toast(
                crate::notifications::ToastTone::Error,
                format!("Discard failed: {err}"),
            ),
        }
    }

    pub(crate) fn open_worldline_terminal(&mut self, cmp_id: &str, label: WorldlineLabel) {
        if let Some(existing_tid) = self
            .worldlines
            .comparison(cmp_id)
            .and_then(|c| c.candidate(label).terminal_id.clone())
            && let Some(tab_idx) = self
                .terminals
                .tabs
                .iter()
                .position(|t| t.id == existing_tid && t.exited_code.is_none())
        {
            self.activate_terminal_tab(tab_idx);
            self.show_terminal = true;
            self.active_pane = ActivePane::Terminal;
            return;
        }
        let Some((primary_root, sibling_root, cand_root, session_dir)) =
            self.worldlines.comparison(cmp_id).map(|c| {
                let cand = c.candidate(label);
                let sibling = c.candidate(match label {
                    WorldlineLabel::A => WorldlineLabel::B,
                    WorldlineLabel::B => WorldlineLabel::A,
                });
                (
                    c.primary_root.clone(),
                    sibling.root.clone(),
                    cand.root.clone(),
                    cand.session_dir.clone(),
                )
            })
        else {
            return;
        };
        let mut extra_env = vec![
            (
                selt_shared::subagent_wire::WORLDLINE_CANDIDATE_ENV.to_string(),
                "1".to_string(),
            ),
            (
                "SELT_WORLDLINE_LABEL".to_string(),
                label.as_str().to_string(),
            ),
        ];
        if let Some(sdir) = &session_dir {
            extra_env.push((
                "SELT_WORLDLINE_SESSION_DIR".to_string(),
                sdir.to_string_lossy().into_owned(),
            ));
            extra_env.push((
                "SELT_CORE_SESSION_DIR".to_string(),
                sdir.to_string_lossy().into_owned(),
            ));
            extra_env.push(("SELT_CORE_RESUME".to_string(), "1".to_string()));
        }
        let shell = default_shell();
        let spawn_res = {
            #[cfg(target_os = "macos")]
            {
                let sandbox_bin = "/usr/bin/sandbox-exec";
                if std::path::Path::new(sandbox_bin).is_file() {
                    let profile = selt_runtime::candidate_sandbox::build_candidate_seatbelt_profile_with_denies(
                        &cand_root,
                        &[primary_root, sibling_root],
                        true,
                    );
                    let mut args = vec!["-p".to_string(), profile, shell.clone()];
                    args.extend(selt_runtime::terminal::interactive_shell_args(&shell));
                    self.terminals.spawn_command_with_env(
                        format!("Candidate {}", label.as_str()),
                        sandbox_bin.to_string(),
                        args,
                        cand_root,
                        extra_env,
                    )
                } else {
                    self.terminals
                        .spawn_shell_path_with_env(cand_root, shell, extra_env)
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = (primary_root, sibling_root);
                self.terminals
                    .spawn_shell_path_with_env(cand_root, shell, extra_env)
            }
        };
        match spawn_res {
            Ok(tid) => {
                self.worldlines.set_candidate_terminal(cmp_id, label, tid);
                self.show_terminal = true;
                self.active_pane = ActivePane::Terminal;
            }
            Err(err) => self.push_toast(
                crate::notifications::ToastTone::Error,
                format!("Terminal spawn failed: {err}"),
            ),
        }
    }
}

fn file_status_color(status: WorldlineFileStatus, p: SeltPalette) -> Color {
    match status {
        WorldlineFileStatus::Created => p.green,
        WorldlineFileStatus::Modified => p.accent,
        WorldlineFileStatus::Deleted => p.red,
    }
}

fn underline_tab(
    key: &'static str,
    label: &'static str,
    count: Option<usize>,
    active: bool,
    p: SeltPalette,
    tab: WorldlinesTab,
) -> El {
    let a11y_label = match count {
        Some(n) => format!("{label} ({n})"),
        None => label.to_string(),
    };
    let mut tab_el = row()
        .key(key)
        .role("tab")
        .label(a11y_label)
        .focusable(true)
        .h(32.0)
        .shrink_by(0.0)
        .center_y()
        .gap(6.0)
        .cursor(Cursor::Pointer)
        .border_sides(
            [0.0, 0.0, 2.0, 0.0],
            if active { p.accent } else { Color::TRANSPARENT },
        )
        .on_press(move |s: &mut AppState| {
            s.worldlines_ui.active_tab = Some(tab);
        })
        .child(
            text(label)
                .font(TextStyle::new(12.0, if active { 600.0 } else { 500.0 }))
                .color(if active { p.text } else { p.text_dim })
                .a11y_hidden(),
        );
    if let Some(n) = count {
        tab_el = tab_el.child(
            el().px(6.0)
                .py(1.0)
                .radius(999.0)
                .shrink_by(0.0)
                .fill(if active {
                    p.accent.alpha(0.16)
                } else {
                    p.bg_raised
                })
                .child(
                    text(n.to_string())
                        .font(TextStyle::new(11.0, 500.0).mono())
                        .color(if active { p.accent } else { p.text_dim })
                        .a11y_hidden(),
                ),
        );
    }
    tab_el
}

#[allow(clippy::too_many_arguments)]
fn candidate_card(
    cmp_id: &str,
    idx: usize,
    cand: &CandidateInfo,
    promoted: Option<WorldlineLabel>,
    recommended_winner: Option<WorldlineLabel>,
    mine_override_armed: bool,
    more_open: bool,
    files_open: bool,
    mono: TextStyle,
    p: SeltPalette,
) -> El {
    let label = cand.label;
    let tag = label.as_str().to_ascii_lowercase();
    let cand_key = format!("{cmp_id}:{tag}");
    let is_promoted = promoted == Some(label);
    let is_recommended = !is_promoted && recommended_winner == Some(label);
    let is_winner = is_promoted || is_recommended;
    let id_open = cmp_id.to_string();
    let id_prom = cmp_id.to_string();
    let id_exp = cmp_id.to_string();
    let id_bundle = cmp_id.to_string();
    let id_commit = cmp_id.to_string();
    let toggle_more_key = cand_key.clone();
    let toggle_files_key = cand_key;

    let files_count = cand.changed_files.len();
    let files_chip_label = format!(
        "{files_count} {} {}",
        if files_count == 1 { "file" } else { "files" },
        if files_open { "▴" } else { "▾" }
    );

    let cand_title = text(format!("Candidate {}", label.as_str()))
        .font(TextStyle::new(12.5, 500.0))
        .color(if is_winner { p.green } else { p.text })
        .min_w(0.0)
        .truncate();
    let cand_badge = if is_promoted {
        el().key(format!("worldline-cand-badge-{tag}-{idx}"))
            .px(6.0)
            .py(2.0)
            .radius(999.0)
            .shrink_by(0.0)
            .fill(p.green.alpha(0.12))
            .child(
                text("Promoted")
                    .font(TextStyle::new(11.0, 500.0))
                    .color(p.green),
            )
    } else if is_recommended {
        el().key(format!("worldline-cand-badge-{tag}-{idx}"))
            .px(6.0)
            .py(2.0)
            .radius(999.0)
            .shrink_by(0.0)
            .fill(p.green.alpha(0.12))
            .child(
                text("Recommended")
                    .font(TextStyle::new(11.0, 500.0))
                    .color(p.green),
            )
    } else {
        el().key(format!("worldline-cand-badge-{tag}-{idx}"))
            .shrink_by(0.0)
    };
    let cand_files_btn = el()
        .key(format!("worldline-cand-files-{tag}-{idx}"))
        .role("button")
        .label(format!(
            "Toggle changed files for Candidate {}",
            label.as_str()
        ))
        .focusable(true)
        .h(22.0)
        .px(8.0)
        .w_fit()
        .shrink_by(0.0)
        .center()
        .radius(5.0)
        .cursor(Cursor::Pointer)
        .fill(if files_open { p.bg_hover } else { p.bg_raised })
        .hover(p.bg_hover)
        .on_press(move |s: &mut AppState| {
            if !s
                .worldlines_ui
                .expanded_file_cands
                .remove(&toggle_files_key)
            {
                s.worldlines_ui
                    .expanded_file_cands
                    .insert(toggle_files_key.clone());
            }
        })
        .child(
            text(files_chip_label)
                .font(TextStyle::new(11.0, 500.0).mono())
                .color(if files_open { p.text } else { p.text_dim })
                .a11y_hidden(),
        );
    let cand_header = row()
        .w_full()
        .min_w(0.0)
        .center_y()
        .justify_between()
        .gap(6.0)
        .flex_wrap()
        .child(
            row()
                .min_w(0.0)
                .center_y()
                .gap(6.0)
                .flex_wrap()
                .child(cand_title)
                .child(cand_badge),
        )
        .child(cand_files_btn);
    let mut card = col()
        .key(format!("worldline-cand-{tag}-{idx}"))
        .grow(1.0)
        .min_w(0.0)
        .px(12.0)
        .py(10.0)
        .gap(8.0)
        .radius(radius::MD)
        .continuous_corners()
        .fill(if is_winner { p.green.alpha(0.03) } else { p.bg })
        .border(
            1.0,
            if is_winner {
                p.green.alpha(0.35)
            } else {
                p.border.alpha(0.55)
            },
        )
        .child(cand_header)
        .child(
            row()
                .w_full()
                .min_w(0.0)
                .center_y()
                .gap(6.0)
                .flex_wrap()
                .child(action_pill(
                    format!("worldline-open-{tag}-{idx}"),
                    "Open",
                    ButtonStyle::Secondary,
                    p,
                    move |s| s.open_worldline_terminal(&id_open, label),
                ))
                .child(action_pill(
                    format!("worldline-promote-{tag}-{idx}"),
                    if mine_override_armed {
                        format!("Override Mine · Promote {}", label.as_str())
                    } else {
                        format!("Promote {}", label.as_str())
                    },
                    if mine_override_armed {
                        ButtonStyle::Tinted(p.yellow)
                    } else {
                        ButtonStyle::Tinted(p.green)
                    },
                    p,
                    move |s| s.promote_worldline_candidate(&id_prom, label),
                ))
                .child(action_pill(
                    format!("worldline-cand-more-{tag}-{idx}"),
                    if more_open { "More ▴" } else { "More ▾" },
                    ButtonStyle::Ghost,
                    p,
                    move |s| {
                        if !s.worldlines_ui.expanded_more_cands.remove(&toggle_more_key) {
                            s.worldlines_ui
                                .expanded_more_cands
                                .insert(toggle_more_key.clone());
                        }
                    },
                )),
        );

    if more_open {
        card = card
            .child(
                el().key(format!("worldline-cand-more-div-{tag}-{idx}"))
                    .w_full()
                    .h(1.0)
                    .fill(p.border.alpha(0.45)),
            )
            .child(
                row()
                    .key(format!("worldline-cand-more-drawer-{tag}-{idx}"))
                    .w_full()
                    .min_w(0.0)
                    .center_y()
                    .gap(4.0)
                    .flex_wrap()
                    .child(action_pill(
                        format!("worldline-export-{tag}-{idx}"),
                        "Patch",
                        ButtonStyle::Ghost,
                        p,
                        move |s| s.export_worldline_patch(&id_exp, label),
                    ))
                    .child(action_pill(
                        format!("worldline-bundle-{tag}-{idx}"),
                        "Bundle",
                        ButtonStyle::Ghost,
                        p,
                        move |s| s.export_worldline_bundle(&id_bundle, label),
                    ))
                    .child(action_pill(
                        format!("worldline-commit-{tag}-{idx}"),
                        "Commit Msg",
                        ButtonStyle::Ghost,
                        p,
                        move |s| s.suggest_commit_for_worldline(&id_commit, label),
                    )),
            );
    }

    if files_open {
        let mut file_list = col()
            .key(format!("worldline-cand-filelist-{tag}-{idx}"))
            .w_full()
            .gap(2.0)
            .pt(2.0);
        if cand.changed_files.is_empty() {
            file_list = file_list.child(
                text("No changes from base yet.")
                    .font(mono)
                    .color(p.text_dim),
            );
        } else {
            for (fidx, f) in cand.changed_files.iter().take(20).enumerate() {
                let cid_click = cmp_id.to_string();
                let rel_click = f.rel_path.clone();
                file_list = file_list.child(
                    row()
                        .key(format!("worldline-file-diff-{tag}-{idx}-{fidx}"))
                        .role("button")
                        .label(format!("Diff {}", f.rel_path))
                        .focusable(true)
                        .w_full()
                        .px(6.0)
                        .py(4.0)
                        .gap(6.0)
                        .radius(radius::SM)
                        .cursor(Cursor::Pointer)
                        .hover(p.bg_hover)
                        .on_press(move |s: &mut AppState| {
                            s.preview_worldline_file_diff(&cid_click, label, &rel_click);
                        })
                        .child(
                            el().px(5.0)
                                .py(1.0)
                                .radius(4.0)
                                .shrink_by(0.0)
                                .fill(file_status_color(f.status, p).alpha(0.14))
                                .child(
                                    text(f.status.badge())
                                        .font(TextStyle::new(10.5, 600.0).mono())
                                        .color(file_status_color(f.status, p))
                                        .a11y_hidden(),
                                ),
                        )
                        .child(
                            text(f.rel_path.clone())
                                .font(mono)
                                .color(p.text.alpha(0.92))
                                .truncate()
                                .a11y_hidden(),
                        ),
                );
            }
        }
        card = card.child(file_list);
    }
    card
}

#[allow(clippy::too_many_arguments)]
fn pair_card(
    idx: usize,
    cmp: &WorldlineComparison,
    recommended_winner: Option<WorldlineLabel>,
    evaluating: bool,
    pending_mine_override: Option<&(String, WorldlineLabel)>,
    pair_more_open: bool,
    a_more_open: bool,
    b_more_open: bool,
    a_files_open: bool,
    b_files_open: bool,
    tier: RightPaneTier,
    mono: TextStyle,
    p: SeltPalette,
) -> El {
    let id_cmp = cmp.id.clone();
    let id_ev = cmp.id.clone();
    let id_dis = cmp.id.clone();
    let id_more = cmp.id.clone();
    let pair_title = row()
        .min_w(0.0)
        .center_y()
        .gap(8.0)
        .child(
            text(cmp.id.clone())
                .font(TextStyle::new(12.5, 600.0).mono())
                .color(p.accent)
                .shrink_by(0.0),
        )
        .child(
            text(
                cmp.challenge_prompt
                    .as_deref()
                    .unwrap_or(WORLDLINE_PAIR_ROLES_LINE),
            )
            .font(TextStyle::new(12.0, 400.0))
            .color(p.text_dim.alpha(0.72))
            .grow(1.0)
            .min_w(0.0)
            .truncate(),
        );
    let pair_actions = row()
        .max_w_full()
        .min_w(0.0)
        .center_y()
        .gap(6.0)
        .flex_wrap()
        .child(action_pill(
            format!("worldline-compare-ab-{idx}"),
            "Compare A ⇄ B",
            ButtonStyle::Secondary,
            p,
            move |s| s.compare_worldline_ab(&id_cmp),
        ))
        .child(action_pill(
            format!("worldline-evidence-btn-{idx}"),
            if evaluating {
                "Evaluating…"
            } else {
                "Evidence"
            },
            ButtonStyle::Ghost,
            p,
            move |s| {
                if !evaluating {
                    s.evaluate_worldline_evidence_action(&id_ev);
                }
            },
        ))
        .child(action_pill(
            format!("worldline-pair-more-{idx}"),
            "•••",
            ButtonStyle::Ghost,
            p,
            move |s| {
                if !s.worldlines_ui.expanded_more_pairs.remove(&id_more) {
                    s.worldlines_ui.expanded_more_pairs.insert(id_more.clone());
                }
            },
        ));
    let pair_header = if tier.is_wide() {
        row()
            .w_full()
            .min_w(0.0)
            .px(14.0)
            .py(11.0)
            .center_y()
            .gap(8.0)
            .child(pair_title.grow(1.0))
            .child(pair_actions)
    } else {
        col()
            .w_full()
            .min_w(0.0)
            .px(12.0)
            .py(10.0)
            .gap(8.0)
            .child(pair_title.w_full())
            .child(row().w_full().min_w(0.0).flex_wrap().child(pair_actions))
    };
    let mut card = hairline_container(p)
        .key(format!("worldline-pair-{idx}"))
        .child(pair_header);
    if pair_more_open {
        card = card
            .child(
                el().key(format!("worldline-pair-more-div-{idx}"))
                    .w_full()
                    .h(1.0)
                    .fill(p.border.alpha(0.45)),
            )
            .child(
                row()
                    .key(format!("worldline-pair-more-row-{idx}"))
                    .w_full()
                    .px(14.0)
                    .py(8.0)
                    .center_y()
                    .child(spacer())
                    .child(action_pill(
                        format!("worldline-discard-{idx}"),
                        "Discard",
                        ButtonStyle::Tinted(p.red),
                        p,
                        move |s| s.discard_worldline(&id_dis),
                    )),
            );
    }
    let cand_container = if tier.is_wide() {
        row().w_full().min_w(0.0).padding(12.0).gap(10.0)
    } else {
        col().w_full().min_w(0.0).padding(10.0).gap(8.0)
    };
    card = card
        .child(
            el().key(format!("worldline-pair-body-div-{idx}"))
                .w_full()
                .h(1.0)
                .fill(p.border.alpha(0.45)),
        )
        .child(
            cand_container
                .child(candidate_card(
                    &cmp.id,
                    idx,
                    &cmp.candidate_a,
                    cmp.promoted,
                    recommended_winner,
                    pending_mine_override
                        .is_some_and(|(id, lbl)| id == &cmp.id && *lbl == WorldlineLabel::A),
                    a_more_open,
                    a_files_open,
                    mono,
                    p,
                ))
                .child(candidate_card(
                    &cmp.id,
                    idx,
                    &cmp.candidate_b,
                    cmp.promoted,
                    recommended_winner,
                    pending_mine_override
                        .is_some_and(|(id, lbl)| id == &cmp.id && *lbl == WorldlineLabel::B),
                    b_more_open,
                    b_files_open,
                    mono,
                    p,
                )),
        );
    card
}

pub(crate) fn worldlines_pane(state: &AppState, p: SeltPalette) -> El {
    let mono = TextStyle::new(12.0, 400.0).mono();
    let tier = state.right_pane_tier();
    let is_compact = tier.is_compact();
    let pairs: Vec<&WorldlineComparison> = match state.active_root() {
        Some(root) => state.worldlines.comparisons_for_project(&root),
        None => Vec::new(),
    };
    let subtitle = if pairs.is_empty() {
        "Ready".to_string()
    } else {
        format!("{} active", pairs.len())
    };
    let active_tab = state
        .worldlines_ui
        .active_tab
        .unwrap_or(WorldlinesTab::Pairs);
    let show_composer = pairs.is_empty() || state.worldlines_ui.composer_open;
    let compare_count = state
        .worldlines_ui
        .ab_diff
        .as_ref()
        .map(|(_, files)| files.len())
        .or_else(|| {
            (state.worldlines_ui.file_diff_preview.is_some()
                || state.worldlines_ui.patch_preview.is_some())
            .then_some(1)
        })
        .unwrap_or(0);

    let title_group = row()
        .h(28.0)
        .min_w(0.0)
        .shrink_by(1.0)
        .center_y()
        .gap(6.0)
        .child(
            text("Worldlines")
                .font(TextStyle::new(13.0, 600.0))
                .color(p.text)
                .shrink_by(0.0),
        )
        .child(
            text("·")
                .font(TextStyle::new(12.0, 400.0))
                .color(p.text_dim.alpha(0.55))
                .shrink_by(0.0),
        )
        .child(
            text(subtitle)
                .font(TextStyle::new(12.0, 400.0))
                .color(p.text_dim)
                .min_w(0.0)
                .shrink_by(1.0)
                .truncate(),
        );

    let mut header_actions = row().min_w(0.0).center_y().gap(6.0).flex_wrap();
    if !pairs.is_empty() {
        header_actions = header_actions.child(action_pill(
            "worldlines-refresh-btn",
            "Refresh",
            ButtonStyle::Ghost,
            p,
            |s| s.refresh_worldlines_for_active_project(),
        ));
    }

    let toggle_is_close = show_composer && !pairs.is_empty();
    header_actions = header_actions.child(action_pill(
        "worldlines-new-toggle",
        if toggle_is_close {
            "Close Form"
        } else {
            "+ New A/B"
        },
        if toggle_is_close {
            ButtonStyle::Secondary
        } else {
            ButtonStyle::Primary
        },
        p,
        |s| s.worldlines_ui.composer_open = !s.worldlines_ui.composer_open,
    ));
    let header = row()
        .key("worldlines-header")
        .w_full()
        .min_w(0.0)
        .min_h(42.0)
        .px(if is_compact { 10.0 } else { 14.0 })
        .py(7.0)
        .items_start()
        .gap(8.0)
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
        .child(
            row()
                .grow(1.0)
                .min_w(0.0)
                .center_y()
                .justify_between()
                .gap(6.0)
                .flex_wrap()
                .child(title_group)
                .child(header_actions),
        )
        .child(el().h(28.0).center().shrink_by(0.0).child(panel_close_btn(
            "worldlines-back",
            "Close Worldlines",
            p,
            |s, tx| {
                s.close_worldlines_panel();
                s.focus_terminal_if_visible(tx);
            },
        )));

    let subtabs = row()
        .key("worldlines-subtabs")
        .w_full()
        .min_w(0.0)
        .min_h(36.0)
        .px(12.0)
        .center_y()
        .gap(if is_compact { 12.0 } else { 18.0 })
        .flex_wrap()
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border)
        .child(underline_tab(
            "worldlines-tab-pairs",
            "Pairs",
            Some(pairs.len()),
            active_tab == WorldlinesTab::Pairs,
            p,
            WorldlinesTab::Pairs,
        ))
        .child(underline_tab(
            "worldlines-tab-compare",
            "Compare",
            Some(compare_count),
            active_tab == WorldlinesTab::Compare,
            p,
            WorldlinesTab::Compare,
        ))
        .child(underline_tab(
            "worldlines-tab-evidence",
            "Evidence",
            None,
            active_tab == WorldlinesTab::Evidence,
            p,
            WorldlinesTab::Evidence,
        ));

    let mut body = col()
        .key("worldlines-body")
        .w_full()
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .padding(if is_compact { 10.0 } else { 16.0 })
        .gap(12.0)
        .scroll(ScrollSpec::default());

    if let Some(busy_msg) = &state.worldlines_ui.busy_op {
        body = body.child(
            row()
                .key("worldlines-busy-banner")
                .w_full()
                .px(14.0)
                .py(10.0)
                .center_y()
                .gap(8.0)
                .radius(radius::MD)
                .continuous_corners()
                .clip_rounded(radius::MD)
                .fill(p.accent.alpha(0.06))
                .border(1.0, p.accent.alpha(0.35))
                .child(
                    text(busy_msg.clone())
                        .w_full()
                        .min_w(0.0)
                        .wrap_anywhere()
                        .font(TextStyle::new(12.0, 400.0))
                        .color(p.accent),
                ),
        );
    }

    if show_composer {
        body = body.child(composer_bar(state, tier, mono, p));
    }

    match active_tab {
        WorldlinesTab::Pairs => {
            if pairs.is_empty() {
                body = body.child(
                    empty_card(
                        "No active worldline pairs",
                        "Enter a challenge prompt above or click Fork A/B to compare two isolated candidates.",
                        p,
                    )
                    .key("worldlines-pairs-empty"),
                );
            } else {
                for (idx, cmp) in pairs.iter().enumerate() {
                    let evaluating =
                        state.worldlines_ui.evaluating_cmp.as_deref() == Some(cmp.id.as_str());
                    let recommended_winner = state
                        .worldlines_ui
                        .evidence_by_cmp
                        .get(&cmp.id)
                        .and_then(|v| v.winner);
                    let pair_more_open = state.worldlines_ui.expanded_more_pairs.contains(&cmp.id);
                    let a_key = format!("{}:a", cmp.id);
                    let b_key = format!("{}:b", cmp.id);
                    body = body.child(pair_card(
                        idx,
                        cmp,
                        recommended_winner,
                        evaluating,
                        state.worldlines_ui.pending_mine_override.as_ref(),
                        pair_more_open,
                        state.worldlines_ui.expanded_more_cands.contains(&a_key),
                        state.worldlines_ui.expanded_more_cands.contains(&b_key),
                        state.worldlines_ui.expanded_file_cands.contains(&a_key),
                        state.worldlines_ui.expanded_file_cands.contains(&b_key),
                        tier,
                        mono,
                        p,
                    ));
                }
            }
        }
        WorldlinesTab::Compare => {
            let has_any = state.worldlines_ui.ab_diff.is_some()
                || state.worldlines_ui.file_diff_preview.is_some()
                || state.worldlines_ui.patch_preview.is_some();
            if !has_any {
                body = body.child(
                    empty_card(
                        "Nothing to compare yet",
                        "Click Compare A ⇄ B or select a file from the Pairs tab to inspect diffs.",
                        p,
                    )
                    .key("worldlines-compare-empty"),
                );
            } else {
                if let Some((cmp_id, diff_files)) = &state.worldlines_ui.ab_diff {
                    let mut diff_box = hairline_container(p)
                        .key("worldlines-ab-diff")
                        .px(14.0)
                        .py(12.0)
                        .gap(4.0)
                        .child(
                            row()
                                .w_full()
                                .min_w(0.0)
                                .center_y()
                                .gap(8.0)
                                .child(
                                    text(format!(
                                        "A ⇄ B Diff ({cmp_id}) · {} file(s)",
                                        diff_files.len()
                                    ))
                                    .font(TextStyle::new(12.0, 600.0).mono())
                                    .color(p.accent)
                                    .grow(1.0)
                                    .min_w(0.0)
                                    .truncate(),
                                )
                                .child(panel_close_btn(
                                    "worldlines-ab-close",
                                    "Close A/B diff",
                                    p,
                                    |s, _| s.worldlines_ui.ab_diff = None,
                                )),
                        );
                    for (fidx, f) in diff_files.iter().take(50).enumerate() {
                        let cid_ab = cmp_id.clone();
                        let rel_ab = f.rel_path.clone();
                        diff_box = diff_box.child(
                            row()
                                .key(format!("worldlines-ab-file-{fidx}"))
                                .role("button")
                                .label(format!("Compare A and B diff for {}", f.rel_path))
                                .focusable(true)
                                .w_full()
                                .px(6.0)
                                .py(4.0)
                                .gap(8.0)
                                .radius(radius::SM)
                                .cursor(Cursor::Pointer)
                                .hover(p.bg_hover)
                                .on_press(move |s: &mut AppState| {
                                    s.preview_worldline_ab_file_diff(&cid_ab, &rel_ab);
                                })
                                .child(
                                    el().px(5.0)
                                        .py(1.0)
                                        .radius(4.0)
                                        .shrink_by(0.0)
                                        .fill(file_status_color(f.status, p).alpha(0.14))
                                        .child(
                                            text(f.status.badge())
                                                .font(TextStyle::new(10.5, 600.0).mono())
                                                .color(file_status_color(f.status, p))
                                                .a11y_hidden(),
                                        ),
                                )
                                .child(
                                    text(f.rel_path.clone())
                                        .font(mono)
                                        .color(p.text.alpha(0.92))
                                        .grow(1.0)
                                        .min_w(0.0)
                                        .truncate()
                                        .a11y_hidden(),
                                ),
                        );
                    }
                    body = body.child(diff_box);
                }

                if let Some((title, diff_text)) = &state.worldlines_ui.file_diff_preview {
                    body = body.child(file_diff_preview_box(title, diff_text, mono, p));
                }

                if let Some((title, patch)) = &state.worldlines_ui.patch_preview {
                    let mut patch_lines = col().w_full().gap(2.0);
                    for line in patch.lines().take(200) {
                        let col_line = if line.starts_with('+') && !line.starts_with("+++") {
                            p.green
                        } else if line.starts_with('-') && !line.starts_with("---") {
                            p.red
                        } else {
                            p.text_dim
                        };
                        patch_lines = patch_lines.child(
                            text(line.to_string())
                                .font(mono)
                                .color(col_line)
                                .shrink_by(0.0),
                        );
                    }
                    let patch_box = hairline_container(p)
                        .key("worldlines-patch-preview")
                        .px(14.0)
                        .py(12.0)
                        .gap(2.0)
                        .child(
                            row()
                                .w_full()
                                .min_w(0.0)
                                .center_y()
                                .gap(8.0)
                                .pb(4.0)
                                .child(
                                    text(format!("Exported Patch · {title}"))
                                        .font(TextStyle::new(12.0, 600.0).mono())
                                        .color(p.text)
                                        .grow(1.0)
                                        .min_w(0.0)
                                        .truncate(),
                                )
                                .child(panel_close_btn(
                                    "worldlines-patch-close",
                                    "Close exported patch",
                                    p,
                                    |s, _| s.worldlines_ui.patch_preview = None,
                                )),
                        )
                        .child(
                            el().w_full()
                                .min_w(0.0)
                                .scroll_x()
                                .scroll_x_wheel(true)
                                .child(patch_lines),
                        );
                    body = body.child(patch_box);
                }
            }
        }
        WorldlinesTab::Evidence => {
            body = body.child(evidence_profile_bar(state, p));
            let mut shown_any = false;
            for (idx, cmp) in pairs.iter().enumerate() {
                if let Some(verdict) = state.worldlines_ui.evidence_by_cmp.get(&cmp.id) {
                    body = body.child(evidence_verdict_card(idx, verdict, tier, p));
                    shown_any = true;
                }
            }
            if !shown_any {
                body = body.child(
                    empty_card(
                        if pairs.is_empty() {
                            "No active worldline pairs"
                        } else {
                            "No evidence evaluated yet"
                        },
                        if pairs.is_empty() {
                            "Fork an A/B pair first, then evaluate evidence across your selected profile."
                        } else {
                            "Select a profile above and click Evidence on a pair in the Pairs tab."
                        },
                        p,
                    )
                    .key("worldlines-evidence-empty"),
                );
            }
        }
    }

    col()
        .key("worldlines-pane")
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .radius(radius::LG)
        .continuous_corners()
        .clip_rounded(radius::LG)
        .fill(p.bg)
        .border(1.0, p.border)
        .child(header)
        .child(subtabs)
        .child(body)
}

fn apply_moment_files_to_comparison(
    mgr: &mut WorldlineManager,
    cmp: &selt_runtime::worldlines::WorldlineComparison,
    moment_files: &std::collections::BTreeMap<String, Option<String>>,
) -> Result<(), String> {
    for cand_root in [&cmp.candidate_a.root, &cmp.candidate_b.root] {
        for (rel, content) in moment_files {
            let validated =
                selt_runtime::workspace::validate_rel_path(rel).map_err(|e| e.to_string())?;
            let target = cand_root.join(validated);
            match content {
                Some(text) => {
                    if let Some(parent) = target.parent() {
                        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                    }
                    std::fs::write(&target, text).map_err(|e| e.to_string())?;
                }
                None => match std::fs::remove_file(&target) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.to_string()),
                },
            }
        }
    }
    mgr.refresh_comparison(&cmp.id)?;
    Ok(())
}

fn collect_commit_diff_files(
    mgr: &WorldlineManager,
    comparison_id: &str,
    label: WorldlineLabel,
) -> Vec<selt_runtime::commit_message::CommitDiffFile> {
    let Some(cmp) = mgr.comparison(comparison_id).cloned() else {
        return Vec::new();
    };
    let cand = match label {
        WorldlineLabel::A => &cmp.candidate_a,
        WorldlineLabel::B => &cmp.candidate_b,
    };
    cand.changed_files
        .iter()
        .map(|f| {
            let before = mgr
                .read_state_file(comparison_id, &cmp.base_state_id, &f.rel_path)
                .ok()
                .flatten()
                .or_else(|| {
                    selt_runtime::workspace::WorkspaceManager::read_text_file(
                        &cmp.primary_root,
                        &f.rel_path,
                    )
                    .ok()
                });
            let after =
                selt_runtime::workspace::WorkspaceManager::read_text_file(&cand.root, &f.rel_path)
                    .ok();
            let status = match f.status {
                WorldlineFileStatus::Created => {
                    selt_runtime::commit_message::CommitFileStatus::Created
                }
                WorldlineFileStatus::Modified => {
                    selt_runtime::commit_message::CommitFileStatus::Modified
                }
                WorldlineFileStatus::Deleted => {
                    selt_runtime::commit_message::CommitFileStatus::Deleted
                }
            };
            selt_runtime::commit_message::CommitDiffFile {
                rel_path: f.rel_path.clone(),
                before,
                after,
                status,
            }
        })
        .collect()
}
