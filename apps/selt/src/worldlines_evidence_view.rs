//! Worldlines Challenge bar, Evidence profile selector, 6-adapter Verdict Card,
//! and clickable per-file diff preview.

use std::collections::BTreeSet;
use std::sync::mpsc;
use std::time::{SystemTime, UNIX_EPOCH};

use rune::tok::{TextStyle, radius, space, type_};
use rune::{Align, El, TextEdit, col, row, spacer, text, text_input};
use selt_runtime::session_retention::RetentionPolicy;
use selt_runtime::verify::benchmark_config_from_pkg_text;
use selt_runtime::worldline_evidence::{
    CandidateEvidence, EvidenceEvalOptions, EvidenceHomeStore, EvidenceProfile, EvidenceVerdict,
    evaluate_worldline_evidence, rank_candidates,
};
use selt_runtime::worldlines::{WorldlineLabel, WorldlineManager};
use selt_shared::review_hunk::compute_review_hunks;
use selt_terminal::state::TerminalTabKind;

use crate::app::AppState;
use crate::bg_ops::AsyncSearchHub;
use crate::notifications::ToastTone;
use crate::review_panel::{ButtonStyle, action_pill, action_pill_sized, panel_close_btn};
use crate::theme::SeltPalette;
use crate::worldlines_panel::WorldlineBgOutcome;

impl AppState {
    pub(crate) fn start_worldline_challenge(&mut self) {
        if self.worldlines_ui.busy_op.is_some() {
            return;
        }
        let Some(root) = self.active_root() else {
            self.status_message =
                Some("Open a Git project folder before starting a challenge".into());
            return;
        };
        let prompt = self.worldlines_ui.challenge_input.text.trim().to_string();
        let active_session = self.active_agent_session_bundle_dir();
        if let Some(wake) = self.bg_wake.clone() {
            let ddir = self.worldlines_data_dir();
            let (tx, rx) = mpsc::channel();
            self.worldlines_ui.busy_op = Some("Starting A/B challenge…".into());
            self.worldlines_ui.bg_op_rx = Some(rx);
            self.status_message = Some("Starting A/B challenge…".into());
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
                if launched > 0 {
                    self.status_message = Some(format!(
                        "Started A/B challenge {} · launched {launched} candidate agent(s)",
                        cmp.id
                    ));
                } else {
                    self.status_message = Some(format!("Started A/B challenge {}", cmp.id));
                }
            }
            Err(err) => self.status_message = Some(err),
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
            self.status_message = Some(format!("Evaluating evidence for {cmp_id}…"));
            std::thread::spawn(move || {
                let mut bg_mgr = WorldlineManager::new(ddir.clone());
                let res = evaluate_worldline_evidence(&mut bg_mgr, &cid, profile, &opts);
                if let Ok(ref verdict) = res {
                    let _ = EvidenceHomeStore::new(&ddir).save(verdict);
                }
                let _ = tx.send(res);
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
                self.status_message = Some(format!("Evidence evaluated for {cmp_id}"));
            }
            Err(err) => self.status_message = Some(format!("Evidence evaluation failed: {err}")),
        }
    }

    pub(crate) fn export_worldline_bundle(&mut self, cmp_id: &str, label: WorldlineLabel) {
        match self.worldlines.export_bundle(cmp_id, label) {
            Ok(dir) => {
                let msg = format!(
                    "Exported Candidate {} bundle to {}",
                    label.as_str(),
                    dir.display()
                );
                self.push_info_toast(msg.clone());
                self.status_message = Some(msg);
            }
            Err(err) => self.status_message = Some(format!("Bundle export failed: {err}")),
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
    }

    pub(crate) fn poll_worldlines_background(&mut self) -> bool {
        let mut changed = false;
        if !self.worldlines_ui.recovery_notified {
            self.worldlines_ui.recovery_notified = true;
            let sroot = self.sessions_root_for_active_project();
            if sroot.is_dir() && self.bg_wake.is_some() {
                let active_ids: BTreeSet<String> = self
                    .terminals
                    .tabs
                    .iter()
                    .filter_map(|t| match &t.kind {
                        TerminalTabKind::Agent { session_id, .. } => session_id.clone(),
                        _ => None,
                    })
                    .collect();
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let rx = AsyncSearchHub::dispatch_retention_prune(
                    sroot,
                    active_ids,
                    RetentionPolicy::default(),
                    now,
                    self.bg_wake.clone(),
                );
                self.worldlines_ui.bg_retention_rx = Some(rx);
            }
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
                                Ok(cmp) => {
                                    self.open_worldlines_panel();
                                    self.status_message =
                                        Some(format!("Forked worldline pair {}", cmp.id));
                                }
                                Err(err) => self.status_message = Some(err),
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
                        WorldlineBgOutcome::Refresh { manager, refreshed } => {
                            self.merge_worldlines_manager(manager);
                            self.status_message =
                                Some(format!("Refreshed {refreshed} worldline pair(s)"));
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
                    self.push_toast(ToastTone::Error, msg.clone());
                    self.status_message = Some(msg);
                    changed = true;
                }
            }
        }
        if let Some(rx) = &self.worldlines_ui.bg_evidence_rx {
            match rx.try_recv() {
                Ok(res) => {
                    self.worldlines_ui.bg_evidence_rx = None;
                    self.worldlines_ui.evaluating_cmp = None;
                    match res {
                        Ok(verdict) => {
                            let cid = verdict.comparison_id.clone();
                            let _ = self.worldlines.refresh_comparison(&cid);
                            self.worldlines_ui
                                .evidence_by_cmp
                                .insert(cid.clone(), verdict);
                            self.status_message = Some(format!("Evidence evaluated for {cid}"));
                        }
                        Err(err) => {
                            self.status_message =
                                Some(format!("Evidence evaluation failed: {err}"));
                        }
                    }
                    changed = true;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.worldlines_ui.bg_evidence_rx = None;
                    self.worldlines_ui.evaluating_cmp = None;
                    let msg = "Evidence evaluation worker terminated unexpectedly".to_string();
                    self.push_toast(ToastTone::Error, msg.clone());
                    self.status_message = Some(msg);
                    changed = true;
                }
            }
        }
        if let Some(rx) = &self.worldlines_ui.bg_retention_rx {
            match rx.try_recv() {
                Ok(msg) => {
                    self.worldlines_ui.bg_retention_rx = None;
                    if let crate::bg_ops::BgSearchResult::Retention(rep) = msg
                        && rep.pruned > 0
                    {
                        self.status_message = Some(format!(
                            "Pruned {} old session(s) ({} KB reclaimed)",
                            rep.pruned,
                            rep.reclaimed_bytes / 1024
                        ));
                        changed = true;
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.worldlines_ui.bg_retention_rx = None;
                    let msg = "Session retention worker terminated unexpectedly".to_string();
                    self.push_toast(ToastTone::Error, msg.clone());
                    self.status_message = Some(msg);
                    changed = true;
                }
            }
        }
        changed |= self.poll_mcp_test();
        changed
    }
}

pub(crate) fn challenge_and_profile_bar(state: &AppState, mono: TextStyle, p: SeltPalette) -> El {
    let challenge_row = row()
        .key("worldlines-challenge-bar")
        .w_full()
        .center_y()
        .gap(6.0)
        .child(
            text_input(&state.worldlines_ui.challenge_input, mono)
                .key("worldlines-challenge-input")
                .label("Challenge prompt")
                .single_line()
                .align_y(Align::Center)
                .grow(1.0)
                .min_w(0.0)
                .h(28.0)
                .px(8.0)
                .radius(6.0)
                .fill(p.bg_panel)
                .border(1.0, p.border)
                .color(p.text)
                .placeholder("Challenge prompt for A/B candidates…", p.text_dim)
                .on_edit(|s: &mut AppState| &mut s.worldlines_ui.challenge_input)
                .on_submit(|s: &mut AppState, _| s.start_worldline_challenge()),
        )
        .child(action_pill_sized(
            "worldlines-challenge-btn",
            "Challenge A/B",
            28.0,
            ButtonStyle::Secondary,
            p,
            |s| s.start_worldline_challenge(),
        ));

    let mut profiles = row()
        .key("worldlines-evidence-profiles")
        .w_full()
        .center_y()
        .flex_wrap()
        .gap(4.0)
        .child(
            text("Evidence profile:")
                .font(type_::LABEL)
                .color(p.text_dim)
                .shrink_by(0.0),
        );
    for prof in EvidenceProfile::ALL {
        let active = state.worldlines_ui.evidence_profile == prof;
        profiles = profiles.child(action_pill(
            format!("evidence-profile-{}", prof.id()),
            prof.label(),
            if active {
                ButtonStyle::Secondary
            } else {
                ButtonStyle::Ghost
            },
            p,
            move |s| s.select_evidence_profile(prof),
        ));
    }

    col().w_full().gap(6.0).child(challenge_row).child(profiles)
}

fn format_cand_summary(c: &CandidateEvidence) -> String {
    let ver = if c.verify.runs > 0 {
        format!(
            "verify:{}/{}{}",
            c.verify.passes,
            c.verify.runs,
            if c.verify.flaky { "(flaky)" } else { "" }
        )
    } else {
        "verify:n/a".into()
    };
    let deps = format!(
        "deps:+{}/-{}",
        c.dependencies.added.len(),
        c.dependencies.removed.len()
    );
    let api = format!(
        "api:+{}/-{}",
        c.api.added_symbols.len(),
        c.api.removed_symbols.len()
    );
    let foot = format!(
        "loc:{}f +{}/-{}",
        c.footprint.files_changed, c.footprint.lines_added, c.footprint.lines_removed
    );
    let bench = c
        .benchmark
        .as_ref()
        .map(|b| format!(" · bench:{:.2}{}", b.median_value, b.unit))
        .unwrap_or_default();
    let mine = if c.trajectory.mine_conflicts.is_empty() {
        String::new()
    } else {
        format!(" · mine-conflicts:{}", c.trajectory.mine_conflicts.len())
    };
    format!(
        "{}: {ver} · {deps} · {api} · {foot}{bench} · traj:{}rec/{}err{mine}",
        c.label.as_str(),
        c.trajectory.session_records,
        c.trajectory.tool_errors
    )
}

pub(crate) fn evidence_verdict_card(
    idx: usize,
    verdict: &EvidenceVerdict,
    mono: TextStyle,
    p: SeltPalette,
) -> El {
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

    let mut card = col()
        .key(format!("worldline-evidence-card-{idx}"))
        .w_full()
        .padding(space::S2)
        .gap(4.0)
        .radius(6.0)
        .fill(p.bg)
        .border(1.0, p.border)
        .child(
            row()
                .w_full()
                .center_y()
                .gap(8.0)
                .child(
                    text(format!("{winner_label} ({})", verdict.profile.label()))
                        .font(TextStyle::new(11.5, 600.0).mono())
                        .color(winner_col),
                )
                .child(spacer())
                .child(
                    text(verdict.reasons.join(" · "))
                        .font(type_::LABEL)
                        .color(p.text_dim)
                        .truncate(),
                ),
        )
        .child(
            text(format_cand_summary(&verdict.candidate_a))
                .font(mono)
                .color(p.text)
                .truncate(),
        )
        .child(
            text(format_cand_summary(&verdict.candidate_b))
                .font(mono)
                .color(p.text)
                .truncate(),
        );

    if !verdict.candidate_a.trajectory.mine_conflicts.is_empty()
        || !verdict.candidate_b.trajectory.mine_conflicts.is_empty()
    {
        card = card.child(
            text("Warning: candidate modifies Mine-protected file(s).")
                .font(type_::LABEL)
                .color(p.yellow),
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
    let mut box_el = col()
        .key("worldlines-file-diff-preview")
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
                    text(format!("File Diff · {title}"))
                        .font(TextStyle::new(11.5, 600.0).mono())
                        .color(p.text),
                )
                .child(spacer())
                .child(panel_close_btn(
                    "worldlines-file-diff-close",
                    "Close file diff",
                    p,
                    |s, _| s.worldlines_ui.file_diff_preview = None,
                )),
        );
    for line in diff_text.lines().take(200) {
        let col_line = if line.starts_with('+') && !line.starts_with("+++") {
            p.green
        } else if line.starts_with('-') && !line.starts_with("---") {
            p.red
        } else {
            p.text_dim
        };
        box_el = box_el.child(text(line.to_string()).font(mono).color(col_line));
    }
    box_el
}
