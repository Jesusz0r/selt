//! Desktop UI actions, clean shutdown teardown, and status formatting for the
//! native app auto-updater.

use rune::Tx;
use selt_runtime::app_update::{AppUpdateErrorPhase, AppUpdateState};
use selt_runtime::lsp::LspManager;
use selt_runtime::preview::WebPreviewManager;

use crate::app::AppState;
use crate::notifications::ToastTone;

impl AppState {
    pub(crate) fn poll_app_update(&mut self) -> bool {
        let Some(next) = self.app_updater.poll() else {
            return false;
        };
        self.apply_app_update_transition(next);
        true
    }

    pub(crate) fn apply_app_update_transition(&mut self, next: AppUpdateState) {
        match &next {
            AppUpdateState::Ready { version } => {
                self.manual_update_check_pending = false;
                self.show_update_check_error_pill = false;
                if self.notified_update_ready_version.as_deref() != Some(version.as_str()) {
                    self.notified_update_ready_version = Some(version.clone());
                    self.push_toast(
                        ToastTone::Success,
                        format!(
                            "Selt v{version} is ready — click Update in the status bar to restart"
                        ),
                    );
                }
            }
            AppUpdateState::Current => {
                self.show_update_check_error_pill = false;
                if self.manual_update_check_pending {
                    self.manual_update_check_pending = false;
                    let msg = format!("Selt v{} is up to date", self.app_updater.current_version());
                    self.push_toast(ToastTone::Success, msg.clone());
                    self.status_message = Some(msg);
                }
            }
            AppUpdateState::Error { phase, message } => {
                let is_manual = std::mem::take(&mut self.manual_update_check_pending);
                let is_stage = *phase == AppUpdateErrorPhase::Stage;
                if is_manual || is_stage {
                    self.show_update_check_error_pill = true;
                    let prefix = if is_stage {
                        "Update failed"
                    } else {
                        "Update check failed"
                    };
                    let msg = format!("{prefix}: {message}");
                    self.push_toast(ToastTone::Error, msg.clone());
                    self.status_message = Some(msg);
                } else {
                    self.show_update_check_error_pill = false;
                }
            }
            AppUpdateState::Available { .. } | AppUpdateState::Downloading { .. } => {
                self.manual_update_check_pending = false;
                self.show_update_check_error_pill = false;
            }
            AppUpdateState::Disabled | AppUpdateState::Checking => {}
        }
        self.app_update_state = next;
    }

    pub(crate) fn check_for_updates_command(&mut self) {
        self.poll_app_update();
        match self.app_update_state.clone() {
            AppUpdateState::Ready { version } => {
                self.notified_update_ready_version = Some(version.clone());
                let msg =
                    format!("Selt v{version} is ready — click Update in the status bar to restart");
                self.push_toast(ToastTone::Success, msg.clone());
                self.status_message = Some(msg);
                return;
            }
            AppUpdateState::Checking => {
                self.manual_update_check_pending = true;
                self.push_toast(ToastTone::Info, "Already checking for Selt updates…");
                return;
            }
            AppUpdateState::Available { version } => {
                self.push_toast(ToastTone::Info, format!("Downloading Selt v{version}…"));
                return;
            }
            AppUpdateState::Downloading { version, percent } => {
                self.push_toast(
                    ToastTone::Info,
                    format!("Downloading Selt v{version} ({percent}%)…"),
                );
                return;
            }
            AppUpdateState::Disabled | AppUpdateState::Current | AppUpdateState::Error { .. } => {}
        }

        match self.app_updater.check_now() {
            Ok(()) => {
                self.manual_update_check_pending = true;
                self.app_update_state = self.app_updater.state();
                self.push_toast(ToastTone::Info, "Checking for Selt updates…".to_string());
            }
            Err(err) => {
                self.manual_update_check_pending = false;
                self.push_toast(ToastTone::Error, err.clone());
                self.status_message = Some(err);
            }
        }
    }

    pub(crate) fn handle_app_update_pill_press(&mut self, tx: &mut Tx) {
        self.poll_app_update();
        match self.app_update_state.clone() {
            AppUpdateState::Ready { .. } => {
                self.request_install_app_update(tx);
            }
            AppUpdateState::Available { version } => {
                self.push_toast(ToastTone::Info, format!("Downloading Selt v{version}…"));
            }
            AppUpdateState::Downloading { version, percent } => {
                self.push_toast(
                    ToastTone::Info,
                    format!("Downloading Selt v{version} ({percent}%)…"),
                );
            }
            AppUpdateState::Error { .. } => match self.app_updater.check_now() {
                Ok(()) => {
                    self.manual_update_check_pending = true;
                    self.app_update_state = self.app_updater.state();
                    self.push_toast(ToastTone::Info, "Retrying Selt update…");
                }
                Err(err) => {
                    self.manual_update_check_pending = false;
                    self.push_toast(ToastTone::Error, err.clone());
                    self.status_message = Some(err);
                }
            },
            _ => {
                self.check_for_updates_command();
            }
        }
    }

    pub(crate) fn request_install_app_update(&mut self, tx: &mut Tx) {
        if self.prompt_unsaved_for_update_if_dirty() {
            return;
        }
        self.finish_install_app_update(tx, false);
    }

    pub(crate) fn finish_install_app_update(&mut self, tx: &mut Tx, discard_drafts: bool) {
        match self.app_updater.install_and_restart() {
            Ok(version) => {
                if discard_drafts {
                    self.clear_all_discarded_drafts();
                }
                self.status_message = Some(format!("Restarting to install Selt v{version}…"));
                let _ = self.flush_pending_drafts(true);
                self.save_layout_prefs();
                tx.quit();
            }
            Err(err) => {
                self.app_update_state = self.app_updater.state();
                self.push_toast(ToastTone::Error, err.clone());
                self.status_message = Some(err);
            }
        }
    }

    /// Explicit teardown run from Rune's `.on_quit(...)` hook before `fast_exit`
    /// (`libc::_exit(0)`) terminates the process, ensuring CEF sidecars, PTY process
    /// groups, subagents, LSP servers, IPC sockets, and drafts shut down cleanly before
    /// an auto-update bundle swap and relaunch.
    pub(crate) fn shutdown_for_quit(&mut self) {
        let _ = self.flush_pending_drafts(true);
        self.save_layout_prefs();
        if let Some(srv) = self.mcp_ui.companion.server.take() {
            srv.stop();
        }
        self.cli_server = None;
        self.hook_server = None;
        self.lsp = LspManager::new(None);
        let tids: Vec<String> = self.terminals.tabs.iter().map(|t| t.id.clone()).collect();
        for tid in &tids {
            self.plan_board_ui
                .subagent_host
                .kill_owner_runs(tid, "app-exit");
        }
        // Replace preview manager so `BrowserEngineProcess::drop` tears down the CEF sidecar now.
        self.previews = WebPreviewManager::new(None);
        // Release cross-process session retention claims before clearing tabs.
        let claims: Vec<_> = self
            .terminals
            .tabs
            .iter()
            .filter_map(|t| match &t.kind {
                selt_terminal::state::TerminalTabKind::Agent {
                    session_id: Some(sid),
                    session_file,
                } => self
                    .session_claim_root(session_file.as_deref())
                    .map(|root| (root, sid.clone())),
                _ => None,
            })
            .collect();
        for (root, sid) in claims {
            selt_runtime::session_retention::SessionRetentionOwner::new(root).release_claim(&sid);
        }
        // Clear terminal tabs so every `PtySession::drop` kills its child process group now.
        self.terminals.tabs.clear();
        self.terminals.active = None;
    }
}

pub(crate) fn app_update_status_summary(state: &AppUpdateState) -> String {
    match state {
        AppUpdateState::Disabled => {
            "Development build — automatic updates activate in packaged releases.".to_string()
        }
        AppUpdateState::Current => "You are on the latest version.".to_string(),
        AppUpdateState::Checking => "Checking for updates…".to_string(),
        AppUpdateState::Available { version } => {
            format!("Selt v{version} is available — starting download…")
        }
        AppUpdateState::Downloading { version, percent } => {
            format!("Downloading Selt v{version} ({percent}%)…")
        }
        AppUpdateState::Ready { version } => {
            format!("Selt v{version} is downloaded and ready — restart to apply.")
        }
        AppUpdateState::Error { phase, message } => {
            let prefix = match phase {
                AppUpdateErrorPhase::Check => "Update check failed",
                AppUpdateErrorPhase::Stage => "Update failed",
            };
            format!("{prefix}: {message}")
        }
    }
}

#[cfg(test)]
mod tests {
    use rune::{Env, Runtime};
    use selt_runtime::app_update::{AppUpdateErrorPhase, AppUpdateState};
    use selt_runtime::sidecar::{SidecarEvent, SidecarEventKind};

    use crate::app::AppState;
    use crate::tests::{temp_dir, test_runtime_with};
    use crate::unsaved::PendingUnsavedAction;
    use crate::view;

    #[test]
    fn status_bar_update_pill_reflects_lifecycle_and_guards_unsaved_files() {
        let data_dir = temp_dir("app-update-pill");
        let mut rt = test_runtime_with(AppState::with_data_dir(data_dir.clone()));

        // Hidden when Disabled / Current / Checking, and never rendered in the topbar.
        assert!(rt.find("topbar-app-update-pill").is_none());
        assert!(rt.find("status-app-update-pill").is_none());
        rt.update(|s, _| s.app_update_state = AppUpdateState::Current);
        rt.frame(1.0 / 60.0);
        assert!(rt.find("status-app-update-pill").is_none());
        rt.update(|s, _| s.app_update_state = AppUpdateState::Checking);
        rt.frame(1.0 / 60.0);
        assert!(rt.find("status-app-update-pill").is_none());

        // Visible during Downloading in the footer and clicking pushes a progress toast.
        rt.update(|s, _| {
            s.app_update_state = AppUpdateState::Downloading {
                version: "0.3.1".into(),
                percent: 42,
            };
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("topbar-app-update-pill").is_none());
        assert!(rt.find("status-app-update-pill").is_some());
        rt.click("status-app-update-pill");
        assert!(
            rt.state
                .stacked_toasts
                .iter()
                .any(|t| t.message.contains("0.3.1") && t.message.contains("42%"))
        );

        // Visible when Ready; clicking while an editor tab is dirty opens unsaved prompt.
        rt.update(|s, _| {
            s.app_update_state = AppUpdateState::Ready {
                version: "0.3.1".into(),
            };
            s.editor.open_text("notes.md", "hello", false);
            s.editor.tabs[0].dirty = true;
            s.drafts
                .save_draft(&s.editor_project_key, "notes.md", "hello-draft")
                .unwrap();
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("topbar-app-update-pill").is_none());
        assert!(rt.find("status-app-update-pill").is_some());
        rt.click("status-app-update-pill");
        let prompt = rt
            .state
            .pending_unsaved
            .as_ref()
            .expect("unsaved confirmation modal should open before update restart");
        assert_eq!(prompt.action, PendingUnsavedAction::UpdateRestart);
        assert!(rt.presented("unsaved-confirm-modal").is_some());

        // Clicking Discard when `install_and_restart()` fails (unpackaged test build) MUST preserve
        // crash-recovery drafts on disk so user work is not lost.
        rt.click("unsaved-discard-btn");
        assert!(rt.state.pending_unsaved.is_none());
        let preserved = rt.state.drafts.load_drafts(&rt.state.editor_project_key);
        assert_eq!(
            preserved.get("notes.md").map(String::as_str),
            Some("hello-draft"),
            "draft must remain on disk when update install fails"
        );

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn settings_general_tab_displays_update_controls_per_state() {
        let data_dir = temp_dir("app-update-settings");
        let mut rt = test_runtime_with(AppState::with_data_dir(data_dir.clone()));

        rt.click("topbar-settings");
        assert!(rt.presented("settings-modal").is_some());
        assert!(rt.presented("settings-update-disabled").is_some());

        rt.update(|s, _| s.app_update_state = AppUpdateState::Current);
        rt.frame(1.0 / 60.0);
        assert!(rt.find("settings-update-check").is_some());

        rt.update(|s, _| {
            s.app_update_state = AppUpdateState::Downloading {
                version: "0.3.1".into(),
                percent: 65,
            };
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.presented("settings-update-busy").is_some());

        rt.update(|s, _| {
            s.app_update_state = AppUpdateState::Ready {
                version: "0.3.1".into(),
            };
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("settings-update-restart").is_some());

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn manual_check_transitions_emit_up_to_date_and_error_toasts_and_dedupe_ready() {
        let data_dir = temp_dir("app-update-toasts");
        let mut state = AppState::with_data_dir(data_dir.clone());

        state.manual_update_check_pending = true;
        state.apply_app_update_transition(AppUpdateState::Current);
        assert!(!state.manual_update_check_pending);
        assert!(
            state
                .stacked_toasts
                .iter()
                .any(|t| t.message.contains("up to date"))
        );

        state.stacked_toasts.clear();
        state.manual_update_check_pending = true;
        state.apply_app_update_transition(AppUpdateState::Error {
            phase: AppUpdateErrorPhase::Check,
            message: "network down".into(),
        });
        assert!(!state.manual_update_check_pending);
        assert!(state.show_update_check_error_pill);
        assert!(state.stacked_toasts.iter().any(|t| {
            t.tone == crate::notifications::ToastTone::Error && t.message.contains("network down")
        }));

        // Background download/verification failure surfaces immediately even without a manual check.
        state.stacked_toasts.clear();
        state.manual_update_check_pending = false;
        state.app_update_state = AppUpdateState::Downloading {
            version: "0.3.2".into(),
            percent: 100,
        };
        state.apply_app_update_transition(AppUpdateState::Error {
            phase: AppUpdateErrorPhase::Stage,
            message: "signature mismatch".into(),
        });
        assert!(state.stacked_toasts.iter().any(|t| {
            t.tone == crate::notifications::ToastTone::Error
                && t.message.contains("Update failed: signature mismatch")
        }));

        // Silent background check failure does not spam toasts or show the footer pill.
        state.stacked_toasts.clear();
        state.manual_update_check_pending = false;
        state.app_update_state = AppUpdateState::Checking;
        state.apply_app_update_transition(AppUpdateState::Error {
            phase: AppUpdateErrorPhase::Check,
            message: "offline".into(),
        });
        assert!(state.stacked_toasts.is_empty());
        assert!(!state.show_update_check_error_pill);

        state.stacked_toasts.clear();
        state.apply_app_update_transition(AppUpdateState::Ready {
            version: "0.3.1".into(),
        });
        state.apply_app_update_transition(AppUpdateState::Ready {
            version: "0.3.1".into(),
        });
        let ready_toasts: Vec<_> = state
            .stacked_toasts
            .iter()
            .filter(|t| t.message.contains("0.3.1 is ready"))
            .collect();
        assert_eq!(ready_toasts.len(), 1);
        assert_eq!(
            ready_toasts[0].tone,
            crate::notifications::ToastTone::Success
        );
        assert!(
            ready_toasts[0].message.contains("status bar"),
            "ready toast should reference status bar, got: {}",
            ready_toasts[0].message
        );
        assert!(!ready_toasts[0].message.contains("top bar"));

        // Clicking the Error footer pill must NOT re-emit the stale "Update failed" toast.
        let mut rt = test_runtime_with(state);
        rt.update(|s, _| {
            s.stacked_toasts.clear();
            s.app_update_state = AppUpdateState::Error {
                phase: AppUpdateErrorPhase::Stage,
                message: "stale prior failure".into(),
            };
        });
        rt.frame(1.0 / 60.0);
        rt.click("status-app-update-pill");
        assert!(
            !rt.state
                .stacked_toasts
                .iter()
                .any(|t| t.message.contains("stale prior failure")),
            "clicking Retry update must not echo the stale prior error"
        );

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn omnibar_is_centered_and_footer_update_pill_does_not_overlap_at_min_width() {
        for (win_w, win_h) in [(960.0_f32, 600.0_f32), (1280.0_f32, 800.0_f32)] {
            let data_dir = temp_dir("app-update-layout");
            let mut state = AppState::with_data_dir(data_dir.clone());
            state.seed_workspace_scene();
            let tid = state.terminals.active_tab().unwrap().id.clone();
            if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == tid) {
                tab.kind = selt_terminal::state::TerminalTabKind::Agent {
                    session_id: None,
                    session_file: None,
                };
            }
            state.terminals.activity.apply_sidecar_event(&SidecarEvent {
                terminal_id: tid,
                generation: 1,
                kind: SidecarEventKind::AgentSettings {
                    model: Some("openai/gpt-5.4".into()),
                    thinking_level: Some("medium".into()),
                    usage: Some(
                        "tokens 1.9M in/45.6k out · cache last 98% · recent10 92% · session 94% · context ~118.4k/272k 44% · last $0.0769 · session $3.01".into(),
                    ),
                    permissions: None,
                },
            });
            state.status_message = Some("Long status message ".repeat(10));
            state.app_update_state = AppUpdateState::Ready {
                version: "0.3.1".into(),
            };
            let env = Env {
                system_dark: true,
                scale: 2.0,
            };
            let mut rt = Runtime::new(state, view, (win_w, win_h), env);
            rt.frame(0.0);
            rt.frame(1.0 / 60.0);

            assert!(rt.find("topbar-app-update-pill").is_none());
            let omnibar_rect = rt.presented("topbar-omnibar").expect("omnibar present").0;
            let omnibar_center = omnibar_rect[0] + omnibar_rect[2] / 2.0;
            assert!(
                (omnibar_center - win_w / 2.0).abs() <= 1.0,
                "omnibar center ({omnibar_center}) not centered in {win_w}px header (expected {})",
                win_w / 2.0
            );

            let bar_rect = rt.presented("status-bar").expect("status-bar present").0;
            let left_rect = rt.presented("status-left").expect("status-left present").0;
            let usage_rect = rt
                .presented("status-usage")
                .expect("status-usage present")
                .0;
            let pill_rect = rt
                .presented("status-app-update-pill")
                .expect("footer update pill present")
                .0;
            let state_rect = rt
                .presented("status-state")
                .expect("status-state present")
                .0;

            assert!(
                left_rect[2] >= 180.0,
                "status-left shrunk below 180 at {win_w}"
            );
            assert!(
                left_rect[0] + left_rect[2] <= usage_rect[0] + 0.5,
                "status-left right ({}) overlapped usage left ({}) at {win_w}",
                left_rect[0] + left_rect[2],
                usage_rect[0]
            );
            assert!(
                pill_rect[1] >= bar_rect[1] - 0.5
                    && pill_rect[1] + pill_rect[3] <= bar_rect[1] + bar_rect[3] + 0.5,
                "update pill vertically outside status bar at {win_w}: {pill_rect:?} vs {bar_rect:?}"
            );
            assert!(
                usage_rect[0] + usage_rect[2] <= pill_rect[0] + 0.5,
                "usage right ({}) overlapped update pill left ({}) at {win_w}",
                usage_rect[0] + usage_rect[2],
                pill_rect[0]
            );
            assert!(
                pill_rect[0] + pill_rect[2] <= state_rect[0] + 0.5,
                "update pill right ({}) overlapped status-state left ({}) at {win_w}",
                pill_rect[0] + pill_rect[2],
                state_rect[0]
            );
            assert!(
                state_rect[0] + state_rect[2] <= win_w + 0.5,
                "status-state overflowed right edge at {win_w}: {state_rect:?}"
            );
            let _ = std::fs::remove_dir_all(&data_dir);
        }
    }

    #[test]
    fn omnibar_stays_centered_with_asymmetric_macos_chrome_insets_and_long_project() {
        let data_dir = temp_dir("app-update-macos-insets");
        let state = AppState::with_data_dir(data_dir.clone());
        let env = Env {
            system_dark: true,
            scale: 2.0,
        };
        let mac_view = |s: &AppState, _cx: &mut rune::Cx<AppState>| {
            let p = crate::theme::palette(s.prefs.theme);
            let hooks = crate::hooks::topbar_hooks();
            let mut chrome_insets = rune::ChromeInsets::default();
            chrome_insets.leading = 78.0;
            rune::col().w_full().h_full().child(crate::topbar::topbar(
                crate::topbar::TopbarProps {
                    chrome_insets,
                    project_name: Some("very-long-repository-name-for-topbar-truncation-check"),
                    branch: Some("feature/long-branch-name"),
                    show_explorer: true,
                    show_schedules: false,
                    schedules_count: 1,
                    schedules_missed: 0,
                    show_preview: false,
                    show_editor: true,
                    attention_count: 12,
                    attention_items: &[],
                    attention_open: false,
                    settings_open: false,
                    omnibar_shortcut: "⌘K".into(),
                },
                p,
                &hooks,
            ))
        };
        let mut rt = Runtime::new(state, mac_view, (960.0, 600.0), env);
        rt.frame(0.0);

        let omnibar_rect = rt.presented("topbar-omnibar").expect("omnibar present").0;
        let project_rect = rt
            .presented("topbar-project-pill")
            .expect("project pill present")
            .0;
        let att_rect = rt
            .presented("topbar-attention-pill")
            .expect("attention pill present")
            .0;
        let omnibar_center = omnibar_rect[0] + omnibar_rect[2] / 2.0;
        assert!(
            (omnibar_center - 480.0).abs() <= 1.0,
            "omnibar center ({omnibar_center}) shifted off 480.0 with macOS chrome insets"
        );
        assert!(
            project_rect[0] + project_rect[2] <= omnibar_rect[0] + 0.5,
            "project pill right ({}) overlapped omnibar left ({})",
            project_rect[0] + project_rect[2],
            omnibar_rect[0]
        );
        assert!(
            omnibar_rect[0] + omnibar_rect[2] <= att_rect[0] + 0.5,
            "omnibar right ({}) overlapped attention pill left ({})",
            omnibar_rect[0] + omnibar_rect[2],
            att_rect[0]
        );
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn background_check_error_hides_footer_pill_while_stage_error_shows_it() {
        let data_dir = temp_dir("app-update-phase-pill");
        let mut rt = test_runtime_with(AppState::with_data_dir(data_dir.clone()));

        // Silent background check error -> pill stays hidden.
        rt.update(|s, _| {
            s.manual_update_check_pending = false;
            s.apply_app_update_transition(AppUpdateState::Error {
                phase: AppUpdateErrorPhase::Check,
                message: "offline".into(),
            });
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.presented("status-app-update-pill").is_none());

        // Stage error -> pill appears and toast is emitted even without manual check.
        rt.update(|s, _| {
            s.apply_app_update_transition(AppUpdateState::Error {
                phase: AppUpdateErrorPhase::Stage,
                message: "SHA-256 mismatch".into(),
            });
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.presented("status-app-update-pill").is_some());
        assert!(
            rt.state
                .stacked_toasts
                .iter()
                .any(|t| t.message.contains("Update failed: SHA-256 mismatch"))
        );

        let _ = std::fs::remove_dir_all(&data_dir);
    }
}
