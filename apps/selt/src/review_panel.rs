//! Change Review diff pane & timeline snapshot viewer (`v0.1.80:src/review.ts`).
//!
//! Displays per-hunk diff cards with fail-closed Accept Hunk / Revert Hunk
//! buttons, whole-file Accept / Revert with 1-click Undo banner, file switcher
//! pills, and read-only timeline moment snapshot inspection.

use rune::tok::{TextStyle, radius, space, type_};
use rune::{Color, Cursor, El, ScrollSpec, Tx, col, el, row, spacer, text};
use selt_runtime::commit_message::{CommitDiffFile, CommitFileStatus};
use selt_runtime::timeline::{ReviewFileStatus, content_sha256_hex};
use selt_runtime::workspace::WorkspaceManager;
use selt_shared::review_hunk::{ReviewHunkSpec, ReviewHunkView};

use crate::app::{ActivePane, AppState, RightPane};
use crate::review_diff::{render_review_hunks, render_snapshot_pane};
use crate::theme::SeltPalette;
use crate::timeline_bar::SnapshotPreview;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UndoRevertBanner {
    pub(crate) terminal_id: String,
    pub(crate) rel_path: String,
    pub(crate) content: String,
    pub(crate) baseline: Option<String>,
}

pub(crate) struct ReviewUiState {
    pub(crate) terminal_id: Option<String>,
    pub(crate) active_path: Option<String>,
    pub(crate) side_by_side: bool,
    pub(crate) active_hunk_idx: usize,
    pub(crate) undo_revert: Option<UndoRevertBanner>,
    pub(crate) snapshot_view: Option<SnapshotPreview>,
    pub(crate) snapshot_scroll_x: f32,
    pub(crate) snapshot_scroll_y: f32,
    pub(crate) snapshot_viewport_w: f32,
    pub(crate) snapshot_viewport_h: f32,
    pub(crate) cached_baseline: String,
    pub(crate) cached_current: String,
    pub(crate) cached_disk_hash: Option<String>,
    pub(crate) cached_hunks: Vec<ReviewHunkView>,
    pub(crate) cached_error: Option<String>,
}

impl Default for ReviewUiState {
    fn default() -> Self {
        Self {
            terminal_id: None,
            active_path: None,
            side_by_side: false,
            active_hunk_idx: 0,
            undo_revert: None,
            snapshot_view: None,
            snapshot_scroll_x: 0.0,
            snapshot_scroll_y: 0.0,
            snapshot_viewport_w: 600.0,
            snapshot_viewport_h: 600.0,
            cached_baseline: String::new(),
            cached_current: String::new(),
            cached_disk_hash: None,
            cached_hunks: Vec::new(),
            cached_error: None,
        }
    }
}

impl AppState {
    pub(crate) fn refresh_review_hunks(&mut self) {
        self.review_ui.cached_hunks.clear();
        self.review_ui.cached_baseline.clear();
        self.review_ui.cached_current.clear();
        self.review_ui.cached_disk_hash = None;
        self.review_ui.cached_error = None;
        if self.right_pane != RightPane::Review || self.review_ui.snapshot_view.is_some() {
            return;
        }
        let Some(tid) = self
            .review_ui
            .terminal_id
            .clone()
            .or_else(|| self.terminals.active_tab().map(|t| t.id.clone()))
        else {
            return;
        };
        let files = self.timeline.modified_files(&tid);
        let active_path = self
            .review_ui
            .active_path
            .clone()
            .filter(|ap| files.iter().any(|f| f.rel_path == *ap))
            .or_else(|| files.first().map(|f| f.rel_path.clone()));
        self.review_ui.active_path = active_path.clone();
        let (Some(rel), Some(root)) = (active_path.as_deref(), self.active_root()) else {
            self.review_ui.active_hunk_idx = 0;
            return;
        };
        match self.timeline.hunks_for_file(&tid, &root, rel) {
            Ok((base, cur, hunks)) => {
                self.review_ui.cached_disk_hash = Some(content_sha256_hex(cur.as_bytes()));
                self.review_ui.cached_baseline = base;
                self.review_ui.cached_current = cur;
                self.review_ui.active_hunk_idx = self
                    .review_ui
                    .active_hunk_idx
                    .min(hunks.len().saturating_sub(1));
                self.review_ui.cached_hunks = hunks;
            }
            Err(err) => self.review_ui.cached_error = Some(err),
        }
    }

    pub(crate) fn toggle_review_side_by_side(&mut self) {
        self.review_ui.side_by_side = !self.review_ui.side_by_side;
    }

    pub(crate) fn select_review_hunk(&mut self, idx: usize) {
        if idx < self.review_ui.cached_hunks.len() {
            self.review_ui.active_hunk_idx = idx;
        }
    }

    pub(crate) fn scroll_active_review_hunk(&self, tx: &mut rune::Tx) {
        let idx = self.review_ui.active_hunk_idx;
        let key = if self.review_ui.side_by_side {
            format!("review-hunk-split-{idx}")
        } else {
            format!("review-hunk-{idx}")
        };
        tx.scroll_into_view_in("review-body", key);
    }

    pub(crate) fn review_step_hunk(&mut self, delta: isize) -> bool {
        let count = self.review_ui.cached_hunks.len();
        if count == 0 {
            return false;
        }
        let next = (self.review_ui.active_hunk_idx as isize + delta).clamp(0, (count - 1) as isize)
            as usize;
        self.review_ui.active_hunk_idx = next;
        true
    }

    pub(crate) fn close_review_pane(&mut self) {
        self.review_ui.undo_revert = None;
        self.close_right_pane_completely();
    }

    pub(crate) fn hide_review_pane_if_empty(&mut self) {
        let has_matching_undo =
            self.review_ui.undo_revert.as_ref().is_some_and(|u| {
                self.review_ui.terminal_id.as_deref() == Some(u.terminal_id.as_str())
            });
        if self.right_pane != RightPane::Review
            || self.review_ui.snapshot_view.is_some()
            || has_matching_undo
        {
            return;
        }
        let has_files = self
            .review_ui
            .terminal_id
            .as_deref()
            .is_some_and(|tid| !self.timeline.modified_files(tid).is_empty());
        if !has_files {
            self.close_review_pane();
            self.pending_focus_terminal = true;
        }
    }

    pub(crate) fn open_review_for_active_terminal(&mut self) {
        let Some(tid) = self.terminals.active_tab().map(|t| t.id.clone()) else {
            self.status_message = Some("No active terminal to review".to_string());
            return;
        };
        let files = self.timeline.modified_files(&tid);
        let first_path = files.first().map(|f| f.rel_path.clone());
        let keep_active = self
            .review_ui
            .active_path
            .as_deref()
            .filter(|p| files.iter().any(|f| f.rel_path == *p))
            .map(ToString::to_string);
        self.set_right_pane(RightPane::Review);
        self.review_ui.snapshot_view = None;
        self.review_ui.snapshot_scroll_x = 0.0;
        self.review_ui.snapshot_scroll_y = 0.0;
        self.review_ui.terminal_id = Some(tid);
        self.review_ui.active_path = keep_active.or(first_path);
        self.terminal_fullscreen = false;
        self.active_pane = ActivePane::Editor;
        self.refresh_review_hunks();
    }

    pub(crate) fn select_review_file(&mut self, rel_path: &str) {
        self.review_ui.snapshot_view = None;
        self.review_ui.active_path = Some(rel_path.to_string());
        self.refresh_review_hunks();
    }

    pub(crate) fn open_review_on_file(&mut self, rel_path: &str) {
        self.review_ui.active_path = Some(rel_path.to_string());
        self.open_review_for_active_terminal();
    }

    pub(crate) fn suggest_commit_for_active_review(&mut self) {
        let Some(tid) = self
            .review_ui
            .terminal_id
            .clone()
            .or_else(|| self.terminals.active_tab().map(|t| t.id.clone()))
        else {
            return;
        };
        let Some(root) = self.active_root() else {
            return;
        };
        let files: Vec<CommitDiffFile> = self
            .timeline
            .modified_files(&tid)
            .into_iter()
            .map(|f| {
                let after = WorkspaceManager::read_text_file(&root, &f.rel_path).ok();
                let status = match f.status {
                    ReviewFileStatus::Created => CommitFileStatus::Created,
                    ReviewFileStatus::Modified => CommitFileStatus::Modified,
                    ReviewFileStatus::Deleted => CommitFileStatus::Deleted,
                };
                CommitDiffFile {
                    rel_path: f.rel_path.clone(),
                    before: f.baseline.clone(),
                    after,
                    status,
                }
            })
            .collect();
        self.open_commit_modal_for_files("Change Review", files);
    }

    pub(crate) fn review_accept_active_file(&mut self) {
        let (Some(tid), Some(path)) = (
            self.review_ui.terminal_id.clone(),
            self.review_ui.active_path.clone(),
        ) else {
            return;
        };
        self.timeline.accept_file(&tid, &path);
        self.review_ui.active_path = self
            .timeline
            .modified_files(&tid)
            .first()
            .map(|f| f.rel_path.clone());
        self.refresh_review_hunks();
        self.status_message = Some(format!("Accepted changes in {path}"));
        self.hide_review_pane_if_empty();
    }

    pub(crate) fn review_revert_active_file(&mut self) {
        let (Some(tid), Some(path), Some(root)) = (
            self.review_ui.terminal_id.clone(),
            self.review_ui.active_path.clone(),
            self.active_root(),
        ) else {
            return;
        };
        let lease = match self.leases.acquire(&root, "review") {
            Ok(l) => l,
            Err(err) => {
                self.status_message = Some(err.to_string());
                return;
            }
        };
        let expected_hash = self.review_ui.cached_disk_hash.clone();
        let res = self
            .timeline
            .revert_file_checked(&tid, &root, &path, expected_hash.as_deref());
        self.leases.release(&lease);
        match res {
            Ok(outcome) => {
                if let Ok(disk_now) = WorkspaceManager::read_text_file(&root, &path) {
                    self.editor.apply_disk_change(&path, &disk_now);
                } else {
                    self.apply_editor_disk_deleted(&path);
                }
                self.refresh_tree();
                let baseline = outcome.baseline;
                self.review_ui.undo_revert =
                    outcome.previous_disk.map(|content| UndoRevertBanner {
                        terminal_id: tid.clone(),
                        rel_path: outcome.rel_path,
                        content,
                        baseline,
                    });
                self.review_ui.active_path = self
                    .timeline
                    .modified_files(&tid)
                    .first()
                    .map(|f| f.rel_path.clone());
                self.refresh_review_hunks();
                self.status_message = Some(format!("Reverted {path}"));
                self.hide_review_pane_if_empty();
            }
            Err(err) => self.status_message = Some(format!("Revert failed: {err}")),
        }
    }

    pub(crate) fn review_undo_last_revert(&mut self) {
        let (Some(undo), Some(root)) = (self.review_ui.undo_revert.clone(), self.active_root())
        else {
            return;
        };
        let lease = match self.leases.acquire(&root, "review-undo") {
            Ok(l) => l,
            Err(err) => {
                self.status_message = Some(err.to_string());
                return;
            }
        };
        let write_res = WorkspaceManager::write_text_file(&root, &undo.rel_path, &undo.content);
        self.leases.release(&lease);
        match write_res {
            Ok(()) => {
                self.review_ui.undo_revert = None;
                self.timeline.restore_reverted_file(
                    &undo.terminal_id,
                    &undo.rel_path,
                    undo.baseline,
                    &undo.content,
                );
                self.review_ui.terminal_id = Some(undo.terminal_id);
                self.review_ui.active_path = Some(undo.rel_path.clone());
                self.editor.apply_disk_change(&undo.rel_path, &undo.content);
                self.refresh_tree();
                self.refresh_review_hunks();
                self.status_message = Some(format!("Restored changes to {}", undo.rel_path));
            }
            Err(err) => self.status_message = Some(format!("Undo failed: {err}")),
        }
    }

    pub(crate) fn review_accept_hunk(&mut self, hunk: ReviewHunkSpec) {
        let (Some(tid), Some(path), Some(root)) = (
            self.review_ui.terminal_id.clone(),
            self.review_ui.active_path.clone(),
            self.active_root(),
        ) else {
            return;
        };
        let disk = WorkspaceManager::read_text_file(&root, &path).unwrap_or_default();
        match self.timeline.accept_hunk(&tid, &path, &disk, &hunk) {
            Ok(out) => {
                if out.fully_accepted {
                    self.review_ui.active_path = self
                        .timeline
                        .modified_files(&tid)
                        .first()
                        .map(|f| f.rel_path.clone());
                    self.status_message = Some(format!("Accepted all hunks in {path}"));
                } else {
                    self.status_message = Some(format!("Accepted hunk in {path}"));
                }
                self.refresh_review_hunks();
                self.hide_review_pane_if_empty();
            }
            Err(err) => self.status_message = Some(format!("Accept hunk failed: {err}")),
        }
    }

    pub(crate) fn review_revert_hunk(&mut self, hunk: ReviewHunkSpec) {
        let (Some(tid), Some(path), Some(root)) = (
            self.review_ui.terminal_id.clone(),
            self.review_ui.active_path.clone(),
            self.active_root(),
        ) else {
            return;
        };
        let disk = WorkspaceManager::read_text_file(&root, &path).unwrap_or_default();
        let lease = match self.leases.acquire(&root, "review-hunk") {
            Ok(l) => l,
            Err(err) => {
                self.status_message = Some(err.to_string());
                return;
            }
        };
        let res = self.timeline.revert_hunk(&tid, &root, &path, &disk, &hunk);
        self.leases.release(&lease);
        match res {
            Ok(out) => {
                if out.fully_reverted && WorkspaceManager::read_text_file(&root, &path).is_err() {
                    self.apply_editor_disk_deleted(&path);
                } else {
                    self.editor.apply_disk_change(&path, &out.next_disk);
                }
                self.refresh_tree();
                if out.fully_reverted {
                    self.review_ui.active_path = self
                        .timeline
                        .modified_files(&tid)
                        .first()
                        .map(|f| f.rel_path.clone());
                    self.status_message = Some(format!("Reverted {path}"));
                } else {
                    self.status_message = Some(format!("Reverted hunk in {path}"));
                }
                self.refresh_review_hunks();
                self.hide_review_pane_if_empty();
            }
            Err(err) => self.status_message = Some(format!("Revert hunk failed: {err}")),
        }
    }
}

/// Visual hierarchy for Mineral Precision action buttons across Review,
/// Activity, Checks, Plan Board, and Worldlines panels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ButtonStyle {
    /// Solid accent primary CTA (at most one per header or toolbar).
    Primary,
    /// Clean monochrome surface button matching Selt's native chrome.
    Secondary,
    /// Borderless quiet toolbar button (matches editor Save / Find / Diff / Wrap).
    Ghost,
    /// Clean monochrome surface with semantic tinted label (e.g. green Accept,
    /// red Revert/Discard) and gentle tinted hover.
    Tinted(Color),
}

pub(crate) fn action_pill(
    key: impl Into<String>,
    label: impl Into<String>,
    style: ButtonStyle,
    p: SeltPalette,
    on_press: impl Fn(&mut AppState) + 'static,
) -> El {
    action_pill_sized(key, label, 24.0, style, p, on_press)
}

pub(crate) fn action_pill_sized(
    key: impl Into<String>,
    label: impl Into<String>,
    height: f32,
    style: ButtonStyle,
    p: SeltPalette,
    on_press: impl Fn(&mut AppState) + 'static,
) -> El {
    let text_label = label.into();
    let (bg, border, hover_bg, fg, weight) = match style {
        ButtonStyle::Primary => (p.accent, p.accent, p.accent.alpha(0.86), p.on_accent, 600.0),
        ButtonStyle::Secondary => (p.bg_raised, p.border, p.bg_hover, p.text, 500.0),
        ButtonStyle::Ghost => (
            Color::TRANSPARENT,
            Color::TRANSPARENT,
            p.bg_hover,
            p.text_dim,
            500.0,
        ),
        ButtonStyle::Tinted(tint) => (p.bg_raised, p.border, tint.alpha(0.14), tint, 500.0),
    };

    el().key(key.into())
        .role("button")
        .label(text_label.clone())
        .focusable(true)
        .h(height)
        .px(10.0)
        .w_fit()
        .shrink_by(0.0)
        .center()
        .radius(6.0)
        .cursor(Cursor::Pointer)
        .fill(bg)
        .hover(hover_bg)
        .border(1.0, border)
        .on_press(on_press)
        .child(
            text(text_label)
                .font(TextStyle::new(11.5, weight))
                .color(fg)
                .a11y_hidden(),
        )
}

/// Compact left-aligned `×` close button shared by closeable right-pane panels
/// (Checks, Plan Board, Worldlines, Review, Snapshot).
pub(crate) fn panel_close_btn(
    key: &'static str,
    a11y_label: &'static str,
    p: SeltPalette,
    on_press: impl Fn(&mut AppState, &mut Tx) + 'static,
) -> El {
    el().key(key)
        .role("button")
        .label(a11y_label)
        .focusable(true)
        .size(24.0, 24.0)
        .shrink_by(0.0)
        .center()
        .radius(6.0)
        .cursor(Cursor::Pointer)
        .fill(Color::TRANSPARENT)
        .hover(p.bg_hover)
        .on_press(on_press)
        .child(
            text("×")
                .font(TextStyle::new(14.0, 500.0))
                .color(p.text_dim)
                .a11y_hidden(),
        )
}

fn status_badge_color(status: ReviewFileStatus, p: SeltPalette) -> Color {
    match status {
        ReviewFileStatus::Created => p.green,
        ReviewFileStatus::Modified => p.accent,
        ReviewFileStatus::Deleted => p.red,
    }
}

pub(crate) fn review_pane(state: &AppState, p: SeltPalette) -> El {
    let mono = TextStyle::new(12.0, 400.0).mono();
    if let Some(snap) = &state.review_ui.snapshot_view {
        return render_snapshot_pane(
            snap,
            state.review_ui.snapshot_scroll_x,
            state.review_ui.snapshot_scroll_y,
            state.review_ui.snapshot_viewport_w,
            state.review_ui.snapshot_viewport_h,
            mono,
            p,
        );
    }

    let tid = state
        .review_ui
        .terminal_id
        .clone()
        .or_else(|| state.terminals.active_tab().map(|t| t.id.clone()))
        .unwrap_or_default();
    let files = state.timeline.modified_files(&tid);
    let active_path = state
        .review_ui
        .active_path
        .clone()
        .filter(|ap| files.iter().any(|f| f.rel_path == *ap))
        .or_else(|| files.first().map(|f| f.rel_path.clone()));

    let mut file_tabs = row().grow(1.0).min_w(0.0).center_y().gap(4.0).scroll_x();
    for (idx, file) in files.iter().enumerate() {
        let is_active = active_path.as_deref() == Some(file.rel_path.as_str());
        let rel = file.rel_path.clone();
        let badge_col = status_badge_color(file.status, p);
        file_tabs = file_tabs.child(
            row()
                .key(format!("review-file-{idx}"))
                .role("tab")
                .label(file.rel_path.clone())
                .focusable(true)
                .h(26.0)
                .px(space::S2)
                .w_fit()
                .shrink_by(0.0)
                .center_y()
                .gap(6.0)
                .radius(6.0)
                .cursor(Cursor::Pointer)
                .fill(if is_active {
                    p.bg_raised
                } else {
                    Color::TRANSPARENT
                })
                .border(
                    1.0,
                    if is_active {
                        p.border
                    } else {
                        Color::TRANSPARENT
                    },
                )
                .hover(p.bg_hover)
                .on_press(move |s: &mut AppState| s.select_review_file(&rel))
                .child(
                    text(file.status.badge())
                        .font(TextStyle::new(10.5, 600.0).mono())
                        .color(badge_col)
                        .a11y_hidden(),
                )
                .child(
                    text(file.rel_path.clone())
                        .font(TextStyle::new(11.5, 500.0).mono())
                        .color(if is_active { p.text } else { p.text_dim })
                        .a11y_hidden(),
                ),
        );
    }

    let mut header = row()
        .key("review-header")
        .w_full()
        .h(38.0)
        .px(10.0)
        .center_y()
        .gap(6.0)
        .fill(p.bg_panel)
        .child(file_tabs);

    let mut actions_bar: Option<El> = None;
    if let Some(path) = active_path.clone() {
        let open_path = path.clone();
        let hunk_count = state.review_ui.cached_hunks.len();
        header = header
            .child(action_pill(
                "review-mode-toggle",
                if state.review_ui.side_by_side {
                    "Unified"
                } else {
                    "Split"
                },
                ButtonStyle::Ghost,
                p,
                |s| s.toggle_review_side_by_side(),
            ))
            .child(action_pill(
                "review-open",
                "Open",
                ButtonStyle::Secondary,
                p,
                move |s| {
                    s.close_review_pane();
                    s.open_file(&open_path, false);
                },
            ));

        let mut bar = row()
            .key("review-actions-bar")
            .w_full()
            .h(34.0)
            .px(space::S2)
            .center_y()
            .gap(6.0)
            .fill(p.bg_panel);
        if hunk_count > 1 {
            bar = bar
                .child(
                    el().key("review-hunk-prev")
                        .role("button")
                        .label("Previous hunk")
                        .focusable(true)
                        .h(24.0)
                        .px(9.0)
                        .w_fit()
                        .shrink_by(0.0)
                        .center()
                        .radius(6.0)
                        .cursor(Cursor::Pointer)
                        .fill(Color::TRANSPARENT)
                        .hover(p.bg_hover)
                        .border(1.0, Color::TRANSPARENT)
                        .on_press(|s: &mut AppState, tx: &mut rune::Tx| {
                            if s.review_step_hunk(-1) {
                                s.scroll_active_review_hunk(tx);
                            }
                        })
                        .child(
                            text("↑")
                                .font(TextStyle::new(11.5, 500.0))
                                .color(p.text_dim)
                                .a11y_hidden(),
                        ),
                )
                .child(
                    text(format!(
                        "{}/{}",
                        state.review_ui.active_hunk_idx + 1,
                        hunk_count
                    ))
                    .font(TextStyle::new(11.0, 500.0).mono())
                    .color(p.text_dim)
                    .shrink_by(0.0),
                )
                .child(
                    el().key("review-hunk-next")
                        .role("button")
                        .label("Next hunk")
                        .focusable(true)
                        .h(24.0)
                        .px(9.0)
                        .w_fit()
                        .shrink_by(0.0)
                        .center()
                        .radius(6.0)
                        .cursor(Cursor::Pointer)
                        .fill(Color::TRANSPARENT)
                        .hover(p.bg_hover)
                        .border(1.0, Color::TRANSPARENT)
                        .on_press(|s: &mut AppState, tx: &mut rune::Tx| {
                            if s.review_step_hunk(1) {
                                s.scroll_active_review_hunk(tx);
                            }
                        })
                        .child(
                            text("↓")
                                .font(TextStyle::new(11.5, 500.0))
                                .color(p.text_dim)
                                .a11y_hidden(),
                        ),
                );
        } else {
            bar = bar.child(
                text(if hunk_count == 1 {
                    "1 hunk".to_string()
                } else {
                    "No diff hunks".to_string()
                })
                .font(type_::LABEL)
                .color(p.text_dim),
            );
        }
        bar = bar
            .child(spacer())
            .child(action_pill(
                "review-commit",
                "Commit Msg",
                ButtonStyle::Secondary,
                p,
                |s| s.suggest_commit_for_active_review(),
            ))
            .child(action_pill(
                "review-accept",
                "Accept",
                ButtonStyle::Tinted(p.green),
                p,
                |s| {
                    s.review_accept_active_file();
                },
            ))
            .child(action_pill(
                "review-revert",
                "Revert",
                ButtonStyle::Tinted(p.red),
                p,
                |s| {
                    s.review_revert_active_file();
                },
            ));
        actions_bar = Some(bar);
    }

    header = header.child(panel_close_btn(
        "review-back",
        "Close Review",
        p,
        |s, tx| {
            s.close_review_pane();
            s.focus_terminal_if_visible(tx);
        },
    ));

    let mut root_col = col()
        .key("review-pane")
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .clip_x()
        .radius(radius::LG)
        .fill(p.bg)
        .border(1.0, p.border)
        .child(header)
        .child(el().w_full().h(1.0).fill(p.border));

    if let Some(bar) = actions_bar {
        root_col = root_col
            .child(bar)
            .child(el().w_full().h(1.0).fill(p.border));
    }

    if let Some(undo) = &state.review_ui.undo_revert {
        root_col = root_col
            .child(
                row()
                    .key("review-undo-banner")
                    .w_full()
                    .h(32.0)
                    .px(space::S3)
                    .center_y()
                    .gap(8.0)
                    .fill(p.bg_raised)
                    .child(
                        text(format!("Reverted {}", undo.rel_path))
                            .font(type_::BODY)
                            .color(p.text)
                            .grow(1.0)
                            .min_w(0.0)
                            .truncate(),
                    )
                    .child(action_pill(
                        "review-undo-btn",
                        "Undo",
                        ButtonStyle::Primary,
                        p,
                        |s| s.review_undo_last_revert(),
                    ))
                    .child(panel_close_btn(
                        "review-undo-dismiss",
                        "Dismiss undo banner",
                        p,
                        |s, tx| {
                            s.review_ui.undo_revert = None;
                            s.hide_review_pane_if_empty();
                            if s.right_pane == RightPane::None {
                                s.focus_terminal_if_visible(tx);
                            }
                        },
                    )),
            )
            .child(el().w_full().h(1.0).fill(p.border));
    }

    let mut body = col()
        .key("review-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .padding(space::S3)
        .gap(10.0)
        .scroll(ScrollSpec::default());

    if let Some(err) = &state.review_ui.cached_error {
        body = body.child(text(err.clone()).font(type_::BODY).color(p.red));
    } else if active_path.is_some() {
        let hunks = &state.review_ui.cached_hunks;
        if !hunks.is_empty() {
            for card in render_review_hunks(
                hunks,
                &state.review_ui.cached_baseline,
                &state.review_ui.cached_current,
                state.review_ui.side_by_side,
                state.review_ui.active_hunk_idx,
                mono,
                p,
            ) {
                body = body.child(card);
            }
        } else {
            body = body.child(
                text("No remaining diff hunks for this file.")
                    .font(type_::BODY)
                    .color(p.text_dim),
            );
        }
    } else {
        body = body.child(
            text("All agent changes have been reviewed.")
                .font(type_::BODY)
                .color(p.text_dim),
        );
    }

    root_col.child(body)
}
