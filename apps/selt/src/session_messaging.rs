//! Cross-session live messaging, handoff-completion notifications, and async
//! late-subagent wakeup delivery into `<events_dir>/inbox-<terminal_id>/`.

use std::time::Duration;

use selt_runtime::activity::ActivityStatus;
use selt_runtime::cli_server::{CliControlResponse, PendingCliCommand};
use selt_shared::session_inbox::{
    MAX_SESSION_INBOX_BODY_CHARS, MAX_SESSION_MSG_HOPS, SessionInboxKind, SessionInboxMessage,
    append_session_inbox_message,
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

const HANDOFF_SUMMARY_MAX_CHARS: usize = 4_000;
const ASYNC_SUBAGENT_BUSY_GRACE: Duration = Duration::from_secs(2);

fn non_empty_trimmed<'a>(val: Option<&'a Value>) -> Option<&'a str> {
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
                Some(n) if (1..=u64::from(MAX_SESSION_MSG_HOPS)).contains(&n) => n as u8,
                _ => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "hop must be an integer between 1 and {MAX_SESSION_MSG_HOPS}"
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
                .map(ToString::to_string);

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

        let arm_parent = if notify_on_done
            && source_can_receive_done
            && let Some(ref stid) = source_tid
        {
            let already_armed = self.terminals.tabs[target_idx]
                .handoff_parent
                .as_ref()
                .is_some_and(|p| p.notify_on_settle && p.terminal_id != *stid);
            if !already_armed {
                self.terminals.tabs[target_idx].handoff_parent = Some(TerminalHandoffParent {
                    terminal_id: stid.clone(),
                    session_id: source_sid.clone(),
                    notify_on_settle: true,
                });
                true
            } else {
                false
            }
        } else {
            false
        };

        let mut msg = SessionInboxMessage::new(SessionInboxKind::SessionMessage, message);
        msg.from_session_id = source_sid;
        msg.from_terminal_id = source_tid;
        msg.from_title = source_title;
        msg.hop = hop;

        let ok_msg_text = format!("Sent message to {target_title} ({target_tid})");
        if self.bg_wake.is_some() {
            let reply_tx = pending.reply_tx;
            let _ = std::thread::Builder::new()
                .name("selt-session-send".into())
                .spawn(move || {
                    let resp = match append_session_inbox_message(&events_dir, &target_tid, &msg) {
                        Ok(msg_id) => CliControlResponse::ok_msg(
                            ok_msg_text,
                            Some(json!({
                                "targetTerminalId": target_tid,
                                "targetSessionId": target_sid,
                                "messageId": msg_id,
                                "hop": hop,
                                "notifyOnDone": arm_parent,
                            })),
                        ),
                        Err(err) => CliControlResponse::err(err),
                    };
                    let _ = reply_tx.send(resp);
                });
        } else {
            let resp = match append_session_inbox_message(&events_dir, &target_tid, &msg) {
                Ok(msg_id) => CliControlResponse::ok_msg(
                    ok_msg_text,
                    Some(json!({
                        "targetTerminalId": target_tid,
                        "targetSessionId": target_sid,
                        "messageId": msg_id,
                        "hop": hop,
                        "notifyOnDone": arm_parent,
                    })),
                ),
                Err(err) => {
                    if arm_parent {
                        self.terminals.tabs[target_idx].handoff_parent = None;
                    }
                    CliControlResponse::err(err)
                }
            };
            let _ = pending.reply_tx.send(resp);
        }
    }

    pub(crate) fn handle_cli_session_list_live(&mut self, pending: PendingCliCommand) {
        let cmd = &pending.command;
        let source_tid = non_empty_trimmed(cmd.get("terminalId"));
        let explicit_project =
            non_empty_trimmed(cmd.get("projectKey").or_else(|| cmd.get("project_key")))
                .map(ToString::to_string);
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

    pub(crate) fn notify_handoff_parent_if_armed(&mut self, child_tid: &str, outcome: &str) {
        let Some(child_idx) = self.terminals.tabs.iter().position(|t| t.id == child_tid) else {
            return;
        };
        let parent_tid = {
            let child = &mut self.terminals.tabs[child_idx];
            let Some(ref mut hp) = child.handoff_parent else {
                return;
            };
            if !hp.notify_on_settle {
                return;
            }
            hp.notify_on_settle = false;
            hp.terminal_id.clone()
        };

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

        let parent_alive = self.terminals.tabs.iter().any(|t| {
            t.id == parent_tid
                && t.exited_code.is_none()
                && matches!(t.kind, TerminalTabKind::Agent { .. })
        });
        if !parent_alive {
            return;
        }

        let remaining_siblings = self
            .terminals
            .remaining_handoff_siblings(&parent_tid, child_tid);
        let Some(events_dir) = self.terminals.events_dir().cloned() else {
            return;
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
            let mut msg = SessionInboxMessage::new(SessionInboxKind::HandoffCompleted, body);
            msg.from_session_id = child_sid;
            msg.from_terminal_id = Some(child_tid_owned);
            msg.from_title = Some(child_title_for_msg);
            msg.outcome = Some(outcome_owned);
            msg.remaining_siblings = Some(remaining_siblings);
            let _ = append_session_inbox_message(&events_dir, &parent_tid, &msg);
        };

        if self.bg_wake.is_some() {
            let _ = std::thread::Builder::new()
                .name("selt-handoff-notify".into())
                .spawn(deliver);
        } else {
            deliver();
        }
        self.push_info_toast(format!(
            "Handoff '{child_title}' finished → notified parent"
        ));
    }

    pub(crate) fn poll_exited_handoff_children(&mut self) {
        let exited: Vec<(String, Option<i32>, bool)> = self
            .terminals
            .tabs
            .iter()
            .filter(|tab| {
                tab.exited_code.is_some()
                    && tab
                        .handoff_parent
                        .as_ref()
                        .is_some_and(|p| p.notify_on_settle)
            })
            .map(|tab| {
                (
                    tab.id.clone(),
                    tab.exited_code,
                    matches!(tab.kind, TerminalTabKind::ExternalCli { .. }),
                )
            })
            .collect();
        for (tid, code_opt, is_external) in exited {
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
