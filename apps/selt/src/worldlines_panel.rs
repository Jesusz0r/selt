//! Worldlines A/B comparison pane (`v0.1.80:src/worldlines.ts`).
//!
//! Displays isolated candidate A/B pairs with `Fork A/B`, `Refresh`, `Compare A ⇄ B`,
//! `Open Terminal`, 3-way merge `Promote A` / `Promote B` (under workspace write lease),
//! `Export Patch`, and `Discard`. Zero filesystem I/O inside `view()`.

use rune::tok::{TextStyle, radius, space, type_};
use rune::{Color, El, ScrollSpec, col, el, row, spacer, text};
use selt_runtime::workspace::WorkspaceManager;
use selt_runtime::worldlines::{
    CandidateInfo, WorldlineChangedFile, WorldlineComparison, WorldlineFileStatus, WorldlineLabel,
};
use selt_terminal::state::TerminalTabKind;

use crate::app::{ActivePane, AppState};
use crate::theme::SeltPalette;

const WORLDLINE_PAIR_ROLES_LINE: &str = "A is the result · B is a retry";

#[derive(Default)]
pub(crate) struct WorldlinesUiState {
    pub(crate) open: bool,
    pub(crate) ab_diff: Option<(String, Vec<WorldlineChangedFile>)>,
    pub(crate) patch_preview: Option<(String, String)>,
}

impl AppState {
    pub(crate) fn open_worldlines_panel(&mut self) {
        self.worldlines_ui.open = true;
        self.checks_ui.open = false;
        self.review_ui.open = false;
        self.plan_board_ui.open = false;
        self.show_preview = false;
        self.show_editor = true;
        self.terminal_fullscreen = false;
        self.active_pane = ActivePane::Editor;
    }

    pub(crate) fn close_worldlines_panel(&mut self) {
        self.worldlines_ui.open = false;
    }

    pub(crate) fn fork_worldline_for_active_project(&mut self) {
        let Some(root) = self.active_root() else {
            self.status_message = Some("Open a Git project folder before forking".to_string());
            return;
        };
        let active_session = self.terminals.active_tab().and_then(|t| match &t.kind {
            TerminalTabKind::Agent {
                session_file: Some(path),
                ..
            } => Some(path.clone()),
            _ => None,
        });
        match self
            .worldlines
            .fork_comparison(&root, active_session.as_deref(), None)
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
        let Some(root) = self.active_root() else {
            return;
        };
        let ids: Vec<String> = self
            .worldlines
            .comparisons_for_project(&root)
            .into_iter()
            .map(|c| c.id.clone())
            .collect();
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
                let before = selt_runtime::workspace::WorkspaceManager::read_text_file(
                    &cmp.primary_root,
                    &f.rel_path,
                )
                .ok();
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
        let Some(root) = self.active_root() else {
            return;
        };
        let lease = match self.leases.acquire(&root, "worldline-promote") {
            Ok(l) => l,
            Err(err) => {
                self.status_message = Some(err.to_string());
                return;
            }
        };
        let res = self.worldlines.promote_candidate(cmp_id, label);
        self.leases.release(&lease);
        match res {
            Ok(outcome) => {
                for item in &outcome.applied_files {
                    if let Ok(text) = WorkspaceManager::read_text_file(&root, &item.rel_path) {
                        self.editor.apply_disk_change(&item.rel_path, &text);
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
            Err(err) => self.status_message = Some(err),
        }
    }

    pub(crate) fn discard_worldline(&mut self, cmp_id: &str) {
        match self.worldlines.discard_comparison(cmp_id) {
            Ok(()) => {
                if self
                    .worldlines_ui
                    .ab_diff
                    .as_ref()
                    .is_some_and(|(id, _)| id == cmp_id)
                {
                    self.worldlines_ui.ab_diff = None;
                }
                self.worldlines_ui.patch_preview = None;
                self.status_message = Some(format!("Discarded worldline {cmp_id}"));
            }
            Err(err) => self.status_message = Some(format!("Discard failed: {err}")),
        }
    }

    pub(crate) fn open_worldline_terminal(&mut self, cmp_id: &str, label: WorldlineLabel) {
        let Some(cand_root) = self
            .worldlines
            .comparison(cmp_id)
            .map(|c| c.candidate(label).root.clone())
        else {
            return;
        };
        match self.terminals.spawn_shell(cand_root) {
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

fn pill(
    key: impl Into<String>,
    label: impl Into<String>,
    tint: Color,
    fill: Color,
    on_press: impl Fn(&mut AppState) + 'static,
) -> El {
    let text_label = label.into();
    el().key(key.into())
        .role("button")
        .label(text_label.clone())
        .focusable(true)
        .h(24.0)
        .px(space::S2)
        .center()
        .radius(radius::SM)
        .fill(fill)
        .border(1.0, tint)
        .on_press(on_press)
        .child(
            text(text_label)
                .font(type_::LABEL)
                .color(tint)
                .a11y_hidden(),
        )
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
    mono: TextStyle,
    p: SeltPalette,
) -> El {
    let label = cand.label;
    let tag = label.as_str().to_ascii_lowercase();
    let is_winner = promoted == Some(label);
    let id_open = cmp_id.to_string();
    let id_prom = cmp_id.to_string();
    let id_exp = cmp_id.to_string();
    let id_commit = cmp_id.to_string();

    let mut card = col()
        .key(format!("worldline-cand-{tag}-{idx}"))
        .grow(1.0)
        .min_w(0.0)
        .padding(space::S2)
        .gap(6.0)
        .radius(radius::MD)
        .fill(p.bg_raised)
        .border(1.0, if is_winner { p.green } else { p.border })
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
                .child(pill(
                    format!("worldline-open-{tag}-{idx}"),
                    "Open",
                    p.text,
                    p.bg_panel,
                    move |s| s.open_worldline_terminal(&id_open, label),
                ))
                .child(pill(
                    format!("worldline-promote-{tag}-{idx}"),
                    format!("Promote {}", label.as_str()),
                    p.green,
                    p.bg_panel,
                    move |s| s.promote_worldline_candidate(&id_prom, label),
                ))
                .child(pill(
                    format!("worldline-export-{tag}-{idx}"),
                    "Patch",
                    p.text_dim,
                    p.bg_panel,
                    move |s| s.export_worldline_patch(&id_exp, label),
                ))
                .child(pill(
                    format!("worldline-commit-{tag}-{idx}"),
                    "Commit Msg",
                    p.accent,
                    p.bg_panel,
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
        for f in cand.changed_files.iter().take(20) {
            card = card.child(
                row()
                    .w_full()
                    .gap(6.0)
                    .child(
                        text(f.status.badge())
                            .font(TextStyle::new(10.5, 600.0).mono())
                            .color(file_status_color(f.status, p)),
                    )
                    .child(text(f.rel_path.clone()).font(mono).color(p.text).truncate()),
            );
        }
    }
    card
}

fn pair_card(idx: usize, cmp: &WorldlineComparison, mono: TextStyle, p: SeltPalette) -> El {
    let id_cmp = cmp.id.clone();
    let id_dis = cmp.id.clone();
    col()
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
                        .color(p.accent),
                )
                .child(
                    text(WORLDLINE_PAIR_ROLES_LINE)
                        .font(type_::LABEL)
                        .color(p.text_dim),
                )
                .child(spacer())
                .child(pill(
                    format!("worldline-compare-ab-{idx}"),
                    "Compare A ⇄ B",
                    p.text,
                    p.bg_raised,
                    move |s| s.compare_worldline_ab(&id_cmp),
                ))
                .child(pill(
                    format!("worldline-discard-{idx}"),
                    "Discard",
                    p.red,
                    p.bg_raised,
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
                    mono,
                    p,
                ))
                .child(candidate_card(
                    &cmp.id,
                    idx,
                    &cmp.candidate_b,
                    cmp.promoted,
                    mono,
                    p,
                )),
        )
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
        .px(space::S2)
        .center_y()
        .gap(6.0)
        .fill(p.bg_panel)
        .child(pill(
            "worldlines-back",
            "Back",
            p.text_dim,
            p.bg_raised,
            |s| s.close_worldlines_panel(),
        ))
        .child(
            text(format!("Worldlines ({})", pairs.len()))
                .font(TextStyle::new(12.5, 600.0))
                .color(p.text),
        )
        .child(spacer())
        .child(pill(
            "worldlines-fork-btn",
            "Fork A/B",
            p.accent,
            p.bg_raised,
            |s| s.fork_worldline_for_active_project(),
        ))
        .child(pill(
            "worldlines-refresh-btn",
            "Refresh",
            p.text_dim,
            p.bg_raised,
            |s| s.refresh_worldlines_for_active_project(),
        ));

    let mut body = col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .padding(space::S3)
        .gap(10.0)
        .scroll(ScrollSpec::default());

    if pairs.is_empty() {
        body = body.child(
            text("No active worldline pairs. Click Fork A/B to create isolated candidate trees.")
                .font(type_::BODY)
                .color(p.text_dim),
        );
    } else {
        for (idx, cmp) in pairs.iter().enumerate() {
            body = body.child(pair_card(idx, cmp, mono, p));
        }
    }

    if let Some((cmp_id, diff_files)) = &state.worldlines_ui.ab_diff {
        let mut diff_box = col()
            .key("worldlines-ab-diff")
            .w_full()
            .padding(space::S2)
            .gap(4.0)
            .radius(radius::MD)
            .fill(p.bg_panel)
            .border(1.0, p.accent)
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
                    .child(pill(
                        "worldlines-ab-close",
                        "×",
                        p.text_dim,
                        Color::TRANSPARENT,
                        |s| s.worldlines_ui.ab_diff = None,
                    )),
            );
        for f in diff_files.iter().take(50) {
            diff_box = diff_box.child(
                row()
                    .w_full()
                    .gap(6.0)
                    .child(
                        text(f.status.badge())
                            .font(TextStyle::new(10.5, 600.0).mono())
                            .color(file_status_color(f.status, p)),
                    )
                    .child(text(f.rel_path.clone()).font(mono).color(p.text)),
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
                    .child(pill(
                        "worldlines-patch-close",
                        "×",
                        p.text_dim,
                        Color::TRANSPARENT,
                        |s| s.worldlines_ui.patch_preview = None,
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
