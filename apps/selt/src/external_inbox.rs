//! Idle-gated 2-stage PTY inbox delivery for opt-in external CLI tabs (Phase 3).
//!
//! Reuses `<events_dir>/inbox-<terminal_id>/` (`selt_shared::session_inbox`),
//! performs zero filesystem I/O on the Rune UI thread, retains drained messages
//! in-memory if pre-paste gates close (zero message loss), and submits via a
//! non-blocking `bracketed paste -> 100ms -> \r` state machine driven by
//! `WakeKey::new(7)`.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use selt_runtime::activity::ActivityStatus;
use selt_runtime::plan_board::BoardSessionStatus;
use selt_shared::session_inbox::{
    InboxPromptFooterStyle, SessionInboxMessage, append_session_inbox_message,
    count_unread_session_inbox, drain_session_inbox, format_inbox_messages_for_prompt_with_style,
};
use selt_terminal::state::TerminalTabKind;

use crate::app::AppState;
use crate::session_messaging::tab_can_receive_inbox;

pub(crate) const IDLE_INJECT_DEBOUNCE: Duration = Duration::from_millis(500);
pub(crate) const USER_INPUT_QUIET_GRACE: Duration = Duration::from_secs(3);
pub(crate) const PASTE_TO_ENTER_DELAY: Duration = Duration::from_millis(100);
const MIN_WAKE_DELAY: Duration = Duration::from_millis(16);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingExternalSubmit {
    pub(crate) terminal_id: String,
    pub(crate) generation: u64,
    pub(crate) submit_at: Instant,
    pub(crate) pasted_at: Instant,
}

#[derive(Debug)]
pub(crate) struct BgExternalDrainResult {
    pub(crate) terminal_id: String,
    pub(crate) generation: u64,
    pub(crate) messages: Vec<SessionInboxMessage>,
    pub(crate) remaining_on_disk: usize,
    pub(crate) observed_at: Instant,
}

#[derive(Debug)]
pub(crate) struct BgInboxEnqueued {
    pub(crate) terminal_id: String,
    pub(crate) added: usize,
    pub(crate) enqueued_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExternalGateStatus {
    Ready,
    Wait(Duration),
    Blocked,
}

impl AppState {
    /// Purely in-memory count of unread on-disk and retained in-memory inbox
    /// messages queued for an external CLI tab. Safe to call inside `view()`.
    pub(crate) fn external_queued_inbox_count(&self, terminal_id: &str) -> usize {
        self.plan_board_ui
            .external_inbox_on_disk
            .get(terminal_id)
            .copied()
            .unwrap_or(0)
            .saturating_add(
                self.plan_board_ui
                    .external_pending_delivery
                    .get(terminal_id)
                    .map_or(0, Vec::len),
            )
    }

    pub(crate) fn inc_pending_inbox_write(&mut self, terminal_id: &str) {
        let entry = self
            .plan_board_ui
            .pending_inbox_writes
            .entry(terminal_id.to_string())
            .or_insert(0);
        *entry = entry.saturating_add(1);
    }

    pub(crate) fn dec_pending_inbox_write(&mut self, terminal_id: &str) {
        let remove =
            if let Some(count) = self.plan_board_ui.pending_inbox_writes.get_mut(terminal_id) {
                *count = count.saturating_sub(1);
                *count == 0
            } else {
                false
            };
        if remove {
            self.plan_board_ui.pending_inbox_writes.remove(terminal_id);
        }
    }

    pub(crate) fn has_pending_inbox_write(&self, terminal_id: &str) -> bool {
        self.plan_board_ui
            .pending_inbox_writes
            .get(terminal_id)
            .copied()
            .unwrap_or(0)
            > 0
    }

    /// Purely in-memory check for whether an external CLI tab has any queued,
    /// draining, in-flight write, or Stage-2-pending inbox work.
    pub(crate) fn external_tab_has_pending_inbox_work(&self, terminal_id: &str) -> bool {
        self.external_queued_inbox_count(terminal_id) > 0
            || self.has_pending_inbox_write(terminal_id)
            || self
                .plan_board_ui
                .external_pending_submits
                .contains_key(terminal_id)
            || self
                .plan_board_ui
                .external_drain_in_flight
                .contains(terminal_id)
    }

    fn is_external_inbox_message_blocked(
        &self,
        terminal_id: &str,
        msg: &SessionInboxMessage,
    ) -> bool {
        let paused = self
            .terminals
            .tabs
            .iter()
            .find(|t| t.id == terminal_id)
            .is_some_and(|t| self.is_collab_paused(&t.project_key));
        self.plan_board_ui
            .peer_hop_tracker
            .is_message_blocked_for_terminal(terminal_id, msg, paused)
    }

    fn external_tab_has_delivery_gate(&self, terminal_id: &str) -> bool {
        let paused = self
            .terminals
            .tabs
            .iter()
            .find(|t| t.id == terminal_id)
            .is_some_and(|t| self.is_collab_paused(&t.project_key));
        paused
            || self
                .plan_board_ui
                .peer_hop_tracker
                .has_any_capped_entry_for_terminal(terminal_id)
    }

    fn external_has_deliverable_in_memory(&self, terminal_id: &str) -> bool {
        self.plan_board_ui
            .external_pending_delivery
            .get(terminal_id)
            .is_some_and(|m| {
                m.iter()
                    .any(|msg| !self.is_external_inbox_message_blocked(terminal_id, msg))
            })
    }

    /// Purely in-memory check for whether an external CLI tab has deliverable
    /// inbox work that should defer settle notifications. Held-back messages
    /// waiting on `user_input_dirty`, disabled bracketed paste, collaboration
    /// pause, or hop cap do not stall parent notifications.
    pub(crate) fn external_tab_has_deliverable_inbox(&self, terminal_id: &str) -> bool {
        let Some(tab) = self.terminals.tabs.iter().find(|t| t.id == terminal_id) else {
            return false;
        };
        if !tab_can_receive_inbox(tab)
            || tab.user_input_dirty
            || !tab.emulator.bracketed_paste_enabled()
        {
            return false;
        }
        if self.external_tab_has_delivery_gate(terminal_id) {
            let on_disk = self
                .plan_board_ui
                .external_inbox_on_disk
                .get(terminal_id)
                .copied()
                .unwrap_or(0);
            return on_disk > 0
                || self.has_pending_inbox_write(terminal_id)
                || self.external_has_deliverable_in_memory(terminal_id)
                || self
                    .plan_board_ui
                    .external_pending_submits
                    .contains_key(terminal_id)
                || self
                    .plan_board_ui
                    .external_drain_in_flight
                    .contains(terminal_id);
        }
        self.external_tab_has_pending_inbox_work(terminal_id)
    }

    pub(crate) fn note_external_inbox_enqueued(&mut self, terminal_id: &str, added: usize) {
        self.note_external_inbox_enqueued_at(terminal_id, added, Instant::now());
    }

    pub(crate) fn note_external_inbox_enqueued_at(
        &mut self,
        terminal_id: &str,
        added: usize,
        enqueued_at: Instant,
    ) {
        if added == 0 {
            return;
        }
        let is_external = self.terminals.tabs.iter().any(|t| {
            t.id == terminal_id
                && t.exited_code.is_none()
                && matches!(t.kind, TerminalTabKind::ExternalCli { .. })
        });
        if is_external {
            let entry = self
                .plan_board_ui
                .external_inbox_on_disk
                .entry(terminal_id.to_string())
                .or_insert(0);
            *entry = entry.saturating_add(added);
            self.plan_board_ui
                .external_inbox_last_enqueued_at
                .entry(terminal_id.to_string())
                .and_modify(|prev| *prev = (*prev).max(enqueued_at))
                .or_insert(enqueued_at);
        }
    }

    pub(crate) fn drain_external_inbox_enqueued_notifications(&mut self) -> bool {
        let mut changed = false;
        while let Ok(enq) = self.plan_board_ui.bg_external_inbox_rx.try_recv() {
            self.dec_pending_inbox_write(&enq.terminal_id);
            self.note_external_inbox_enqueued_at(&enq.terminal_id, enq.added, enq.enqueued_at);
            changed = true;
        }
        changed
    }

    pub(crate) fn dispatch_inbox_writes(
        &mut self,
        thread_name: &str,
        project_key: Option<&str>,
        events_dir: PathBuf,
        writes: Vec<(String, SessionInboxMessage)>,
    ) {
        if writes.is_empty() {
            return;
        }
        if let Some(wake) = self.bg_wake.clone() {
            if let Some(pk) = project_key {
                self.arm_collab_grace(pk);
            }
            let tracked_tids: Vec<String> = writes.iter().map(|(tid, _)| tid.clone()).collect();
            for tid in &tracked_tids {
                self.inc_pending_inbox_write(tid);
            }
            let inbox_tx = self.plan_board_ui.bg_external_inbox_tx.clone();
            let outcome_tx = self.plan_board_ui.bg_session_send_tx.clone();
            let spawn_res = std::thread::Builder::new()
                .name(thread_name.to_string())
                .spawn(move || {
                    let mut reset_reviewer_hops_pairs: Vec<(String, String)> = Vec::new();
                    let mut ack_peer_edit_pairs: Vec<(String, String, Option<u64>)> = Vec::new();
                    for (tid, msg) in writes {
                        let ok = append_session_inbox_message(&events_dir, &tid, &msg).is_ok();
                        if ok && !msg.progress_terminal_ids.is_empty() {
                            for peer_tid in &msg.progress_terminal_ids {
                                reset_reviewer_hops_pairs.push((peer_tid.clone(), tid.clone()));
                                ack_peer_edit_pairs.push((peer_tid.clone(), tid.clone(), None));
                            }
                        }
                        let _ = inbox_tx.send(BgInboxEnqueued {
                            terminal_id: tid,
                            added: usize::from(ok),
                            enqueued_at: Instant::now(),
                        });
                    }
                    if !reset_reviewer_hops_pairs.is_empty() || !ack_peer_edit_pairs.is_empty() {
                        let _ = outcome_tx.send(crate::plan_board_panel::BgSessionSendOutcome {
                            ok: true,
                            target_tid: String::new(),
                            dedupe_key: None,
                            rollback_waiter_tid: None,
                            disarm_parent_tid: None,
                            peer_exchange: None,
                            reopen_working: None,
                            external_hop_record: None,
                            reset_reviewer_hops_pairs,
                            ack_peer_edit_pairs,
                            record_review_sidecar_offset: None,
                            advance_round_sidecar_offset: None,
                            reset_round_evidence_tid: None,
                            append_wait_buffer: None,
                        });
                    }
                    wake();
                });
            if spawn_res.is_err() {
                for tid in &tracked_tids {
                    self.dec_pending_inbox_write(tid);
                }
            }
        } else {
            for (tid, msg) in writes {
                if append_session_inbox_message(&events_dir, &tid, &msg).is_ok() {
                    self.note_external_inbox_enqueued(&tid, 1);
                    for peer_tid in &msg.progress_terminal_ids {
                        self.reset_external_peer_pair_hops(peer_tid, &tid);
                        self.ack_peer_edit_progress(peer_tid, &tid);
                    }
                }
            }
        }
    }

    pub(crate) fn external_inbox_gate_status(
        &self,
        terminal_id: &str,
        now: Instant,
    ) -> ExternalGateStatus {
        let Some(tab_idx) = self.terminals.tabs.iter().position(|t| t.id == terminal_id) else {
            return ExternalGateStatus::Blocked;
        };
        let tab = &self.terminals.tabs[tab_idx];
        if !matches!(tab.kind, TerminalTabKind::ExternalCli { .. }) || !tab_can_receive_inbox(tab) {
            return ExternalGateStatus::Blocked;
        }
        #[cfg(not(test))]
        if tab.pty.is_none() {
            return ExternalGateStatus::Blocked;
        }
        if self
            .plan_board_ui
            .external_pending_submits
            .contains_key(terminal_id)
        {
            return ExternalGateStatus::Blocked;
        }
        let Some(activity) = self.terminals.activity.activity_for(terminal_id) else {
            return ExternalGateStatus::Blocked;
        };
        if activity.status != ActivityStatus::Idle
            || activity.run_active
            || activity.pending_intervention_id.is_some()
        {
            return ExternalGateStatus::Blocked;
        }
        let Some(idle_since) = activity.idle_since else {
            return ExternalGateStatus::Blocked;
        };
        if !tab.emulator.bracketed_paste_enabled() {
            return ExternalGateStatus::Blocked;
        }
        if tab.user_input_dirty {
            return ExternalGateStatus::Blocked;
        }
        if self.external_tab_has_delivery_gate(terminal_id) {
            let on_disk = self
                .plan_board_ui
                .external_inbox_on_disk
                .get(terminal_id)
                .copied()
                .unwrap_or(0);
            if on_disk == 0 && !self.external_has_deliverable_in_memory(terminal_id) {
                return ExternalGateStatus::Blocked;
            }
        }
        let is_active_tab = self.terminals.active == Some(tab_idx);
        if is_active_tab && self.terminals.has_active_ime_session() {
            return ExternalGateStatus::Blocked;
        }
        let idle_wait = IDLE_INJECT_DEBOUNCE.checked_sub(now.saturating_duration_since(idle_since));
        let quiet_wait = tab
            .last_user_input_at
            .and_then(|ts| USER_INPUT_QUIET_GRACE.checked_sub(now.saturating_duration_since(ts)));
        let wait = match (idle_wait, quiet_wait) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        match wait.filter(|d| !d.is_zero()) {
            Some(d) => ExternalGateStatus::Wait(d),
            None => ExternalGateStatus::Ready,
        }
    }

    pub(crate) fn poll_external_inbox_delivery(&mut self) -> bool {
        self.poll_external_inbox_delivery_at(Instant::now())
    }

    pub(crate) fn poll_external_inbox_delivery_at(&mut self, now: Instant) -> bool {
        let mut changed = false;

        // Step A: drain background enqueue notifications into in-memory counters.
        changed |= self.drain_external_inbox_enqueued_notifications();

        // Step B: drain completed background inbox reads, retaining messages on
        // the UI thread so closing gates never lose drained messages.
        while let Ok(res) = self.plan_board_ui.bg_external_drain_rx.try_recv() {
            self.plan_board_ui
                .external_drain_in_flight
                .remove(&res.terminal_id);
            let live_match = self.terminals.tabs.iter().any(|t| {
                t.id == res.terminal_id && t.generation == res.generation && t.exited_code.is_none()
            });
            if !live_match {
                self.plan_board_ui
                    .external_inbox_on_disk
                    .remove(&res.terminal_id);
                self.plan_board_ui
                    .external_pending_delivery
                    .remove(&res.terminal_id);
                changed = true;
                continue;
            }
            let msg_count = res.messages.len();
            if msg_count > 0 {
                self.plan_board_ui
                    .external_pending_delivery
                    .entry(res.terminal_id.clone())
                    .or_default()
                    .extend(res.messages);
            }
            let can_clear = self
                .plan_board_ui
                .external_inbox_last_enqueued_at
                .get(&res.terminal_id)
                .copied()
                .is_none_or(|enq| res.observed_at > enq);
            if msg_count == 0 && res.remaining_on_disk == 0 && can_clear {
                self.plan_board_ui
                    .external_inbox_on_disk
                    .remove(&res.terminal_id);
            } else {
                let cur = self
                    .plan_board_ui
                    .external_inbox_on_disk
                    .get(&res.terminal_id)
                    .copied()
                    .unwrap_or(0);
                let next = cur.saturating_sub(msg_count).max(res.remaining_on_disk);
                if next == 0 {
                    self.plan_board_ui
                        .external_inbox_on_disk
                        .remove(&res.terminal_id);
                } else {
                    self.plan_board_ui
                        .external_inbox_on_disk
                        .insert(res.terminal_id, next);
                }
            }
            changed = true;
        }

        // Step C: advance non-blocking Stage 2 submits (`paste -> 100ms -> \r`).
        let pending_tids: Vec<String> = self
            .plan_board_ui
            .external_pending_submits
            .keys()
            .cloned()
            .collect();
        for tid in pending_tids {
            let Some(pending) = self
                .plan_board_ui
                .external_pending_submits
                .get(&tid)
                .cloned()
            else {
                continue;
            };
            let tab_idx = self.terminals.tabs.iter().position(|t| t.id == tid);
            let Some(idx) = tab_idx else {
                self.plan_board_ui.external_pending_submits.remove(&tid);
                changed = true;
                continue;
            };
            let tab = &self.terminals.tabs[idx];
            if tab.exited_code.is_some()
                || tab.session_ending
                || tab.generation != pending.generation
            {
                self.plan_board_ui.external_pending_submits.remove(&tid);
                changed = true;
                continue;
            }
            let is_active_tab = self.terminals.active == Some(idx);
            let activity_still_idle = self.terminals.activity.activity_for(&tid).is_some_and(|a| {
                a.status == ActivityStatus::Idle
                    && !a.run_active
                    && a.pending_intervention_id.is_none()
            });
            let user_typed_since_paste = tab
                .last_user_input_at
                .is_some_and(|ts| ts >= pending.pasted_at)
                || (is_active_tab && self.terminals.has_active_ime_session());
            if !activity_still_idle
                || !tab.emulator.bracketed_paste_enabled()
                || user_typed_since_paste
            {
                self.plan_board_ui.external_pending_submits.remove(&tid);
                changed = true;
                continue;
            }
            if now >= pending.submit_at {
                self.plan_board_ui.external_pending_submits.remove(&tid);
                if self.write_external_inbox_submit(&tid) {
                    self.plan_board_ui
                        .external_deferred_settle_outcome
                        .remove(&tid);
                    self.terminals.activity.mark_working_optimistic(&tid);
                    if let Some(tab) = self.terminals.tabs.iter_mut().find(|t| t.id == tid) {
                        tab.last_injected_at = Some(now);
                    }
                    if let Some(entry) = self
                        .plan_board_ui
                        .board_sessions
                        .iter_mut()
                        .find(|s| s.terminal_id == tid)
                    {
                        entry.status = BoardSessionStatus::Working;
                        entry.waiting_on_tasks.clear();
                    }
                    self.clear_plan_wait_registration(&tid);
                }
                changed = true;
            }
        }

        // Step D: attempt Stage 1 paste (or async drain) for eligible queued tabs.
        let candidate_tids: Vec<(String, u64)> = self
            .terminals
            .tabs
            .iter()
            .filter(|t| {
                matches!(t.kind, TerminalTabKind::ExternalCli { .. })
                    && self.external_queued_inbox_count(&t.id) > 0
            })
            .map(|t| (t.id.clone(), t.generation))
            .collect();

        for (tid, generation) in candidate_tids {
            if self.external_inbox_gate_status(&tid, now) != ExternalGateStatus::Ready {
                continue;
            }
            if self.external_has_deliverable_in_memory(&tid) {
                if self.stage1_paste_external_inbox(&tid, generation, now) {
                    changed = true;
                }
                continue;
            }
            let on_disk = self
                .plan_board_ui
                .external_inbox_on_disk
                .get(&tid)
                .copied()
                .unwrap_or(0);
            if on_disk == 0 || self.plan_board_ui.external_drain_in_flight.contains(&tid) {
                continue;
            }
            let Some(events_dir) = self.terminals.events_dir().cloned() else {
                continue;
            };
            let claimer = format!("ext-{tid}");
            if let Some(wake) = self.bg_wake.clone() {
                let drain_tx = self.plan_board_ui.bg_external_drain_tx.clone();
                let tid_bg = tid.clone();
                let spawn_res = std::thread::Builder::new()
                    .name("selt-ext-inbox-drain".into())
                    .spawn(move || {
                        let observed_at = Instant::now();
                        let messages = drain_session_inbox(&events_dir, &tid_bg, &claimer);
                        let remaining_on_disk = count_unread_session_inbox(&events_dir, &tid_bg);
                        let _ = drain_tx.send(BgExternalDrainResult {
                            terminal_id: tid_bg,
                            generation,
                            messages,
                            remaining_on_disk,
                            observed_at,
                        });
                        wake();
                    });
                if spawn_res.is_ok() {
                    self.plan_board_ui.external_drain_in_flight.insert(tid);
                }
            } else {
                let messages = drain_session_inbox(&events_dir, &tid, &claimer);
                let remaining_on_disk = count_unread_session_inbox(&events_dir, &tid);
                if remaining_on_disk == 0 {
                    self.plan_board_ui.external_inbox_on_disk.remove(&tid);
                } else {
                    self.plan_board_ui
                        .external_inbox_on_disk
                        .insert(tid.clone(), remaining_on_disk);
                }
                if !messages.is_empty() {
                    self.plan_board_ui
                        .external_pending_delivery
                        .entry(tid.clone())
                        .or_default()
                        .extend(messages);
                    if self.stage1_paste_external_inbox(&tid, generation, now) {
                        changed = true;
                    }
                }
            }
        }

        changed |= self.flush_external_deferred_settles();
        changed
    }

    pub(crate) fn flush_external_deferred_settles(&mut self) -> bool {
        if self
            .plan_board_ui
            .external_deferred_settle_outcome
            .is_empty()
        {
            return false;
        }
        let tids: Vec<String> = self
            .plan_board_ui
            .external_deferred_settle_outcome
            .keys()
            .cloned()
            .collect();
        let mut changed = false;
        for tid in tids {
            if let Some(act) = self.terminals.activity.activity_for(&tid)
                && act.status == ActivityStatus::Idle
                && !act.run_active
                && !self.external_tab_has_deliverable_inbox(&tid)
                && let Some(outcome) = self
                    .plan_board_ui
                    .external_deferred_settle_outcome
                    .remove(&tid)
            {
                let _ = self.notify_handoff_parent_if_armed(&tid, &outcome);
                changed = true;
            }
        }
        changed
    }

    fn stage1_paste_external_inbox(&mut self, tid: &str, generation: u64, now: Instant) -> bool {
        let Some(all_msgs) = self.plan_board_ui.external_pending_delivery.remove(tid) else {
            return false;
        };
        if all_msgs.is_empty() {
            return false;
        }
        let has_gate = self.external_tab_has_delivery_gate(tid);
        let (msgs, deferred): (Vec<_>, Vec<_>) = if has_gate {
            all_msgs
                .into_iter()
                .partition(|m| !self.is_external_inbox_message_blocked(tid, m))
        } else {
            (all_msgs, Vec::new())
        };
        if !deferred.is_empty() {
            self.plan_board_ui
                .external_pending_delivery
                .entry(tid.to_string())
                .or_default()
                .extend(deferred);
        }
        if msgs.is_empty() {
            return false;
        }
        let payload =
            format_inbox_messages_for_prompt_with_style(&msgs, InboxPromptFooterStyle::ExternalCli);
        if !self.write_external_inbox_paste(tid, &payload) {
            // Preserve messages in-memory for the next idle window (zero loss).
            self.plan_board_ui
                .external_pending_delivery
                .entry(tid.to_string())
                .or_default()
                .splice(0..0, msgs);
            return false;
        }
        self.apply_external_inbox_hops(tid, &msgs, true);
        self.plan_board_ui.external_pending_submits.insert(
            tid.to_string(),
            PendingExternalSubmit {
                terminal_id: tid.to_string(),
                generation,
                submit_at: now + PASTE_TO_ENTER_DELAY,
                pasted_at: now,
            },
        );
        true
    }

    fn write_external_inbox_paste(&mut self, tid: &str, payload: &str) -> bool {
        #[cfg(test)]
        if let Some(tab) = self.terminals.tabs.iter().find(|t| t.id == tid)
            && tab.pty.is_none()
            && tab.exited_code.is_none()
        {
            let bracketed = tab.emulator.bracketed_paste_enabled();
            let bytes = selt_terminal::input::encode_paste(payload, bracketed);
            self.plan_board_ui
                .test_external_pty_writes
                .push((tid.to_string(), bytes));
            return true;
        }
        self.terminals.send_paste_to_tab(tid, payload)
    }

    fn write_external_inbox_submit(&mut self, tid: &str) -> bool {
        #[cfg(test)]
        if let Some(tab) = self.terminals.tabs.iter().find(|t| t.id == tid)
            && tab.pty.is_none()
            && tab.exited_code.is_none()
        {
            self.plan_board_ui
                .test_external_pty_writes
                .push((tid.to_string(), b"\r".to_vec()));
            return true;
        }
        self.terminals.write_bytes_to_tab(tid, b"\r")
    }

    pub(crate) fn next_external_inbox_wake_delay(&self) -> Option<Duration> {
        self.next_external_inbox_wake_delay_at(Instant::now())
    }

    pub(crate) fn next_external_inbox_wake_delay_at(&self, now: Instant) -> Option<Duration> {
        let mut best: Option<Duration> = None;
        let mut consider = |d: Duration| {
            let clamped = d.max(MIN_WAKE_DELAY);
            best = Some(match best {
                Some(cur) => cur.min(clamped),
                None => clamped,
            });
        };
        for pending in self.plan_board_ui.external_pending_submits.values() {
            consider(pending.submit_at.saturating_duration_since(now));
        }
        for tab in &self.terminals.tabs {
            if !matches!(tab.kind, TerminalTabKind::ExternalCli { .. })
                || self.external_queued_inbox_count(&tab.id) == 0
                || self
                    .plan_board_ui
                    .external_drain_in_flight
                    .contains(&tab.id)
            {
                continue;
            }
            let has_retained = self.external_has_deliverable_in_memory(&tab.id);
            if !has_retained && self.terminals.events_dir().is_none() {
                continue;
            }
            match self.external_inbox_gate_status(&tab.id, now) {
                ExternalGateStatus::Ready => consider(Duration::ZERO),
                ExternalGateStatus::Wait(d) => consider(d),
                ExternalGateStatus::Blocked => {}
            }
        }
        best
    }

    pub(crate) fn request_manual_external_inbox_delivery(&mut self, terminal_id: &str) {
        if let Some(tab) = self.terminals.tabs.iter_mut().find(|t| t.id == terminal_id) {
            tab.user_input_dirty = false;
            tab.last_user_input_at = None;
        }
        self.poll_external_inbox_delivery();
        if self.next_external_inbox_wake_delay().is_some()
            && let Some(wake) = &self.bg_wake
        {
            wake();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::mpsc;

    use selt_runtime::cli_server::{CliControlResponse, PendingCliCommand};
    use selt_runtime::external_cli::ExternalCli;
    use selt_runtime::external_cli::server::HookMessage;
    use selt_runtime::plan_board::{BoardNoteKind, BoardSessionEntry};
    use selt_shared::session_inbox::{MAX_NO_PROGRESS_HOPS, SessionInboxKind};
    use selt_terminal::state::TerminalHandoffParent;
    use serde_json::json;

    use super::*;
    use crate::terminal_chooser::apply_external_hook_message;
    use crate::tests::test_runtime_with;

    fn temp_dir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("selt-ext-inbox-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn seed_ext_tab(
        state: &mut AppState,
        title: &str,
        cli_id: &str,
        hooks_installed: bool,
        session_id: Option<&str>,
    ) -> (String, u64) {
        let proj = state.active_project_key();
        let tid = state.terminals.seed_demo_tab(title, b"");
        let generation = {
            let tab = state
                .terminals
                .tabs
                .iter_mut()
                .find(|t| t.id == tid)
                .unwrap();
            tab.project_key = proj;
            tab.hooks_installed = hooks_installed;
            tab.kind = TerminalTabKind::ExternalCli {
                id: cli_id.to_string(),
                label: title.to_string(),
                program: cli_id.to_string(),
                session_id: session_id.map(ToString::to_string),
            };
            tab.generation
        };
        (tid, generation)
    }

    fn hook_msg(tid: &str, generation: u64, cli: ExternalCli, payload: &str) -> HookMessage {
        HookMessage {
            token: String::new(),
            terminal_id: tid.to_string(),
            generation,
            cli: Some(cli),
            payload: Some(payload.to_string()),
            head: None,
            tail: None,
            delivered_inbox: Vec::new(),
            undelivered_inbox: Vec::new(),
            remaining_on_disk: 0,
            authoritative_on_disk: None,
            observed_at: None,
            stop_continued: false,
            pre_tool_denied_reason: None,
        }
    }

    fn send_cmd(state: &mut AppState, command: serde_json::Value) -> CliControlResponse {
        let (tx, rx) = mpsc::channel();
        state.handle_cli_command(PendingCliCommand {
            command,
            reply_tx: tx,
        });
        rx.recv().unwrap()
    }

    #[test]
    fn lifecycle_hooks_split_stop_failure_session_end_and_suppress_initial_idle() {
        let data_dir = temp_dir("hooks-data");
        let proj_dir = temp_dir("hooks-proj");
        let mut state = AppState::with_data_dir(data_dir.clone());
        state.open_project_dir(&proj_dir).unwrap();
        let proj = state.active_project_key();
        let (tid, generation) = seed_ext_tab(&mut state, "Claude", "claude", true, Some("c-1"));
        {
            let tab = state
                .terminals
                .tabs
                .iter_mut()
                .find(|t| t.id == tid)
                .unwrap();
            tab.suppress_initial_idle = true;
            tab.user_input_dirty = true;
        }
        state.plan_board_ui.board_sessions.push(BoardSessionEntry {
            terminal_id: tid.clone(),
            project_key: proj,
            session_id: Some("c-1".into()),
            title: "Claude".into(),
            parent_terminal_id: None,
            task_text: None,
            paths: Vec::new(),
            status: BoardSessionStatus::Working,
            messageable: true,
            waiting_on_tasks: Vec::new(),
        });

        // Initial SessionStart is suppressed when spawned with an immediate handoff prompt.
        apply_external_hook_message(
            &mut state,
            &hook_msg(
                &tid,
                generation,
                ExternalCli::Claude,
                r#"{"hook_event_name":"SessionStart"}"#,
            ),
        );
        assert_eq!(
            state.terminals.activity.status_for(&tid),
            ActivityStatus::Unknown
        );

        // UserPromptSubmit transitions to Working, clears idle_since and user_input_dirty.
        apply_external_hook_message(
            &mut state,
            &hook_msg(
                &tid,
                generation,
                ExternalCli::Claude,
                r#"{"hook_event_name":"UserPromptSubmit"}"#,
            ),
        );
        assert_eq!(
            state.terminals.activity.status_for(&tid),
            ActivityStatus::Working
        );
        assert!(
            state
                .terminals
                .activity
                .activity_for(&tid)
                .unwrap()
                .idle_since
                .is_none()
        );
        assert!(
            !state
                .terminals
                .tabs
                .iter()
                .find(|t| t.id == tid)
                .unwrap()
                .user_input_dirty
        );

        // Normal Stop clears suppress_initial_idle and marks Done (never Failed).
        apply_external_hook_message(
            &mut state,
            &hook_msg(
                &tid,
                generation,
                ExternalCli::Claude,
                r#"{"hook_event_name":"Stop"}"#,
            ),
        );
        assert_eq!(
            state.terminals.activity.status_for(&tid),
            ActivityStatus::Idle
        );
        assert!(
            !state
                .terminals
                .tabs
                .iter()
                .find(|t| t.id == tid)
                .unwrap()
                .suppress_initial_idle
        );
        assert_eq!(
            state
                .plan_board_ui
                .board_sessions
                .iter()
                .find(|s| s.terminal_id == tid)
                .unwrap()
                .status,
            BoardSessionStatus::Done
        );

        // Subsequent SessionStart after suppress_initial_idle cleared marks Idle immediately.
        apply_external_hook_message(
            &mut state,
            &hook_msg(
                &tid,
                generation,
                ExternalCli::Claude,
                r#"{"hook_event_name":"UserPromptSubmit"}"#,
            ),
        );
        apply_external_hook_message(
            &mut state,
            &hook_msg(
                &tid,
                generation,
                ExternalCli::Claude,
                r#"{"hook_event_name":"SessionStart"}"#,
            ),
        );
        assert_eq!(
            state.terminals.activity.status_for(&tid),
            ActivityStatus::Idle
        );

        // StopFailure marks Failed.
        apply_external_hook_message(
            &mut state,
            &hook_msg(
                &tid,
                generation,
                ExternalCli::Claude,
                r#"{"hook_event_name":"StopFailure"}"#,
            ),
        );
        assert_eq!(
            state
                .plan_board_ui
                .board_sessions
                .iter()
                .find(|s| s.terminal_id == tid)
                .unwrap()
                .status,
            BoardSessionStatus::Failed
        );

        // SessionEnd marks session_ending + Unknown and blocks future SessionStart/Stop from re-enabling Idle.
        apply_external_hook_message(
            &mut state,
            &hook_msg(
                &tid,
                generation,
                ExternalCli::Claude,
                r#"{"hook_event_name":"SessionEnd"}"#,
            ),
        );
        let tab = state.terminals.tabs.iter().find(|t| t.id == tid).unwrap();
        assert!(tab.session_ending);
        assert!(!tab_can_receive_inbox(tab));
        assert_eq!(
            state.terminals.activity.status_for(&tid),
            ActivityStatus::Unknown
        );
        assert!(
            state
                .terminals
                .activity
                .activity_for(&tid)
                .unwrap()
                .idle_since
                .is_none()
        );

        apply_external_hook_message(
            &mut state,
            &hook_msg(
                &tid,
                generation,
                ExternalCli::Claude,
                r#"{"hook_event_name":"SessionStart"}"#,
            ),
        );
        apply_external_hook_message(
            &mut state,
            &hook_msg(
                &tid,
                generation,
                ExternalCli::Claude,
                r#"{"hook_event_name":"Stop"}"#,
            ),
        );
        assert_eq!(
            state.terminals.activity.status_for(&tid),
            ActivityStatus::Unknown
        );

        let _ = fs::remove_dir_all(&data_dir);
        let _ = fs::remove_dir_all(&proj_dir);
    }

    #[test]
    fn opt_in_scope_and_strict_idle_gate_enforce_all_guards() {
        let data_dir = temp_dir("gate-data");
        let proj_dir = temp_dir("gate-proj");
        let mut state = AppState::with_data_dir(data_dir.clone());
        state.open_project_dir(&proj_dir).unwrap();

        let (claude_ok, claude_gen) = seed_ext_tab(&mut state, "Claude", "claude", true, None);
        let (claude_no_hooks, _) = seed_ext_tab(&mut state, "Claude2", "claude", false, None);
        let (codex, _) = seed_ext_tab(&mut state, "Codex", "codex", true, None);
        let (grok, _) = seed_ext_tab(&mut state, "Grok", "grok", true, None);
        let (gemini, _) = seed_ext_tab(&mut state, "Gemini", "gemini", true, None);
        let (muse, _) = seed_ext_tab(&mut state, "Muse", "muse", true, None);

        for enabled_id in [&claude_ok, &codex, &grok, &gemini, &muse] {
            assert!(
                tab_can_receive_inbox(
                    state
                        .terminals
                        .tabs
                        .iter()
                        .find(|t| t.id == *enabled_id)
                        .unwrap()
                ),
                "{enabled_id} with hooks installed must opt into bidirectional inbox delivery"
            );
        }
        assert!(
            !tab_can_receive_inbox(
                state
                    .terminals
                    .tabs
                    .iter()
                    .find(|t| t.id == claude_no_hooks)
                    .unwrap()
            ),
            "{claude_no_hooks} without hooks installed must remain blocked"
        );

        let now = Instant::now();
        // Unknown status -> Blocked.
        assert_eq!(
            state.external_inbox_gate_status(&claude_ok, now),
            ExternalGateStatus::Blocked
        );

        // Idle + missing BRACKETED_PASTE -> Blocked.
        apply_external_hook_message(
            &mut state,
            &hook_msg(
                &claude_ok,
                claude_gen,
                ExternalCli::Claude,
                r#"{"hook_event_name":"SessionStart"}"#,
            ),
        );
        state
            .terminals
            .activity
            .set_idle_since(&claude_ok, Some(now - Duration::from_secs(1)));
        assert_eq!(
            state.external_inbox_gate_status(&claude_ok, now),
            ExternalGateStatus::Blocked
        );

        // ALT_SCREEN + BRACKETED_PASTE is allowed once debounce elapsed.
        {
            let tab = state
                .terminals
                .tabs
                .iter_mut()
                .find(|t| t.id == claude_ok)
                .unwrap();
            tab.emulator.feed_bytes(b"\x1b[?1049h\x1b[?2004h");
        }
        assert_eq!(
            state.external_inbox_gate_status(&claude_ok, now),
            ExternalGateStatus::Ready
        );

        // Idle debounce < 500ms -> Wait.
        state
            .terminals
            .activity
            .set_idle_since(&claude_ok, Some(now - Duration::from_millis(200)));
        assert_eq!(
            state.external_inbox_gate_status(&claude_ok, now),
            ExternalGateStatus::Wait(Duration::from_millis(300))
        );
        state
            .terminals
            .activity
            .set_idle_since(&claude_ok, Some(now - Duration::from_secs(1)));

        // Pending intervention -> Blocked.
        apply_external_hook_message(
            &mut state,
            &hook_msg(
                &claude_ok,
                claude_gen,
                ExternalCli::Claude,
                r#"{"hook_event_name":"PermissionRequest","tool_name":"Bash"}"#,
            ),
        );
        assert_eq!(
            state.external_inbox_gate_status(&claude_ok, now),
            ExternalGateStatus::Blocked
        );
        apply_external_hook_message(
            &mut state,
            &hook_msg(
                &claude_ok,
                claude_gen,
                ExternalCli::Claude,
                r#"{"hook_event_name":"Stop"}"#,
            ),
        );
        state
            .terminals
            .activity
            .set_idle_since(&claude_ok, Some(now - Duration::from_secs(1)));

        // user_input_dirty -> Blocked.
        state
            .terminals
            .tabs
            .iter_mut()
            .find(|t| t.id == claude_ok)
            .unwrap()
            .user_input_dirty = true;
        assert_eq!(
            state.external_inbox_gate_status(&claude_ok, now),
            ExternalGateStatus::Blocked
        );
        state
            .terminals
            .tabs
            .iter_mut()
            .find(|t| t.id == claude_ok)
            .unwrap()
            .user_input_dirty = false;

        // Recent user input < 3s -> Wait.
        state
            .terminals
            .tabs
            .iter_mut()
            .find(|t| t.id == claude_ok)
            .unwrap()
            .last_user_input_at = Some(now - Duration::from_secs(1));
        assert_eq!(
            state.external_inbox_gate_status(&claude_ok, now),
            ExternalGateStatus::Wait(Duration::from_secs(2))
        );
        state
            .terminals
            .tabs
            .iter_mut()
            .find(|t| t.id == claude_ok)
            .unwrap()
            .last_user_input_at = Some(now - Duration::from_secs(4));
        assert_eq!(
            state.external_inbox_gate_status(&claude_ok, now),
            ExternalGateStatus::Ready
        );

        // Active IME session on active tab -> Blocked.
        let active_idx = state
            .terminals
            .tabs
            .iter()
            .position(|t| t.id == claude_ok)
            .unwrap();
        state.terminals.active = Some(active_idx);
        state
            .terminals
            .handle_ime(&rune::Ime::Preedit("ni".into(), None, Vec::new()));
        assert_eq!(
            state.external_inbox_gate_status(&claude_ok, now),
            ExternalGateStatus::Blocked
        );
        state.terminals.handle_ime(&rune::Ime::Disabled);
        assert!(matches!(
            state.external_inbox_gate_status(&claude_ok, now),
            ExternalGateStatus::Wait(_)
        ));
        assert_eq!(
            state.external_inbox_gate_status(&claude_ok, now + Duration::from_secs(4)),
            ExternalGateStatus::Ready
        );

        let _ = fs::remove_dir_all(&data_dir);
        let _ = fs::remove_dir_all(&proj_dir);
    }

    #[test]
    fn two_stage_delivery_targets_background_tab_and_aborts_on_typing_after_paste() {
        let data_dir = temp_dir("twostage-data");
        let proj_dir = temp_dir("twostage-proj");
        let mut state = AppState::with_data_dir(data_dir.clone());
        state.open_project_dir(&proj_dir).unwrap();
        let events_dir = state.terminals.events_dir().unwrap().clone();

        let (ext_tid, ext_gen) = seed_ext_tab(&mut state, "Claude", "claude", true, Some("c-1"));
        let proj = state.active_project_key();
        let agent_tid = state.terminals.seed_demo_tab("Agent", b"");
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == agent_tid) {
            tab.project_key = proj;
            tab.kind = TerminalTabKind::Agent {
                session_id: Some("a-1".into()),
                session_file: None,
            };
        }
        // Keep the native agent tab focused so Claude is a background tab.
        assert_eq!(state.terminals.active, Some(1));

        let t0 = Instant::now();
        apply_external_hook_message(
            &mut state,
            &hook_msg(
                &ext_tid,
                ext_gen,
                ExternalCli::Claude,
                r#"{"hook_event_name":"SessionStart"}"#,
            ),
        );
        state
            .terminals
            .activity
            .set_idle_since(&ext_tid, Some(t0 - Duration::from_secs(1)));
        state
            .terminals
            .tabs
            .iter_mut()
            .find(|t| t.id == ext_tid)
            .unwrap()
            .emulator
            .feed_bytes(b"\x1b[?2004h");

        let resp = send_cmd(
            &mut state,
            json!({
                "type": "session_send",
                "sourceTerminalId": agent_tid,
                "targetTerminalId": ext_tid,
                "message": "Please inspect auth.rs",
            }),
        );
        assert!(resp.ok);
        assert_eq!(state.external_queued_inbox_count(&ext_tid), 1);

        // Stage 1 pastes bracketed prompt with ExternalCli footer and arms Stage 2 timer.
        assert!(state.poll_external_inbox_delivery_at(t0));
        assert_eq!(state.plan_board_ui.test_external_pty_writes.len(), 1);
        let (written_tid, paste_bytes) = &state.plan_board_ui.test_external_pty_writes[0];
        assert_eq!(written_tid, &ext_tid);
        let paste_str = String::from_utf8_lossy(paste_bytes);
        assert!(paste_str.starts_with("\x1b[200~"));
        assert!(paste_str.ends_with("\x1b[201~"));
        assert!(paste_str.contains("selt sessions send"));
        assert!(!paste_str.contains("sessions(action="));
        assert!(
            state
                .plan_board_ui
                .external_pending_submits
                .contains_key(&ext_tid)
        );
        assert!(state.next_external_inbox_wake_delay_at(t0).is_some());

        // Before 100ms elapsed, Stage 2 does not fire.
        state.poll_external_inbox_delivery_at(t0 + Duration::from_millis(50));
        assert_eq!(state.plan_board_ui.test_external_pty_writes.len(), 1);

        // After 100ms elapsed, Stage 2 sends \r and optimistically marks Working.
        state.poll_external_inbox_delivery_at(t0 + Duration::from_millis(120));
        assert_eq!(state.plan_board_ui.test_external_pty_writes.len(), 2);
        assert_eq!(
            state.plan_board_ui.test_external_pty_writes[1],
            (ext_tid.clone(), b"\r".to_vec())
        );
        assert_eq!(
            state.terminals.activity.status_for(&ext_tid),
            ActivityStatus::Working
        );
        assert!(
            state
                .terminals
                .tabs
                .iter()
                .find(|t| t.id == ext_tid)
                .unwrap()
                .last_injected_at
                .is_some()
        );

        // Now test Stage 2 abort if the user types after Stage 1 paste.
        let t1 = t0 + Duration::from_secs(5);
        apply_external_hook_message(
            &mut state,
            &hook_msg(
                &ext_tid,
                ext_gen,
                ExternalCli::Claude,
                r#"{"hook_event_name":"Stop"}"#,
            ),
        );
        state
            .terminals
            .activity
            .set_idle_since(&ext_tid, Some(t1 - Duration::from_secs(1)));
        let mut msg2 = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "Second msg");
        msg2.hop = 1;
        append_session_inbox_message(&events_dir, &ext_tid, &msg2).unwrap();
        state.note_external_inbox_enqueued(&ext_tid, 1);

        assert!(state.poll_external_inbox_delivery_at(t1));
        assert_eq!(state.plan_board_ui.test_external_pty_writes.len(), 3);
        state
            .terminals
            .tabs
            .iter_mut()
            .find(|t| t.id == ext_tid)
            .unwrap()
            .last_user_input_at = Some(t1 + Duration::from_millis(20));
        state.poll_external_inbox_delivery_at(t1 + Duration::from_millis(120));
        assert_eq!(state.plan_board_ui.test_external_pty_writes.len(), 3);
        assert!(
            !state
                .plan_board_ui
                .external_pending_submits
                .contains_key(&ext_tid)
        );

        let _ = fs::remove_dir_all(&data_dir);
        let _ = fs::remove_dir_all(&proj_dir);
    }

    #[test]
    fn hop_guard_updates_on_receive_blocks_at_limit_and_resets_on_human_note() {
        let data_dir = temp_dir("hop-data");
        let proj_dir = temp_dir("hop-proj");
        let mut state = AppState::with_data_dir(data_dir.clone());
        state.open_project_dir(&proj_dir).unwrap();
        let events_dir = state.terminals.events_dir().unwrap().clone();

        let (ext_tid, ext_gen) = seed_ext_tab(&mut state, "Claude", "claude", true, Some("c-1"));
        let proj = state.active_project_key();
        let agent_tid = state.terminals.seed_demo_tab("Agent", b"");
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == agent_tid) {
            tab.project_key = proj;
            tab.kind = TerminalTabKind::Agent {
                session_id: Some("a-1".into()),
                session_file: None,
            };
        }

        let now = Instant::now();
        apply_external_hook_message(
            &mut state,
            &hook_msg(
                &ext_tid,
                ext_gen,
                ExternalCli::Claude,
                r#"{"hook_event_name":"SessionStart"}"#,
            ),
        );
        state
            .terminals
            .activity
            .set_idle_since(&ext_tid, Some(now - Duration::from_secs(1)));
        state
            .terminals
            .tabs
            .iter_mut()
            .find(|t| t.id == ext_tid)
            .unwrap()
            .emulator
            .feed_bytes(b"\x1b[?2004h");

        // Incoming message at hop == MAX_NO_PROGRESS_HOPS advances host counter to MAX.
        let mut dm = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "ping at max");
        dm.hop = MAX_NO_PROGRESS_HOPS;
        append_session_inbox_message(&events_dir, &ext_tid, &dm).unwrap();
        state.note_external_inbox_enqueued(&ext_tid, 1);
        assert!(state.poll_external_inbox_delivery_at(now));
        assert!(state.poll_external_inbox_delivery_at(now + Duration::from_millis(120)));
        assert_eq!(
            state
                .plan_board_ui
                .peer_hop_tracker
                .max_hop_for_terminal(&ext_tid),
            MAX_NO_PROGRESS_HOPS
        );

        // Outbound session_send and broadcast board_post fail closed at MAX_NO_PROGRESS_HOPS + 1.
        let send_err = send_cmd(
            &mut state,
            json!({
                "type": "session_send",
                "sourceTerminalId": ext_tid,
                "targetTerminalId": agent_tid,
                "message": "ping back",
            }),
        );
        assert!(!send_err.ok);

        let post_err = send_cmd(
            &mut state,
            json!({
                "type": "plan_board_post",
                "sourceTerminalId": ext_tid,
                "topic": "loop",
                "message": "broadcast loop",
                "broadcast": true,
            }),
        );
        assert!(!post_err.ok);

        // Human BoardNote resets host hop counter to 0 on receive.
        let t2 = now + Duration::from_secs(5);
        apply_external_hook_message(
            &mut state,
            &hook_msg(
                &ext_tid,
                ext_gen,
                ExternalCli::Claude,
                r#"{"hook_event_name":"Stop"}"#,
            ),
        );
        state
            .terminals
            .activity
            .set_idle_since(&ext_tid, Some(t2 - Duration::from_secs(1)));
        let mut human_note = SessionInboxMessage::new(SessionInboxKind::BoardNote, "Human reset");
        human_note.hop = 0;
        human_note.from_terminal_id = None;
        append_session_inbox_message(&events_dir, &ext_tid, &human_note).unwrap();
        state.note_external_inbox_enqueued(&ext_tid, 1);
        assert!(state.poll_external_inbox_delivery_at(t2));
        assert_eq!(
            state
                .plan_board_ui
                .peer_hop_tracker
                .max_hop_for_terminal(&ext_tid),
            0
        );

        let proj = state.active_project_key();
        assert!(
            state
                .post_plan_board_note_for_project(
                    &proj,
                    Some("reset"),
                    "ok",
                    Some(BoardNoteKind::Status),
                    None,
                    Some(&ext_tid),
                    None,
                    None,
                    1,
                    false,
                    false,
                )
                .is_ok()
        );

        let _ = fs::remove_dir_all(&data_dir);
        let _ = fs::remove_dir_all(&proj_dir);
    }

    #[test]
    fn async_drain_retention_manual_deliver_ui_badges_and_cleanup() {
        let data_dir = temp_dir("retain-data");
        let proj_dir = temp_dir("retain-proj");
        let mut state = AppState::with_data_dir(data_dir.clone());
        state.open_project_dir(&proj_dir).unwrap();
        let events_dir = state.terminals.events_dir().unwrap().clone();

        let (ext_tid, ext_gen) = seed_ext_tab(&mut state, "Claude", "claude", true, Some("c-1"));
        let proj = state.active_project_key();
        let parent_tid = state.terminals.seed_demo_tab("Parent", b"");
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == parent_tid) {
            tab.project_key = proj;
            tab.kind = TerminalTabKind::Agent {
                session_id: Some("p-1".into()),
                session_file: None,
            };
        }
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == ext_tid) {
            tab.handoff_parent = Some(TerminalHandoffParent {
                terminal_id: parent_tid.clone(),
                session_id: Some("p-1".into()),
                notify_on_settle: true,
            });
            tab.emulator.feed_bytes(b"\x1b[?2004h");
        }

        let now = Instant::now();
        apply_external_hook_message(
            &mut state,
            &hook_msg(
                &ext_tid,
                ext_gen,
                ExternalCli::Claude,
                r#"{"hook_event_name":"SessionStart"}"#,
            ),
        );
        state
            .terminals
            .activity
            .set_idle_since(&ext_tid, Some(now - Duration::from_secs(1)));

        // Simulate async drain completing after the user started typing.
        state
            .plan_board_ui
            .external_drain_in_flight
            .insert(ext_tid.clone());
        state
            .plan_board_ui
            .external_inbox_on_disk
            .insert(ext_tid.clone(), 1);
        state
            .terminals
            .tabs
            .iter_mut()
            .find(|t| t.id == ext_tid)
            .unwrap()
            .user_input_dirty = true;
        let drained_msg = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "retained");
        state
            .plan_board_ui
            .bg_external_drain_tx
            .send(BgExternalDrainResult {
                terminal_id: ext_tid.clone(),
                generation: ext_gen,
                messages: vec![drained_msg],
                remaining_on_disk: 0,
                observed_at: now,
            })
            .unwrap();
        assert!(state.poll_external_inbox_delivery_at(now));
        assert_eq!(state.external_queued_inbox_count(&ext_tid), 1);
        assert!(state.plan_board_ui.test_external_pty_writes.is_empty());

        // Messages held back by user_input_dirty must NOT stall parent settle notifications.
        assert!(!state.external_tab_has_deliverable_inbox(&ext_tid));
        assert!(state.notify_handoff_parent_if_armed(&ext_tid, "success"));
        assert_eq!(
            selt_shared::session_inbox::drain_session_inbox(&events_dir, &parent_tid, "test").len(),
            1
        );

        // UI renders CLI badge (even though messageable == true), queued (1), and Deliver button.
        // Parent is root (key_idx = 0) and external Claude handoff child is key_idx = 1.
        let mut rt = test_runtime_with(state);
        rt.state.open_plan_board_panel();
        rt.frame(1.0 / 60.0);
        rt.click("plan-tab-sessions");
        rt.frame(1.0 / 60.0);
        assert!(rt.presented("plan-session-cli-1").is_some());
        assert!(rt.presented("plan-session-queued-1").is_some());
        assert!(rt.presented("plan-session-deliver-1").is_some());

        // Clicking Deliver clears user_input_dirty and immediately pastes retained message.
        rt.click("plan-session-deliver-1");
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.external_queued_inbox_count(&ext_tid), 0);
        assert_eq!(rt.state.plan_board_ui.test_external_pty_writes.len(), 1);

        // Closing the external tab purges all per-tab in-memory delivery maps.
        rt.state
            .plan_board_ui
            .external_inbox_on_disk
            .insert(ext_tid.clone(), 1);
        let ext_idx = rt
            .state
            .terminals
            .tabs
            .iter()
            .position(|t| t.id == ext_tid)
            .unwrap();
        rt.state.close_terminal_tab_by_index(ext_idx);
        assert!(
            !rt.state
                .plan_board_ui
                .external_inbox_on_disk
                .contains_key(&ext_tid)
        );
        assert!(
            !rt.state
                .plan_board_ui
                .external_pending_delivery
                .contains_key(&ext_tid)
        );
        assert!(
            !rt.state
                .plan_board_ui
                .external_drain_in_flight
                .contains(&ext_tid)
        );
        assert!(
            !rt.state
                .plan_board_ui
                .external_pending_submits
                .contains_key(&ext_tid)
        );

        let _ = fs::remove_dir_all(&data_dir);
        let _ = fs::remove_dir_all(&proj_dir);
    }

    #[test]
    fn stage2_aborts_on_intervention_working_lost_bracketed_paste_and_session_end() {
        let data_dir = temp_dir("stage2-abort-data");
        let proj_dir = temp_dir("stage2-abort-proj");
        let mut state = AppState::with_data_dir(data_dir.clone());
        state.open_project_dir(&proj_dir).unwrap();
        let events_dir = state.terminals.events_dir().unwrap().clone();

        let (ext_tid, ext_gen) = seed_ext_tab(&mut state, "Claude", "claude", true, Some("c-1"));
        state
            .terminals
            .tabs
            .iter_mut()
            .find(|t| t.id == ext_tid)
            .unwrap()
            .emulator
            .feed_bytes(b"\x1b[?2004h");

        let queue_and_stage1 = |state: &mut AppState, now: Instant, body: &str| {
            apply_external_hook_message(
                state,
                &hook_msg(
                    &ext_tid,
                    ext_gen,
                    ExternalCli::Claude,
                    r#"{"hook_event_name":"Stop"}"#,
                ),
            );
            state
                .terminals
                .activity
                .set_idle_since(&ext_tid, Some(now - Duration::from_secs(1)));
            let msg = SessionInboxMessage::new(SessionInboxKind::SessionMessage, body);
            append_session_inbox_message(&events_dir, &ext_tid, &msg).unwrap();
            state.note_external_inbox_enqueued(&ext_tid, 1);
            assert!(state.poll_external_inbox_delivery_at(now));
            assert!(
                state
                    .plan_board_ui
                    .external_pending_submits
                    .contains_key(&ext_tid)
            );
        };

        let t0 = Instant::now();
        // 1. PermissionRequest arrives during the 100ms window -> Stage 2 aborts.
        queue_and_stage1(&mut state, t0, "m1");
        let writes_before = state.plan_board_ui.test_external_pty_writes.len();
        apply_external_hook_message(
            &mut state,
            &hook_msg(
                &ext_tid,
                ext_gen,
                ExternalCli::Claude,
                r#"{"hook_event_name":"PermissionRequest","tool_name":"Bash"}"#,
            ),
        );
        state.poll_external_inbox_delivery_at(t0 + Duration::from_millis(120));
        assert_eq!(
            state.plan_board_ui.test_external_pty_writes.len(),
            writes_before
        );
        assert!(
            !state
                .plan_board_ui
                .external_pending_submits
                .contains_key(&ext_tid)
        );

        // 2. UserPromptSubmit arrives during the 100ms window -> Stage 2 aborts.
        let t1 = t0 + Duration::from_secs(5);
        queue_and_stage1(&mut state, t1, "m2");
        let writes_before = state.plan_board_ui.test_external_pty_writes.len();
        apply_external_hook_message(
            &mut state,
            &hook_msg(
                &ext_tid,
                ext_gen,
                ExternalCli::Claude,
                r#"{"hook_event_name":"UserPromptSubmit"}"#,
            ),
        );
        state.poll_external_inbox_delivery_at(t1 + Duration::from_millis(120));
        assert_eq!(
            state.plan_board_ui.test_external_pty_writes.len(),
            writes_before
        );
        assert!(
            !state
                .plan_board_ui
                .external_pending_submits
                .contains_key(&ext_tid)
        );

        // 3. BRACKETED_PASTE disabled during the 100ms window -> Stage 2 aborts.
        let t2 = t1 + Duration::from_secs(5);
        queue_and_stage1(&mut state, t2, "m3");
        let writes_before = state.plan_board_ui.test_external_pty_writes.len();
        state
            .terminals
            .tabs
            .iter_mut()
            .find(|t| t.id == ext_tid)
            .unwrap()
            .emulator
            .feed_bytes(b"\x1b[?2004l");
        state.poll_external_inbox_delivery_at(t2 + Duration::from_millis(120));
        assert_eq!(
            state.plan_board_ui.test_external_pty_writes.len(),
            writes_before
        );
        assert!(
            !state
                .plan_board_ui
                .external_pending_submits
                .contains_key(&ext_tid)
        );

        // 4. SessionEnd cancels pending Stage 2 submit immediately.
        let t3 = t2 + Duration::from_secs(5);
        state
            .terminals
            .tabs
            .iter_mut()
            .find(|t| t.id == ext_tid)
            .unwrap()
            .emulator
            .feed_bytes(b"\x1b[?2004h");
        queue_and_stage1(&mut state, t3, "m4");
        let writes_before = state.plan_board_ui.test_external_pty_writes.len();
        apply_external_hook_message(
            &mut state,
            &hook_msg(
                &ext_tid,
                ext_gen,
                ExternalCli::Claude,
                r#"{"hook_event_name":"SessionEnd"}"#,
            ),
        );
        assert!(
            !state
                .plan_board_ui
                .external_pending_submits
                .contains_key(&ext_tid)
        );
        state.poll_external_inbox_delivery_at(t3 + Duration::from_millis(120));
        assert_eq!(
            state.plan_board_ui.test_external_pty_writes.len(),
            writes_before
        );

        let _ = fs::remove_dir_all(&data_dir);
        let _ = fs::remove_dir_all(&proj_dir);
    }

    #[test]
    fn next_wake_delay_skips_in_flight_drain_to_avoid_spin() {
        let data_dir = temp_dir("wake-spin-data");
        let proj_dir = temp_dir("wake-spin-proj");
        let mut state = AppState::with_data_dir(data_dir.clone());
        state.open_project_dir(&proj_dir).unwrap();

        let (ext_tid, ext_gen) = seed_ext_tab(&mut state, "Claude", "claude", true, None);
        let now = Instant::now();
        apply_external_hook_message(
            &mut state,
            &hook_msg(
                &ext_tid,
                ext_gen,
                ExternalCli::Claude,
                r#"{"hook_event_name":"SessionStart"}"#,
            ),
        );
        state
            .terminals
            .activity
            .set_idle_since(&ext_tid, Some(now - Duration::from_secs(1)));
        state
            .terminals
            .tabs
            .iter_mut()
            .find(|t| t.id == ext_tid)
            .unwrap()
            .emulator
            .feed_bytes(b"\x1b[?2004h");
        state
            .plan_board_ui
            .external_inbox_on_disk
            .insert(ext_tid.clone(), 1);
        state
            .plan_board_ui
            .external_drain_in_flight
            .insert(ext_tid.clone());

        assert!(state.next_external_inbox_wake_delay_at(now).is_none());

        state
            .plan_board_ui
            .external_drain_in_flight
            .remove(&ext_tid);
        assert!(state.next_external_inbox_wake_delay_at(now).is_some());

        let _ = fs::remove_dir_all(&data_dir);
        let _ = fs::remove_dir_all(&proj_dir);
    }

    #[test]
    fn worldline_guard_blocks_collab_mutations_and_solo_post_and_shift_enter_preserve_hops() {
        use selt_runtime::worldlines::{CandidateInfo, WorldlineComparison, WorldlineLabel};

        let data_dir = temp_dir("wl-guard-data");
        let proj_dir = temp_dir("wl-guard-proj");
        let mut state = AppState::with_data_dir(data_dir.clone());
        state.open_project_dir(&proj_dir).unwrap();
        let proj = state.active_project_key();

        let (ext_tid, _) = seed_ext_tab(&mut state, "Claude", "claude", true, Some("c-1"));

        // Solo plan_board_post(broadcast=true) with zero notified peers must not increment hops.
        let solo_resp = send_cmd(
            &mut state,
            json!({
                "type": "plan_board_post",
                "sourceTerminalId": ext_tid,
                "topic": "solo",
                "message": "nobody else is open",
                "broadcast": true,
            }),
        );
        assert!(solo_resp.ok);
        assert_eq!(
            solo_resp.data.unwrap()["notifiedTerminals"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
        assert_eq!(
            state
                .plan_board_ui
                .peer_hop_tracker
                .max_hop_for_terminal(&ext_tid),
            0
        );

        // Shift+Enter must not reset hops; plain Enter must.
        state.set_external_no_progress_hops(&ext_tid, 2);
        let ext_idx = state
            .terminals
            .tabs
            .iter()
            .position(|t| t.id == ext_tid)
            .unwrap();
        state.terminals.active = Some(ext_idx);
        let mut shift = rune::Mods::NONE;
        shift.shift = true;
        state.reset_external_hops_on_terminal_enter(&rune::KeyEvent {
            key: rune::Key::Enter,
            mods: shift,
        });
        assert_eq!(
            state
                .plan_board_ui
                .peer_hop_tracker
                .max_hop_for_terminal(&ext_tid),
            2
        );
        state.reset_external_hops_on_terminal_enter(&rune::KeyEvent {
            key: rune::Key::Enter,
            mods: rune::Mods::NONE,
        });
        assert_eq!(
            state
                .plan_board_ui
                .peer_hop_tracker
                .max_hop_for_terminal(&ext_tid),
            0
        );

        // Server-side Worldline candidate guard blocks send, post, and close even without client env check.
        let wl_tid = state.terminals.seed_demo_tab("WL-A", b"");
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == wl_tid) {
            tab.project_key = proj;
            tab.kind = TerminalTabKind::Agent {
                session_id: Some("wl-sess-a".into()),
                session_file: None,
            };
        }
        state.worldlines.seed_demo_comparison(WorldlineComparison {
            id: "cmp-guard".into(),
            primary_root: proj_dir.clone(),
            source_git_dir: proj_dir.join(".git"),
            object_format: "sha1".into(),
            store_dir: data_dir.join("wl-store"),
            store_lifecycle: serde_json::Map::new(),
            base_state_id: "base".into(),
            candidate_a: CandidateInfo {
                label: WorldlineLabel::A,
                root: proj_dir.clone(),
                session_dir: None,
                head_state_id: "a".into(),
                terminal_id: Some(wl_tid.clone()),
                changed_files: Vec::new(),
            },
            candidate_b: CandidateInfo {
                label: WorldlineLabel::B,
                root: proj_dir.clone(),
                session_dir: None,
                head_state_id: "b".into(),
                terminal_id: None,
                changed_files: Vec::new(),
            },
            created_at_ms: 0,
            promoted: None,
            challenge_prompt: None,
        });

        for cmd in [
            json!({
                "type": "session_send",
                "sourceTerminalId": wl_tid,
                "targetTerminalId": ext_tid,
                "message": "blocked",
            }),
            json!({
                "type": "plan_board_post",
                "sourceTerminalId": wl_tid,
                "topic": "blocked",
                "message": "blocked",
            }),
            json!({
                "type": "session_close",
                "sourceTerminalId": wl_tid,
                "targetTerminalId": ext_tid,
            }),
        ] {
            let resp = send_cmd(&mut state, cmd);
            assert!(!resp.ok);
            assert!(
                resp.error
                    .as_deref()
                    .is_some_and(|e| e.contains("Worldline candidate")),
                "unexpected error: {:?}",
                resp.error
            );
        }

        let _ = fs::remove_dir_all(&data_dir);
        let _ = fs::remove_dir_all(&proj_dir);
    }

    #[test]
    fn stop_continuation_keeps_working_and_undelivered_inbox_is_retained() {
        let data_dir = temp_dir("stop-cont-data");
        let proj_dir = temp_dir("stop-cont-proj");
        let mut state = AppState::with_data_dir(data_dir.clone());
        state.open_project_dir(&proj_dir).unwrap();
        let events_dir = state.terminals.events_dir().unwrap().clone();

        let (muse_tid, muse_gen) = seed_ext_tab(&mut state, "Muse", "muse", true, Some("m-1"));
        let (agy_tid, agy_gen) = seed_ext_tab(&mut state, "Gemini", "gemini", true, Some("g-1"));
        let parent_tid = state.terminals.seed_demo_tab("Parent", b"");
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == muse_tid) {
            tab.handoff_parent = Some(TerminalHandoffParent {
                terminal_id: parent_tid.clone(),
                session_id: None,
                notify_on_settle: true,
            });
        }
        state.note_external_inbox_enqueued(&muse_tid, 1);

        // Stop with stop_continued=true must keep tab Working, bump hops, and NOT notify parent.
        let mut delivered =
            SessionInboxMessage::new(SessionInboxKind::SessionMessage, "Keep going");
        delivered.hop = 2;
        delivered.from_terminal_id = Some(parent_tid.clone());
        let mut stop_cont = hook_msg(
            &muse_tid,
            muse_gen,
            ExternalCli::Muse,
            r#"{"hook_event_name":"Stop"}"#,
        );
        stop_cont.delivered_inbox = vec![delivered];
        stop_cont.stop_continued = true;
        apply_external_hook_message(&mut state, &stop_cont);

        assert_eq!(
            state.terminals.activity.status_for(&muse_tid),
            ActivityStatus::Working
        );
        assert_eq!(
            state
                .plan_board_ui
                .peer_hop_tracker
                .effective_hop_for_peer(&muse_tid, &parent_tid),
            2
        );
        assert_eq!(
            state
                .plan_board_ui
                .peer_hop_tracker
                .unattributed_hop_for(&muse_tid),
            0
        );
        assert!(
            !selt_shared::session_inbox::has_pending_session_inbox(&events_dir, &parent_tid),
            "stop_continued must not prematurely trigger HandoffCompleted"
        );

        // Undelivered inbox fallback preserves messages in external_pending_delivery.
        let undeliv = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "Retry via PTY");
        let mut failed_write = hook_msg(
            &muse_tid,
            muse_gen,
            ExternalCli::Muse,
            r#"{"hook_event_name":"PostToolUse","tool_name":"read_file"}"#,
        );
        failed_write.undelivered_inbox = vec![undeliv];
        apply_external_hook_message(&mut state, &failed_write);
        assert_eq!(
            state
                .plan_board_ui
                .external_pending_delivery
                .get(&muse_tid)
                .map(Vec::len),
            Some(1)
        );

        // Gemini PreInvocation clears user_input_dirty.
        state
            .terminals
            .tabs
            .iter_mut()
            .find(|t| t.id == agy_tid)
            .unwrap()
            .user_input_dirty = true;
        apply_external_hook_message(
            &mut state,
            &hook_msg(
                &agy_tid,
                agy_gen,
                ExternalCli::Gemini,
                r#"{"hookEventName":"PreInvocation","invocationNum":0}"#,
            ),
        );
        assert!(
            !state
                .terminals
                .tabs
                .iter()
                .find(|t| t.id == agy_tid)
                .unwrap()
                .user_input_dirty
        );

        let _ = fs::remove_dir_all(&data_dir);
        let _ = fs::remove_dir_all(&proj_dir);
    }
}
