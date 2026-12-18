//! Full Mineral Precision Settings modal backed by `AppPreferences` persistence.

use rune::tok::{TextStyle, radius, type_};
use rune::{Color, ColorScheme, Cursor, El, ScrollSpec, Tx, col, el, row, spacer, text};
use selt_editor::kit::{SeltPalette, palette};
use selt_shared::preferences::ThemeId;

use crate::app::{ActiveModal, AppState};
use crate::settings_companion::companion_tab;
use crate::settings_mcp::mcp_tab;
use crate::settings_tabs::{agent_alerts_tab, editor_terminal_tab, general_tab, shortcuts_tab};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SettingsTab {
    #[default]
    General,
    EditorTerminal,
    AgentAlerts,
    Mcp,
    Remote,
    Shortcuts,
}

impl SettingsTab {
    const ALL: [(Self, &'static str, &'static str); 6] = [
        (Self::General, "settings-tab-general", "General"),
        (
            Self::EditorTerminal,
            "settings-tab-editor",
            "Editor & Terminal",
        ),
        (Self::AgentAlerts, "settings-tab-agent", "Agent & Alerts"),
        (Self::Mcp, "settings-tab-mcp", "MCP Servers"),
        (Self::Remote, "settings-tab-remote", "Remote"),
        (Self::Shortcuts, "settings-tab-shortcuts", "Shortcuts"),
    ];
}

fn theme_key(id: ThemeId) -> &'static str {
    match id {
        ThemeId::Dark => "theme-dark",
        ThemeId::Light => "theme-light",
        ThemeId::HighContrast => "theme-high-contrast",
        ThemeId::Atom => "theme-atom",
    }
}

fn theme_subtitle(id: ThemeId) -> &'static str {
    match id {
        ThemeId::Dark => "Balanced mineral charcoal surface",
        ThemeId::Light => "Crisp daylight paper palette",
        ThemeId::HighContrast => "Maximum legibility and sharp borders",
        ThemeId::Atom => "Warm One Dark syntax heritage",
    }
}

pub(crate) fn section_heading(title: &'static str, subtitle: &'static str, p: SeltPalette) -> El {
    col()
        .w_full()
        .gap(3.0)
        .child(text(title).font(TextStyle::new(15.0, 600.0)).color(p.text))
        .child(
            text(subtitle)
                .font(TextStyle::new(11.5, 400.0))
                .color(p.text_dim),
        )
}

pub(crate) fn group_label(label: &'static str, p: SeltPalette) -> El {
    text(label).font(type_::SECTION).color(p.text_dim)
}

fn nav_item(
    tab: SettingsTab,
    key: &'static str,
    label: &'static str,
    active: bool,
    p: SeltPalette,
) -> El {
    let mut item = row()
        .key(key)
        .role("button")
        .label(label)
        .checked(active)
        .focusable(true)
        .w_full()
        .h(32.0)
        .px(10.0)
        .center_y()
        .gap(8.0)
        .radius(7.0)
        .cursor(Cursor::Pointer)
        .fill(if active {
            p.bg_raised
        } else {
            Color::TRANSPARENT
        })
        .hover(p.bg_hover)
        .border(1.0, if active { p.border } else { Color::TRANSPARENT })
        .on_press(move |s: &mut AppState| {
            s.shortcut_recorder.command = None;
            s.confirm_clear_browser_data = false;
            s.settings_tab = tab;
            match tab {
                SettingsTab::Mcp => s.refresh_mcp_inventory(),
                SettingsTab::AgentAlerts => s.refresh_project_permissions(),
                SettingsTab::Remote => s.refresh_companion_status(),
                _ => {}
            }
        });
    if active {
        item = item.child(el().size(3.0, 14.0).radius(1.5).fill(p.accent));
    }
    item.child(
        text(label)
            .font(TextStyle::new(12.5, if active { 600.0 } else { 500.0 }))
            .color(if active { p.text } else { p.text_dim })
            .a11y_hidden(),
    )
}

pub(crate) fn choice_pill(
    key: String,
    label: &str,
    font: TextStyle,
    active: bool,
    p: SeltPalette,
    on_press: impl Fn(&mut AppState, &mut Tx) + 'static,
) -> El {
    el().key(key)
        .role("button")
        .label(label.to_string())
        .checked(active)
        .focusable(true)
        .h(28.0)
        .px(11.0)
        .shrink_by(0.0)
        .center()
        .radius(radius::SM)
        .cursor(Cursor::Pointer)
        .fill(if active { p.accent } else { p.bg_raised })
        .hover(if active { p.accent } else { p.bg_hover })
        .border(1.0, if active { p.accent } else { p.border })
        .on_press(on_press)
        .child(
            text(label.to_string())
                .font(font)
                .color(if active { p.on_accent } else { p.text })
                .a11y_hidden(),
        )
}

pub(crate) fn theme_card(id: ThemeId, active: bool, p: SeltPalette) -> El {
    let sw = palette(id);
    let swatch = col()
        .size(34.0, 26.0)
        .padding(3.0)
        .gap(2.0)
        .radius(5.0)
        .fill(sw.bg)
        .border(1.0, sw.border)
        .child(
            row()
                .w_full()
                .center_y()
                .justify_between()
                .child(el().size(12.0, 3.0).radius(1.5).fill(sw.accent))
                .child(el().size(4.0, 4.0).radius(2.0).fill(sw.green)),
        )
        .child(el().size(20.0, 3.0).radius(1.5).fill(sw.text.alpha(0.65)))
        .child(el().size(14.0, 3.0).radius(1.5).fill(sw.text_dim));

    col()
        .key(theme_key(id))
        .role("button")
        .label(id.label())
        .checked(active)
        .focusable(true)
        .w(246.0)
        .padding(10.0)
        .gap(6.0)
        .radius(9.0)
        .cursor(Cursor::Pointer)
        .fill(if active { p.accent.alpha(0.10) } else { p.bg })
        .hover(p.bg_hover)
        .border(1.0, if active { p.accent } else { p.border })
        .on_press(move |s: &mut AppState, tx: &mut Tx| {
            s.update_prefs(|prefs| prefs.theme = id);
            tx.set_color_scheme(if id == ThemeId::Light {
                ColorScheme::Light
            } else {
                ColorScheme::Dark
            });
        })
        .child(
            row().w_full().center_y().gap(9.0).child(swatch).child(
                text(id.label())
                    .font(TextStyle::new(12.5, 600.0))
                    .color(if active { p.accent } else { p.text })
                    .a11y_hidden(),
            ),
        )
        .child(
            text(theme_subtitle(id))
                .font(TextStyle::new(10.5, 400.0))
                .color(p.text_dim)
                .a11y_hidden(),
        )
}

pub(crate) fn switch_row(
    key: &'static str,
    title: &'static str,
    subtitle: &'static str,
    enabled: bool,
    p: SeltPalette,
    on_toggle: impl Fn(&mut AppState, &mut Tx) + 'static,
) -> El {
    let knob =
        el().size(14.0, 14.0)
            .radius(7.0)
            .fill(if enabled { p.on_accent } else { p.text_dim });
    let track = row()
        .w(34.0)
        .h(18.0)
        .px(2.0)
        .center_y()
        .radius(9.0)
        .fill(if enabled { p.accent } else { p.bg })
        .border(1.0, if enabled { p.accent } else { p.border })
        .child(if enabled { spacer() } else { el() })
        .child(knob)
        .child(if enabled { el() } else { spacer() });

    row()
        .key(key)
        .role("switch")
        .label(title)
        .checked(enabled)
        .focusable(true)
        .w_full()
        .px(12.0)
        .py(9.0)
        .center_y()
        .justify_between()
        .gap(12.0)
        .radius(radius::MD)
        .cursor(Cursor::Pointer)
        .fill(p.bg)
        .hover(p.bg_hover)
        .border(1.0, p.border)
        .on_press(on_toggle)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(title)
                        .font(TextStyle::new(12.0, 500.0))
                        .color(p.text)
                        .a11y_hidden(),
                )
                .child(
                    text(subtitle)
                        .font(TextStyle::new(10.5, 400.0))
                        .color(p.text_dim)
                        .a11y_hidden(),
                ),
        )
        .child(track)
}

pub(crate) fn stepper_row(
    title: &'static str,
    subtitle: &'static str,
    size_px: u8,
    keys: [&'static str; 2],
    p: SeltPalette,
    on_dec: impl Fn(&mut AppState, &mut Tx) + 'static,
    on_inc: impl Fn(&mut AppState, &mut Tx) + 'static,
) -> El {
    let [dec_key, inc_key] = keys;
    let btn = |key: &'static str, label: &'static str, disabled: bool| {
        let mut b = el()
            .key(key)
            .role("button")
            .label(format!("{title} {label}"))
            .focusable(!disabled)
            .size(26.0, 26.0)
            .center()
            .radius(radius::SM)
            .fill(p.bg_raised)
            .border(1.0, p.border)
            .child(
                text(label)
                    .font(TextStyle::new(13.0, 600.0).mono())
                    .color(if disabled { p.text_dim } else { p.text })
                    .a11y_hidden(),
            );
        if !disabled {
            b = b.cursor(Cursor::Pointer).hover(p.bg_hover);
        }
        b
    };
    let dec = if size_px > 10 {
        btn(dec_key, "-", false).on_press(on_dec)
    } else {
        btn(dec_key, "-", true)
    };
    let inc = if size_px < 20 {
        btn(inc_key, "+", false).on_press(on_inc)
    } else {
        btn(inc_key, "+", true)
    };

    row()
        .w_full()
        .px(12.0)
        .py(9.0)
        .center_y()
        .justify_between()
        .gap(12.0)
        .radius(radius::MD)
        .cursor(Cursor::Pointer)
        .fill(p.bg)
        .border(1.0, p.border)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(text(title).font(TextStyle::new(12.0, 500.0)).color(p.text))
                .child(
                    text(subtitle)
                        .font(TextStyle::new(10.5, 400.0))
                        .color(p.text_dim),
                ),
        )
        .child(
            row()
                .center_y()
                .gap(8.0)
                .child(dec)
                .child(
                    text(format!("{size_px}px"))
                        .font(TextStyle::new(12.0, 600.0).mono())
                        .color(p.text),
                )
                .child(inc),
        )
}

pub(crate) fn settings_overlay(state: &AppState, p: SeltPalette) -> Option<El> {
    if state.active_modal != ActiveModal::Settings {
        return None;
    }

    let nav_rail = SettingsTab::ALL.into_iter().fold(
        col()
            .w(176.0)
            .h_full()
            .padding(10.0)
            .gap(4.0)
            .fill(p.bg)
            .border_sides([0.0, 1.0, 0.0, 0.0], p.border),
        |rail, (tab, key, label)| {
            rail.child(nav_item(tab, key, label, state.settings_tab == tab, p))
        },
    );

    let body_content = if let Some(err) = &state.prefs_load_error {
        col()
            .key("settings-prefs-error")
            .w_full()
            .gap(12.0)
            .padding(14.0)
            .radius(8.0)
            .continuous_corners()
            .fill(p.red.alpha(0.08))
            .border(1.0, p.red.alpha(0.28))
            .child(
                text("Preferences file could not be loaded")
                    .font(TextStyle::new(13.0, 600.0))
                    .color(p.red),
            )
            .child(
                text(format!(
                    "{err}. Edits are paused so your existing file is not overwritten."
                ))
                .font(TextStyle::new(11.5, 400.0))
                .color(p.text)
                .wrap_anywhere(),
            )
            .child(
                row()
                    .gap(8.0)
                    .child(
                        el().key("settings-prefs-retry")
                            .role("button")
                            .label("Retry loading preferences")
                            .focusable(true)
                            .h(28.0)
                            .px(12.0)
                            .center()
                            .radius(radius::SM)
                            .cursor(Cursor::Pointer)
                            .fill(p.bg_raised)
                            .hover(p.bg_hover)
                            .border(1.0, p.border)
                            .on_press(|s: &mut AppState, tx: &mut Tx| {
                                match s.workspace.load_preferences_checked() {
                                    Ok(prefs) => {
                                        s.prefs = prefs;
                                        s.prefs_load_error = None;
                                        s.apply_prefs_to_components();
                                        tx.set_color_scheme(if s.prefs.theme == ThemeId::Light {
                                            ColorScheme::Light
                                        } else {
                                            ColorScheme::Dark
                                        });
                                        s.push_success_toast("Reloaded preferences");
                                    }
                                    Err(e) => {
                                        s.push_toast(
                                            crate::notifications::ToastTone::Error,
                                            format!("Preferences file could not be loaded: {e}"),
                                        );
                                        s.prefs_load_error = Some(e);
                                    }
                                }
                            })
                            .child(
                                text("Retry")
                                    .font(TextStyle::new(11.5, 500.0))
                                    .color(p.text),
                            ),
                    )
                    .child(
                        el().key("settings-prefs-reset")
                            .role("button")
                            .label("Reset preferences to defaults")
                            .focusable(true)
                            .h(28.0)
                            .px(12.0)
                            .center()
                            .radius(radius::SM)
                            .cursor(Cursor::Pointer)
                            .fill(p.red.alpha(0.18))
                            .hover(p.red.alpha(0.28))
                            .border(1.0, p.red)
                            .on_press(|s: &mut AppState, tx: &mut Tx| s.reset_preferences(tx))
                            .child(
                                text("Reset all")
                                    .font(TextStyle::new(11.5, 500.0))
                                    .color(p.red),
                            ),
                    ),
            )
    } else {
        match state.settings_tab {
            SettingsTab::General => general_tab(state, p),
            SettingsTab::EditorTerminal => editor_terminal_tab(state, p),
            SettingsTab::AgentAlerts => agent_alerts_tab(state, p),
            SettingsTab::Mcp => mcp_tab(state, p),
            SettingsTab::Remote => companion_tab(state, p),
            SettingsTab::Shortcuts => shortcuts_tab(state, p),
        }
    };

    let modal = col()
        .key("settings-modal")
        .role("dialog")
        .label("Settings")
        .modal_tx(true, |s: &mut AppState, _| {
            if s.shortcut_recorder.command.is_some() {
                s.shortcut_recorder.command = None;
                s.shortcut_recorder.feedback = None;
            } else {
                s.close_settings_modal();
            }
        })
        .modal_scope("app-modal-host")
        .w(760.0)
        .h(540.0)
        .radius(radius::LG)
        .clip_rounded(radius::LG)
        .fill(p.bg_panel)
        .border(1.0, p.border)
        .child(
            row()
                .w_full()
                .h(52.0)
                .px(20.0)
                .center_y()
                .justify_between()
                .border_sides([0.0, 0.0, 1.0, 0.0], p.border)
                .child(
                    row()
                        .center_y()
                        .gap(10.0)
                        .child(
                            text("Settings")
                                .font(TextStyle::new(15.0, 600.0))
                                .color(p.text),
                        )
                        .child(
                            text("Appearance, editor, terminal, and notifications")
                                .font(TextStyle::new(11.5, 400.0))
                                .color(p.text_dim),
                        ),
                )
                .child(
                    el().key("settings-close")
                        .role("button")
                        .label("Close settings")
                        .focusable(true)
                        .size(26.0, 26.0)
                        .center()
                        .radius(radius::SM)
                        .cursor(Cursor::Pointer)
                        .fill(p.bg_raised)
                        .hover(p.bg_hover)
                        .border(1.0, p.border)
                        .on_press(|s: &mut AppState| s.close_settings_modal())
                        .child(
                            text("×")
                                .font(TextStyle::new(14.0, 500.0))
                                .color(p.text_dim)
                                .a11y_hidden(),
                        ),
                ),
        )
        .child(
            row().w_full().grow(1.0).min_h(0.0).child(nav_rail).child(
                col()
                    .key("settings-body")
                    .grow(1.0)
                    .min_w(0.0)
                    .h_full()
                    .padding(20.0)
                    .scroll(ScrollSpec::default())
                    .child(body_content),
            ),
        )
        .child({
            let mut footer = row()
                .w_full()
                .h(48.0)
                .px(20.0)
                .center_y()
                .justify_between()
                .border_sides([1.0, 0.0, 0.0, 0.0], p.border)
                .child(
                    text("Preferences save automatically to local workspace storage")
                        .font(TextStyle::new(11.0, 400.0))
                        .color(p.text_dim),
                );
            if state.prefs_load_error.is_none() {
                footer = footer.child(choice_pill(
                    "settings-reset-defaults".to_string(),
                    "Reset Defaults",
                    TextStyle::new(11.5, 500.0),
                    false,
                    p,
                    |s, tx| s.reset_preferences(tx),
                ));
            }
            footer
        });

    Some(
        col()
            .key("settings-backdrop")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .pt(48.0)
            .items_center()
            .fill(p.bg.alpha(0.65))
            .child(modal),
    )
}

impl AppState {
    pub(crate) fn refresh_project_permissions(&mut self) {
        let key = self.active_project_key();
        self.project_permissions = selt_runtime::permissions_store::load_project_permissions(
            self.workspace.data_dir(),
            &key,
        );
    }

    pub(crate) fn add_active_project_permission_rule(&mut self) {
        let raw = self.perm_rule_input.text.trim().to_string();
        if raw.is_empty() {
            return;
        }
        let key = self.active_project_key();
        match selt_runtime::permissions_store::add_project_permission_rule(
            self.workspace.data_dir(),
            &key,
            self.perm_rule_kind,
            &raw,
        ) {
            Ok(rules) => {
                self.project_permissions = rules;
                self.perm_rule_input = rune::TextEdit::new("");
            }
            Err(err) => {
                self.push_toast(crate::notifications::ToastTone::Warning, err);
            }
        }
    }

    pub(crate) fn remove_active_project_permission_rule(
        &mut self,
        kind: selt_shared::permissions::PermissionRuleKind,
        rule: &str,
    ) {
        let key = self.active_project_key();
        match selt_runtime::permissions_store::remove_project_permission_rule(
            self.workspace.data_dir(),
            &key,
            kind,
            rule,
        ) {
            Ok(rules) => {
                self.project_permissions = rules;
            }
            Err(err) => self.push_toast(crate::notifications::ToastTone::Error, err),
        }
    }

    pub(crate) fn clear_active_project_permissions(&mut self) {
        let key = self.active_project_key();
        match selt_runtime::permissions_store::clear_project_permissions(
            self.workspace.data_dir(),
            &key,
        ) {
            Ok(rules) => {
                self.project_permissions = rules;
            }
            Err(err) => self.push_toast(crate::notifications::ToastTone::Error, err),
        }
    }

    pub(crate) fn refresh_cli_install_status(&mut self) {
        self.cli_installed = std::env::current_exe()
            .ok()
            .zip(selt_runtime::cli_install::default_cli_target_path())
            .is_some_and(|(exe, target)| {
                selt_runtime::cli_install::is_cli_installed(&target, &exe)
            });
    }

    pub(crate) fn install_cli_command(&mut self) {
        let Ok(exe) = std::env::current_exe() else {
            self.push_toast(
                crate::notifications::ToastTone::Error,
                "Could not locate running selt binary",
            );
            return;
        };
        let Some(target) = selt_runtime::cli_install::default_cli_target_path() else {
            self.push_toast(
                crate::notifications::ToastTone::Error,
                "HOME directory not set",
            );
            return;
        };
        match selt_runtime::cli_install::install_cli_symlink(&exe, &target) {
            Ok(path) => {
                self.cli_installed = true;
                self.push_success_toast(format!("Installed CLI at {}", path.display()));
            }
            Err(err) => {
                self.push_toast(
                    crate::notifications::ToastTone::Error,
                    format!("CLI install failed: {err}"),
                );
            }
        }
    }

    pub(crate) fn uninstall_cli_command(&mut self) {
        let Some(target) = selt_runtime::cli_install::default_cli_target_path() else {
            self.push_toast(
                crate::notifications::ToastTone::Error,
                "HOME directory not set",
            );
            return;
        };
        match selt_runtime::cli_install::uninstall_cli_symlink(&target) {
            Ok(removed) => {
                self.cli_installed = false;
                let msg = if removed {
                    format!("Removed CLI symlink at {}", target.display())
                } else {
                    "CLI symlink was not installed".to_string()
                };
                if removed {
                    self.push_success_toast(msg);
                } else {
                    self.push_info_toast(msg);
                }
            }
            Err(err) => {
                self.push_toast(
                    crate::notifications::ToastTone::Error,
                    format!("CLI uninstall failed: {err}"),
                );
            }
        }
    }

    pub(crate) fn prune_old_sessions_command(&mut self) {
        let sessions_root = self.sessions_root_for_active_project();
        let mut active = self.roster.all_rostered_session_ids();
        for t in &self.terminals.tabs {
            if let selt_terminal::state::TerminalTabKind::Agent {
                session_id: Some(sid),
                ..
            } = &t.kind
            {
                active.insert(sid.clone());
            }
        }
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let policy = selt_runtime::session_retention::RetentionPolicy::default();
        if self.bg_wake.is_some() {
            let rx = crate::bg_ops::AsyncSearchHub::dispatch_retention_prune(
                sessions_root,
                active,
                policy,
                now_ms,
                self.bg_wake.clone(),
            );
            self.worldlines_ui.bg_retention_rx = Some(rx);
            self.push_info_toast("Pruning old sessions in background…");
        } else {
            let rep = selt_runtime::session_retention::prune_old_sessions(
                &sessions_root,
                &active,
                &policy,
                now_ms,
            );
            self.notify_retention_report(&rep);
        }
    }

    pub(crate) fn notify_retention_report(
        &mut self,
        rep: &selt_runtime::session_retention::RetentionReport,
    ) {
        if rep.pruned > 0 {
            let reclaimed = if rep.reclaimed_bytes < 1024 {
                format!("{} B", rep.reclaimed_bytes)
            } else {
                format!("{} KB", rep.reclaimed_bytes / 1024)
            };
            self.push_success_toast(format!(
                "Pruned {} old session(s) ({reclaimed} reclaimed)",
                rep.pruned
            ));
        } else {
            self.push_info_toast(format!("No old sessions to prune ({} kept)", rep.kept));
        }
    }

    pub(crate) fn clear_all_browser_data_command(&mut self) {
        self.confirm_clear_browser_data = false;
        let _ = self.poll_bg_preview_rpc();
        if self.bg_clear_browser_data.is_some() || self.guard_preview_busy() {
            return;
        }
        let pending_handoffs: Vec<_> = self.pending_cli_handoffs.drain().collect();
        self.previews.close_all_sessions();
        for (pid, waiters) in pending_handoffs {
            for (_, waiter_tx) in waiters {
                let _ = waiter_tx.send(selt_runtime::cli_server::CliControlResponse::ok_data(
                    serde_json::json!({
                        "previewId": pid,
                        "decision": "cancel",
                        "reason": "browser data cleared",
                        "openTabs": [],
                    }),
                ));
            }
        }
        let _ = self.sync_preview_pixels();
        self.preview_errors_open = false;
        self.preview_confirm_clear_site = None;
        self.preview_inspect_drag = None;
        self.preview_expanded_log = None;
        self.preview_wheel_accum = [0.0, 0.0];
        if self.right_pane == crate::app::RightPane::Preview {
            self.close_right_pane_completely();
        }
        for ui in self.project_ui.values_mut() {
            if ui.right_pane == crate::app::RightPane::Preview {
                ui.right_pane = crate::app::RightPane::None;
            }
            ui.preview_errors_open = false;
        }
        self.save_layout_prefs();
        let cache_dir = self.previews.cache_dir().to_path_buf();
        if let Some(wake) = self.bg_wake.clone() {
            let (tx, rx) = std::sync::mpsc::channel();
            self.bg_clear_browser_data = Some(rx);
            let _ = std::thread::Builder::new()
                .name("selt-clear-browser-data".into())
                .spawn(move || {
                    let res = selt_runtime::preview::manager::wipe_preview_browser_data(&cache_dir);
                    let _ = tx.send(res);
                    wake();
                });
        } else {
            let res = selt_runtime::preview::manager::wipe_preview_browser_data(&cache_dir);
            self.notify_clear_browser_data_result(res);
        }
    }

    pub(crate) fn notify_clear_browser_data_result(&mut self, res: Result<u64, String>) {
        match res {
            Ok(bytes) if bytes >= 1024 * 1024 => {
                let mb = (bytes as f64) / (1024.0 * 1024.0);
                self.push_success_toast(format!(
                    "Cleared browser cookies & site data ({mb:.1} MB reclaimed)"
                ));
            }
            Ok(bytes) if bytes >= 1024 => {
                self.push_success_toast(format!(
                    "Cleared browser cookies & site data ({} KB reclaimed)",
                    bytes / 1024
                ));
            }
            Ok(_) => {
                self.push_success_toast("Cleared browser cookies & site data");
            }
            Err(err) => {
                self.push_toast(
                    crate::notifications::ToastTone::Error,
                    format!("Failed to clear browser data: {err}"),
                );
            }
        }
    }
}
