//! Remote Companion Settings tab & live pairing bridge
//! (`v0.1.80:electron/companion-server.ts` + Settings pairing UI).

use std::time::{SystemTime, UNIX_EPOCH};

use rune::tok::{TextStyle, radius, type_};
use rune::{El, col, row, spacer, text};
use selt_runtime::companion::{
    CompanionApprovalItem, CompanionAttentionPayload, CompanionBindMode, CompanionCommand,
    CompanionProjectBrief, CompanionServer, CompanionStatus, CompanionTerminalBrief,
};
use selt_terminal::state::TerminalTabKind;

use crate::app::AppState;
use crate::notifications::{collect_attention_entries, project_work_counts};
use crate::settings::{choice_pill, group_label, section_heading};
use crate::theme::SeltPalette;

#[derive(Default)]
pub(crate) struct CompanionUiState {
    pub(crate) server: Option<CompanionServer>,
    pub(crate) bind_mode: CompanionBindMode,
    pub(crate) status: CompanionStatus,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl AppState {
    pub(crate) fn refresh_companion_status(&mut self) {
        if let Some(srv) = &self.mcp_ui.companion.server {
            self.mcp_ui.companion.status = srv.status();
        } else {
            self.mcp_ui.companion.status = CompanionStatus {
                running: false,
                bind_mode: self.mcp_ui.companion.bind_mode,
                url: None,
                active_sessions: 0,
                pairing: None,
            };
        }
    }

    pub(crate) fn toggle_companion_server(&mut self) {
        if let Some(srv) = self.mcp_ui.companion.server.take() {
            srv.stop();
            self.refresh_companion_status();
            self.status_message = Some("Remote Companion stopped".into());
            return;
        }
        let mode = self.mcp_ui.companion.bind_mode;
        match CompanionServer::start(mode, 0) {
            Ok(srv) => {
                let url = srv.url();
                self.mcp_ui.companion.server = Some(srv);
                self.push_companion_attention();
                self.refresh_companion_status();
                self.status_message = Some(format!("Remote Companion listening on {url}"));
            }
            Err(err) => self.status_message = Some(err),
        }
    }

    pub(crate) fn set_companion_bind_mode(&mut self, mode: CompanionBindMode) {
        if self.mcp_ui.companion.bind_mode == mode {
            return;
        }
        self.mcp_ui.companion.bind_mode = mode;
        if self.mcp_ui.companion.server.is_some() {
            // Restart cleanly on the new bind mode.
            self.toggle_companion_server();
            self.toggle_companion_server();
        } else {
            self.refresh_companion_status();
        }
    }

    pub(crate) fn generate_companion_pairing(&mut self) {
        if self.mcp_ui.companion.server.is_none() {
            self.toggle_companion_server();
        }
        if let Some(srv) = &self.mcp_ui.companion.server {
            let info = srv.generate_pairing_code();
            self.refresh_companion_status();
            self.status_message = Some(format!("Pairing code generated: {}", info.code));
        }
    }

    pub(crate) fn revoke_companion_sessions(&mut self) {
        if let Some(srv) = &self.mcp_ui.companion.server {
            let count = srv.revoke_all_sessions();
            self.refresh_companion_status();
            self.status_message = Some(format!("Revoked {count} paired companion session(s)"));
        }
    }

    pub(crate) fn push_companion_attention(&self) {
        let Some(srv) = &self.mcp_ui.companion.server else {
            return;
        };
        let attention_items = collect_attention_entries(self);
        let projects = self
            .workspace
            .projects()
            .iter()
            .map(|proj| {
                let (working, attention_count) =
                    project_work_counts(self, &proj.storage_key, &attention_items);
                CompanionProjectBrief {
                    project_id: proj.storage_key.clone(),
                    name: proj.name.clone(),
                    working,
                    attention_count,
                }
            })
            .collect();
        let active_name = self
            .workspace
            .active_project()
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "General".into());
        let terminals = self
            .terminals
            .tabs
            .iter()
            .map(|t| {
                let kind = match &t.kind {
                    TerminalTabKind::Agent { .. } => "agent",
                    TerminalTabKind::ExternalCli { .. } => "external-cli",
                    TerminalTabKind::Shell { .. } => "shell",
                };
                let (state_str, reason) = self
                    .terminals
                    .activity
                    .activity_for(&t.id)
                    .map(|a| {
                        (
                            format!("{:?}", a.status).to_ascii_lowercase(),
                            a.blocked_reason.clone(),
                        )
                    })
                    .unwrap_or_else(|| ("idle".into(), None));
                CompanionTerminalBrief {
                    terminal_id: t.id.clone(),
                    project_name: active_name.clone(),
                    kind: kind.into(),
                    state: state_str,
                    reason,
                }
            })
            .collect();
        let approvals = self
            .plan_board_ui
            .pending_approvals
            .iter()
            .map(|req| CompanionApprovalItem {
                request_id: req.request_id.clone(),
                run_id: req.run_id.clone(),
                command: req.command.clone(),
            })
            .collect();
        srv.update_attention(CompanionAttentionPayload {
            generated_at_ms: now_ms(),
            projects,
            terminals,
            approvals,
        });
    }

    pub(crate) fn poll_companion_server(&mut self) -> bool {
        if self.mcp_ui.companion.server.is_none() {
            return false;
        }
        self.push_companion_attention();
        let cmds = self
            .mcp_ui
            .companion
            .server
            .as_ref()
            .map(CompanionServer::drain_commands)
            .unwrap_or_default();
        let mut changed = false;
        for cmd in cmds {
            match cmd {
                CompanionCommand::SendPrompt { terminal_id, text } => {
                    if let Some(pos) = self.terminals.tabs.iter().position(|t| t.id == terminal_id)
                    {
                        self.terminals.active = Some(pos);
                    }
                    self.terminals.send_paste(&text);
                    self.last_preview_draft = Some(text);
                    self.status_message = Some(format!("Received remote prompt for {terminal_id}"));
                    changed = true;
                }
                CompanionCommand::ResolveApproval {
                    request_id,
                    approved,
                } => {
                    if let Some(idx) = self
                        .plan_board_ui
                        .pending_approvals
                        .iter()
                        .position(|r| r.request_id == request_id)
                    {
                        self.decide_subagent_approval(idx, approved);
                        changed = true;
                    }
                }
            }
        }
        let prev = self.mcp_ui.companion.status.clone();
        self.refresh_companion_status();
        if prev != self.mcp_ui.companion.status {
            changed = true;
        }
        changed
    }
}

pub(crate) fn companion_tab(state: &AppState, p: SeltPalette) -> El {
    let mono = TextStyle::new(12.0, 500.0).mono();
    let st = &state.mcp_ui.companion.status;
    let running = st.running;
    let url_copy = st.url.clone();

    let mut content = col()
        .key("settings-remote-tab")
        .w_full()
        .gap(14.0)
        .child(section_heading(
            "Remote Companion",
            "Opt-in loopback or Tailscale HTTP + SSE dashboard with single-use pairing codes.",
            p,
        ))
        .child(
            row()
                .w_full()
                .padding(12.0)
                .center_y()
                .justify_between()
                .radius(radius::MD)
                .fill(p.bg_raised)
                .border(1.0, p.border)
                .child(
                    col()
                        .gap(3.0)
                        .child(
                            text(if running {
                                "Companion Server Running"
                            } else {
                                "Companion Server Stopped"
                            })
                            .font(TextStyle::new(12.5, 600.0))
                            .color(if running {
                                p.green
                            } else {
                                p.text
                            }),
                        )
                        .child(
                            text(
                                st.url
                                    .as_deref()
                                    .unwrap_or("Disabled by default (zero listening sockets)"),
                            )
                            .font(mono)
                            .color(p.text_dim),
                        ),
                )
                .child(choice_pill(
                    "companion-toggle-btn".into(),
                    if running { "Stop" } else { "Start" },
                    TextStyle::new(11.5, 600.0),
                    running,
                    p,
                    |s, _| s.toggle_companion_server(),
                )),
        )
        .child(group_label("BIND MODE", p))
        .child(
            row()
                .w_full()
                .gap(8.0)
                .child(choice_pill(
                    "companion-bind-loopback".into(),
                    "Loopback (127.0.0.1)",
                    TextStyle::new(11.5, 500.0),
                    state.mcp_ui.companion.bind_mode == CompanionBindMode::Loopback,
                    p,
                    |s, _| s.set_companion_bind_mode(CompanionBindMode::Loopback),
                ))
                .child(choice_pill(
                    "companion-bind-tailscale".into(),
                    "Tailscale (100.64/10)",
                    TextStyle::new(11.5, 500.0),
                    state.mcp_ui.companion.bind_mode == CompanionBindMode::Tailscale,
                    p,
                    |s, _| s.set_companion_bind_mode(CompanionBindMode::Tailscale),
                )),
        )
        .child(group_label("PAIRING & SESSIONS", p));

    let mut actions = row().w_full().center_y().gap(8.0).child(choice_pill(
        "companion-pair-btn".into(),
        "Generate Pairing Code",
        TextStyle::new(11.5, 600.0),
        false,
        p,
        |s, _| s.generate_companion_pairing(),
    ));
    if let Some(u) = url_copy {
        actions = actions.child(choice_pill(
            "companion-copy-url".into(),
            "Copy URL",
            TextStyle::new(11.5, 500.0),
            false,
            p,
            move |s, tx| {
                tx.copy(u.clone());
                s.status_message = Some("Copied Remote Companion URL".into());
            },
        ));
    }
    actions = actions
        .child(spacer())
        .child(
            text(format!("{} active session(s)", st.active_sessions))
                .font(type_::LABEL)
                .color(p.text_dim),
        )
        .child(choice_pill(
            "companion-revoke-btn".into(),
            "Revoke All",
            TextStyle::new(11.5, 500.0),
            false,
            p,
            |s, _| s.revoke_companion_sessions(),
        ));
    content = content.child(actions);

    if let Some(pair) = &st.pairing {
        content = content.child(
            row()
                .key("companion-pairing-code")
                .w_full()
                .padding(12.0)
                .center_y()
                .justify_between()
                .radius(radius::MD)
                .fill(p.bg)
                .border(1.0, p.accent)
                .child(
                    text(format!("Single-use code: {}", pair.code))
                        .font(TextStyle::new(14.0, 700.0).mono())
                        .color(p.accent),
                )
                .child(
                    text("Expires in 2 min · 5 attempts max")
                        .font(type_::LABEL)
                        .color(p.text_dim),
                ),
        );
    }

    content
}
