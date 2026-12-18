//! Worldlines A/B comparison pane (`v0.1.80:src/worldlines.ts`).
//!
//! Displays isolated candidate A/B pairs with `Fork A/B`, `Refresh`, `Compare A ⇄ B`,
//! `Open Terminal`, 3-way merge `Promote A` / `Promote B` (under workspace write lease),
//! `Export Patch`, and `Discard`. Zero filesystem I/O inside `view()`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::mpsc;

use rune::tok::{TextStyle, radius, space, type_};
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

use crate::app::{ActivePane, AppState, RightPane};
use crate::review_panel::{ButtonStyle, action_pill, panel_close_btn};
use crate::theme::SeltPalette;
use crate::worldlines_evidence_view::{
    challenge_and_profile_bar, evidence_verdict_card, file_diff_preview_box,
};

const WORLDLINE_PAIR_ROLES_LINE: &str = "A is the result · B is a retry";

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
        refreshed: usize,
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
}

pub(crate) struct WorldlinesUiState {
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
    pub(crate) bg_evidence_rx: Option<mpsc::Receiver<Result<EvidenceVerdict, String>>>,
    pub(crate) bg_retention_rx: Option<mpsc::Receiver<crate::bg_ops::BgSearchResult>>,
    pub(crate) recovery_notified: bool,
}

impl Default for WorldlinesUiState {
    fn default() -> Self {
        Self {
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
        self.fork_worldline_for_active_project_through(None);
    }

    pub(crate) fn fork_worldline_for_active_project_through(&mut self, through_seq: Option<u64>) {
        if self.worldlines_ui.busy_op.is_some() {
            return;
        }
        let Some(root) = self.active_root() else {
            self.status_message = Some("Open a Git project folder before forking".to_string());
            return;
        };
        let active_session = self.active_agent_session_bundle_dir();
        if let Some(wake) = self.bg_wake.clone() {
            let ddir = self.worldlines_data_dir();
            let (tx, rx) = mpsc::channel();
            self.worldlines_ui.busy_op = Some("Forking worldline pair…".into());
            self.worldlines_ui.bg_op_rx = Some(rx);
            self.status_message = Some("Forking worldline pair…".into());
            std::thread::spawn(move || {
                let mut mgr = WorldlineManager::new(ddir);
                let result = mgr.fork_comparison(&root, active_session.as_deref(), through_seq);
                let _ = tx.send(WorldlineBgOutcome::Fork {
                    manager: mgr,
                    result,
                });
                wake();
            });
            return;
        }
        match self
            .worldlines
            .fork_comparison(&root, active_session.as_deref(), through_seq)
        {
            Ok(cmp) => {
                self.open_worldlines_panel();
                self.status_message = Some(format!("Forked worldline pair {}", cmp.id));
            }
            Err(err) => {
                self.status_message = Some(err);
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
                let mut refreshed = 0usize;
                for id in ids {
                    if mgr.refresh_comparison(&id).is_ok() {
                        refreshed += 1;
                    }
                }
                let _ = tx.send(WorldlineBgOutcome::Refresh {
                    manager: mgr,
                    refreshed,
                });
                wake();
            });
            return;
        }
        let mut refreshed = 0usize;
        for id in ids {
            if self.worldlines.refresh_comparison(&id).is_ok() {
                refreshed += 1;
            }
        }
        self.status_message = Some(format!("Refreshed {refreshed} worldline pair(s)"));
    }

    pub(crate) fn compare_worldline_ab(&mut self, cmp_id: &str) {
        match self.worldlines.diff_ab(cmp_id) {
            Ok(files) => {
                let count = files.len();
                self.worldlines_ui.ab_diff = Some((cmp_id.to_string(), files));
                self.status_message =
                    Some(format!("A ⇄ B diff for {cmp_id}: {count} file(s) differ"));
            }
            Err(err) => self.status_message = Some(format!("Compare A ⇄ B failed: {err}")),
        }
    }

    pub(crate) fn suggest_commit_for_worldline(
        &mut self,
        comparison_id: &str,
        label: WorldlineLabel,
    ) {
        let _ = self.worldlines.refresh_comparison(comparison_id);
        let Some(cmp) = self.worldlines.comparison(comparison_id).cloned() else {
            return;
        };
        let cand = match label {
            WorldlineLabel::A => &cmp.candidate_a,
            WorldlineLabel::B => &cmp.candidate_b,
        };
        let files: Vec<selt_runtime::commit_message::CommitDiffFile> = cand
            .changed_files
            .iter()
            .map(|f| {
                let before = self
                    .worldlines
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
                let after = selt_runtime::workspace::WorkspaceManager::read_text_file(
                    &cand.root,
                    &f.rel_path,
                )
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
            .collect();
        self.open_commit_modal_for_files(format!("Candidate {}", label.as_str()), files);
    }

    pub(crate) fn export_worldline_patch(&mut self, cmp_id: &str, label: WorldlineLabel) {
        match self.worldlines.export_patch(cmp_id, label) {
            Ok(patch) => {
                let title = format!("{cmp_id} · Candidate {}", label.as_str());
                let body = if patch.trim().is_empty() {
                    "(no changes relative to fork base)".to_string()
                } else {
                    patch
                };
                self.worldlines_ui.patch_preview = Some((title, body));
                self.status_message =
                    Some(format!("Exported patch for {cmp_id} ({})", label.as_str()));
            }
            Err(err) => self.status_message = Some(format!("Export patch failed: {err}")),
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
                self.status_message = Some(err.to_string());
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
            self.status_message = Some(format!("Promoting Candidate {}…", label.as_str()));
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
                self.status_message = Some(format!(
                    "Promoted Candidate {} ({} file(s) updated)",
                    outcome.label.as_str(),
                    outcome.applied_files.len()
                ));
            }
            Err(err) => {
                if err.contains("Mine-protected") {
                    self.worldlines_ui.pending_mine_override = Some((cmp_id.to_string(), label));
                    self.push_toast(crate::notifications::ToastTone::Warning, err.clone());
                } else {
                    self.push_toast(crate::notifications::ToastTone::Error, err.clone());
                }
                self.status_message = Some(err);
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
            self.status_message = Some(format!("Discarding worldline {cmp_id}…"));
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
                self.worldlines_ui.patch_preview = None;
                self.worldlines_ui.file_diff_preview = None;
                self.status_message = Some(format!("Discarded worldline {cmp_id}"));
            }
            Err(err) => self.status_message = Some(format!("Discard failed: {err}")),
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
            self.terminals.activate_tab(tab_idx);
            self.show_terminal = true;
            self.active_pane = ActivePane::Terminal;
            self.status_message = Some(format!("Focused Candidate {} terminal", label.as_str()));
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
                    self.terminals.spawn_command_with_env(
                        format!("Candidate {}", label.as_str()),
                        sandbox_bin.to_string(),
                        vec!["-p".to_string(), profile, shell],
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
                self.status_message = Some(format!("Opened Candidate {} terminal", label.as_str()));
            }
            Err(err) => self.status_message = Some(format!("Terminal spawn failed: {err}")),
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

fn candidate_card(
    cmp_id: &str,
    idx: usize,
    cand: &CandidateInfo,
    promoted: Option<WorldlineLabel>,
    mine_override_armed: bool,
    mono: TextStyle,
    p: SeltPalette,
) -> El {
    let label = cand.label;
    let tag = label.as_str().to_ascii_lowercase();
    let is_winner = promoted == Some(label);
    let id_open = cmp_id.to_string();
    let id_prom = cmp_id.to_string();
    let id_exp = cmp_id.to_string();
    let id_bundle = cmp_id.to_string();
    let id_commit = cmp_id.to_string();

    let mut card = col()
        .key(format!("worldline-cand-{tag}-{idx}"))
        .grow(1.0)
        .min_w(0.0)
        .padding(space::S2)
        .gap(6.0)
        .radius(radius::MD)
        .fill(p.bg_raised)
        .border(
            1.0,
            if is_winner {
                p.green.alpha(0.45)
            } else {
                p.border
            },
        )
        .child(
            row()
                .w_full()
                .center_y()
                .gap(6.0)
                .child(
                    text(format!(
                        "Candidate {}{}",
                        label.as_str(),
                        if is_winner { " (promoted)" } else { "" }
                    ))
                    .font(TextStyle::new(12.0, 600.0))
                    .color(if is_winner { p.green } else { p.text }),
                )
                .child(spacer())
                .child(
                    text(format!("{} file(s)", cand.changed_files.len()))
                        .font(mono)
                        .color(p.text_dim),
                ),
        )
        .child(
            row()
                .w_full()
                .center_y()
                .gap(6.0)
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
                )),
        )
        .child(
            row()
                .w_full()
                .center_y()
                .gap(4.0)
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

    if cand.changed_files.is_empty() {
        card = card.child(
            text("No changes from base yet.")
                .font(mono)
                .color(p.text_dim),
        );
    } else {
        for (fidx, f) in cand.changed_files.iter().take(20).enumerate() {
            let cid_click = cmp_id.to_string();
            let rel_click = f.rel_path.clone();
            card = card.child(
                row()
                    .key(format!("worldline-file-diff-{tag}-{idx}-{fidx}"))
                    .role("button")
                    .label(format!("Diff {}", f.rel_path))
                    .focusable(true)
                    .w_full()
                    .gap(6.0)
                    .radius(radius::SM)
                    .cursor(Cursor::Pointer)
                    .hover(p.bg_hover)
                    .on_press(move |s: &mut AppState| {
                        s.preview_worldline_file_diff(&cid_click, label, &rel_click);
                    })
                    .child(
                        text(f.status.badge())
                            .font(TextStyle::new(10.5, 600.0).mono())
                            .color(file_status_color(f.status, p))
                            .a11y_hidden(),
                    )
                    .child(
                        text(f.rel_path.clone())
                            .font(mono)
                            .color(p.text)
                            .truncate()
                            .a11y_hidden(),
                    ),
            );
        }
    }
    card
}

fn pair_card(
    idx: usize,
    cmp: &WorldlineComparison,
    verdict: Option<&EvidenceVerdict>,
    evaluating: bool,
    pending_mine_override: Option<&(String, WorldlineLabel)>,
    mono: TextStyle,
    p: SeltPalette,
) -> El {
    let id_cmp = cmp.id.clone();
    let id_ev = cmp.id.clone();
    let id_dis = cmp.id.clone();
    let mut card = col()
        .key(format!("worldline-pair-{idx}"))
        .w_full()
        .padding(space::S2)
        .gap(8.0)
        .radius(radius::MD)
        .fill(p.bg_panel)
        .border(1.0, p.border)
        .child(
            row()
                .w_full()
                .center_y()
                .gap(6.0)
                .child(
                    text(cmp.id.clone())
                        .font(TextStyle::new(11.5, 600.0).mono())
                        .color(p.accent)
                        .shrink_by(0.0),
                )
                .child(
                    text(
                        cmp.challenge_prompt
                            .as_deref()
                            .unwrap_or(WORLDLINE_PAIR_ROLES_LINE),
                    )
                    .font(type_::LABEL)
                    .color(p.text_dim)
                    .grow(1.0)
                    .min_w(0.0)
                    .truncate(),
                )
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
                    format!("worldline-compare-ab-{idx}"),
                    "Compare A ⇄ B",
                    ButtonStyle::Secondary,
                    p,
                    move |s| s.compare_worldline_ab(&id_cmp),
                ))
                .child(action_pill(
                    format!("worldline-discard-{idx}"),
                    "Discard",
                    ButtonStyle::Tinted(p.red),
                    p,
                    move |s| s.discard_worldline(&id_dis),
                )),
        )
        .child(
            row()
                .w_full()
                .gap(8.0)
                .child(candidate_card(
                    &cmp.id,
                    idx,
                    &cmp.candidate_a,
                    cmp.promoted,
                    pending_mine_override
                        .is_some_and(|(id, lbl)| id == &cmp.id && *lbl == WorldlineLabel::A),
                    mono,
                    p,
                ))
                .child(candidate_card(
                    &cmp.id,
                    idx,
                    &cmp.candidate_b,
                    cmp.promoted,
                    pending_mine_override
                        .is_some_and(|(id, lbl)| id == &cmp.id && *lbl == WorldlineLabel::B),
                    mono,
                    p,
                )),
        );
    if let Some(v) = verdict {
        card = card.child(evidence_verdict_card(idx, v, mono, p));
    }
    card
}

pub(crate) fn worldlines_pane(state: &AppState, p: SeltPalette) -> El {
    let mono = TextStyle::new(11.5, 400.0).mono();
    let pairs: Vec<&WorldlineComparison> = match state.active_root() {
        Some(root) => state.worldlines.comparisons_for_project(&root),
        None => Vec::new(),
    };

    let header = row()
        .key("worldlines-header")
        .w_full()
        .h(38.0)
        .px(10.0)
        .center_y()
        .gap(6.0)
        .fill(p.bg_panel)
        .child(
            text(format!("Worldlines ({})", pairs.len()))
                .font(TextStyle::new(12.5, 600.0))
                .color(p.text),
        )
        .child(spacer())
        .child(action_pill(
            "worldlines-refresh-btn",
            "Refresh",
            ButtonStyle::Ghost,
            p,
            |s| s.refresh_worldlines_for_active_project(),
        ))
        .child(action_pill(
            "worldlines-fork-btn",
            "Fork A/B",
            ButtonStyle::Primary,
            p,
            |s| s.fork_worldline_for_active_project(),
        ))
        .child(panel_close_btn(
            "worldlines-back",
            "Close Worldlines",
            p,
            |s, tx| {
                s.close_worldlines_panel();
                s.focus_terminal_if_visible(tx);
            },
        ));

    let mut body = col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .padding(space::S3)
        .gap(10.0)
        .scroll(ScrollSpec::default())
        .child(challenge_and_profile_bar(state, mono, p));

    if let Some(busy_msg) = &state.worldlines_ui.busy_op {
        body = body.child(
            row()
                .key("worldlines-busy-banner")
                .w_full()
                .padding(space::S2)
                .center_y()
                .gap(8.0)
                .radius(8.0)
                .continuous_corners()
                .fill(p.accent.alpha(0.08))
                .border(1.0, p.accent.alpha(0.28))
                .child(
                    text(busy_msg.clone())
                        .w_full()
                        .min_w(0.0)
                        .wrap_anywhere()
                        .font(mono)
                        .color(p.accent),
                ),
        );
    }

    if pairs.is_empty() {
        body = body.child(
            text("No active worldline pairs. Click Fork A/B or start a Challenge above.")
                .font(type_::BODY)
                .color(p.text_dim),
        );
    } else {
        for (idx, cmp) in pairs.iter().enumerate() {
            let verdict = state.worldlines_ui.evidence_by_cmp.get(&cmp.id);
            let evaluating = state.worldlines_ui.evaluating_cmp.as_deref() == Some(cmp.id.as_str());
            body = body.child(pair_card(
                idx,
                cmp,
                verdict,
                evaluating,
                state.worldlines_ui.pending_mine_override.as_ref(),
                mono,
                p,
            ));
        }
    }

    if let Some((title, diff_text)) = &state.worldlines_ui.file_diff_preview {
        body = body.child(file_diff_preview_box(title, diff_text, mono, p));
    }

    if let Some((cmp_id, diff_files)) = &state.worldlines_ui.ab_diff {
        let mut diff_box = col()
            .key("worldlines-ab-diff")
            .w_full()
            .padding(space::S2)
            .gap(4.0)
            .radius(radius::MD)
            .fill(p.bg_panel)
            .border(1.0, p.accent.alpha(0.45))
            .child(
                row()
                    .w_full()
                    .center_y()
                    .child(
                        text(format!(
                            "A ⇄ B Diff ({cmp_id}) · {} file(s)",
                            diff_files.len()
                        ))
                        .font(TextStyle::new(11.5, 600.0).mono())
                        .color(p.accent),
                    )
                    .child(spacer())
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
                    .gap(6.0)
                    .radius(radius::SM)
                    .cursor(Cursor::Pointer)
                    .hover(p.bg_hover)
                    .on_press(move |s: &mut AppState| {
                        s.preview_worldline_ab_file_diff(&cid_ab, &rel_ab);
                    })
                    .child(
                        text(f.status.badge())
                            .font(TextStyle::new(10.5, 600.0).mono())
                            .color(file_status_color(f.status, p))
                            .a11y_hidden(),
                    )
                    .child(
                        text(f.rel_path.clone())
                            .font(mono)
                            .color(p.text)
                            .a11y_hidden(),
                    ),
            );
        }
        body = body.child(diff_box);
    }

    if let Some((title, patch)) = &state.worldlines_ui.patch_preview {
        let mut patch_box = col()
            .key("worldlines-patch-preview")
            .w_full()
            .padding(space::S2)
            .gap(2.0)
            .radius(radius::MD)
            .fill(p.bg_panel)
            .border(1.0, p.border)
            .child(
                row()
                    .w_full()
                    .center_y()
                    .child(
                        text(format!("Exported Patch · {title}"))
                            .font(TextStyle::new(11.5, 600.0).mono())
                            .color(p.text),
                    )
                    .child(spacer())
                    .child(panel_close_btn(
                        "worldlines-patch-close",
                        "Close exported patch",
                        p,
                        |s, _| s.worldlines_ui.patch_preview = None,
                    )),
            );
        for line in patch.lines().take(200) {
            let col_line = if line.starts_with('+') && !line.starts_with("+++") {
                p.green
            } else if line.starts_with('-') && !line.starts_with("---") {
                p.red
            } else {
                p.text_dim
            };
            patch_box = patch_box.child(text(line.to_string()).font(mono).color(col_line));
        }
        body = body.child(patch_box);
    }

    col()
        .key("worldlines-pane")
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .radius(radius::LG)
        .fill(p.bg)
        .border(1.0, p.border)
        .child(header)
        .child(el().w_full().h(1.0).fill(p.border))
        .child(body)
}
