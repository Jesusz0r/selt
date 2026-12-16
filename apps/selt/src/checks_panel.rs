//! Contextual Checks & Verify pane (`v0.1.80:src/main/checks-panel.ts` + `check-details.ts`).
//!
//! Selection never executes or cancels a check; users trigger Verify explicitly,
//! inspect exact-generation Markdown reports lazily, and send failures straight
//! back to the active terminal. Zero blocking filesystem I/O inside `view()`.

use std::sync::mpsc;

use rune::tok::{TextStyle, radius, space, type_};
use rune::{Align, Color, El, ScrollSpec, TextEdit, col, el, row, spacer, text, text_input};
use selt_runtime::cli_server::CliControlResponse;
use selt_runtime::verify::{VerifyState, detect_test_command};

use crate::app::{ActivePane, AppState};
use crate::theme::SeltPalette;

pub(crate) struct ChecksUiState {
    pub(crate) open: bool,
    pub(crate) show_report: bool,
    pub(crate) detected_label: Option<String>,
    pub(crate) custom_command: TextEdit,
    pub(crate) sandbox_offline: bool,
    pub(crate) pending_cli_verifies: Vec<(String, bool, mpsc::Sender<CliControlResponse>)>,
}

impl Default for ChecksUiState {
    fn default() -> Self {
        Self {
            open: false,
            show_report: false,
            detected_label: None,
            custom_command: TextEdit::new(""),
            sandbox_offline: true,
            pending_cli_verifies: Vec::new(),
        }
    }
}

impl AppState {
    pub(crate) fn refresh_detected_verify_command(&mut self) {
        self.checks_ui.detected_label = self
            .active_root()
            .and_then(|root| detect_test_command(&root))
            .map(|c| c.label);
    }

    pub(crate) fn open_checks_panel(&mut self) {
        self.refresh_detected_verify_command();
        self.checks_ui.open = true;
        self.review_ui.open = false;
        self.worldlines_ui.open = false;
        self.plan_board_ui.open = false;
        self.show_preview = false;
        self.show_editor = true;
        self.terminal_fullscreen = false;
        self.active_pane = ActivePane::Editor;
    }

    pub(crate) fn close_checks_panel(&mut self) {
        self.checks_ui.open = false;
    }

    pub(crate) fn run_verify_for_active_terminal(&mut self) {
        let Some((tid, generation)) = self
            .terminals
            .active_tab()
            .map(|t| (t.id.clone(), t.generation))
        else {
            self.status_message = Some("No active terminal for Verify".to_string());
            return;
        };
        let Some(root) = self.active_root() else {
            self.status_message = Some("Open a project folder before running Verify".to_string());
            return;
        };
        let custom = self.checks_ui.custom_command.text.trim().to_string();
        let custom_opt = (!custom.is_empty()).then_some(custom.as_str());
        match self.verify.start_verify(
            &tid,
            generation,
            root,
            custom_opt,
            self.checks_ui.sandbox_offline,
        ) {
            Ok(_) => {
                self.clear_right_pane_overlays();
                self.checks_ui.open = true;
                self.checks_ui.show_report = true;
                self.show_editor = true;
                self.terminal_fullscreen = false;
                self.status_message = Some("Verify started".to_string());
            }
            Err(err) => {
                self.status_message = Some(err);
            }
        }
    }

    pub(crate) fn cancel_verify_for_active_terminal(&mut self) {
        if let Some(tid) = self.terminals.active_tab().map(|t| t.id.clone()) {
            self.verify.cancel_verify(&tid);
            self.status_message = Some("Cancelling Verify…".to_string());
        }
    }

    pub(crate) fn send_verify_report_to_terminal(&mut self) {
        let Some((tid, generation)) = self
            .terminals
            .active_tab()
            .map(|t| (t.id.clone(), t.generation))
        else {
            return;
        };
        let Some(report) = self.verify.report_for(&tid, generation) else {
            self.status_message = Some("No check report available for this terminal".to_string());
            return;
        };
        self.terminals.send_paste(&report);
        self.last_preview_draft = Some(report);
        self.active_pane = ActivePane::Terminal;
        self.status_message = Some("Sent verify report to terminal".to_string());
    }
}

fn state_color(state: VerifyState, p: SeltPalette) -> Color {
    match state {
        VerifyState::Pass => p.green,
        VerifyState::Fail | VerifyState::Timeout => p.red,
        VerifyState::Running => p.accent,
        VerifyState::Stale => p.yellow,
        VerifyState::Untested | VerifyState::Cancelled => p.text_dim,
    }
}

fn pill_btn(
    key: &'static str,
    label: &'static str,
    tint: Color,
    fill: Color,
    on_press: impl Fn(&mut AppState) + 'static,
) -> El {
    el().key(key)
        .role("button")
        .label(label)
        .focusable(true)
        .h(24.0)
        .px(space::S2)
        .center()
        .radius(radius::SM)
        .fill(fill)
        .border(1.0, tint)
        .on_press(on_press)
        .child(text(label).font(type_::LABEL).color(tint).a11y_hidden())
}

pub(crate) fn checks_pane(state: &AppState, p: SeltPalette) -> El {
    let mono = TextStyle::new(11.5, 400.0).mono();
    let active_tab = state.terminals.active_tab();
    let (tid_label, verify_info, report_text) = match active_tab {
        Some(tab) => {
            let info = state.verify.info_for(&tab.id);
            let report = if state.checks_ui.show_report {
                state.verify.report_for(&tab.id, tab.generation)
            } else {
                None
            };
            (Some(tab.id.clone()), info, report)
        }
        None => (None, Default::default(), None),
    };

    let status_col = state_color(verify_info.state, p);
    let is_running = verify_info.state == VerifyState::Running;
    let detected = state
        .checks_ui
        .detected_label
        .as_deref()
        .unwrap_or("No test command detected");
    let root_label = state
        .active_root()
        .map(|r| r.to_string_lossy().into_owned())
        .unwrap_or_else(|| "No workspace open".to_string());

    let mut header = row()
        .key("checks-header")
        .w_full()
        .h(38.0)
        .px(space::S2)
        .center_y()
        .gap(6.0)
        .fill(p.bg_panel)
        .child(pill_btn(
            "checks-back",
            "Back",
            p.text_dim,
            p.bg_raised,
            |s| {
                s.close_checks_panel();
            },
        ))
        .child(
            text("Checks")
                .font(TextStyle::new(12.5, 600.0))
                .color(p.text),
        )
        .child(
            el().key("checks-status-badge")
                .h(20.0)
                .px(space::S2)
                .center()
                .radius(radius::SM)
                .fill(p.bg_raised)
                .border(1.0, status_col)
                .child(
                    text(verify_info.state.label())
                        .font(type_::LABEL)
                        .color(status_col),
                ),
        )
        .child(spacer());

    if is_running {
        header = header.child(pill_btn(
            "checks-cancel-btn",
            "Cancel",
            p.red,
            p.bg_raised,
            |s| s.cancel_verify_for_active_terminal(),
        ));
    } else {
        header = header.child(pill_btn(
            "checks-run-btn",
            "Run Verify",
            p.accent,
            p.bg_raised,
            |s| s.run_verify_for_active_terminal(),
        ));
    }
    header = header
        .child(pill_btn(
            "checks-details-btn",
            if state.checks_ui.show_report {
                "Hide Details"
            } else {
                "Details"
            },
            p.text_dim,
            p.bg_raised,
            |s| s.checks_ui.show_report = !s.checks_ui.show_report,
        ))
        .child(pill_btn(
            "checks-send-btn",
            "Send to Terminal",
            p.text,
            p.bg_raised,
            |s| s.send_verify_report_to_terminal(),
        ));

    let context_summary = match tid_label {
        Some(tid) => {
            let cmd = verify_info.command.as_deref().unwrap_or(detected);
            let mut s = format!(
                "{tid} · {root_label}\n{} · {cmd}",
                verify_info.state.label()
            );
            if let Some(reason) = &verify_info.stale_reason {
                s.push_str(&format!("\n{reason}"));
            }
            s
        }
        None => "Select a terminal to run or inspect workspace checks.".to_string(),
    };

    let cmd_row = row()
        .w_full()
        .center_y()
        .gap(8.0)
        .child(
            text_input(&state.checks_ui.custom_command, mono)
                .key("checks-cmd-input")
                .label("Custom verify command")
                .single_line()
                .align_y(Align::Center)
                .grow(1.0)
                .min_w(0.0)
                .h(28.0)
                .px(8.0)
                .radius(radius::SM)
                .fill(p.bg_panel)
                .border(1.0, p.border)
                .color(p.text)
                .placeholder(format!("Auto: {detected}"), p.text_dim)
                .on_edit(|s: &mut AppState| &mut s.checks_ui.custom_command)
                .on_submit(|s: &mut AppState, _| s.run_verify_for_active_terminal()),
        )
        .child(pill_btn(
            "checks-sandbox-toggle",
            if state.checks_ui.sandbox_offline {
                "Offline Sandbox: On"
            } else {
                "Offline Sandbox: Off"
            },
            if state.checks_ui.sandbox_offline {
                p.green
            } else {
                p.yellow
            },
            p.bg_raised,
            |s| s.checks_ui.sandbox_offline = !s.checks_ui.sandbox_offline,
        ));

    let mut body = col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .padding(space::S3)
        .gap(10.0)
        .scroll(ScrollSpec::default())
        .child(
            col()
                .key("checks-context")
                .w_full()
                .padding(space::S2)
                .gap(4.0)
                .radius(radius::MD)
                .fill(p.bg_panel)
                .border(1.0, p.border)
                .child(text(context_summary).font(mono).color(p.text)),
        )
        .child(cmd_row);

    if state.checks_ui.show_report {
        let mut report_box = col()
            .key("checks-report")
            .w_full()
            .padding(space::S2)
            .gap(2.0)
            .radius(radius::MD)
            .fill(p.bg_panel)
            .border(1.0, p.border);
        let content = report_text.unwrap_or_else(|| {
            "No check details recorded for this terminal generation yet. Click Run Verify."
                .to_string()
        });
        for line in content.lines().take(400) {
            report_box = report_box.child(text(line.to_string()).font(mono).color(p.text));
        }
        body = body.child(report_box);
    }

    col()
        .key("checks-pane")
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .radius(radius::LG)
        .fill(p.bg)
        .border(1.0, p.border)
        .child(header)
        .child(el().w_full().h(1.0).fill(p.border))
        .child(body)
}
