//! Cross-session live messaging, handoff-completion notifications, and async
//! late-subagent wakeup delivery into `<events_dir>/inbox-<terminal_id>/`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use selt_runtime::activity::ActivityStatus;
use selt_runtime::cli_server::{CliControlResponse, PendingCliCommand};
use selt_runtime::plan_board::{
    BoardNote, BoardSessionStatus, MAX_BOARD_NOTE_BODY_CHARS, upsert_board_note,
};
use selt_shared::project_keys::canonicalize_project_key;
use selt_shared::session_inbox::{
    MAX_NO_PROGRESS_HOPS, MAX_SESSION_INBOX_BODY_CHARS, SessionInboxKind, SessionInboxMessage,
    append_session_inbox_message, has_pending_session_inbox,
};
use selt_shared::session_meta::read_last_assistant_message_from_bundle;
use selt_shared::subagent_wire::{
    remove_subagent_marker, subagent_cancel_file_name, subagent_commit_lock_name,
    subagent_decision_file_name, subagent_inbox_file_name, subagent_live_file_name,
    subagent_outbox_file_name, subagent_result_file_name, subagent_settling_file_name,
};
use selt_terminal::state::{TerminalHandoffParent, TerminalTabKind};
use serde_json::{Value, json};

use crate::app::AppState;
use crate::plan_board_panel::{BgSessionCloseCheck, BgSessionSendOutcome};

const HANDOFF_SUMMARY_MAX_CHARS: usize = 4_000;
const ASYNC_SUBAGENT_BUSY_GRACE: Duration = Duration::from_secs(2);
const MAX_RECENT_SESSION_SENDS: usize = 32;
const SESSION_SEND_DEDUPE_TTL: Duration = Duration::from_secs(60);

fn normalized_message_fingerprint(text: &str) -> u64 {
    const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0100_0000_01b3;
    let mut hash = FNV_OFFSET_BASIS;
    let mut pending_space = false;
    let mut wrote_any = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if wrote_any {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            hash ^= u64::from(b' ');
            hash = hash.wrapping_mul(FNV_PRIME);
            pending_space = false;
        }
        for lower in ch.to_lowercase() {
            let mut buf = [0u8; 4];
            for byte in lower.encode_utf8(&mut buf).as_bytes() {
                hash ^= u64::from(*byte);
                hash = hash.wrapping_mul(FNV_PRIME);
            }
        }
        wrote_any = true;
    }
    hash
}

fn non_empty_trimmed(val: Option<&Value>) -> Option<&str> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

impl AppState {
    fn is_terminal_busy(&self, terminal_id: &str) -> bool {
        self.terminals
            .activity
            .activity_for(terminal_id)
            .is_some_and(|a| {
                a.run_active
                    || matches!(a.status, ActivityStatus::Working | ActivityStatus::Blocked)
            })
    }

    pub(crate) fn handle_cli_session_send(&mut self, pending: PendingCliCommand) {
        let cmd = &pending.command;
        let message = cmd
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if message.is_empty() {
            let _ = pending
                .reply_tx
                .send(CliControlResponse::err("message must not be empty"));
            return;
        }
        if message.contains('\0') {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "message must not contain NUL bytes",
            ));
            return;
        }
        if message.chars().count() > MAX_SESSION_INBOX_BODY_CHARS {
            let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                "message exceeds {MAX_SESSION_INBOX_BODY_CHARS} characters"
            )));
            return;
        }

        let hop: u8 = match cmd.get("hop") {
            None => 1,
            Some(v) => match v.as_u64() {
                Some(n) if (1..=u64::from(MAX_NO_PROGRESS_HOPS)).contains(&n) => n as u8,
                _ => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "hop must be an integer between 1 and {MAX_NO_PROGRESS_HOPS}"
                    )));
                    return;
                }
            },
        };

        let notify_on_done = cmd
            .get("notifyOnDone")
            .or_else(|| cmd.get("notify_on_done"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let target_session_id = non_empty_trimmed(
            cmd.get("targetSessionId")
                .or_else(|| cmd.get("target_session_id")),
        )
        .map(ToString::to_string);
        let target_terminal_id = non_empty_trimmed(
            cmd.get("targetTerminalId")
                .or_else(|| cmd.get("target_terminal_id")),
        )
        .map(ToString::to_string);

        if target_session_id.is_none() && target_terminal_id.is_none() {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "session_send requires targetSessionId or targetTerminalId",
            ));
            return;
        }

        let source_tid = non_empty_trimmed(
            cmd.get("sourceTerminalId")
                .or_else(|| cmd.get("source_terminal_id")),
        )
        .map(ToString::to_string);
        let source_sid = non_empty_trimmed(
            cmd.get("sourceSessionId")
                .or_else(|| cmd.get("source_session_id")),
        )
        .map(ToString::to_string);
        let explicit_project =
            non_empty_trimmed(cmd.get("projectKey").or_else(|| cmd.get("project_key")))
                .map(canonicalize_project_key);

        let source_tab_info = source_tid.as_deref().and_then(|stid| {
            self.terminals.tabs.iter().find(|t| t.id == stid).map(|t| {
                (
                    t.project_key.clone(),
                    t.title.clone(),
                    t.exited_code.is_none() && matches!(t.kind, TerminalTabKind::Agent { .. }),
                )
            })
        });
        let source_project = source_tab_info
            .as_ref()
            .map(|(pk, _, _)| pk.clone())
            .or(explicit_project)
            .unwrap_or_else(|| self.active_project_key());
        let source_title = source_tab_info.as_ref().map(|(_, title, _)| title.clone());
        let source_can_receive_done = source_tab_info
            .as_ref()
            .is_some_and(|(_, _, can_recv)| *can_recv);

        let target_idx = self.terminals.tabs.iter().position(|t| {
            if let Some(ref tid) = target_terminal_id {
                return t.id == *tid;
            }
            if let Some(ref sid) = target_session_id {
                return matches!(
                    &t.kind,
                    TerminalTabKind::Agent {
                        session_id: Some(s),
                        ..
                    } if s == sid
                );
            }
            false
        });
        let Some(target_idx) = target_idx else {
            let _ = pending
                .reply_tx
                .send(CliControlResponse::err("Target session is not open"));
            return;
        };

        let (target_tid, target_sid, target_title) = {
            let target = &self.terminals.tabs[target_idx];
            if target.project_key != source_project {
                let _ = pending.reply_tx.send(CliControlResponse::err(
                    "Cannot send messages across different projects",
                ));
                return;
            }
            let target_sid = match &target.kind {
                TerminalTabKind::Agent { session_id, .. } => session_id.clone(),
                TerminalTabKind::ExternalCli { session_id, .. } => session_id.clone(),
                TerminalTabKind::Shell { .. } => None,
            };
            if source_tid.as_deref() == Some(target.id.as_str())
                || (source_sid.is_some() && source_sid == target_sid)
            {
                let _ = pending.reply_tx.send(CliControlResponse::err(
                    "Cannot send a message to the same session",
                ));
                return;
            }
            if target.exited_code.is_some() {
                let _ = pending
                    .reply_tx
                    .send(CliControlResponse::err("Target session has already exited"));
                return;
            }
            if !matches!(target.kind, TerminalTabKind::Agent { .. }) {
                let _ = pending.reply_tx.send(CliControlResponse::err(
                    "Target terminal is not a live Selt agent session",
                ));
                return;
            }
            (target.id.clone(), target_sid, target.title.clone())
        };

        let Some(events_dir) = self.terminals.events_dir().cloned() else {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "Session messaging inbox is unavailable (no events directory)",
            ));
            return;
        };

        let now = Instant::now();
        self.plan_board_ui
            .recent_session_sends
            .retain(|(_, _, _, ts)| now.duration_since(*ts) < SESSION_SEND_DEDUPE_TTL);
        if let Some(ref stid) = source_tid {
            // Receiving a reply from target clears reverse entries so the coordinator isn't blocked.
            self.plan_board_ui
                .recent_session_sends
                .retain(|(src, dst, _, _)| !(src == &target_tid && dst == stid));
        }

        let dedupe_key = source_tid.as_ref().map(|stid| {
            (
                stid.clone(),
                target_tid.clone(),
                normalized_message_fingerprint(message),
            )
        });
        if let Some(ref key) = dedupe_key
            && self
                .plan_board_ui
                .recent_session_sends
                .iter()
                .any(|(src, dst, fp, _)| src == &key.0 && dst == &key.1 && *fp == key.2)
        {
            let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
                format!("Skipped duplicate message to {target_title} ({target_tid})"),
                Some(json!({
                    "targetTerminalId": target_tid,
                    "targetSessionId": target_sid,
                    "deduplicated": true,
                    "hop": hop,
                    "notifyOnDone": false,
                })),
            ));
            return;
        }

        let (arm_parent, disarm_parent_tid, rollback_waiter_tid) = if notify_on_done
            && source_can_receive_done
            && let Some(ref stid) = source_tid
        {
            let target = &mut self.terminals.tabs[target_idx];
            let already_waiter = target.settle_waiters.iter().any(|w| w.terminal_id == *stid);
            let was_primary_armed = target
                .handoff_parent
                .as_ref()
                .is_some_and(|hp| hp.terminal_id == *stid && hp.notify_on_settle);
            let (armed, rearmed_primary) =
                target.rearm_or_add_settle_waiter(TerminalHandoffParent {
                    terminal_id: stid.clone(),
                    session_id: source_sid.clone(),
                    notify_on_settle: true,
                });
            let disarm_parent = (rearmed_primary && !was_primary_armed).then(|| stid.clone());
            let rollback_waiter =
                (armed && !rearmed_primary && !already_waiter).then(|| stid.clone());
            (armed, disarm_parent, rollback_waiter)
        } else {
            (false, None, None)
        };

        let mut msg = SessionInboxMessage::new(SessionInboxKind::SessionMessage, message);
        msg.from_session_id = source_sid;
        msg.from_terminal_id = source_tid;
        msg.from_title = source_title;
        msg.hop = hop;

        let ok_msg_text = format!("Sent message to {target_title} ({target_tid})");
        if let Some(wake) = self.bg_wake.clone() {
            let reply_tx = pending.reply_tx;
            let outcome_tx = self.plan_board_ui.bg_session_send_tx.clone();
            let target_tid_for_outcome = target_tid.clone();
            let _ = std::thread::Builder::new()
                .name("selt-session-send".into())
                .spawn(move || {
                    let (ok, resp) =
                        match append_session_inbox_message(&events_dir, &target_tid, &msg) {
                            Ok(msg_id) => (
                                true,
                                CliControlResponse::ok_msg(
                                    ok_msg_text,
                                    Some(json!({
                                        "targetTerminalId": target_tid,
                                        "targetSessionId": target_sid,
                                        "messageId": msg_id,
                                        "hop": hop,
                                        "notifyOnDone": arm_parent,
                                    })),
                                ),
                            ),
                            Err(err) => (false, CliControlResponse::err(err)),
                        };
                    let _ = outcome_tx.send(BgSessionSendOutcome {
                        ok,
                        target_tid: target_tid_for_outcome,
                        dedupe_key,
                        rollback_waiter_tid,
                        disarm_parent_tid,
                    });
                    let _ = reply_tx.send(resp);
                    wake();
                });
        } else {
            let resp = match append_session_inbox_message(&events_dir, &target_tid, &msg) {
                Ok(msg_id) => {
                    if let Some((src, dst, fp)) = dedupe_key {
                        while self.plan_board_ui.recent_session_sends.len()
                            >= MAX_RECENT_SESSION_SENDS
                        {
                            self.plan_board_ui.recent_session_sends.pop_front();
                        }
                        self.plan_board_ui
                            .recent_session_sends
                            .push_back((src, dst, fp, now));
                    }
                    CliControlResponse::ok_msg(
                        ok_msg_text,
                        Some(json!({
                            "targetTerminalId": target_tid,
                            "targetSessionId": target_sid,
                            "messageId": msg_id,
                            "hop": hop,
                            "notifyOnDone": arm_parent,
                        })),
                    )
                }
                Err(err) => {
                    if let Some(dtid) = disarm_parent_tid {
                        if let Some(ref mut hp) = self.terminals.tabs[target_idx].handoff_parent
                            && hp.terminal_id == dtid
                        {
                            hp.notify_on_settle = false;
                        }
                    } else if let Some(rtid) = rollback_waiter_tid {
                        self.terminals.tabs[target_idx]
                            .settle_waiters
                            .retain(|w| w.terminal_id != rtid);
                    }
                    CliControlResponse::err(err)
                }
            };
            let _ = pending.reply_tx.send(resp);
        }
    }

    pub(crate) fn handle_cli_session_close(&mut self, pending: PendingCliCommand) {
        let cmd = &pending.command;
        let target_session_id = non_empty_trimmed(
            cmd.get("targetSessionId")
                .or_else(|| cmd.get("target_session_id")),
        )
        .map(ToString::to_string);
        let target_terminal_id = non_empty_trimmed(
            cmd.get("targetTerminalId")
                .or_else(|| cmd.get("target_terminal_id")),
        )
        .map(ToString::to_string);

        if target_session_id.is_none() && target_terminal_id.is_none() {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "session_close requires targetSessionId or targetTerminalId",
            ));
            return;
        }

        let source_tid = non_empty_trimmed(
            cmd.get("sourceTerminalId")
                .or_else(|| cmd.get("source_terminal_id"))
                .or_else(|| cmd.get("terminalId")),
        )
        .map(ToString::to_string);
        let source_sid = non_empty_trimmed(
            cmd.get("sourceSessionId")
                .or_else(|| cmd.get("source_session_id")),
        )
        .map(ToString::to_string);
        let explicit_project =
            non_empty_trimmed(cmd.get("projectKey").or_else(|| cmd.get("project_key")))
                .map(canonicalize_project_key);
        let force = cmd.get("force").and_then(Value::as_bool).unwrap_or(false);

        let source_tab_project = source_tid.as_deref().and_then(|stid| {
            self.terminals
                .tabs
                .iter()
                .find(|t| t.id == stid)
                .map(|t| t.project_key.clone())
        });
        if source_tid.is_some() && source_tab_project.is_none() && explicit_project.is_none() {
            let _ = pending
                .reply_tx
                .send(CliControlResponse::err("Source terminal not found"));
            return;
        }
        let source_project = source_tab_project
            .or(explicit_project)
            .unwrap_or_else(|| self.active_project_key());

        let target_idx = self.terminals.tabs.iter().position(|t| {
            if t.project_key != source_project {
                return false;
            }
            let tid_matches = target_terminal_id.as_deref().is_none_or(|tid| t.id == tid);
            let sid_matches = target_session_id.as_deref().is_none_or(|sid| {
                matches!(
                    &t.kind,
                    TerminalTabKind::Agent {
                        session_id: Some(s),
                        ..
                    } | TerminalTabKind::ExternalCli {
                        session_id: Some(s),
                        ..
                    } if s == sid
                )
            });
            tid_matches && sid_matches
        });
        let Some(target_idx) = target_idx else {
            let _ = pending
                .reply_tx
                .send(CliControlResponse::err("Target session is not open"));
            return;
        };

        let (target_tid, target_sid, target_title, target_exited, target_is_agent) = {
            let target = &self.terminals.tabs[target_idx];
            if matches!(target.kind, TerminalTabKind::Shell { .. }) {
                let _ = pending.reply_tx.send(CliControlResponse::err(
                    "Target terminal is a shell tab; only agent/CLI session tabs can be closed",
                ));
                return;
            }
            let (target_sid, target_is_agent) = match &target.kind {
                TerminalTabKind::Agent { session_id, .. } => (session_id.clone(), true),
                TerminalTabKind::ExternalCli { session_id, .. } => (session_id.clone(), false),
                TerminalTabKind::Shell { .. } => (None, false),
            };
            (
                target.id.clone(),
                target_sid,
                target.title.clone(),
                target.exited_code.is_some(),
                target_is_agent,
            )
        };

        if source_tid.as_deref() == Some(target_tid.as_str())
            || (source_sid.is_some() && source_sid == target_sid)
        {
            let _ = pending
                .reply_tx
                .send(CliControlResponse::err("Cannot close your own session tab"));
            return;
        }

        if !force {
            if let Some(reason) = self.session_close_active_reason(target_idx) {
                let _ = pending.reply_tx.send(CliControlResponse::err(reason));
                return;
            }
            if !target_exited
                && target_is_agent
                && let Some(events_dir) = self.terminals.events_dir().cloned()
            {
                if let Some(wake) = self.bg_wake.clone() {
                    let check_tx = self.plan_board_ui.bg_session_close_tx.clone();
                    let target_tid_bg = target_tid.clone();
                    let reply_tx = pending.reply_tx;
                    let _ = std::thread::Builder::new()
                        .name("selt-session-close-check".into())
                        .spawn(move || {
                            let has_pending_inbox =
                                has_pending_session_inbox(&events_dir, &target_tid_bg);
                            let _ = check_tx.send(BgSessionCloseCheck {
                                target_tid: target_tid_bg,
                                source_project,
                                source_tid,
                                source_sid,
                                has_pending_inbox,
                                reply_tx,
                            });
                            wake();
                        });
                    return;
                }
                if has_pending_session_inbox(&events_dir, &target_tid) {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "Target session '{target_title}' ({target_tid}) has unread inbox messages; wait for it to process them or pass force=true to close it"
                    )));
                    return;
                }
            }
        }

        self.finish_cli_session_close(
            target_idx,
            source_tid.as_deref(),
            source_sid.as_deref(),
            force,
            pending.reply_tx,
        );
    }

    fn session_close_active_reason(&self, target_idx: usize) -> Option<String> {
        let target = &self.terminals.tabs[target_idx];
        if target.exited_code.is_some() {
            return None;
        }
        let target_tid = &target.id;
        let target_title = &target.title;
        let is_running =
            self.is_terminal_busy(target_tid)
                || self.plan_board_ui.board_sessions.iter().any(|s| {
                    s.terminal_id == *target_tid && s.status == BoardSessionStatus::Working
                });
        if is_running {
            return Some(format!(
                "Target session '{target_title}' ({target_tid}) is still running; wait for it to finish or pass force=true to close it"
            ));
        }

        let has_active_subagents = !self
            .plan_board_ui
            .subagent_host
            .active_runs_for(target_tid)
            .is_empty()
            || self
                .plan_board_ui
                .pending_approvals
                .iter()
                .any(|req| req.parent_terminal_id == *target_tid)
            || self
                .plan_board_ui
                .pending_async_subagent_wakeups
                .iter()
                .any(|(ptid, _, _)| ptid == target_tid);
        if has_active_subagents {
            return Some(format!(
                "Target session '{target_title}' ({target_tid}) still has active background subagents or pending approvals; wait for them to finish or pass force=true to close it"
            ));
        }

        if matches!(target.kind, TerminalTabKind::ExternalCli { .. }) {
            let board_finished = self.plan_board_ui.board_sessions.iter().any(|s| {
                s.terminal_id == *target_tid
                    && matches!(
                        s.status,
                        BoardSessionStatus::Done | BoardSessionStatus::Failed
                    )
            });
            let activity_unknown = self
                .terminals
                .activity
                .activity_for(target_tid)
                .is_none_or(|a| a.status == ActivityStatus::Unknown);
            if !board_finished && activity_unknown {
                return Some(format!(
                    "Target external CLI session '{target_title}' ({target_tid}) is still open and its idle state cannot be verified; pass force=true to close it"
                ));
            }
        }

        None
    }

    pub(crate) fn complete_bg_session_close_check(&mut self, check: BgSessionCloseCheck) {
        let Some(target_idx) = self
            .terminals
            .tabs
            .iter()
            .position(|t| t.id == check.target_tid && t.project_key == check.source_project)
        else {
            let _ = check
                .reply_tx
                .send(CliControlResponse::err("Target session is not open"));
            return;
        };

        let target_sid = match &self.terminals.tabs[target_idx].kind {
            TerminalTabKind::Agent { session_id, .. } => session_id.clone(),
            TerminalTabKind::ExternalCli { session_id, .. } => session_id.clone(),
            TerminalTabKind::Shell { .. } => {
                let _ = check.reply_tx.send(CliControlResponse::err(
                    "Target terminal is a shell tab; only agent/CLI session tabs can be closed",
                ));
                return;
            }
        };

        if check.source_tid.as_deref() == Some(check.target_tid.as_str())
            || (check.source_sid.is_some() && check.source_sid == target_sid)
        {
            let _ = check
                .reply_tx
                .send(CliControlResponse::err("Cannot close your own session tab"));
            return;
        }

        if let Some(reason) = self.session_close_active_reason(target_idx) {
            let _ = check.reply_tx.send(CliControlResponse::err(reason));
            return;
        }

        if check.has_pending_inbox && self.terminals.tabs[target_idx].exited_code.is_none() {
            let target = &self.terminals.tabs[target_idx];
            let _ = check.reply_tx.send(CliControlResponse::err(format!(
                "Target session '{}' ({}) has unread inbox messages; wait for it to process them or pass force=true to close it",
                target.title, target.id
            )));
            return;
        }

        self.finish_cli_session_close(
            target_idx,
            check.source_tid.as_deref(),
            check.source_sid.as_deref(),
            false,
            check.reply_tx,
        );
    }

    fn finish_cli_session_close(
        &mut self,
        target_idx: usize,
        source_tid: Option<&str>,
        source_sid: Option<&str>,
        force: bool,
        reply_tx: mpsc::Sender<CliControlResponse>,
    ) {
        let (target_tid, target_sid, target_title) = {
            let target = &self.terminals.tabs[target_idx];
            let target_sid = match &target.kind {
                TerminalTabKind::Agent { session_id, .. } => session_id.clone(),
                TerminalTabKind::ExternalCli { session_id, .. } => session_id.clone(),
                TerminalTabKind::Shell { .. } => None,
            };
            (target.id.clone(), target_sid, target.title.clone())
        };

        if source_tid.is_some() || source_sid.is_some() {
            let target = &mut self.terminals.tabs[target_idx];
            let matches_caller = |hp: &TerminalHandoffParent| {
                if let Some(stid) = source_tid {
                    hp.terminal_id == stid
                } else {
                    source_sid.is_some() && hp.session_id.as_deref() == source_sid
                }
            };
            if let Some(ref mut hp) = target.handoff_parent
                && matches_caller(hp)
            {
                hp.notify_on_settle = false;
            }
            target.settle_waiters.retain(|w| !matches_caller(w));
        }

        self.close_terminal_tab_by_index(target_idx);

        let _ = reply_tx.send(CliControlResponse::ok_msg(
            format!("Closed session {target_title} ({target_tid})"),
            Some(json!({
                "closedTerminalId": target_tid,
                "closedSessionId": target_sid,
                "title": target_title,
                "forced": force,
            })),
        ));
    }

    pub(crate) fn handle_cli_session_list_live(&mut self, pending: PendingCliCommand) {
        let cmd = &pending.command;
        let source_tid = non_empty_trimmed(cmd.get("terminalId"));
        let explicit_project =
            non_empty_trimmed(cmd.get("projectKey").or_else(|| cmd.get("project_key")))
                .map(canonicalize_project_key);
        let source_project = source_tid
            .and_then(|tid| {
                self.terminals
                    .tabs
                    .iter()
                    .find(|t| t.id == tid)
                    .map(|t| t.project_key.clone())
            })
            .or(explicit_project)
            .unwrap_or_else(|| self.active_project_key());

        let list: Vec<Value> = self
            .terminals
            .tabs
            .iter()
            .filter(|t| t.project_key == source_project)
            .map(|tab| {
                let (kind, session_id) = match &tab.kind {
                    TerminalTabKind::Agent { session_id, .. } => ("agent", session_id.clone()),
                    TerminalTabKind::ExternalCli { session_id, .. } => {
                        ("external_cli", session_id.clone())
                    }
                    TerminalTabKind::Shell { .. } => ("shell", None),
                };
                let busy = self.is_terminal_busy(&tab.id);
                let parent_terminal_id = tab.handoff_parent.as_ref().map(|p| p.terminal_id.clone());
                json!({
                    "terminalId": tab.id,
                    "sessionId": session_id,
                    "title": tab.title,
                    "kind": kind,
                    "busy": busy,
                    "exited": tab.exited_code.is_some(),
                    "parentTerminalId": parent_terminal_id,
                })
            })
            .collect();

        let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
            "Live sessions",
            Some(json!({ "sessions": list })),
        ));
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn post_plan_board_note_for_project(
        &mut self,
        project_key: &str,
        topic: Option<&str>,
        message: &str,
        author_terminal_id: Option<&str>,
        author_session_id: Option<&str>,
        author_title: Option<&str>,
        hop: u8,
        broadcast: bool,
        is_human_post: bool,
    ) -> Result<(BoardNote, Vec<String>), String> {
        if broadcast && hop > MAX_NO_PROGRESS_HOPS {
            return Err(format!("hop limit exceeded ({hop}/{MAX_NO_PROGRESS_HOPS})"));
        }
        self.ensure_board_notes_loaded_for_project(project_key);
        static NOTE_SEQ: AtomicU64 = AtomicU64::new(1);
        let now = selt_shared::now_ms();
        let seq = NOTE_SEQ.fetch_add(1, Ordering::Relaxed);
        let note = BoardNote {
            id: format!("note-{now}-{seq}"),
            project_key: project_key.to_string(),
            topic: topic.unwrap_or("general").to_string(),
            body: message.to_string(),
            author_terminal_id: author_terminal_id.map(ToString::to_string),
            author_session_id: author_session_id.map(ToString::to_string),
            author_title: author_title.map(ToString::to_string),
            updated_at_ms: now,
        };
        let (stored, changed) = upsert_board_note(&mut self.plan_board_ui.board_notes, note)?;
        if changed {
            self.persist_board_notes_for_project(project_key);
        }
        let mut notified_tids = Vec::new();
        if changed
            && broadcast
            && let Some(events_dir) = self.terminals.events_dir().cloned()
        {
            let author_parent_tid = if is_human_post {
                None
            } else {
                author_terminal_id.and_then(|atid| {
                    self.terminals
                        .tabs
                        .iter()
                        .find(|t| t.id == atid)
                        .and_then(|t| t.handoff_parent.as_ref().map(|p| p.terminal_id.as_str()))
                })
            };
            notified_tids = self
                .terminals
                .tabs
                .iter()
                .filter(|t| {
                    if t.project_key != project_key
                        || t.exited_code.is_some()
                        || !matches!(t.kind, TerminalTabKind::Agent { .. })
                        || Some(t.id.as_str()) == author_terminal_id
                    {
                        return false;
                    }
                    if is_human_post {
                        true
                    } else {
                        let is_working = self.is_terminal_busy(&t.id)
                            || self.plan_board_ui.board_sessions.iter().any(|s| {
                                s.terminal_id == t.id && s.status == BoardSessionStatus::Working
                            });
                        let is_related = if let Some(atid) = author_terminal_id {
                            let target_parent_tid =
                                t.handoff_parent.as_ref().map(|p| p.terminal_id.as_str());
                            let is_sibling = author_parent_tid.is_some()
                                && target_parent_tid == author_parent_tid;
                            let is_parent = author_parent_tid == Some(t.id.as_str());
                            let is_child = target_parent_tid == Some(atid);
                            is_sibling || is_parent || is_child
                        } else {
                            false
                        };
                        is_working || is_related
                    }
                })
                .map(|t| t.id.clone())
                .collect();
            if !notified_tids.is_empty() {
                let mut msg =
                    SessionInboxMessage::new(SessionInboxKind::BoardNote, stored.body.clone());
                msg.topic = Some(stored.topic.clone());
                msg.from_terminal_id = stored.author_terminal_id.clone();
                msg.from_session_id = stored.author_session_id.clone();
                msg.from_title = stored.author_title.clone();
                msg.hop = hop;
                let targets = notified_tids.clone();
                let deliver = move || {
                    for tid in targets {
                        let _ = append_session_inbox_message(&events_dir, &tid, &msg);
                    }
                };
                if self.bg_wake.is_some() {
                    let _ = std::thread::Builder::new()
                        .name("selt-board-broadcast".into())
                        .spawn(deliver);
                } else {
                    deliver();
                }
            }
        }
        Ok((stored, notified_tids))
    }

    pub(crate) fn handle_cli_plan_board_read(&mut self, pending: PendingCliCommand) {
        let cmd = &pending.command;
        let source_tid = non_empty_trimmed(
            cmd.get("terminalId")
                .or_else(|| cmd.get("sourceTerminalId"))
                .or_else(|| cmd.get("source_terminal_id")),
        );
        let explicit_project =
            non_empty_trimmed(cmd.get("projectKey").or_else(|| cmd.get("project_key")))
                .map(canonicalize_project_key);
        let active_project = self.active_project_key();
        let source_project = source_tid
            .and_then(|tid| {
                self.terminals
                    .tabs
                    .iter()
                    .find(|t| t.id == tid)
                    .map(|t| t.project_key.clone())
            })
            .or(explicit_project)
            .unwrap_or_else(|| active_project.clone());

        self.ensure_board_notes_loaded_for_project(&source_project);
        let sessions = self.effective_board_sessions_for_project(&source_project);
        let notes: Vec<_> = self
            .plan_board_ui
            .board_notes
            .iter()
            .filter(|n| n.project_key == source_project)
            .cloned()
            .collect();
        let tasks = self.load_plan_tasks_for_project(&source_project);

        let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
            "Plan Board",
            Some(json!({
                "projectKey": source_project,
                "sessions": sessions,
                "tasks": tasks,
                "notes": notes,
            })),
        ));
    }

    pub(crate) fn handle_cli_plan_board_post(&mut self, pending: PendingCliCommand) {
        let cmd = &pending.command;
        let message = cmd
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if message.is_empty() {
            let _ = pending
                .reply_tx
                .send(CliControlResponse::err("message must not be empty"));
            return;
        }
        if message.contains('\0') {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "message must not contain NUL bytes",
            ));
            return;
        }
        if message.chars().count() > MAX_BOARD_NOTE_BODY_CHARS {
            let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                "message exceeds {MAX_BOARD_NOTE_BODY_CHARS} characters"
            )));
            return;
        }

        let broadcast = cmd
            .get("broadcast")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let hop: u8 = match cmd.get("hop") {
            None => 1,
            Some(v) => match v.as_u64() {
                Some(n) if !broadcast && n <= u64::from(u8::MAX) => n as u8,
                Some(n) if (1..=u64::from(MAX_NO_PROGRESS_HOPS)).contains(&n) => n as u8,
                _ => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "hop must be an integer between 1 and {MAX_NO_PROGRESS_HOPS}"
                    )));
                    return;
                }
            },
        };
        if cmd
            .get("topic")
            .and_then(Value::as_str)
            .is_some_and(|t| t.contains('\0'))
        {
            let _ = pending
                .reply_tx
                .send(CliControlResponse::err("topic must not contain NUL bytes"));
            return;
        }
        let topic = non_empty_trimmed(cmd.get("topic"));
        let source_tid = non_empty_trimmed(
            cmd.get("terminalId")
                .or_else(|| cmd.get("sourceTerminalId"))
                .or_else(|| cmd.get("source_terminal_id")),
        )
        .map(ToString::to_string);
        let source_sid = non_empty_trimmed(
            cmd.get("sourceSessionId")
                .or_else(|| cmd.get("source_session_id")),
        )
        .map(ToString::to_string);
        let explicit_project =
            non_empty_trimmed(cmd.get("projectKey").or_else(|| cmd.get("project_key")))
                .map(canonicalize_project_key);
        let source_tab_info = source_tid.as_deref().and_then(|stid| {
            self.terminals
                .tabs
                .iter()
                .find(|t| t.id == stid)
                .map(|t| (t.project_key.clone(), t.title.clone()))
        });
        if source_tid.is_some() && source_tab_info.is_none() && explicit_project.is_none() {
            let _ = pending
                .reply_tx
                .send(CliControlResponse::err("Source terminal not found"));
            return;
        }
        let source_project = source_tab_info
            .as_ref()
            .map(|(pk, _)| pk.clone())
            .or(explicit_project)
            .unwrap_or_else(|| self.active_project_key());
        let source_title = source_tab_info.as_ref().map(|(_, title)| title.clone());

        match self.post_plan_board_note_for_project(
            &source_project,
            topic,
            message,
            source_tid.as_deref(),
            source_sid.as_deref(),
            source_title.as_deref(),
            hop,
            broadcast,
            false,
        ) {
            Ok((stored, notified)) => {
                let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
                    format!("Posted Plan Board note [{}]", stored.topic),
                    Some(json!({
                        "noteId": stored.id,
                        "topic": stored.topic,
                        "notifiedTerminals": notified,
                        "hop": hop,
                    })),
                ));
            }
            Err(err) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
            }
        }
    }

    pub(crate) fn notify_handoff_parent_if_armed(&mut self, child_tid: &str, outcome: &str) {
        if let Some(entry) = self
            .plan_board_ui
            .board_sessions
            .iter_mut()
            .find(|s| s.terminal_id == child_tid)
        {
            entry.status = if outcome == "success" {
                BoardSessionStatus::Done
            } else {
                BoardSessionStatus::Failed
            };
        }

        let Some(child_idx) = self.terminals.tabs.iter().position(|t| t.id == child_tid) else {
            return;
        };
        if outcome != "closed"
            && self.terminals.tabs[child_idx].exited_code.is_none()
            && let Some(events_dir) = self.terminals.events_dir()
            && has_pending_session_inbox(events_dir, child_tid)
        {
            return;
        }
        let mut raw_recipients: Vec<(String, bool)> = Vec::new();
        let mut primary_tid: Option<String> = None;
        {
            let child = &mut self.terminals.tabs[child_idx];
            if let Some(ref mut hp) = child.handoff_parent
                && hp.notify_on_settle
            {
                hp.notify_on_settle = false;
                primary_tid = Some(hp.terminal_id.clone());
                raw_recipients.push((hp.terminal_id.clone(), true));
            }
            for waiter in child.settle_waiters.drain(..) {
                if !waiter.notify_on_settle {
                    continue;
                }
                if primary_tid.as_deref() == Some(waiter.terminal_id.as_str())
                    || raw_recipients
                        .iter()
                        .any(|(tid, _)| tid == &waiter.terminal_id)
                {
                    continue;
                }
                raw_recipients.push((waiter.terminal_id, false));
            }
        }
        if raw_recipients.is_empty() {
            return;
        }

        let (child_title, child_sid, child_session_file, is_external_cli) = {
            let child = &self.terminals.tabs[child_idx];
            match &child.kind {
                TerminalTabKind::Agent {
                    session_id,
                    session_file,
                } => (
                    child.title.clone(),
                    session_id.clone(),
                    session_file.clone(),
                    false,
                ),
                TerminalTabKind::ExternalCli { session_id, .. } => {
                    (child.title.clone(), session_id.clone(), None, true)
                }
                TerminalTabKind::Shell { .. } => (child.title.clone(), None, None, false),
            }
        };

        let live_recipients: Vec<(String, Option<usize>)> = raw_recipients
            .into_iter()
            .filter(|(rtid, _)| {
                self.terminals.tabs.iter().any(|t| {
                    t.id == *rtid
                        && t.exited_code.is_none()
                        && matches!(t.kind, TerminalTabKind::Agent { .. })
                })
            })
            .map(|(rtid, is_primary)| {
                let remaining =
                    is_primary.then(|| self.terminals.remaining_handoff_siblings(&rtid, child_tid));
                (rtid, remaining)
            })
            .collect();
        if live_recipients.is_empty() {
            return;
        }

        let Some(events_dir) = self.terminals.events_dir().cloned() else {
            return;
        };

        let has_primary = live_recipients
            .iter()
            .any(|(_, remaining)| remaining.is_some());
        let recipient_count = live_recipients.len();
        let child_tid_owned = child_tid.to_string();
        let child_title_for_msg = child_title.clone();
        let outcome_owned = outcome.to_string();
        let deliver = move || {
            let body = if is_external_cli {
                "(external CLI session finished; inspect its tab for output)".to_string()
            } else if let Some(file) = child_session_file {
                read_last_assistant_message_from_bundle(&file, HANDOFF_SUMMARY_MAX_CHARS)
                    .unwrap_or_else(|| "(completed with no recorded assistant summary)".to_string())
            } else {
                "(completed with no recorded assistant summary)".to_string()
            };
            for (recipient_tid, remaining_siblings) in live_recipients {
                let mut msg =
                    SessionInboxMessage::new(SessionInboxKind::HandoffCompleted, body.clone());
                msg.from_session_id = child_sid.clone();
                msg.from_terminal_id = Some(child_tid_owned.clone());
                msg.from_title = Some(child_title_for_msg.clone());
                msg.outcome = Some(outcome_owned.clone());
                msg.remaining_siblings = remaining_siblings;
                let _ = append_session_inbox_message(&events_dir, &recipient_tid, &msg);
            }
        };

        if self.bg_wake.is_some() {
            let _ = std::thread::Builder::new()
                .name("selt-handoff-notify".into())
                .spawn(deliver);
        } else {
            deliver();
        }
        let toast = if recipient_count == 1 && has_primary {
            format!("Handoff '{child_title}' finished → notified parent")
        } else if recipient_count == 1 {
            format!("Handoff '{child_title}' finished → notified waiter")
        } else {
            format!("Handoff '{child_title}' finished → notified {recipient_count} sessions")
        };
        self.push_info_toast(toast);
    }

    pub(crate) fn poll_exited_handoff_children(&mut self) {
        let mut exited_for_board: Vec<(String, i32)> = Vec::new();
        let mut exited_armed: Vec<(String, Option<i32>, bool)> = Vec::new();
        for tab in &self.terminals.tabs {
            let Some(code) = tab.exited_code else {
                continue;
            };
            exited_for_board.push((tab.id.clone(), code));
            if tab
                .handoff_parent
                .as_ref()
                .is_some_and(|p| p.notify_on_settle)
                || tab.settle_waiters.iter().any(|w| w.notify_on_settle)
            {
                exited_armed.push((
                    tab.id.clone(),
                    Some(code),
                    matches!(tab.kind, TerminalTabKind::ExternalCli { .. }),
                ));
            }
        }
        for (tid, code) in exited_for_board {
            if let Some(entry) = self
                .plan_board_ui
                .board_sessions
                .iter_mut()
                .find(|s| s.terminal_id == tid)
                && !matches!(
                    entry.status,
                    BoardSessionStatus::Done | BoardSessionStatus::Failed
                )
            {
                entry.status = if code == 0 {
                    BoardSessionStatus::Done
                } else {
                    BoardSessionStatus::Failed
                };
            }
        }
        for (tid, code_opt, is_external) in exited_armed {
            let outcome = if code_opt == Some(0) && is_external {
                "success".to_string()
            } else {
                format!("exited (code {})", code_opt.unwrap_or(0))
            };
            self.notify_handoff_parent_if_armed(&tid, &outcome);
        }
    }

    pub(crate) fn poll_pending_async_subagent_wakeups(&mut self) {
        let pending = std::mem::take(&mut self.plan_board_ui.pending_async_subagent_wakeups);
        if pending.is_empty() {
            return;
        }
        let mut still_pending = Vec::new();
        for (parent_tid, res, queued_at) in pending {
            let parent_alive = self.terminals.tabs.iter().any(|t| {
                t.id == parent_tid
                    && t.exited_code.is_none()
                    && matches!(t.kind, TerminalTabKind::Agent { .. })
            });
            if !parent_alive {
                continue;
            }
            if self.is_terminal_busy(&parent_tid) && queued_at.elapsed() < ASYNC_SUBAGENT_BUSY_GRACE
            {
                still_pending.push((parent_tid, res, queued_at));
                continue;
            }
            let Some(events_dir) = self.terminals.events_dir().cloned() else {
                continue;
            };
            let deliver = move || {
                let Some(result_name) = subagent_result_file_name(&parent_tid, &res.run_id) else {
                    return;
                };
                let result_path = events_dir.join(&result_name);
                // Gate delivery on winning the removal so synchronous fan-in never double-delivers.
                if std::fs::remove_file(&result_path).is_err() {
                    return;
                }
                remove_subagent_marker(
                    &events_dir,
                    subagent_inbox_file_name(&parent_tid, &res.run_id).as_deref(),
                );
                remove_subagent_marker(
                    &events_dir,
                    subagent_outbox_file_name(&parent_tid, &res.run_id).as_deref(),
                );
                remove_subagent_marker(
                    &events_dir,
                    subagent_decision_file_name(&parent_tid, &res.run_id).as_deref(),
                );
                remove_subagent_marker(
                    &events_dir,
                    subagent_live_file_name(&parent_tid, &res.run_id).as_deref(),
                );
                remove_subagent_marker(
                    &events_dir,
                    subagent_cancel_file_name(&parent_tid, &res.run_id).as_deref(),
                );
                remove_subagent_marker(
                    &events_dir,
                    subagent_settling_file_name(&parent_tid, &res.run_id).as_deref(),
                );
                remove_subagent_marker(
                    &events_dir,
                    subagent_commit_lock_name(&parent_tid, &res.run_id).as_deref(),
                );

                let mut body = String::new();
                if !res.result.trim().is_empty() {
                    body.push_str(res.result.trim());
                }
                if let Some(ref err) = res.error
                    && !err.trim().is_empty()
                {
                    if !body.is_empty() {
                        body.push_str("\n\n");
                    }
                    body.push_str("Error: ");
                    body.push_str(err.trim());
                }
                if !res.touched.is_empty() {
                    if !body.is_empty() {
                        body.push_str("\n\n");
                    }
                    body.push_str("Touched: ");
                    body.push_str(&res.touched.join(", "));
                }
                if body.is_empty() {
                    body.push_str("(subagent completed with no output)");
                }
                let mut msg = SessionInboxMessage::new(SessionInboxKind::SubagentCompleted, body);
                msg.from_session_id = Some(res.run_id.clone());
                msg.from_title = Some(format!("subagent {}", res.run_id));
                msg.outcome = Some(res.outcome.as_str().to_string());
                let _ = append_session_inbox_message(&events_dir, &parent_tid, &msg);
            };
            if self.bg_wake.is_some() {
                let _ = std::thread::Builder::new()
                    .name("selt-subagent-wakeup".into())
                    .spawn(deliver);
            } else {
                deliver();
            }
        }
        self.plan_board_ui.pending_async_subagent_wakeups = still_pending;
    }
}
