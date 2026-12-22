//! Worldlines Challenge bar, Evidence profile selector, 6-adapter Verdict Card,
//! and clickable per-file diff preview.

use std::sync::mpsc;

use crate::app::{AppState, RightPaneTier};
use crate::notifications::ToastTone;
use crate::review_panel::{
    ButtonStyle, action_pill_sized, hairline_container, panel_close_btn, section_label,
};
use crate::theme::SeltPalette;
use crate::worldlines_panel::{WorldlineBgOutcome, WorldlinesTab};
use rune::tok::TextStyle;
use rune::{Align, Color, Cursor, El, TextEdit, col, el, row, text, text_input};
use selt_runtime::verify::benchmark_config_from_pkg_text;
use selt_runtime::worldline_evidence::{
    CandidateEvidence, EvidenceEvalOptions, EvidenceHomeStore, EvidenceProfile, EvidenceVerdict,
    evaluate_worldline_evidence, rank_candidates,
};
use selt_runtime::worldlines::{WorldlineLabel, WorldlineManager};
use selt_shared::review_hunk::compute_review_hunks;

impl AppState {
    pub(crate) fn start_worldline_challenge(&mut self) {
        if self.worldlines_ui.busy_op.is_some() {
            return;
        }
        let Some(root) = self.active_root() else {
            self.push_toast(
                ToastTone::Warning,
                "Open a Git project folder before starting a challenge",
            );
            return;
        };
        let prompt = self.worldlines_ui.challenge_input.text.trim().to_string();
        let active_session = self.active_agent_session_bundle_dir();
        if let Some(wake) = self.bg_wake.clone() {
            let ddir = self.worldlines_data_dir();
            let (tx, rx) = mpsc::channel();
            self.worldlines_ui.busy_op = Some("Starting A/B challenge…".into());
            self.worldlines_ui.bg_op_rx = Some(rx);
            std::thread::spawn(move || {
                let mut mgr = WorldlineManager::new(ddir);
                let result = mgr.start_challenge(&root, &prompt, active_session.as_deref(), None);
                let _ = tx.send(WorldlineBgOutcome::Challenge {
                    manager: mgr,
                    prompt,
                    result,
                });
                wake();
            });
            return;
        }
        let res = self
            .worldlines
            .start_challenge(&root, &prompt, active_session.as_deref(), None);
        self.apply_start_challenge_result(&prompt, res);
    }

    fn apply_start_challenge_result(
        &mut self,
        prompt: &str,
        res: Result<selt_runtime::worldlines::WorldlineComparison, String>,
    ) {
        match res {
            Ok(cmp) => {
                self.worldlines_ui.challenge_input = TextEdit::new("");
                self.worldlines_ui.composer_open = false;
                self.worldlines_ui.active_tab = Some(WorldlinesTab::Pairs);
                let mut launched = 0usize;
                let prompt_opt = (!prompt.is_empty()).then_some(prompt);
                if self.bg_wake.is_some()
                    && crate::terminal_chooser::resolve_core_agent_bin().is_some()
                {
                    if let Ok(tid_a) = self.spawn_worldline_candidate_agent(
                        cmp.candidate_a.root.clone(),
                        WorldlineLabel::A,
                        cmp.candidate_a.session_dir.clone(),
                        prompt_opt,
                    ) {
                        self.worldlines
                            .set_candidate_terminal(&cmp.id, WorldlineLabel::A, tid_a);
                        launched += 1;
                    }
                    if let Ok(tid_b) = self.spawn_worldline_candidate_agent(
                        cmp.candidate_b.root.clone(),
                        WorldlineLabel::B,
                        cmp.candidate_b.session_dir.clone(),
                        prompt_opt,
                    ) {
                        self.worldlines
                            .set_candidate_terminal(&cmp.id, WorldlineLabel::B, tid_b);
                        launched += 1;
                    }
                }
                self.open_worldlines_panel();
                let _ = (cmp, launched);
            }
            Err(err) => self.push_toast(ToastTone::Error, err),
        }
    }

    pub(crate) fn select_evidence_profile(&mut self, profile: EvidenceProfile) {
        self.worldlines_ui.evidence_profile = profile;
        let data_dir = self
            .worldlines
            .worlds_root()
            .parent()
            .unwrap_or_else(|| self.worldlines.worlds_root());
        let store = EvidenceHomeStore::new(data_dir);
        let ids: Vec<String> = self
            .worldlines
            .comparisons()
            .into_iter()
            .map(|c| c.id.clone())
            .collect();
        for id in ids {
            if let Some(cached) = store.load(&id, profile) {
                self.worldlines_ui.evidence_by_cmp.insert(id, cached);
            } else if let Some(prev) = self.worldlines_ui.evidence_by_cmp.get(&id).cloned() {
                let reranked = rank_candidates(&id, profile, prev.candidate_a, prev.candidate_b);
                self.worldlines_ui.evidence_by_cmp.insert(id, reranked);
            }
        }
    }

    pub(crate) fn evaluate_worldline_evidence_action(&mut self, cmp_id: &str) {
        let profile = self.worldlines_ui.evidence_profile;
        let mine_paths = self
            .workspace
            .active_project()
            .map(|p| p.mine_paths.iter().cloned().collect())
            .unwrap_or_default();
        let benchmark = self
            .worldlines
            .comparison(cmp_id)
            .map(|c| c.primary_root.clone())
            .or_else(|| self.active_root())
            .and_then(|root| std::fs::read_to_string(root.join("package.json")).ok())
            .and_then(|pkg| benchmark_config_from_pkg_text(&pkg));
        let opts = EvidenceEvalOptions {
            verify_runs: 1,
            verify_command: None,
            benchmark,
            mine_paths,
            sandbox_offline: self.checks_ui.sandbox_offline,
        };
        let data_dir = self
            .worldlines
            .worlds_root()
            .parent()
            .unwrap_or_else(|| self.worldlines.worlds_root())
            .to_path_buf();

        if let Some(wake) = self.bg_wake.clone() {
            let (tx, rx) = mpsc::channel();
            let cid = cmp_id.to_string();
            let ddir = data_dir.clone();
            self.worldlines_ui.evaluating_cmp = Some(cid.clone());
            self.worldlines_ui.bg_evidence_rx = Some(rx);
            self.worldlines_ui.active_tab = Some(WorldlinesTab::Evidence);
            std::thread::spawn(move || {
                let mut bg_mgr = WorldlineManager::new(ddir.clone());
                let res = evaluate_worldline_evidence(&mut bg_mgr, &cid, profile, &opts);
                if let Ok(ref verdict) = res {
                    let _ = EvidenceHomeStore::new(&ddir).save(verdict);
                }
                let _ = tx.send((bg_mgr, res));
                wake();
            });
            return;
        }

        match evaluate_worldline_evidence(&mut self.worldlines, cmp_id, profile, &opts) {
            Ok(verdict) => {
                let _ = EvidenceHomeStore::new(&data_dir).save(&verdict);
                self.worldlines_ui
                    .evidence_by_cmp
                    .insert(cmp_id.to_string(), verdict);
                self.worldlines_ui.active_tab = Some(WorldlinesTab::Evidence);
            }
            Err(err) => self.push_toast(
                ToastTone::Error,
                format!("Evidence evaluation failed: {err}"),
            ),
        }
    }

    pub(crate) fn export_worldline_bundle(&mut self, cmp_id: &str, label: WorldlineLabel) {
        if let Some(wake) = self.bg_wake.clone() {
            if self.worldlines_ui.busy_op.is_some() {
                return;
            }
            let ddir = self.worldlines_data_dir();
            let cid = cmp_id.to_string();
            let (tx, rx) = mpsc::channel();
            self.worldlines_ui.busy_op = Some("Exporting bundle…".into());
            self.worldlines_ui.bg_op_rx = Some(rx);
            std::thread::spawn(move || {
                let mut mgr = WorldlineManager::new(ddir);
                let result = mgr.export_bundle(&cid, label);
                let _ = tx.send(WorldlineBgOutcome::ExportBundle {
                    manager: mgr,
                    label,
                    result,
                });
                wake();
            });
            return;
        }
        match self.worldlines.export_bundle(cmp_id, label) {
            Ok(dir) => {
                let msg = format!(
                    "Exported Candidate {} bundle to {}",
                    label.as_str(),
                    dir.display()
                );
                self.push_success_toast(msg);
            }
            Err(err) => self.push_toast(ToastTone::Error, format!("Bundle export failed: {err}")),
        }
    }

    pub(crate) fn preview_worldline_ab_file_diff(&mut self, cmp_id: &str, rel_path: &str) {
        let Some(cmp) = self.worldlines.comparison(cmp_id).cloned() else {
            return;
        };
        let a_text = self
            .worldlines
            .read_state_file(cmp_id, &cmp.candidate_a.head_state_id, rel_path)
            .ok()
            .flatten()
            .unwrap_or_default();
        let b_text = self
            .worldlines
            .read_state_file(cmp_id, &cmp.candidate_b.head_state_id, rel_path)
            .ok()
            .flatten()
            .unwrap_or_default();
        let mut out = format!("--- A/{rel_path}\n+++ B/{rel_path}\n");
        for h in compute_review_hunks(&a_text, &b_text) {
            out.push_str(&format!(
                "@@ -{},{} +{},{} @@\n",
                h.spec.original_start_line_number,
                h.original_lines.len(),
                h.spec.modified_start_line_number,
                h.modified_lines.len()
            ));
            for l in &h.original_lines {
                out.push_str(&format!("-{l}\n"));
            }
            for l in &h.modified_lines {
                out.push_str(&format!("+{l}\n"));
            }
        }
        self.worldlines_ui.file_diff_preview = Some((format!("A ⇄ B · {rel_path}"), out));
        self.worldlines_ui.active_tab = Some(WorldlinesTab::Compare);
    }

    pub(crate) fn preview_worldline_file_diff(
        &mut self,
        cmp_id: &str,
        label: WorldlineLabel,
        rel_path: &str,
    ) {
        let Some(cmp) = self.worldlines.comparison(cmp_id).cloned() else {
            return;
        };
        let head = cmp.candidate(label).head_state_id.clone();
        let before = self
            .worldlines
            .read_state_file(cmp_id, &cmp.base_state_id, rel_path)
            .ok()
            .flatten()
            .unwrap_or_default();
        let after = self
            .worldlines
            .read_state_file(cmp_id, &head, rel_path)
            .ok()
            .flatten()
            .unwrap_or_default();
        let mut out = format!("--- a/{rel_path}\n+++ b/{rel_path}\n");
        for h in compute_review_hunks(&before, &after) {
            out.push_str(&format!(
                "@@ -{},{} +{},{} @@\n",
                h.spec.original_start_line_number,
                h.original_lines.len(),
                h.spec.modified_start_line_number,
                h.modified_lines.len()
            ));
            for l in &h.original_lines {
                out.push_str(&format!("-{l}\n"));
            }
            for l in &h.modified_lines {
                out.push_str(&format!("+{l}\n"));
            }
        }
        self.worldlines_ui.file_diff_preview =
            Some((format!("Candidate {} · {rel_path}", label.as_str()), out));
        self.worldlines_ui.active_tab = Some(WorldlinesTab::Compare);
    }

    pub(crate) fn poll_worldlines_background(&mut self) -> bool {
        let mut changed = false;
        if !self.worldlines_ui.recovery_notified {
            self.worldlines_ui.recovery_notified = true;
            for rep in self.worldlines.take_recovery_reports() {
                if rep.action == "rolled-back" {
                    self.push_toast(
                        ToastTone::Warning,
                        format!(
                            "Recovered interrupted promotion for {} ({} file(s) restored)",
                            rep.comparison_id, rep.restored_files
                        ),
                    );
                    changed = true;
                }
            }
        }
        if let Some(rx) = &self.worldlines_ui.bg_op_rx {
            match rx.try_recv() {
                Ok(outcome) => {
                    self.worldlines_ui.bg_op_rx = None;
                    self.worldlines_ui.busy_op = None;
                    if let Some(lease) = self.worldlines_ui.pending_promote_lease.take() {
                        self.leases.release(&lease);
                    }
                    match outcome {
                        WorldlineBgOutcome::Fork { manager, result } => {
                            self.merge_worldlines_manager(manager);
                            match result {
                                Ok(_cmp) => {
                                    self.open_worldlines_panel();
                                }
                                Err(err) => self.push_toast(ToastTone::Error, err),
                            }
                        }
                        WorldlineBgOutcome::Challenge {
                            manager,
                            prompt,
                            result,
                        } => {
                            self.merge_worldlines_manager(manager);
                            self.apply_start_challenge_result(&prompt, result);
                        }
                        WorldlineBgOutcome::Refresh { manager } => {
                            self.merge_worldlines_manager(manager);
                        }
                        WorldlineBgOutcome::Promote {
                            manager,
                            root,
                            cmp_id,
                            label,
                            result,
                        } => {
                            self.merge_worldlines_manager(manager);
                            self.apply_promote_worldline_result(&root, &cmp_id, label, result);
                        }
                        WorldlineBgOutcome::Discard {
                            manager,
                            cmp_id,
                            result,
                        } => {
                            self.merge_worldlines_manager(manager);
                            self.apply_discard_worldline_result(&cmp_id, result);
                        }
                        WorldlineBgOutcome::CompareAb {
                            manager,
                            cmp_id,
                            result,
                        } => {
                            self.merge_worldlines_manager(manager);
                            match result {
                                Ok(files) => {
                                    self.worldlines_ui.ab_diff = Some((cmp_id, files));
                                    self.worldlines_ui.active_tab = Some(WorldlinesTab::Compare);
                                }
                                Err(err) => self.push_toast(
                                    ToastTone::Error,
                                    format!("Compare A ⇄ B failed: {err}"),
                                ),
                            }
                        }
                        WorldlineBgOutcome::ExportPatch {
                            manager,
                            cmp_id,
                            label,
                            result,
                        } => {
                            self.merge_worldlines_manager(manager);
                            match result {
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
                                    ToastTone::Error,
                                    format!("Export patch failed: {err}"),
                                ),
                            }
                        }
                        WorldlineBgOutcome::ExportBundle {
                            manager,
                            label,
                            result,
                        } => {
                            self.merge_worldlines_manager(manager);
                            match result {
                                Ok(dir) => {
                                    let msg = format!(
                                        "Exported Candidate {} bundle to {}",
                                        label.as_str(),
                                        dir.display()
                                    );
                                    self.push_success_toast(msg);
                                }
                                Err(err) => self.push_toast(
                                    ToastTone::Error,
                                    format!("Bundle export failed: {err}"),
                                ),
                            }
                        }
                        WorldlineBgOutcome::SuggestCommit {
                            manager,
                            title,
                            files,
                        } => {
                            self.merge_worldlines_manager(manager);
                            self.open_commit_modal_for_files(title, files);
                        }
                    }
                    changed = true;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.worldlines_ui.bg_op_rx = None;
                    let op = self
                        .worldlines_ui
                        .busy_op
                        .take()
                        .unwrap_or_else(|| "Worldline operation".to_string());
                    if let Some(lease) = self.worldlines_ui.pending_promote_lease.take() {
                        self.leases.release(&lease);
                    }
                    let msg = format!("{op} terminated unexpectedly");
                    self.push_toast(ToastTone::Error, msg);
                    changed = true;
                }
            }
        }
        if let Some(rx) = &self.worldlines_ui.bg_evidence_rx {
            match rx.try_recv() {
                Ok((bg_mgr, res)) => {
                    self.worldlines_ui.bg_evidence_rx = None;
                    self.worldlines_ui.evaluating_cmp = None;
                    self.merge_worldlines_manager(bg_mgr);
                    match res {
                        Ok(verdict) => {
                            let cid = verdict.comparison_id.clone();
                            self.worldlines_ui
                                .evidence_by_cmp
                                .insert(cid.clone(), verdict);
                        }
                        Err(err) => {
                            self.push_toast(
                                ToastTone::Error,
                                format!("Evidence evaluation failed: {err}"),
                            );
                        }
                    }
                    changed = true;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.worldlines_ui.bg_evidence_rx = None;
                    self.worldlines_ui.evaluating_cmp = None;
                    let msg = "Evidence evaluation worker terminated unexpectedly".to_string();
                    self.push_toast(ToastTone::Error, msg);
                    changed = true;
                }
            }
        }
        if let Some(rx) = &self.worldlines_ui.bg_retention_rx {
            match rx.try_recv() {
                Ok(msg) => {
                    self.worldlines_ui.bg_retention_rx = None;
                    if let crate::bg_ops::BgSearchResult::Retention(rep) = msg {
                        self.notify_retention_report(&rep);
                        changed = true;
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.worldlines_ui.bg_retention_rx = None;
                    let msg = "Session retention worker terminated unexpectedly".to_string();
                    self.push_toast(ToastTone::Error, msg);
                    changed = true;
                }
            }
        }
        changed |= self.poll_mcp_test();
        changed |= self.poll_agent_model_catalog();
        changed
    }
}

pub(crate) fn composer_bar(
    state: &AppState,
    tier: RightPaneTier,
    mono: TextStyle,
    p: SeltPalette,
) -> El {
    let input = text_input(&state.worldlines_ui.challenge_input, mono)
        .key("worldlines-challenge-input")
        .label("Challenge prompt")
        .single_line()
        .align_y(Align::Center)
        .min_w(0.0)
        .h(30.0)
        .px(10.0)
        .radius(6.0)
        .fill(p.bg)
        .border(1.0, p.border)
        .color(p.text)
        .placeholder("Challenge prompt for A/B candidates…", p.text_dim)
        .on_edit(|s: &mut AppState| &mut s.worldlines_ui.challenge_input)
        .on_submit(|s: &mut AppState, _| s.start_worldline_challenge());
    let challenge_btn = action_pill_sized(
        "worldlines-challenge-btn",
        "Challenge A/B",
        30.0,
        ButtonStyle::Secondary,
        p,
        |s| s.start_worldline_challenge(),
    );
    let fork_btn = action_pill_sized(
        "worldlines-fork-btn",
        "Fork A/B",
        30.0,
        ButtonStyle::Primary,
        p,
        |s| s.fork_worldline_for_active_project(),
    );
    let inner = if tier.is_compact() {
        col()
            .key("worldlines-challenge-bar")
            .w_full()
            .min_w(0.0)
            .gap(8.0)
            .child(input.w_full())
            .child(
                row()
                    .w_full()
                    .min_w(0.0)
                    .center_y()
                    .gap(8.0)
                    .flex_wrap()
                    .child(challenge_btn)
                    .child(fork_btn),
            )
    } else {
        row()
            .key("worldlines-challenge-bar")
            .w_full()
            .min_w(0.0)
            .center_y()
            .gap(8.0)
            .child(input.grow(1.0))
            .child(challenge_btn)
            .child(fork_btn)
    };
    hairline_container(p)
        .key("worldlines-composer")
        .px(12.0)
        .py(10.0)
        .child(inner)
}

pub(crate) fn evidence_profile_bar(state: &AppState, p: SeltPalette) -> El {
    let mut profiles = row()
        .key("worldlines-evidence-profiles")
        .w_full()
        .min_w(0.0)
        .center_y()
        .gap(4.0)
        .flex_wrap()
        .child(
            el().pr(6.0)
                .shrink_by(0.0)
                .child(section_label("PROFILE", p)),
        );
    for prof in EvidenceProfile::ALL {
        let active = state.worldlines_ui.evidence_profile == prof;
        profiles = profiles.child(
            el().key(format!("evidence-profile-{}", prof.id()))
                .role("button")
                .label(prof.label())
                .checked(active)
                .focusable(true)
                .h(24.0)
                .px(10.0)
                .w_fit()
                .shrink_by(0.0)
                .center()
                .radius(6.0)
                .cursor(Cursor::Pointer)
                .fill(if active {
                    p.bg_raised
                } else {
                    Color::TRANSPARENT
                })
                .hover(p.bg_hover)
                .on_press(move |s: &mut AppState| s.select_evidence_profile(prof))
                .child(
                    text(prof.label())
                        .font(TextStyle::new(12.0, 500.0))
                        .color(if active { p.text } else { p.text_dim })
                        .a11y_hidden(),
                ),
        );
    }
    profiles
}

fn format_tests(c: &CandidateEvidence) -> String {
    if c.verify.runs == 0 {
        "No runs".to_string()
    } else if c.verify.flaky {
        format!("{}/{} passed (flaky)", c.verify.passes, c.verify.runs)
    } else {
        format!("{}/{} passed", c.verify.passes, c.verify.runs)
    }
}

fn format_footprint(c: &CandidateEvidence) -> String {
    format!(
        "{} files (+{} / -{})",
        c.footprint.files_changed, c.footprint.lines_added, c.footprint.lines_removed
    )
}

fn format_dependencies(c: &CandidateEvidence) -> String {
    let added = c.dependencies.added.len();
    let removed = c.dependencies.removed.len();
    if added == 0 && removed == 0 {
        "No changes".to_string()
    } else if removed == 0 {
        format!("+{added} added")
    } else if added == 0 {
        format!("-{removed} removed")
    } else {
        format!("+{added} / -{removed}")
    }
}

fn format_api(c: &CandidateEvidence) -> String {
    let added = c.api.added_symbols.len();
    let removed = c.api.removed_symbols.len();
    if added == 0 && removed == 0 {
        "Unchanged".to_string()
    } else if removed == 0 {
        format!("+{added} symbol(s)")
    } else if added == 0 {
        format!("-{removed} symbol(s)")
    } else {
        format!("+{added} / -{removed}")
    }
}

fn format_trajectory(c: &CandidateEvidence) -> String {
    let err_word = if c.trajectory.tool_errors == 1 {
        "error"
    } else {
        "errors"
    };
    let rec_word = if c.trajectory.session_records == 1 {
        "step"
    } else {
        "steps"
    };
    format!(
        "{} {rec_word} · {} {err_word}",
        c.trajectory.session_records, c.trajectory.tool_errors
    )
}

fn format_benchmark(c: &CandidateEvidence) -> String {
    match &c.benchmark {
        Some(b) => format!("{:.2}{}", b.median_value, b.unit),
        None => "—".to_string(),
    }
}

#[allow(clippy::too_many_arguments)]
fn metric_row(
    label: &'static str,
    val_a: String,
    val_b: String,
    a_better: bool,
    b_better: bool,
    show_top_divider: bool,
    compact: bool,
    p: SeltPalette,
) -> El {
    let row_el = if compact {
        col()
            .w_full()
            .min_w(0.0)
            .px(12.0)
            .py(9.0)
            .gap(4.0)
            .child(
                text(label)
                    .font(TextStyle::new(11.5, 500.0))
                    .color(p.text_dim),
            )
            .child(
                row()
                    .w_full()
                    .min_w(0.0)
                    .center_y()
                    .gap(10.0)
                    .child(
                        text(format!("A: {val_a}"))
                            .font(TextStyle::new(11.5, 400.0).mono())
                            .color(if a_better { p.green } else { p.text })
                            .grow(1.0)
                            .min_w(0.0)
                            .truncate(),
                    )
                    .child(
                        text(format!("B: {val_b}"))
                            .font(TextStyle::new(11.5, 400.0).mono())
                            .color(if b_better { p.green } else { p.text })
                            .grow(1.0)
                            .min_w(0.0)
                            .truncate(),
                    ),
            )
    } else {
        row()
            .w_full()
            .min_w(0.0)
            .px(14.0)
            .py(10.0)
            .center_y()
            .gap(12.0)
            .child(
                el().w(112.0).shrink_by(0.0).child(
                    text(label)
                        .font(TextStyle::new(12.0, 500.0))
                        .color(p.text_dim),
                ),
            )
            .child(
                text(format!("A: {val_a}"))
                    .font(TextStyle::new(11.5, 400.0).mono())
                    .color(if a_better { p.green } else { p.text })
                    .grow(1.0)
                    .min_w(0.0)
                    .truncate(),
            )
            .child(
                text(format!("B: {val_b}"))
                    .font(TextStyle::new(11.5, 400.0).mono())
                    .color(if b_better { p.green } else { p.text })
                    .grow(1.0)
                    .min_w(0.0)
                    .truncate(),
            )
    };
    if show_top_divider {
        col()
            .w_full()
            .child(el().w_full().h(1.0).fill(p.border.alpha(0.45)))
            .child(row_el)
    } else {
        row_el
    }
}

pub(crate) fn evidence_verdict_card(
    idx: usize,
    verdict: &EvidenceVerdict,
    tier: RightPaneTier,
    p: SeltPalette,
) -> El {
    let compact = tier.is_compact();
    let winner_label = match verdict.winner {
        Some(WorldlineLabel::A) => "Winner: Candidate A",
        Some(WorldlineLabel::B) => "Winner: Candidate B",
        None => "Verdict: Tie",
    };
    let winner_col = if verdict.winner.is_some() {
        p.green
    } else {
        p.yellow
    };

    let a = &verdict.candidate_a;
    let b = &verdict.candidate_b;

    let tests_a_better = a.verify.passes > b.verify.passes
        || (a.verify.passes == b.verify.passes && !a.verify.flaky && b.verify.flaky);
    let tests_b_better = b.verify.passes > a.verify.passes
        || (b.verify.passes == a.verify.passes && !b.verify.flaky && a.verify.flaky);

    let a_lines = a.footprint.lines_added + a.footprint.lines_removed;
    let b_lines = b.footprint.lines_added + b.footprint.lines_removed;
    let foot_a_better = a_lines < b_lines;
    let foot_b_better = b_lines < a_lines;

    let deps_a_delta = a.dependencies.added.len();
    let deps_b_delta = b.dependencies.added.len();
    let deps_a_better = deps_a_delta < deps_b_delta;
    let deps_b_better = deps_b_delta < deps_a_delta;

    let api_a_removed = a.api.removed_symbols.len();
    let api_b_removed = b.api.removed_symbols.len();
    let api_a_better = api_a_removed < api_b_removed;
    let api_b_better = api_b_removed < api_a_removed;

    let traj_a_better = a.trajectory.tool_errors < b.trajectory.tool_errors;
    let traj_b_better = b.trajectory.tool_errors < a.trajectory.tool_errors;

    let winner_pill = row()
        .px(8.0)
        .py(3.0)
        .max_w(260.0)
        .min_w(0.0)
        .radius(999.0)
        .shrink_by(0.0)
        .center_y()
        .gap(6.0)
        .fill(winner_col.alpha(0.12))
        .child(
            el().size(6.0, 6.0)
                .shrink_by(0.0)
                .radius(999.0)
                .fill(winner_col),
        )
        .child(
            text(format!("{winner_label} · {}", verdict.profile.label()))
                .font(TextStyle::new(11.5, 500.0))
                .color(winner_col)
                .min_w(0.0)
                .truncate(),
        );
    let card_header = if compact {
        col()
            .w_full()
            .min_w(0.0)
            .px(12.0)
            .py(10.0)
            .gap(6.0)
            .child(row().w_full().min_w(0.0).flex_wrap().child(winner_pill))
            .child(
                text(verdict.reasons.join(" · "))
                    .font(TextStyle::new(12.0, 400.0))
                    .color(p.text_dim)
                    .w_full()
                    .min_w(0.0)
                    .wrap_anywhere(),
            )
    } else {
        row()
            .w_full()
            .min_w(0.0)
            .px(14.0)
            .py(11.0)
            .center_y()
            .gap(10.0)
            .child(winner_pill)
            .child(
                text(verdict.reasons.join(" · "))
                    .font(TextStyle::new(12.0, 400.0))
                    .color(p.text_dim)
                    .grow(1.0)
                    .min_w(0.0)
                    .truncate(),
            )
    };
    let mut card = hairline_container(p)
        .key(format!("worldline-evidence-card-{idx}"))
        .child(card_header)
        .child(metric_row(
            "Tests",
            format_tests(a),
            format_tests(b),
            tests_a_better,
            tests_b_better,
            true,
            compact,
            p,
        ))
        .child(metric_row(
            "Footprint",
            format_footprint(a),
            format_footprint(b),
            foot_a_better,
            foot_b_better,
            true,
            compact,
            p,
        ))
        .child(metric_row(
            "Dependencies",
            format_dependencies(a),
            format_dependencies(b),
            deps_a_better,
            deps_b_better,
            true,
            compact,
            p,
        ))
        .child(metric_row(
            "Public API",
            format_api(a),
            format_api(b),
            api_a_better,
            api_b_better,
            true,
            compact,
            p,
        ))
        .child(metric_row(
            "Trajectory",
            format_trajectory(a),
            format_trajectory(b),
            traj_a_better,
            traj_b_better,
            true,
            compact,
            p,
        ));

    if let (Some(ba), Some(bb)) = (&a.benchmark, &b.benchmark) {
        let bench_a_better = if ba.lower_is_better {
            ba.median_value < bb.median_value
        } else {
            ba.median_value > bb.median_value
        };
        let bench_b_better = if bb.lower_is_better {
            bb.median_value < ba.median_value
        } else {
            bb.median_value > ba.median_value
        };
        card = card.child(metric_row(
            "Benchmark",
            format_benchmark(a),
            format_benchmark(b),
            bench_a_better,
            bench_b_better,
            true,
            compact,
            p,
        ));
    } else if a.benchmark.is_some() || b.benchmark.is_some() {
        card = card.child(metric_row(
            "Benchmark",
            format_benchmark(a),
            format_benchmark(b),
            false,
            false,
            true,
            compact,
            p,
        ));
    }

    if !a.trajectory.mine_conflicts.is_empty() || !b.trajectory.mine_conflicts.is_empty() {
        card = card
            .child(el().w_full().h(1.0).fill(p.border.alpha(0.45)))
            .child(
                row()
                    .w_full()
                    .min_w(0.0)
                    .px(14.0)
                    .py(9.0)
                    .fill(p.yellow.alpha(0.04))
                    .child(
                        text("Warning: candidate modifies Mine-protected file(s).")
                            .font(TextStyle::new(11.5, 400.0))
                            .color(p.yellow)
                            .w_full()
                            .min_w(0.0)
                            .wrap_anywhere(),
                    ),
            );
    }
    card
}

pub(crate) fn file_diff_preview_box(
    title: &str,
    diff_text: &str,
    mono: TextStyle,
    p: SeltPalette,
) -> El {
    let mut diff_lines = col().w_full().gap(2.0);
    for line in diff_text.lines().take(200) {
        let col_line = if line.starts_with('+') && !line.starts_with("+++") {
            p.green
        } else if line.starts_with('-') && !line.starts_with("---") {
            p.red
        } else {
            p.text_dim
        };
        diff_lines = diff_lines.child(
            text(line.to_string())
                .font(mono)
                .color(col_line)
                .shrink_by(0.0),
        );
    }
    hairline_container(p)
        .key("worldlines-file-diff-preview")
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
                    text(format!("File Diff · {title}"))
                        .font(TextStyle::new(12.0, 600.0).mono())
                        .color(p.text)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                )
                .child(panel_close_btn(
                    "worldlines-file-diff-close",
                    "Close file diff",
                    p,
                    |s, _| s.worldlines_ui.file_diff_preview = None,
                )),
        )
        .child(
            el().w_full()
                .min_w(0.0)
                .scroll_x()
                .scroll_x_wheel(true)
                .child(diff_lines),
        )
}
