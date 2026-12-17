//! Contextual Checks & Verify pane (`v0.1.80:src/main/checks-panel.ts` + `check-details.ts`).
//!
//! Selection never executes or cancels a check; users trigger Verify explicitly,
//! inspect exact-generation Markdown reports lazily, and send failures straight
//! back to the active terminal. Zero blocking filesystem I/O inside `view()`.

use std::sync::mpsc;

use rune::tok::{TextStyle, radius, space};
use rune::{
    Align, Color, Cursor, El, ScrollSpec, TextEdit, col, el, row, spacer, text, text_input,
};
use selt_runtime::cli_server::CliControlResponse;
use selt_runtime::verify::{VerifyState, detect_test_command};

use crate::app::{ActivePane, AppState};
use crate::review_panel::{ButtonStyle, action_pill, panel_close_btn};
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
        self.clear_right_pane_overlays();
        self.show_editor = false;
        self.checks_ui.open = true;
        self.terminal_fullscreen = false;
        self.active_pane = ActivePane::Editor;
    }

    pub(crate) fn close_checks_panel(&mut self) {
        self.close_right_pane_completely();
    }

    pub(crate) fn run_verify_for_active_terminal(&mut self) {
        self.refresh_detected_verify_command();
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
                self.show_editor = false;
                self.checks_ui.open = true;
                self.checks_ui.show_report = true;
                self.terminal_fullscreen = false;
                self.active_pane = ActivePane::Editor;
                self.status_message = Some("Verify started".to_string());
            }
            Err(err) => {
                self.clear_right_pane_overlays();
                self.show_editor = false;
                self.checks_ui.open = true;
                self.terminal_fullscreen = false;
                self.active_pane = ActivePane::Editor;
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

pub(crate) fn checks_pane(state: &AppState, p: SeltPalette) -> El {
    let mono = TextStyle::new(11.5, 400.0).mono();
    let active_tab = state.terminals.active_tab();
    let (tid_label, verify_info, has_report, report_text) = match active_tab {
        Some(tab) => {
            let info = state.verify.info_for(&tab.id);
            let raw_report = state.verify.report_for(&tab.id, tab.generation);
            let has_report = raw_report.is_some();
            let report = if state.checks_ui.show_report {
                raw_report
            } else {
                None
            };
            (Some(tab.id.clone()), info, has_report, report)
        }
        None => (None, Default::default(), false, None),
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
        .px(10.0)
        .center_y()
        .gap(6.0)
        .fill(p.bg_panel)
        .child(
            text("Checks")
                .font(TextStyle::new(12.5, 600.0))
                .color(p.text)
                .shrink_by(0.0),
        )
        .child(
            el().key("checks-status-badge")
                .h(20.0)
                .px(8.0)
                .w_fit()
                .shrink_by(0.0)
                .center()
                .radius(999.0)
                .fill(status_col.alpha(0.12))
                .child(
                    text(verify_info.state.label())
                        .font(TextStyle::new(10.5, 500.0))
                        .color(status_col),
                ),
        )
        .child(spacer());

    if is_running {
        header = header.child(action_pill(
            "checks-cancel-btn",
            "Cancel",
            ButtonStyle::Tinted(p.red),
            p,
            |s| s.cancel_verify_for_active_terminal(),
        ));
    } else {
        header = header.child(action_pill(
            "checks-run-btn",
            "Run Verify",
            ButtonStyle::Primary,
            p,
            |s| s.run_verify_for_active_terminal(),
        ));
    }
    header = header.child(panel_close_btn(
        "checks-back",
        "Close Checks",
        p,
        |s, tx| {
            s.close_checks_panel();
            s.focus_terminal_if_visible(tx);
        },
    ));

    let sandbox_label = if state.checks_ui.sandbox_offline {
        "Offline Sandbox: On"
    } else {
        "Offline Sandbox: Off"
    };
    let sandbox_dot = if state.checks_ui.sandbox_offline {
        p.green
    } else {
        p.yellow
    };
    let sandbox_toggle = row()
        .key("checks-sandbox-toggle")
        .role("button")
        .label(sandbox_label)
        .focusable(true)
        .h(24.0)
        .px(9.0)
        .w_fit()
        .shrink_by(0.0)
        .center_y()
        .gap(6.0)
        .radius(6.0)
        .cursor(Cursor::Pointer)
        .fill(p.bg_raised)
        .hover(p.bg_hover)
        .border(1.0, p.border)
        .on_press(|s: &mut AppState| s.checks_ui.sandbox_offline = !s.checks_ui.sandbox_offline)
        .child(
            el().size(6.0, 6.0)
                .radius(3.0)
                .fill(sandbox_dot)
                .a11y_hidden(),
        )
        .child(
            text(sandbox_label)
                .font(TextStyle::new(11.5, 500.0))
                .color(p.text_dim)
                .a11y_hidden(),
        );

    let actions_bar = row()
        .key("checks-actions-bar")
        .w_full()
        .h(34.0)
        .px(space::S2)
        .center_y()
        .gap(6.0)
        .fill(p.bg_panel)
        .child(sandbox_toggle)
        .child(spacer())
        .child(action_pill(
            "checks-details-btn",
            if state.checks_ui.show_report {
                "Hide Details"
            } else {
                "Details"
            },
            ButtonStyle::Ghost,
            p,
            |s| s.checks_ui.show_report = !s.checks_ui.show_report,
        ))
        .child(if has_report {
            action_pill(
                "checks-send-btn",
                "Send to Terminal",
                ButtonStyle::Secondary,
                p,
                |s| s.send_verify_report_to_terminal(),
            )
        } else {
            el().key("checks-send-btn")
                .role("button")
                .label("Send to Terminal")
                .h(24.0)
                .px(9.0)
                .w_fit()
                .shrink_by(0.0)
                .center()
                .radius(6.0)
                .fill(p.bg_raised.alpha(0.5))
                .border(1.0, p.border)
                .child(
                    text("Send to Terminal")
                        .font(TextStyle::new(11.5, 500.0))
                        .color(p.text_dim.alpha(0.55))
                        .a11y_hidden(),
                )
        });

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

    let cmd_input = text_input(&state.checks_ui.custom_command, mono)
        .key("checks-cmd-input")
        .label("Custom verify command")
        .single_line()
        .align_y(Align::Center)
        .w_full()
        .min_w(0.0)
        .h(30.0)
        .px(10.0)
        .radius(6.0)
        .fill(p.bg_panel)
        .border(1.0, p.border)
        .color(p.text)
        .placeholder(format!("Auto: {detected}"), p.text_dim)
        .on_edit(|s: &mut AppState| &mut s.checks_ui.custom_command)
        .on_submit(|s: &mut AppState, _| s.run_verify_for_active_terminal());

    let mut body = col()
        .w_full()
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .padding(space::S3)
        .gap(10.0)
        .scroll(ScrollSpec::default())
        .child(
            col()
                .key("checks-context")
                .w_full()
                .min_w(0.0)
                .padding(space::S2)
                .gap(4.0)
                .radius(radius::MD)
                .fill(p.bg_panel)
                .border(1.0, p.border)
                .child(text(context_summary).font(mono).color(p.text).wrap()),
        )
        .child(cmd_input);

    if state.checks_ui.show_report {
        let mut report_box = col()
            .key("checks-report")
            .w_full()
            .min_w(0.0)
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
            report_box = report_box.child(text(line.to_string()).font(mono).color(p.text).wrap());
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
        .child(actions_bar)
        .child(el().w_full().h(1.0).fill(p.border))
        .child(body)
}
