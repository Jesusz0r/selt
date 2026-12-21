//! Cross-session live messaging, handoff-completion notifications, and async
//! late-subagent wakeup delivery into `<events_dir>/inbox-<terminal_id>/`.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use selt_runtime::activity::ActivityStatus;
use selt_runtime::cli_server::{CliControlResponse, PendingCliCommand};
use selt_runtime::plan_board::{
    BoardNote, BoardNoteKind, BoardNoteUpsertError, BoardSessionStatus, MAX_BOARD_NOTE_BODY_CHARS,
    PlanTaskCompleteOutcome, claim_plan_task, complete_plan_task, delete_board_note,
    resolve_plan_task_index, submit_plan_task_review, upsert_board_note, validate_claim_plan_task,
};
use selt_runtime::project_claims::AcquireClaimError;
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
use crate::plan_board_panel::{BgSessionCloseCheck, BgSessionSendOutcome, PeerExchangeEvent};

const HANDOFF_SUMMARY_MAX_CHARS: usize = 4_000;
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
    pub(crate) fn is_terminal_busy(&self, terminal_id: &str) -> bool {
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

        if self.is_collab_paused(&source_project) {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "Agent collaboration is paused for this project. Resume collaboration in the Plan Board to re-enable peer messaging.",
            ));
            return;
        }

        let redacted_message = self.secret_vault.redact_str(message);
        let message = redacted_message.as_str();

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

        let peer_exchange = PeerExchangeEvent::new(
            source_project.clone(),
            source_tid.clone(),
            source_title.clone().unwrap_or_else(|| "Agent".to_string()),
            target_tid.clone(),
            target_title.clone(),
            message,
        );
        let mut msg = SessionInboxMessage::new(SessionInboxKind::SessionMessage, message);
        msg.from_session_id = source_sid;
        msg.from_terminal_id = source_tid;
        msg.from_title = source_title;
        msg.hop = hop;

        let ok_msg_text = format!("Sent message to {target_title} ({target_tid})");
        if let Some(wake) = self.bg_wake.clone() {
            self.arm_collab_grace(&source_project);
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
                        peer_exchange: ok.then_some(peer_exchange),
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
                    self.record_peer_exchange(peer_exchange);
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

        if let Some(reason) = self.session_close_ownership_error(
            target_idx,
            source_tid.as_deref(),
            source_sid.as_deref(),
        ) {
            let _ = pending.reply_tx.send(CliControlResponse::err(reason));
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

    fn session_parent_terminal_id(&self, terminal_id: &str, project_key: &str) -> Option<String> {
        self.plan_board_ui
            .board_sessions
            .iter()
            .find(|s| s.project_key == project_key && s.terminal_id == terminal_id)
            .and_then(|m| m.parent_terminal_id.clone())
            .or_else(|| {
                self.terminals
                    .tabs
                    .iter()
                    .find(|t| t.id == terminal_id && t.project_key == project_key)
                    .and_then(|t| t.handoff_parent.as_ref().map(|p| p.terminal_id.clone()))
            })
            .filter(|pid| !pid.is_empty() && pid != terminal_id)
    }

    fn session_close_ownership_error(
        &self,
        target_idx: usize,
        source_tid: Option<&str>,
        source_sid: Option<&str>,
    ) -> Option<String> {
        let target = &self.terminals.tabs[target_idx];
        let target_project = target.project_key.as_str();
        let Some(first_parent) = self.session_parent_terminal_id(&target.id, target_project) else {
            return Some(format!(
                "Cannot close primary session '{}' ({}); only child sub-sessions can be closed by agents",
                target.title, target.id
            ));
        };

        let caller_tid = source_tid.map(ToString::to_string).or_else(|| {
            let sid = source_sid?;
            self.terminals.tabs.iter().find_map(|t| {
                if t.project_key != target_project {
                    return None;
                }
                let matches = matches!(
                    &t.kind,
                    TerminalTabKind::Agent {
                        session_id: Some(s),
                        ..
                    } | TerminalTabKind::ExternalCli {
                        session_id: Some(s),
                        ..
                    } if s == sid
                );
                matches.then(|| t.id.clone())
            })
        });
        let Some(caller_tid) = caller_tid else {
            return Some(
                "Cannot verify caller session ownership; specify sourceTerminalId or sourceSessionId to close a child sub-session"
                    .to_string(),
            );
        };

        let mut visited = HashSet::new();
        visited.insert(target.id.clone());
        let mut cur = first_parent;
        let mut root_ancestor = cur.clone();
        while visited.insert(cur.clone()) {
            if cur == caller_tid {
                return None;
            }
            root_ancestor = cur.clone();
            if let Some(next_parent) = self.session_parent_terminal_id(&cur, target_project) {
                cur = next_parent;
            } else {
                break;
            }
        }

        let caller_is_live_primary = self.terminals.tabs.iter().any(|t| {
            t.id == caller_tid && t.project_key == target_project && t.exited_code.is_none()
        }) && self
            .session_parent_terminal_id(&caller_tid, target_project)
            .is_none();
        let root_ancestor_open = self.terminals.tabs.iter().any(|t| {
            t.id == root_ancestor && t.project_key == target_project && t.exited_code.is_none()
        });
        if caller_is_live_primary && !root_ancestor_open {
            return None;
        }

        Some(format!(
            "Cannot close session '{}' ({}): agents may only close their own descendant sub-sessions (or orphaned sub-sessions from a primary session)",
            target.title, target.id
        ))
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

        if let Some(reason) = self.session_close_ownership_error(
            target_idx,
            check.source_tid.as_deref(),
            check.source_sid.as_deref(),
        ) {
            let _ = check.reply_tx.send(CliControlResponse::err(reason));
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
        kind: Option<BoardNoteKind>,
        expected_revision: Option<u64>,
        author_terminal_id: Option<&str>,
        author_session_id: Option<&str>,
        author_title: Option<&str>,
        hop: u8,
        broadcast: bool,
        is_human_post: bool,
    ) -> Result<(BoardNote, Vec<String>, bool), BoardNoteUpsertError> {
        if broadcast && hop > MAX_NO_PROGRESS_HOPS {
            return Err(BoardNoteUpsertError::Invalid(format!(
                "hop limit exceeded ({hop}/{MAX_NO_PROGRESS_HOPS})"
            )));
        }
        self.ensure_board_notes_loaded_for_project(project_key);
        if let Some(load_err) = self.plan_board_ui.board_notes_load_errors.get(project_key) {
            return Err(BoardNoteUpsertError::Invalid(format!(
                "Shared notes file could not be read; writes are paused to prevent data loss ({load_err})"
            )));
        }
        let redacted_topic = topic.map(|t| self.secret_vault.redact_str(t));
        let redacted_body = self.secret_vault.redact_str(message);
        static NOTE_SEQ: AtomicU64 = AtomicU64::new(1);
        let now = selt_shared::now_ms();
        let seq = NOTE_SEQ.fetch_add(1, Ordering::Relaxed);
        let note = BoardNote {
            id: format!("note-{now}-{seq}"),
            project_key: project_key.to_string(),
            topic: redacted_topic.as_deref().unwrap_or("general").to_string(),
            body: redacted_body,
            kind,
            revision: 1,
            author_terminal_id: author_terminal_id.map(ToString::to_string),
            author_session_id: author_session_id.map(ToString::to_string),
            author_title: author_title.map(ToString::to_string),
            updated_at_ms: now,
        };
        let (stored, changed) =
            upsert_board_note(&mut self.plan_board_ui.board_notes, note, expected_revision)?;
        if changed {
            self.persist_board_notes_for_project(project_key);
        }
        let broadcast_suppressed =
            changed && broadcast && !is_human_post && self.is_collab_paused(project_key);
        let mut notified_tids = Vec::new();
        if changed
            && broadcast
            && !broadcast_suppressed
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
            let target_tabs: Vec<(String, String)> = self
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
                .map(|t| (t.id.clone(), t.title.clone()))
                .collect();
            notified_tids = target_tabs.iter().map(|(tid, _)| tid.clone()).collect();
            if !target_tabs.is_empty() {
                let from_label = stored
                    .author_title
                    .clone()
                    .unwrap_or_else(|| "Agent".to_string());
                let note_summary = format!("note [{}]: {}", stored.topic, stored.body);
                if target_tabs.len() <= 3 {
                    for (tid, title) in &target_tabs {
                        self.record_peer_exchange(PeerExchangeEvent::new(
                            project_key.to_string(),
                            stored.author_terminal_id.clone(),
                            from_label.clone(),
                            tid.clone(),
                            title.clone(),
                            &note_summary,
                        ));
                    }
                } else {
                    let (first_tid, _) = &target_tabs[0];
                    self.record_peer_exchange(PeerExchangeEvent::new(
                        project_key.to_string(),
                        stored.author_terminal_id.clone(),
                        from_label,
                        first_tid.clone(),
                        format!("{} sessions", target_tabs.len()),
                        &note_summary,
                    ));
                }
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
                    self.arm_collab_grace(project_key);
                    let _ = std::thread::Builder::new()
                        .name("selt-board-broadcast".into())
                        .spawn(deliver);
                } else {
                    deliver();
                }
            }
        }
        Ok((stored, notified_tids, broadcast_suppressed))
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

        let topic_filter = non_empty_trimmed(cmd.get("topic")).map(|s| s.to_ascii_lowercase());
        let kind_filter = match non_empty_trimmed(cmd.get("kind")) {
            Some(raw) => match BoardNoteKind::parse(raw) {
                Some(k) => Some(k),
                None => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "invalid kind '{raw}' (expected contract, decision, status, or blocker)"
                    )));
                    return;
                }
            },
            None => None,
        };

        self.ensure_board_notes_loaded_for_project(&source_project);
        let sessions = self.effective_board_sessions_for_project(&source_project);
        let notes: Vec<_> = self
            .plan_board_ui
            .board_notes
            .iter()
            .filter(|n| {
                if n.project_key != source_project {
                    return false;
                }
                if let Some(k) = kind_filter
                    && n.kind != Some(k)
                {
                    return false;
                }
                if let Some(ref tf) = topic_filter
                    && !n.topic.to_ascii_lowercase().contains(tf)
                {
                    return false;
                }
                true
            })
            .cloned()
            .collect();
        let tasks = self.load_plan_tasks_for_project(&source_project);
        let paused = self.is_collab_paused(&source_project);
        let notes_load_error = self
            .plan_board_ui
            .board_notes_load_errors
            .get(&source_project)
            .cloned();

        let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
            "Plan Board",
            Some(json!({
                "projectKey": source_project,
                "sessions": sessions,
                "tasks": tasks,
                "notes": notes,
                "paused": paused,
                "notesLoadError": notes_load_error,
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

        let kind = match non_empty_trimmed(cmd.get("kind")) {
            Some(raw) => match BoardNoteKind::parse(raw) {
                Some(k) => Some(k),
                None => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "invalid kind '{raw}' (expected contract, decision, status, or blocker)"
                    )));
                    return;
                }
            },
            None => None,
        };
        let expected_revision = match cmd
            .get("expectedRevision")
            .or_else(|| cmd.get("expected_revision"))
        {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_u64() {
                Some(n) => Some(n),
                None => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(
                        "expectedRevision must be a non-negative integer",
                    ));
                    return;
                }
            },
        };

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
            kind,
            expected_revision,
            source_tid.as_deref(),
            source_sid.as_deref(),
            source_title.as_deref(),
            hop,
            broadcast,
            false,
        ) {
            Ok((stored, notified, broadcast_suppressed)) => {
                let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
                    format!(
                        "Posted Plan Board note [{}] (v{})",
                        stored.topic, stored.revision
                    ),
                    Some(json!({
                        "noteId": stored.id,
                        "topic": stored.topic,
                        "kind": stored.kind.map(BoardNoteKind::as_str),
                        "revision": stored.revision,
                        "notifiedTerminals": notified,
                        "broadcastSuppressed": broadcast_suppressed,
                        "hop": hop,
                    })),
                ));
            }
            Err(BoardNoteUpsertError::Conflict {
                topic,
                expected_revision,
                current,
            }) => {
                let _ = pending.reply_tx.send(CliControlResponse {
                    ok: false,
                    exit_code: 1,
                    message: None,
                    error: Some(format!(
                        "Conflict updating board note [{topic}]: expected revision {expected_revision}, current revision is {}",
                        current.revision
                    )),
                    data: Some(json!({
                        "conflict": true,
                        "topic": topic,
                        "expectedRevision": expected_revision,
                        "currentRevision": current.revision,
                        "currentNote": current,
                    })),
                });
            }
            Err(BoardNoteUpsertError::Invalid(err)) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
            }
        }
    }

    pub(crate) fn handle_cli_plan_board_delete(&mut self, pending: PendingCliCommand) {
        let cmd = &pending.command;
        let note_id = non_empty_trimmed(cmd.get("noteId").or_else(|| cmd.get("note_id")));
        let topic = non_empty_trimmed(cmd.get("topic"));
        let source_tid = non_empty_trimmed(
            cmd.get("terminalId")
                .or_else(|| cmd.get("sourceTerminalId"))
                .or_else(|| cmd.get("source_terminal_id")),
        );
        let explicit_project =
            non_empty_trimmed(cmd.get("projectKey").or_else(|| cmd.get("project_key")))
                .map(canonicalize_project_key);
        let source_tab_project = source_tid.and_then(|stid| {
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

        self.ensure_board_notes_loaded_for_project(&source_project);
        if let Some(load_err) = self
            .plan_board_ui
            .board_notes_load_errors
            .get(&source_project)
        {
            let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                "Shared notes file could not be read; writes are paused to prevent data loss ({load_err})"
            )));
            return;
        }
        match delete_board_note(
            &mut self.plan_board_ui.board_notes,
            &source_project,
            note_id,
            topic,
        ) {
            Ok(Some(removed)) => {
                self.plan_board_ui.expanded_note_ids.remove(&removed.id);
                self.persist_board_notes_for_project(&source_project);
                let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
                    format!("Deleted Plan Board note [{}]", removed.topic),
                    Some(json!({
                        "deleted": true,
                        "noteId": removed.id,
                        "topic": removed.topic,
                    })),
                ));
            }
            Ok(None) => {
                let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
                    "No matching Plan Board note found",
                    Some(json!({ "deleted": false })),
                ));
            }
            Err(err) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
            }
        }
    }

    fn resolve_plan_task_caller(
        &self,
        cmd: &Value,
        action: &str,
    ) -> Result<(String, Option<String>, String, String), String> {
        let source_tid = non_empty_trimmed(
            cmd.get("sourceTerminalId")
                .or_else(|| cmd.get("source_terminal_id"))
                .or_else(|| cmd.get("terminalId")),
        )
        .ok_or_else(|| format!("{action} requires sourceTerminalId"))?
        .to_string();
        let source_sid = non_empty_trimmed(
            cmd.get("sourceSessionId")
                .or_else(|| cmd.get("source_session_id")),
        )
        .map(ToString::to_string);
        let tab = self
            .terminals
            .tabs
            .iter()
            .find(|t| t.id == source_tid)
            .ok_or_else(|| "Source terminal not found".to_string())?;
        if tab.exited_code.is_some() {
            return Err("Source terminal has already exited".to_string());
        }
        if self.worldlines.is_candidate_terminal(&source_tid) {
            return Err(format!("{action} is disabled in worldline candidates"));
        }
        if tab.project_key != self.active_project_key() {
            return Err("Plan task actions require the active project".to_string());
        }
        Ok((
            source_tid,
            source_sid,
            tab.project_key.clone(),
            tab.title.clone(),
        ))
    }

    fn parse_plan_task_selector(cmd: &Value) -> Result<(Option<usize>, Option<&str>), String> {
        let task_index = match cmd.get("taskIndex").or_else(|| cmd.get("task_index")) {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_u64() {
                Some(n) => Some(n as usize),
                None => return Err("taskIndex must be a non-negative integer".to_string()),
            },
        };
        let task_text = non_empty_trimmed(cmd.get("taskText").or_else(|| cmd.get("task_text")));
        Ok((task_index, task_text))
    }

    pub(crate) fn handle_cli_plan_task_claim(&mut self, pending: PendingCliCommand) {
        let cmd = &pending.command;
        let (source_tid, source_sid, source_project, source_title) =
            match self.resolve_plan_task_caller(cmd, "plan_task_claim") {
                Ok(v) => v,
                Err(err) => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(err));
                    return;
                }
            };
        let (task_index, task_text) = match Self::parse_plan_task_selector(cmd) {
            Ok(v) => v,
            Err(err) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
                return;
            }
        };
        if self.plan_board_ui.tasks.is_empty() {
            self.refresh_plan_board();
        }
        let idx = match resolve_plan_task_index(&self.plan_board_ui.tasks, task_index, task_text) {
            Ok(i) => i,
            Err(err) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
                return;
            }
        };
        if let Err(err) = validate_claim_plan_task(&self.plan_board_ui.tasks, idx, &source_tid) {
            let _ = pending.reply_tx.send(CliControlResponse::err(err));
            return;
        }
        let task_paths = self.plan_board_ui.tasks[idx].paths.clone();
        let acquired_claim = if !task_paths.is_empty() {
            match self.acquire_project_claims_for_terminal(
                &source_project,
                &source_tid,
                &source_title,
                &task_paths,
                Some(format!("plan task #{idx}")),
            ) {
                Ok(claim) => Some(claim),
                Err(AcquireClaimError::Invalid(err)) => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(err));
                    return;
                }
                Err(AcquireClaimError::Conflict(c)) => {
                    let _ = pending.reply_tx.send(CliControlResponse {
                        ok: false,
                        exit_code: 1,
                        message: None,
                        error: Some(format!(
                            "Claim conflict on '{}' held by '{}' ({})",
                            c.path, c.held_by_title, c.held_by_terminal_id
                        )),
                        data: Some(json!({
                            "conflict": true,
                            "path": c.path,
                            "heldByTerminalId": c.held_by_terminal_id,
                            "heldByRunId": c.held_by_run_id,
                            "heldByTitle": c.held_by_title,
                        })),
                    });
                    return;
                }
            }
        } else {
            None
        };

        let task_snapshot = match claim_plan_task(
            &mut self.plan_board_ui.tasks,
            idx,
            &source_tid,
            source_sid.as_deref(),
        ) {
            Ok(t) => t.clone(),
            Err(err) => {
                if !task_paths.is_empty() {
                    let _ = self.release_project_claims_for_terminal(
                        &source_project,
                        &source_tid,
                        Some(&task_paths),
                    );
                }
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
                return;
            }
        };

        let ok_resp = CliControlResponse::ok_msg(
            format!("Claimed plan task #{}: {}", idx + 1, task_snapshot.text),
            Some(json!({
                "taskIndex": idx,
                "task": task_snapshot,
                "claim": acquired_claim,
            })),
        );
        if acquired_claim.is_some() {
            self.persist_project_claims_with_reply(&source_project, pending.reply_tx, ok_resp);
        } else {
            let _ = pending.reply_tx.send(ok_resp);
        }
    }

    pub(crate) fn handle_cli_plan_task_submit_review(&mut self, pending: PendingCliCommand) {
        let cmd = &pending.command;
        let (source_tid, source_sid, source_project, source_title) =
            match self.resolve_plan_task_caller(cmd, "plan_task_submit_review") {
                Ok(v) => v,
                Err(err) => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(err));
                    return;
                }
            };
        let (task_index, task_text) = match Self::parse_plan_task_selector(cmd) {
            Ok(v) => v,
            Err(err) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
                return;
            }
        };
        let reviewer_tid = non_empty_trimmed(
            cmd.get("reviewerTerminalId")
                .or_else(|| cmd.get("reviewer_terminal_id")),
        )
        .map(ToString::to_string);
        let reviewer_info = if let Some(ref rtid) = reviewer_tid {
            let Some(rtab) = self.terminals.tabs.iter().find(|t| t.id == *rtid) else {
                let _ = pending
                    .reply_tx
                    .send(CliControlResponse::err("Reviewer terminal not found"));
                return;
            };
            if rtab.project_key != source_project {
                let _ = pending.reply_tx.send(CliControlResponse::err(
                    "Reviewer terminal must be in the same project",
                ));
                return;
            }
            if rtab.exited_code.is_some() || !matches!(rtab.kind, TerminalTabKind::Agent { .. }) {
                let _ = pending.reply_tx.send(CliControlResponse::err(
                    "Reviewer terminal is not a live Selt agent session",
                ));
                return;
            }
            if *rtid == source_tid {
                let _ = pending.reply_tx.send(CliControlResponse::err(
                    "Reviewer cannot be the same session as the task owner",
                ));
                return;
            }
            Some((rtid.clone(), rtab.title.clone()))
        } else {
            None
        };
        let hop: u8 = match cmd.get("hop") {
            None => 1,
            Some(v) => match v.as_u64() {
                Some(n) if reviewer_info.is_none() && n <= u64::from(u8::MAX) => n as u8,
                Some(n) if (1..=u64::from(MAX_NO_PROGRESS_HOPS)).contains(&n) => n as u8,
                _ => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "hop must be an integer between 1 and {MAX_NO_PROGRESS_HOPS}"
                    )));
                    return;
                }
            },
        };
        let raw_summary = non_empty_trimmed(cmd.get("summary").or_else(|| cmd.get("message")))
            .unwrap_or("Ready for review");
        let summary = self.secret_vault.redact_str(raw_summary);

        if self.plan_board_ui.tasks.is_empty() {
            self.refresh_plan_board();
        }
        let idx = match resolve_plan_task_index(&self.plan_board_ui.tasks, task_index, task_text) {
            Ok(i) => i,
            Err(err) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
                return;
            }
        };
        let task_snapshot = match submit_plan_task_review(
            &mut self.plan_board_ui.tasks,
            idx,
            &source_tid,
            reviewer_tid.as_deref(),
        ) {
            Ok(t) => t.clone(),
            Err(err) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
                return;
            }
        };

        let released_claims = if !task_snapshot.paths.is_empty() {
            self.release_project_claims_for_terminal(
                &source_project,
                &source_tid,
                Some(&task_snapshot.paths),
            )
        } else {
            0
        };

        let mut notified_reviewer = false;
        if let Some((rtid, rtitle)) = reviewer_info
            && !self.is_collab_paused(&source_project)
            && let Some(events_dir) = self.terminals.events_dir().cloned()
        {
            let body = format!(
                "Plan task #{} ready for review: {}\n{}",
                idx + 1,
                task_snapshot.text,
                summary
            );
            let mut msg = SessionInboxMessage::new(SessionInboxKind::SessionMessage, &body);
            msg.from_terminal_id = Some(source_tid.clone());
            msg.from_session_id = source_sid;
            msg.from_title = Some(source_title.clone());
            msg.hop = hop;
            self.record_peer_exchange(PeerExchangeEvent::new(
                source_project.clone(),
                Some(source_tid.clone()),
                source_title,
                rtid.clone(),
                rtitle,
                &format!("review task #{}: {summary}", idx + 1),
            ));
            let deliver = move || {
                let _ = append_session_inbox_message(&events_dir, &rtid, &msg);
            };
            if self.bg_wake.is_some() {
                self.arm_collab_grace(&source_project);
                let _ = std::thread::Builder::new()
                    .name("selt-plan-review-notify".into())
                    .spawn(deliver);
            } else {
                deliver();
            }
            notified_reviewer = true;
        }

        let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
            format!("Submitted plan task #{} for review", idx + 1),
            Some(json!({
                "taskIndex": idx,
                "task": task_snapshot,
                "releasedClaims": released_claims,
                "notifiedReviewer": notified_reviewer,
            })),
        ));
    }

    pub(crate) fn handle_cli_plan_task_complete(&mut self, pending: PendingCliCommand) {
        let cmd = &pending.command;
        let (source_tid, source_sid, source_project, source_title) =
            match self.resolve_plan_task_caller(cmd, "plan_task_complete") {
                Ok(v) => v,
                Err(err) => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(err));
                    return;
                }
            };
        let (task_index, task_text) = match Self::parse_plan_task_selector(cmd) {
            Ok(v) => v,
            Err(err) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
                return;
            }
        };
        let outcome = match non_empty_trimmed(cmd.get("outcome")) {
            None => PlanTaskCompleteOutcome::Done,
            Some(raw) => match PlanTaskCompleteOutcome::parse(raw) {
                Some(o) => o,
                None => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "invalid outcome '{raw}' (expected done, reopen, or blocked)"
                    )));
                    return;
                }
            },
        };
        let raw_reason = non_empty_trimmed(cmd.get("reason"));
        let redacted_reason = raw_reason.map(|r| self.secret_vault.redact_str(r));
        let raw_message = non_empty_trimmed(cmd.get("message"));
        let redacted_message = raw_message.map(|m| self.secret_vault.redact_str(m));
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

        if self.plan_board_ui.tasks.is_empty() {
            self.refresh_plan_board();
        }
        let idx = match resolve_plan_task_index(&self.plan_board_ui.tasks, task_index, task_text) {
            Ok(i) => i,
            Err(err) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
                return;
            }
        };
        let task_snapshot = match complete_plan_task(
            &mut self.plan_board_ui.tasks,
            idx,
            &source_tid,
            outcome,
            redacted_reason.as_deref(),
        ) {
            Ok(t) => t.clone(),
            Err(err) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
                return;
            }
        };

        let mut notified_owner = false;
        match outcome {
            PlanTaskCompleteOutcome::Done => {
                if !task_snapshot.paths.is_empty()
                    && let Some(ref owner_tid) = task_snapshot.owner_terminal_id
                {
                    let _ = self.release_project_claims_for_terminal(
                        &source_project,
                        owner_tid,
                        Some(&task_snapshot.paths),
                    );
                }
                self.persist_plan_file();
                self.sync_plan_scheduler();
                self.sync_attention_and_notifications();
            }
            PlanTaskCompleteOutcome::Reopen => {
                if let Some(ref feedback) = redacted_message
                    && let Some(ref owner_tid) = task_snapshot.owner_terminal_id
                    && *owner_tid != source_tid
                    && !self.is_collab_paused(&source_project)
                    && let Some(owner_tab) = self.terminals.tabs.iter().find(|t| {
                        t.id == *owner_tid
                            && t.exited_code.is_none()
                            && t.project_key == source_project
                            && matches!(t.kind, TerminalTabKind::Agent { .. })
                    })
                    && let Some(events_dir) = self.terminals.events_dir().cloned()
                {
                    let owner_tid_owned = owner_tid.clone();
                    let owner_title = owner_tab.title.clone();
                    let body = format!(
                        "Plan task #{} reopened from review: {}\n{}",
                        idx + 1,
                        task_snapshot.text,
                        feedback
                    );
                    let mut msg = SessionInboxMessage::new(SessionInboxKind::SessionMessage, &body);
                    msg.from_terminal_id = Some(source_tid.clone());
                    msg.from_session_id = source_sid;
                    msg.from_title = Some(source_title.clone());
                    msg.hop = hop;
                    self.record_peer_exchange(PeerExchangeEvent::new(
                        source_project.clone(),
                        Some(source_tid),
                        source_title,
                        owner_tid_owned.clone(),
                        owner_title,
                        &format!("reopened task #{}: {feedback}", idx + 1),
                    ));
                    let deliver = move || {
                        let _ = append_session_inbox_message(&events_dir, &owner_tid_owned, &msg);
                    };
                    if self.bg_wake.is_some() {
                        self.arm_collab_grace(&source_project);
                        let _ = std::thread::Builder::new()
                            .name("selt-plan-reopen-notify".into())
                            .spawn(deliver);
                    } else {
                        deliver();
                    }
                    notified_owner = true;
                }
                self.sync_attention_and_notifications();
            }
            PlanTaskCompleteOutcome::Blocked => {
                self.sync_attention_and_notifications();
            }
        }

        let outcome_str = match outcome {
            PlanTaskCompleteOutcome::Done => "done",
            PlanTaskCompleteOutcome::Reopen => "reopen",
            PlanTaskCompleteOutcome::Blocked => "blocked",
        };
        let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
            format!("Updated plan task #{} ({outcome_str})", idx + 1),
            Some(json!({
                "taskIndex": idx,
                "outcome": outcome_str,
                "task": task_snapshot,
                "notifiedOwner": notified_owner,
            })),
        ));
    }

    pub(crate) fn notify_handoff_parent_if_armed(
        &mut self,
        child_tid: &str,
        outcome: &str,
    ) -> bool {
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
            return false;
        };
        if outcome != "closed"
            && self.terminals.tabs[child_idx].exited_code.is_none()
            && let Some(events_dir) = self.terminals.events_dir()
            && has_pending_session_inbox(events_dir, child_tid)
        {
            return false;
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
            return false;
        }

        let (child_proj_key, child_title, child_sid, child_session_file, is_external_cli) = {
            let child = &self.terminals.tabs[child_idx];
            match &child.kind {
                TerminalTabKind::Agent {
                    session_id,
                    session_file,
                } => (
                    child.project_key.clone(),
                    child.title.clone(),
                    session_id.clone(),
                    session_file.clone(),
                    false,
                ),
                TerminalTabKind::ExternalCli { session_id, .. } => (
                    child.project_key.clone(),
                    child.title.clone(),
                    session_id.clone(),
                    None,
                    true,
                ),
                TerminalTabKind::Shell { .. } => (
                    child.project_key.clone(),
                    child.title.clone(),
                    None,
                    None,
                    false,
                ),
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
            return false;
        }

        let Some(events_dir) = self.terminals.events_dir().cloned() else {
            return false;
        };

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
            self.arm_collab_grace(&child_proj_key);
            let _ = std::thread::Builder::new()
                .name("selt-handoff-notify".into())
                .spawn(deliver);
        } else {
            deliver();
        }
        true
    }

    pub(crate) fn poll_exited_handoff_children(&mut self) {
        let mut exited_for_board: Vec<(String, i32, String)> = Vec::new();
        let mut exited_armed: Vec<(String, String, Option<i32>, bool)> = Vec::new();
        for tab in &self.terminals.tabs {
            let Some(code) = tab.exited_code else {
                continue;
            };
            if !matches!(tab.kind, TerminalTabKind::Shell { .. }) {
                exited_for_board.push((tab.id.clone(), code, tab.project_key.clone()));
            }
            if tab
                .handoff_parent
                .as_ref()
                .is_some_and(|p| p.notify_on_settle)
                || tab.settle_waiters.iter().any(|w| w.notify_on_settle)
            {
                exited_armed.push((
                    tab.id.clone(),
                    tab.project_key.clone(),
                    Some(code),
                    matches!(tab.kind, TerminalTabKind::ExternalCli { .. }),
                ));
            }
        }
        let mut affected_projects = std::collections::BTreeSet::new();
        for (tid, code, proj_key) in exited_for_board {
            if let Some(entry) = self
                .plan_board_ui
                .board_sessions
                .iter_mut()
                .find(|s| s.terminal_id == tid)
            {
                if !matches!(
                    entry.status,
                    BoardSessionStatus::Done | BoardSessionStatus::Failed
                ) {
                    entry.status = if code == 0 {
                        BoardSessionStatus::Done
                    } else {
                        BoardSessionStatus::Failed
                    };
                    affected_projects.insert(proj_key);
                }
            } else if self.plan_board_ui.board_notes.iter().any(|n| {
                n.project_key == proj_key
                    && (n.author_terminal_id.is_some() || n.author_session_id.is_some())
            }) {
                affected_projects.insert(proj_key);
            }
        }
        let mut notified_projects = std::collections::BTreeSet::new();
        for (tid, proj_key, code_opt, is_external) in exited_armed {
            let outcome = if code_opt == Some(0) && is_external {
                "success".to_string()
            } else {
                format!("exited (code {})", code_opt.unwrap_or(0))
            };
            if self.notify_handoff_parent_if_armed(&tid, &outcome) {
                notified_projects.insert(proj_key);
            } else {
                affected_projects.insert(proj_key);
            }
        }
        for pk in affected_projects {
            if !notified_projects.contains(&pk) {
                self.maybe_cleanup_finished_project_collaboration(&pk);
            }
        }
    }

    pub(crate) fn poll_pending_async_subagent_wakeups(&mut self) {
        let pending = std::mem::take(&mut self.plan_board_ui.pending_async_subagent_wakeups);
        if pending.is_empty() {
            return;
        }
        let mut still_pending = Vec::new();
        for (parent_tid, res, queued_at) in pending {
            let parent_proj_key = self
                .terminals
                .tabs
                .iter()
                .find(|t| {
                    t.id == parent_tid
                        && t.exited_code.is_none()
                        && matches!(t.kind, TerminalTabKind::Agent { .. })
                })
                .map(|t| t.project_key.clone());
            let Some(parent_proj_key) = parent_proj_key else {
                continue;
            };
            let Some(events_dir) = self.terminals.events_dir().cloned() else {
                continue;
            };
            let Some(result_name) = subagent_result_file_name(&parent_tid, &res.run_id) else {
                continue;
            };
            if self.is_terminal_busy(&parent_tid) {
                // Synchronous fan-in in the active parent turn owns `result.json`.
                // Keep queued only while `result.json` has not been consumed yet;
                // never delete it out from under a running turn.
                if events_dir.join(&result_name).exists() {
                    still_pending.push((parent_tid, res, queued_at));
                }
                continue;
            }
            let deliver = move || {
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
                self.arm_collab_grace(&parent_proj_key);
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
