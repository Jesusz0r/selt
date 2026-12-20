//! Remote Companion Settings tab & live pairing bridge
//! (`v0.1.80:electron/companion-server.ts` + Settings pairing UI).

use std::time::{SystemTime, UNIX_EPOCH};

use rune::tok::{TextStyle, radius, type_};
use rune::{Align, El, TextEdit, col, row, spacer, text, text_input};
use selt_runtime::companion::{
    CompanionApprovalItem, CompanionAttentionPayload, CompanionBindMode, CompanionCommand,
    CompanionProjectBrief, CompanionServer, CompanionStatus, CompanionTerminalBrief,
};
use selt_shared::preferences::CompanionBindMode as PrefCompanionBindMode;
use selt_terminal::state::TerminalTabKind;

use crate::app::AppState;
use crate::notifications::{collect_attention_entries, project_work_counts};
use crate::settings::{choice_pill, group_label, section_heading};
use crate::theme::SeltPalette;
use crate::unsaved::GENERAL_WORKSPACE_KEY;

pub(crate) struct CompanionUiState {
    pub(crate) server: Option<CompanionServer>,
    pub(crate) bind_mode: CompanionBindMode,
    pub(crate) port_input: TextEdit,
    pub(crate) status: CompanionStatus,
    pub(crate) last_attention_fingerprint: Option<String>,
}

impl Default for CompanionUiState {
    fn default() -> Self {
        Self {
            server: None,
            bind_mode: CompanionBindMode::Loopback,
            port_input: TextEdit::new(""),
            status: CompanionStatus::default(),
            last_attention_fingerprint: None,
        }
    }
}

fn pref_to_runtime_bind(mode: PrefCompanionBindMode) -> CompanionBindMode {
    match mode {
        PrefCompanionBindMode::Loopback => CompanionBindMode::Loopback,
        PrefCompanionBindMode::Tailscale => CompanionBindMode::Tailscale,
    }
}

fn runtime_to_pref_bind(mode: CompanionBindMode) -> PrefCompanionBindMode {
    match mode {
        CompanionBindMode::Loopback => PrefCompanionBindMode::Loopback,
        CompanionBindMode::Tailscale => PrefCompanionBindMode::Tailscale,
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl AppState {
    pub(crate) fn refresh_companion_status(&mut self) {
        if self.mcp_ui.companion.server.is_none() {
            self.mcp_ui.companion.bind_mode = pref_to_runtime_bind(self.prefs.companion_bind_mode);
            let want_port = self.prefs.companion_port.to_string();
            if self.mcp_ui.companion.port_input.text.is_empty() {
                self.mcp_ui.companion.port_input = TextEdit::new(&want_port);
            }
        }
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
            self.mcp_ui.companion.last_attention_fingerprint = None;
            self.prefs.companion_enabled = false;
            self.persist_preferences_if_healthy();
            self.refresh_companion_status();
            self.push_info_toast("Remote Companion stopped");
            return;
        }
        let mode = self.mcp_ui.companion.bind_mode;
        let raw_port = self.mcp_ui.companion.port_input.text.trim();
        let port = if raw_port.is_empty() {
            self.prefs.companion_port
        } else {
            match raw_port.parse::<u16>() {
                Ok(p) if p == 0 || p >= 1024 => p,
                _ => {
                    self.push_toast(
                        crate::notifications::ToastTone::Warning,
                        "Invalid port: enter 0 (auto) or 1024–65535",
                    );
                    return;
                }
            }
        };
        self.prefs.companion_port = port;
        match CompanionServer::start(mode, port) {
            Ok(srv) => {
                let url = srv.url();
                self.mcp_ui.companion.server = Some(srv);
                self.mcp_ui.companion.last_attention_fingerprint = None;
                self.prefs.companion_enabled = true;
                self.prefs.companion_bind_mode = runtime_to_pref_bind(mode);
                self.persist_preferences_if_healthy();
                self.push_companion_attention();
                self.refresh_companion_status();
                self.push_success_toast(format!("Remote Companion listening on {url}"));
            }
            Err(err) => self.push_toast(crate::notifications::ToastTone::Error, err),
        }
    }

    pub(crate) fn set_companion_bind_mode(&mut self, mode: CompanionBindMode) {
        if self.mcp_ui.companion.bind_mode == mode {
            return;
        }
        self.mcp_ui.companion.bind_mode = mode;
        self.prefs.companion_bind_mode = runtime_to_pref_bind(mode);
        self.persist_preferences_if_healthy();
        if self.mcp_ui.companion.server.is_some() {
            // Restart cleanly on the new bind mode.
            self.toggle_companion_server();
            self.toggle_companion_server();
        } else {
            self.refresh_companion_status();
        }
    }

    pub(crate) fn apply_companion_port(&mut self) {
        let raw = self.mcp_ui.companion.port_input.text.trim();
        let port = match raw.parse::<u16>() {
            Ok(p) if p == 0 || p >= 1024 => p,
            _ => {
                self.push_toast(
                    crate::notifications::ToastTone::Warning,
                    "Invalid port: enter 0 (auto) or 1024–65535",
                );
                return;
            }
        };
        self.prefs.companion_port = port;
        self.mcp_ui.companion.port_input.text = port.to_string();
        self.persist_preferences_if_healthy();
        if self.mcp_ui.companion.server.is_some() {
            self.toggle_companion_server();
            self.toggle_companion_server();
        }
    }

    pub(crate) fn generate_companion_pairing(&mut self) {
        if self.mcp_ui.companion.server.is_none() {
            self.toggle_companion_server();
        }
        if let Some(srv) = &self.mcp_ui.companion.server {
            let info = srv.generate_pairing_code();
            self.refresh_companion_status();
            self.push_info_toast(format!("Pairing code generated: {}", info.code));
        }
    }

    pub(crate) fn revoke_companion_sessions(&mut self) {
        if let Some(srv) = &self.mcp_ui.companion.server {
            let count = srv.revoke_all_sessions();
            self.refresh_companion_status();
            self.push_info_toast(format!("Revoked {count} paired companion session(s)"));
        }
    }

    pub(crate) fn push_companion_attention(&mut self) {
        if self.mcp_ui.companion.server.is_none() {
            return;
        }
        let attention_items = collect_attention_entries(self);
        let projects: Vec<CompanionProjectBrief> = self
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
        let terminals: Vec<CompanionTerminalBrief> = self
            .terminals
            .tabs
            .iter()
            .map(|t| {
                let kind = match &t.kind {
                    TerminalTabKind::Agent { .. } => "agent",
                    TerminalTabKind::ExternalCli { .. } => "external-cli",
                    TerminalTabKind::Shell { .. } => "shell",
                };
                let project_name = if t.project_key == GENERAL_WORKSPACE_KEY {
                    "General".to_string()
                } else {
                    self.workspace
                        .projects()
                        .iter()
                        .find(|p| p.storage_key == t.project_key)
                        .map(|p| p.name.clone())
                        .unwrap_or_else(|| "General".to_string())
                };
                let (state_str, reason) = self
                    .terminals
                    .activity
                    .activity_for(&t.id)
                    .map(|a| {
                        (
                            format!("{:?}", a.status).to_ascii_lowercase(),
                            a.blocked_reason.clone().or_else(|| a.last_failure.clone()),
                        )
                    })
                    .unwrap_or_else(|| ("idle".into(), None));
                CompanionTerminalBrief {
                    terminal_id: t.id.clone(),
                    project_name,
                    kind: kind.into(),
                    state: state_str,
                    reason,
                }
            })
            .collect();
        let approvals: Vec<CompanionApprovalItem> = self
            .plan_board_ui
            .pending_approvals
            .iter()
            .map(|req| CompanionApprovalItem {
                request_id: req.request_id.clone(),
                run_id: req.run_id.clone(),
                command: req.command.clone(),
            })
            .collect();
        let fingerprint = serde_json::to_string(&(&projects, &terminals, &approvals)).ok();
        if fingerprint.is_some() && fingerprint == self.mcp_ui.companion.last_attention_fingerprint
        {
            return;
        }
        self.mcp_ui.companion.last_attention_fingerprint = fingerprint;
        if let Some(srv) = &self.mcp_ui.companion.server {
            srv.update_attention(CompanionAttentionPayload {
                generated_at_ms: now_ms(),
                projects,
                terminals,
                approvals,
            });
        }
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
            changed |= self.apply_companion_command(cmd);
        }
        let prev = self.mcp_ui.companion.status.clone();
        self.refresh_companion_status();
        if prev != self.mcp_ui.companion.status {
            changed = true;
        }
        changed
    }

    pub(crate) fn apply_companion_command(&mut self, cmd: CompanionCommand) -> bool {
        match cmd {
            CompanionCommand::SendPrompt { terminal_id, text } => {
                let Some(pos) = self.terminals.tabs.iter().position(|t| t.id == terminal_id) else {
                    return false;
                };
                if matches!(self.terminals.tabs[pos].kind, TerminalTabKind::Shell { .. }) {
                    self.push_toast(
                        crate::notifications::ToastTone::Warning,
                        format!(
                            "Rejected remote prompt targeting shell terminal {terminal_id} (agent tabs only)"
                        ),
                    );
                    return true;
                }
                self.terminals.active = Some(pos);
                self.terminals.send_paste(&text);
                if let Some(pty) = self.terminals.active_tab_mut().and_then(|t| t.pty.as_mut()) {
                    let _ = pty.write_bytes(b"\r");
                }
                self.last_preview_draft = Some(text);
                self.push_info_toast(format!("Received remote prompt for {terminal_id}"));
                true
            }
            CompanionCommand::ResolveApproval {
                request_id,
                approved,
            } => self.decide_subagent_approval_by_id(&request_id, approved),
        }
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
                .key("companion-status-card")
                .w_full()
                .padding(14.0)
                .center_y()
                .justify_between()
                .radius(radius::MD)
                .continuous_corners()
                .clip_rounded(radius::MD)
                .fill(p.bg_panel)
                .border(1.0, p.border.alpha(0.55))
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
        .child(group_label("PORT (0 = AUTO)", p))
        .child(
            row()
                .w_full()
                .center_y()
                .gap(8.0)
                .child(
                    text_input(
                        &state.mcp_ui.companion.port_input,
                        TextStyle::new(12.0, 400.0).mono(),
                    )
                    .key("companion-port-input")
                    .label("Companion port")
                    .single_line()
                    .align_y(Align::Center)
                    .w(120.0)
                    .h(28.0)
                    .px(10.0)
                    .radius(radius::SM)
                    .fill(p.bg_panel)
                    .border(1.0, p.border.alpha(0.55))
                    .color(p.text)
                    .placeholder("0", p.text_dim)
                    .on_edit(|s: &mut AppState| &mut s.mcp_ui.companion.port_input)
                    .on_submit(|s: &mut AppState, _| s.apply_companion_port()),
                )
                .child(choice_pill(
                    "companion-port-apply".into(),
                    "Apply",
                    TextStyle::new(11.5, 500.0),
                    false,
                    p,
                    |s, _| s.apply_companion_port(),
                )),
        )
        .child(group_label("PAIRING & SESSIONS", p));

    let mut actions = row()
        .key("companion-actions")
        .w_full()
        .center_y()
        .gap(8.0)
        .child(choice_pill(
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
                s.push_info_toast("Copied Remote Companion URL");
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
        .child(if running && st.active_sessions > 0 {
            choice_pill(
                "companion-revoke-btn".into(),
                "Revoke All",
                TextStyle::new(11.5, 500.0),
                false,
                p,
                |s, _| s.revoke_companion_sessions(),
            )
        } else {
            rune::el()
                .key("companion-revoke-btn")
                .role("button")
                .label("Revoke All")
                .h(26.0)
                .px(11.0)
                .shrink_by(0.0)
                .center()
                .radius(radius::SM)
                .fill(p.bg_raised.alpha(0.5))
                .child(
                    text("Revoke All")
                        .font(TextStyle::new(11.5, 500.0))
                        .color(p.text_dim.alpha(0.55))
                        .a11y_hidden(),
                )
        });
    content = content.child(actions);

    if let Some(pair) = &st.pairing {
        content = content.child(
            row()
                .key("companion-pairing-code")
                .w_full()
                .padding(14.0)
                .center_y()
                .justify_between()
                .radius(radius::MD)
                .continuous_corners()
                .clip_rounded(radius::MD)
                .fill(p.accent.alpha(0.06))
                .border(1.0, p.accent.alpha(0.35))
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
