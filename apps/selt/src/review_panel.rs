//! Change Review diff pane & timeline snapshot viewer (`v0.1.80:src/review.ts`).
//!
//! Displays per-hunk diff cards with fail-closed Accept Hunk / Revert Hunk
//! buttons, whole-file Accept / Revert with 1-click Undo banner, file switcher
//! pills, and read-only timeline moment snapshot inspection.

use std::path::PathBuf;

use rune::tok::{TextStyle, radius};
use rune::{Color, Cursor, El, ScrollSpec, Tx, col, el, row, text};
use selt_runtime::commit_message::{CommitDiffFile, CommitFileStatus};
use selt_runtime::timeline::{
    ReviewFileStatus, ReviewScope, content_sha256_hex, scan_git_review_status,
};
use selt_runtime::workspace::WorkspaceManager;
use selt_shared::review_hunk::{ReviewHunkSpec, ReviewHunkView};

use crate::app::{ActivePane, AppState, RightPane};
use crate::review_diff::{render_review_hunks, render_snapshot_pane};
use crate::theme::SeltPalette;
use crate::timeline_bar::SnapshotPreview;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UndoRevertBanner {
    pub(crate) scope: ReviewScope,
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
    pub(crate) fn sync_terminal_review_scopes(&mut self) {
        let bindings: Vec<(String, ReviewScope)> = self
            .terminals
            .tabs
            .iter()
            .map(|tab| {
                let scope = if self.worldlines.is_candidate_terminal(&tab.id) {
                    ReviewScope::Terminal(tab.id.clone())
                } else {
                    ReviewScope::Project(selt_shared::project_keys::canonicalize_project_key(
                        &tab.project_key,
                    ))
                };
                (tab.id.clone(), scope)
            })
            .collect();
        for (tid, scope) in bindings {
            self.timeline.bind_terminal_scope(&tid, scope);
        }
    }

    pub(crate) fn active_review_scope(&self) -> ReviewScope {
        if let Some(active) = self.terminals.active_tab() {
            if self.worldlines.is_candidate_terminal(&active.id) {
                return ReviewScope::Terminal(active.id.clone());
            }
            if !self.timeline.has_bound_scope(&active.id) {
                let legacy = ReviewScope::Terminal(active.id.clone());
                if self.timeline.modified_count_for_scope(&legacy) > 0 {
                    return legacy;
                }
            }
        }
        ReviewScope::Project(selt_shared::project_keys::canonicalize_project_key(
            &self.active_project_key(),
        ))
    }

    pub(crate) fn review_scope_for_ui(&self) -> ReviewScope {
        if let Some(tid) = self.review_ui.terminal_id.as_deref()
            && self.worldlines.is_candidate_terminal(tid)
        {
            return ReviewScope::Terminal(tid.to_string());
        }
        self.active_review_scope()
    }

    pub(crate) fn review_root_for_scope(&self, scope: &ReviewScope) -> Option<PathBuf> {
        if let ReviewScope::Terminal(tid) = scope
            && self.worldlines.is_candidate_terminal(tid)
            && let Some(tab) = self.terminals.tabs.iter().find(|t| t.id == *tid)
            && !tab.cwd.as_os_str().is_empty()
        {
            return Some(tab.cwd.clone());
        }
        self.active_root()
    }

    pub(crate) fn refresh_git_review_status(&mut self) {
        let scope = self.active_review_scope();
        let Some(root) = self.review_root_for_scope(&scope) else {
            self.bg_review.cancel();
            return;
        };
        if !root.is_dir() {
            return;
        }
        if let Some(wake) = self.bg_wake.clone() {
            self.bg_review.dispatch(scope, root, wake);
        } else {
            let snap = scan_git_review_status(&root);
            if self.timeline.reconcile_git_snapshot(&scope, &root, &snap) {
                self.refresh_review_hunks();
            }
        }
    }

    pub(crate) fn refresh_review_hunks(&mut self) {
        self.review_ui.cached_hunks.clear();
        self.review_ui.cached_baseline.clear();
        self.review_ui.cached_current.clear();
        self.review_ui.cached_disk_hash = None;
        self.review_ui.cached_error = None;
        if self.right_pane != RightPane::Review || self.review_ui.snapshot_view.is_some() {
            return;
        }
        let scope = self.review_scope_for_ui();
        let files = self.timeline.modified_files_for_scope(&scope);
        let active_path = self
            .review_ui
            .active_path
            .clone()
            .filter(|ap| files.iter().any(|f| f.rel_path == *ap))
            .or_else(|| files.first().map(|f| f.rel_path.clone()));
        self.review_ui.active_path = active_path.clone();
        let (Some(rel), Some(root)) = (active_path.as_deref(), self.review_root_for_scope(&scope))
        else {
            self.review_ui.active_hunk_idx = 0;
            return;
        };
        match self.timeline.hunks_for_scope(&scope, &root, rel) {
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
        let scope = self.review_scope_for_ui();
        let has_matching_undo = self
            .review_ui
            .undo_revert
            .as_ref()
            .is_some_and(|u| u.scope == scope);
        if self.right_pane != RightPane::Review
            || self.review_ui.snapshot_view.is_some()
            || has_matching_undo
        {
            return;
        }
        if self.timeline.modified_count_for_scope(&scope) == 0 {
            self.close_review_pane();
            self.pending_focus_terminal = true;
        }
    }

    pub(crate) fn open_review_for_active_terminal(&mut self) {
        self.sync_terminal_review_scopes();
        let tid = self.terminals.active_tab().map(|t| t.id.clone());
        let scope = self.active_review_scope();
        let files = self.timeline.modified_files_for_scope(&scope);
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
        self.review_ui.terminal_id = tid;
        self.review_ui.active_path = keep_active.or(first_path);
        self.terminal_fullscreen = false;
        self.active_pane = ActivePane::Editor;
        self.refresh_git_review_status();
        self.refresh_review_hunks();
    }

    pub(crate) fn select_review_file(&mut self, rel_path: &str) {
        self.review_ui.snapshot_view = None;
        self.review_ui.active_path = Some(rel_path.to_string());
        self.refresh_review_hunks();
    }

    pub(crate) fn suggest_commit_for_active_review(&mut self) {
        let scope = self.review_scope_for_ui();
        let Some(root) = self.review_root_for_scope(&scope) else {
            return;
        };
        let files: Vec<CommitDiffFile> = self
            .timeline
            .modified_files_for_scope(&scope)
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
        let Some(path) = self.review_ui.active_path.clone() else {
            return;
        };
        let scope = self.review_scope_for_ui();
        let root = self.review_root_for_scope(&scope);
        self.timeline
            .accept_file_in_scope(&scope, root.as_deref(), &path);
        self.review_ui.active_path = self
            .timeline
            .modified_files_for_scope(&scope)
            .first()
            .map(|f| f.rel_path.clone());
        self.refresh_review_hunks();
        self.hide_review_pane_if_empty();
    }

    pub(crate) fn sync_primary_editor_after_disk_write(
        &mut self,
        root: &std::path::Path,
        rel_path: &str,
        disk_now: Option<&str>,
    ) {
        if self.active_root().as_deref() != Some(root) {
            return;
        }
        match disk_now {
            Some(text) => self.editor.apply_disk_change(rel_path, text),
            None => self.apply_editor_disk_deleted(rel_path),
        }
    }

    pub(crate) fn refresh_tree_if_primary_root(&mut self, root: &std::path::Path) {
        if self.active_root().as_deref() == Some(root) {
            self.refresh_tree();
        }
    }

    pub(crate) fn review_revert_active_file(&mut self) {
        let Some(path) = self.review_ui.active_path.clone() else {
            return;
        };
        let scope = self.review_scope_for_ui();
        let Some(root) = self.review_root_for_scope(&scope) else {
            return;
        };
        let lease = match self.leases.acquire(&root, "review") {
            Ok(l) => l,
            Err(err) => {
                self.push_toast(crate::notifications::ToastTone::Error, err.to_string());
                return;
            }
        };
        let expected_hash = self.review_ui.cached_disk_hash.clone();
        let res = self.timeline.revert_file_checked_in_scope(
            &scope,
            &root,
            &path,
            expected_hash.as_deref(),
        );
        self.leases.release(&lease);
        match res {
            Ok(outcome) => {
                let disk_now = WorkspaceManager::read_text_file(&root, &path).ok();
                self.sync_primary_editor_after_disk_write(&root, &path, disk_now.as_deref());
                self.refresh_tree_if_primary_root(&root);
                let baseline = outcome.baseline;
                self.review_ui.undo_revert =
                    outcome.previous_disk.map(|content| UndoRevertBanner {
                        scope: scope.clone(),
                        rel_path: outcome.rel_path,
                        content,
                        baseline,
                    });
                self.review_ui.active_path = self
                    .timeline
                    .modified_files_for_scope(&scope)
                    .first()
                    .map(|f| f.rel_path.clone());
                self.refresh_review_hunks();
                self.hide_review_pane_if_empty();
            }
            Err(err) => self.push_toast(
                crate::notifications::ToastTone::Error,
                format!("Revert failed: {err}"),
            ),
        }
    }

    pub(crate) fn review_undo_last_revert(&mut self) {
        let Some(undo) = self.review_ui.undo_revert.clone() else {
            return;
        };
        let Some(root) = self.review_root_for_scope(&undo.scope) else {
            return;
        };
        let lease = match self.leases.acquire(&root, "review-undo") {
            Ok(l) => l,
            Err(err) => {
                self.push_toast(crate::notifications::ToastTone::Error, err.to_string());
                return;
            }
        };
        let write_res = WorkspaceManager::write_text_file(&root, &undo.rel_path, &undo.content);
        self.leases.release(&lease);
        match write_res {
            Ok(()) => {
                self.review_ui.undo_revert = None;
                self.timeline.restore_reverted_file_in_scope(
                    &undo.scope,
                    &undo.rel_path,
                    undo.baseline,
                    &undo.content,
                );
                if let ReviewScope::Terminal(tid) = &undo.scope {
                    self.review_ui.terminal_id = Some(tid.clone());
                }
                self.review_ui.active_path = Some(undo.rel_path.clone());
                self.sync_primary_editor_after_disk_write(
                    &root,
                    &undo.rel_path,
                    Some(&undo.content),
                );
                self.refresh_tree_if_primary_root(&root);
                self.refresh_review_hunks();
            }
            Err(err) => self.push_toast(
                crate::notifications::ToastTone::Error,
                format!("Undo failed: {err}"),
            ),
        }
    }

    pub(crate) fn review_accept_hunk(&mut self, hunk: ReviewHunkSpec) {
        let Some(path) = self.review_ui.active_path.clone() else {
            return;
        };
        let scope = self.review_scope_for_ui();
        let Some(root) = self.review_root_for_scope(&scope) else {
            return;
        };
        let disk = WorkspaceManager::read_text_file(&root, &path).unwrap_or_default();
        match self
            .timeline
            .accept_hunk_in_scope(&scope, &path, &disk, &hunk)
        {
            Ok(out) => {
                if out.fully_accepted {
                    self.review_ui.active_path = self
                        .timeline
                        .modified_files_for_scope(&scope)
                        .first()
                        .map(|f| f.rel_path.clone());
                }
                self.refresh_review_hunks();
                self.hide_review_pane_if_empty();
            }
            Err(err) => self.push_toast(
                crate::notifications::ToastTone::Error,
                format!("Accept hunk failed: {err}"),
            ),
        }
    }

    pub(crate) fn review_revert_hunk(&mut self, hunk: ReviewHunkSpec) {
        let Some(path) = self.review_ui.active_path.clone() else {
            return;
        };
        let scope = self.review_scope_for_ui();
        let Some(root) = self.review_root_for_scope(&scope) else {
            return;
        };
        let disk = WorkspaceManager::read_text_file(&root, &path).unwrap_or_default();
        let lease = match self.leases.acquire(&root, "review-hunk") {
            Ok(l) => l,
            Err(err) => {
                self.push_toast(crate::notifications::ToastTone::Error, err.to_string());
                return;
            }
        };
        let res = self
            .timeline
            .revert_hunk_in_scope(&scope, &root, &path, &disk, &hunk);
        self.leases.release(&lease);
        match res {
            Ok(out) => {
                let disk_now = if out.fully_reverted
                    && WorkspaceManager::read_text_file(&root, &path).is_err()
                {
                    None
                } else {
                    Some(out.next_disk.as_str())
                };
                self.sync_primary_editor_after_disk_write(&root, &path, disk_now);
                self.refresh_tree_if_primary_root(&root);
                if out.fully_reverted {
                    self.review_ui.active_path = self
                        .timeline
                        .modified_files_for_scope(&scope)
                        .first()
                        .map(|f| f.rel_path.clone());
                }
                self.refresh_review_hunks();
                self.hide_review_pane_if_empty();
            }
            Err(err) => self.push_toast(
                crate::notifications::ToastTone::Error,
                format!("Revert hunk failed: {err}"),
            ),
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
        ButtonStyle::Tinted(tint) => (
            tint.alpha(0.12),
            Color::TRANSPARENT,
            tint.alpha(0.20),
            tint,
            500.0,
        ),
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
                .font(TextStyle::new(12.0, weight))
                .color(fg)
                .a11y_hidden(),
        )
}

/// Shared uppercase micro section header for right-side panes.
pub(crate) fn section_label(label: impl Into<String>, p: SeltPalette) -> El {
    text(label.into())
        .font(TextStyle::new(11.0, 500.0))
        .color(p.text_dim.alpha(0.65))
}

/// Shared clipped hairline container for grouped rows and cards.
pub(crate) fn hairline_container(p: SeltPalette) -> El {
    col()
        .w_full()
        .min_w(0.0)
        .radius(radius::MD)
        .continuous_corners()
        .clip_rounded(radius::MD)
        .fill(p.bg_panel)
        .border(1.0, p.border.alpha(0.55))
}

/// Shared calm empty-state card used across right-side panes.
pub(crate) fn empty_card(title: &str, subtitle: &str, p: SeltPalette) -> El {
    let mut card = col()
        .w_full()
        .min_w(0.0)
        .px(16.0)
        .py(40.0)
        .gap(6.0)
        .center()
        .radius(radius::MD)
        .continuous_corners()
        .fill(p.bg_panel)
        .border(1.0, p.border.alpha(0.55))
        .child(
            text(title)
                .font(TextStyle::new(13.0, 500.0))
                .color(p.text)
                .max_w_full()
                .min_w(0.0)
                .wrap(),
        );
    if !subtitle.is_empty() {
        card = card.child(
            text(subtitle)
                .font(TextStyle::new(12.0, 400.0))
                .color(p.text_dim.alpha(0.65))
                .max_w_full()
                .min_w(0.0)
                .wrap(),
        );
    }
    card
}

/// Compact `×` close button shared by closeable right-pane panels
/// (Checks, Plan Board, Worldlines, Schedules, Review, Snapshot).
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
                .color(p.text_dim.alpha(0.65))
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

    let scope = state.review_scope_for_ui();
    let files = state.timeline.modified_files_for_scope(&scope);
    let active_path = state
        .review_ui
        .active_path
        .clone()
        .filter(|ap| files.iter().any(|f| f.rel_path == *ap))
        .or_else(|| files.first().map(|f| f.rel_path.clone()));

    let tier = state.right_pane_tier();
    let is_compact = tier.is_compact();
    let mut file_tabs = row()
        .key("review-file-tabs")
        .w_full()
        .h(36.0)
        .px(if is_compact { 10.0 } else { 16.0 })
        .center_y()
        .gap(if is_compact { 12.0 } else { 18.0 })
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border)
        .scroll_x()
        .scroll_x_wheel(true);
    for (idx, file) in files.iter().enumerate() {
        let is_active = active_path.as_deref() == Some(file.rel_path.as_str());
        let rel = file.rel_path.clone();
        let basename = file
            .rel_path
            .rsplit('/')
            .next()
            .unwrap_or(&file.rel_path)
            .to_string();
        let badge_col = status_badge_color(file.status, p);
        file_tabs = file_tabs.child(
            row()
                .key(format!("review-file-{idx}"))
                .role("tab")
                .label(file.rel_path.clone())
                .help(file.rel_path.clone())
                .focusable(true)
                .h(36.0)
                .w_fit()
                .shrink_by(0.0)
                .center_y()
                .gap(6.0)
                .cursor(Cursor::Pointer)
                .border_sides(
                    [0.0, 0.0, 2.0, 0.0],
                    if is_active {
                        p.accent
                    } else {
                        Color::TRANSPARENT
                    },
                )
                .on_press(move |s: &mut AppState| s.select_review_file(&rel))
                .child(
                    el().px(5.0)
                        .py(1.0)
                        .radius(4.0)
                        .shrink_by(0.0)
                        .fill(badge_col.alpha(0.14))
                        .child(
                            text(file.status.badge())
                                .font(TextStyle::new(10.5, 600.0).mono())
                                .color(badge_col)
                                .a11y_hidden(),
                        ),
                )
                .child(
                    text(basename)
                        .font(TextStyle::new(11.5, if is_active { 600.0 } else { 500.0 }).mono())
                        .color(if is_active { p.text } else { p.text_dim })
                        .a11y_hidden(),
                ),
        );
    }

    let subtitle = if files.is_empty() {
        "All reviewed".to_string()
    } else if files.len() == 1 {
        "1 file".to_string()
    } else {
        format!("{} files", files.len())
    };
    let title_group = row()
        .h(28.0)
        .min_w(0.0)
        .shrink_by(1.0)
        .center_y()
        .gap(6.0)
        .child(
            text("Review")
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
    let mut header_inner = row()
        .grow(1.0)
        .min_w(0.0)
        .center_y()
        .justify_between()
        .gap(6.0)
        .flex_wrap()
        .child(title_group);

    if !files.is_empty() {
        let revert_all_label = if state.activity_ui.confirm_clear_files {
            "Confirm Revert all"
        } else {
            "Revert all"
        };
        let header_actions = row()
            .min_w(0.0)
            .center_y()
            .gap(6.0)
            .flex_wrap()
            .child(action_pill(
                "review-accept-all",
                "Accept all",
                ButtonStyle::Tinted(p.green),
                p,
                |s| s.activity_accept_all_files(),
            ))
            .child(action_pill(
                "review-revert-all",
                revert_all_label,
                if state.activity_ui.confirm_clear_files {
                    ButtonStyle::Tinted(p.red)
                } else {
                    ButtonStyle::Ghost
                },
                p,
                |s| s.activity_revert_all_files_step(),
            ))
            .child(action_pill(
                "review-commit",
                "Commit",
                ButtonStyle::Ghost,
                p,
                |s| s.suggest_commit_for_active_review(),
            ));
        header_inner = header_inner.child(header_actions);
    }
    let header = row()
        .key("review-header")
        .w_full()
        .min_w(0.0)
        .min_h(42.0)
        .px(if is_compact { 10.0 } else { 14.0 })
        .py(7.0)
        .items_start()
        .gap(8.0)
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
        .child(header_inner)
        .child(el().h(28.0).center().shrink_by(0.0).child(panel_close_btn(
            "review-back",
            "Close Review",
            p,
            |s, tx| {
                s.close_review_pane();
                s.focus_terminal_if_visible(tx);
            },
        )));

    let mut actions_bar: Option<El> = None;
    if let Some(path) = active_path.clone() {
        let open_path = path.clone();
        let hunk_count = state.review_ui.cached_hunks.len();

        let mut controls = row()
            .max_w_full()
            .min_w(0.0)
            .center_y()
            .gap(6.0)
            .flex_wrap();
        if hunk_count > 1 {
            controls = controls
                .child(
                    el().key("review-hunk-prev")
                        .role("button")
                        .label("Previous hunk")
                        .focusable(true)
                        .h(22.0)
                        .px(6.0)
                        .w_fit()
                        .shrink_by(0.0)
                        .center()
                        .radius(6.0)
                        .cursor(Cursor::Pointer)
                        .fill(Color::TRANSPARENT)
                        .hover(p.bg_hover)
                        .on_press(|s: &mut AppState, tx: &mut rune::Tx| {
                            if s.review_step_hunk(-1) {
                                s.scroll_active_review_hunk(tx);
                            }
                        })
                        .child(
                            text("↑")
                                .font(TextStyle::new(12.0, 500.0))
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
                    .color(p.text_dim.alpha(0.65))
                    .shrink_by(0.0),
                )
                .child(
                    el().key("review-hunk-next")
                        .role("button")
                        .label("Next hunk")
                        .focusable(true)
                        .h(22.0)
                        .px(6.0)
                        .w_fit()
                        .shrink_by(0.0)
                        .center()
                        .radius(6.0)
                        .cursor(Cursor::Pointer)
                        .fill(Color::TRANSPARENT)
                        .hover(p.bg_hover)
                        .on_press(|s: &mut AppState, tx: &mut rune::Tx| {
                            if s.review_step_hunk(1) {
                                s.scroll_active_review_hunk(tx);
                            }
                        })
                        .child(
                            text("↓")
                                .font(TextStyle::new(12.0, 500.0))
                                .color(p.text_dim)
                                .a11y_hidden(),
                        ),
                );
        }
        controls = controls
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

        let bar = row()
            .key("review-actions-bar")
            .w_full()
            .min_w(0.0)
            .min_h(36.0)
            .px(if is_compact { 10.0 } else { 14.0 })
            .py(6.0)
            .center_y()
            .gap(6.0)
            .flex_wrap()
            .fill(p.bg)
            .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
            .child(
                text(path)
                    .font(TextStyle::new(11.5, 400.0).mono())
                    .color(p.text_dim)
                    .grow(1.0)
                    .min_w(120.0)
                    .truncate(),
            )
            .child(controls);
        actions_bar = Some(bar);
    }

    let mut root_col = col()
        .key("review-pane")
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .radius(radius::LG)
        .continuous_corners()
        .clip_rounded(radius::LG)
        .fill(p.bg)
        .border(1.0, p.border)
        .child(header);

    if !files.is_empty() {
        root_col = root_col.child(file_tabs);
    }

    if let Some(bar) = actions_bar {
        root_col = root_col.child(bar);
    }

    if let Some(undo) = &state.review_ui.undo_revert {
        root_col = root_col.child(
            row()
                .key("review-undo-banner")
                .w_full()
                .px(16.0)
                .py(8.0)
                .center_y()
                .gap(8.0)
                .fill(p.bg_raised)
                .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
                .child(
                    text(format!("Reverted {}", undo.rel_path))
                        .font(TextStyle::new(12.0, 400.0))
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
        );
    }

    let mut body = col()
        .key("review-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .padding(if is_compact { 10.0 } else { 16.0 })
        .gap(12.0)
        .scroll(ScrollSpec::default());

    if let Some(err) = &state.review_ui.cached_error {
        body = body.child(
            row()
                .key("review-error-banner")
                .w_full()
                .min_w(0.0)
                .items_start()
                .gap(8.0)
                .px(12.0)
                .py(10.0)
                .radius(radius::MD)
                .continuous_corners()
                .fill(p.red.alpha(0.08))
                .border(1.0, p.red.alpha(0.35))
                .child(
                    text(err.clone())
                        .font(TextStyle::new(12.0, 400.0))
                        .color(p.red)
                        .grow(1.0)
                        .shrink_by(1.0)
                        .min_w(0.0)
                        .wrap_anywhere(),
                )
                .child(crate::copy_button::copy_icon_button::<AppState>(
                    "review-error-copy",
                    "Copy error",
                    err.clone(),
                    p,
                )),
        );
    } else if active_path.is_some() {
        let hunks = &state.review_ui.cached_hunks;
        if !hunks.is_empty() {
            for card in render_review_hunks(
                hunks,
                &state.review_ui.cached_baseline,
                &state.review_ui.cached_current,
                state.review_ui.side_by_side,
                state.review_ui.active_hunk_idx,
                is_compact,
                mono,
                p,
            ) {
                body = body.child(card);
            }
        } else {
            body = body.child(
                empty_card(
                    "No remaining diff hunks",
                    "This file matches its baseline.",
                    p,
                )
                .key("review-no-hunks-empty"),
            );
        }
    } else {
        body = body.child(
            col()
                .key("review-empty-state")
                .w_full()
                .min_w(0.0)
                .px(16.0)
                .py(40.0)
                .gap(8.0)
                .center()
                .radius(radius::MD)
                .continuous_corners()
                .fill(p.bg_panel)
                .border(1.0, p.border.alpha(0.55))
                .child(
                    row()
                        .h(22.0)
                        .px(9.0)
                        .w_fit()
                        .shrink_by(0.0)
                        .center_y()
                        .gap(6.0)
                        .radius(999.0)
                        .fill(p.green.alpha(0.12))
                        .child(el().size(6.0, 6.0).radius(3.0).fill(p.green))
                        .child(
                            text("All changes reviewed")
                                .font(TextStyle::new(11.5, 500.0))
                                .color(p.green),
                        ),
                )
                .child(
                    text("Workspace is ready to commit")
                        .font(TextStyle::new(13.0, 500.0))
                        .color(p.text)
                        .max_w_full()
                        .min_w(0.0)
                        .wrap(),
                )
                .child(
                    text("Every modified file has been accepted or reverted cleanly.")
                        .font(TextStyle::new(12.0, 400.0))
                        .color(p.text_dim.alpha(0.65))
                        .max_w_full()
                        .min_w(0.0)
                        .wrap(),
                )
                .child(el().pt(4.0).child(action_pill(
                    "review-empty-commit-btn",
                    "Draft Commit Message",
                    ButtonStyle::Primary,
                    p,
                    |s| s.suggest_commit_for_active_review(),
                ))),
        );
    }

    root_col.child(body)
}
