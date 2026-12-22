//! Tab body builders for the Mineral Precision Settings modal.

use rune::tok::{TextStyle, radius, type_};
use rune::{Align, El, Tx, col, el, row, spacer, text, text_input};
use selt_editor::kit::{SeltPalette, code_font_family};
use selt_runtime::app_update::AppUpdateState;
use selt_runtime::os_notify::{OsNotificationPermission, os_notification_status};
use selt_shared::commands::{COMMAND_DEFINITIONS, CommandCategory};
use selt_shared::permissions::{AgentPermissionMode, PermissionRuleKind};
use selt_shared::preferences::{CODE_FONT_FAMILIES, ThemeId};
use selt_terminal::state::TerminalLayout;

use crate::app::AppState;
use crate::palette_view::format_shortcut;
use crate::settings::{
    choice_pill, group_label, grouped_list, section_heading, stepper_row, switch_row, theme_card,
};

fn layout_key(layout: TerminalLayout) -> &'static str {
    match layout {
        TerminalLayout::Left => "layout-left",
        TerminalLayout::Right => "layout-right",
        TerminalLayout::Top => "layout-top",
        TerminalLayout::Bottom => "layout-bottom",
    }
}

fn layout_glyph(layout: TerminalLayout) -> &'static str {
    match layout {
        TerminalLayout::Left => "◧",
        TerminalLayout::Right => "◨",
        TerminalLayout::Top => "⬒",
        TerminalLayout::Bottom => "⬓",
    }
}

fn category_heading(cat: CommandCategory) -> &'static str {
    match cat {
        CommandCategory::File => "FILE",
        CommandCategory::Edit => "EDIT",
        CommandCategory::Terminal => "TERMINAL",
        CommandCategory::View => "VIEW",
        CommandCategory::Settings => "SETTINGS",
    }
}

pub(crate) fn general_tab(state: &AppState, p: SeltPalette) -> El {
    let theme_cards = ThemeId::ALL
        .chunks(2)
        .fold(col().w_full().gap(8.0), |grid, pair| {
            let mut r = row().w_full().gap(8.0);
            for &id in pair {
                r = r.child(theme_card(id, state.prefs.theme == id, p));
            }
            if pair.len() < 2 {
                r = r.child(el().grow(1.0).min_w(0.0));
            }
            grid.child(r)
        });

    let layout_pills = [
        TerminalLayout::Left,
        TerminalLayout::Right,
        TerminalLayout::Top,
        TerminalLayout::Bottom,
    ]
    .into_iter()
    .fold(row().w_full().gap(6.0).flex_wrap(), |r, lay| {
        let active = state.terminals.layout == lay;
        let label = format!("{} {}", layout_glyph(lay), lay.label());
        r.child(choice_pill(
            layout_key(lay).to_string(),
            &label,
            TextStyle::new(11.5, 500.0),
            active,
            p,
            move |s, _| s.set_terminal_layout(lay),
        ))
    });

    let font_pills = CODE_FONT_FAMILIES.iter().enumerate().fold(
        row().w_full().gap(6.0).flex_wrap(),
        |r, (idx, family)| {
            let label = if family.is_empty() {
                "System Mono"
            } else {
                *family
            };
            let fam = (*family).to_string();
            let style = TextStyle::new(11.5, 500.0).family(code_font_family(family));
            r.child(choice_pill(
                format!("settings-font-{idx}"),
                label,
                style,
                state.prefs.font_family == *family,
                p,
                move |s, _| {
                    let next = fam.clone();
                    s.update_prefs(|prefs| prefs.font_family = next);
                },
            ))
        },
    );

    col()
        .key("settings-tab-body-general")
        .w_full()
        .gap(18.0)
        .child(section_heading(
            "General",
            "Theme, workbench split position, and shared code font family.",
            p,
        ))
        .child(
            col()
                .key("settings-theme-section")
                .w_full()
                .gap(8.0)
                .child(group_label("THEME", p))
                .child(theme_cards),
        )
        .child(
            col()
                .key("settings-layout-section")
                .w_full()
                .gap(8.0)
                .child(group_label("TERMINAL LAYOUT", p))
                .child(layout_pills),
        )
        .child(
            col()
                .key("settings-font-section")
                .w_full()
                .gap(8.0)
                .child(group_label("CODE FONT FAMILY", p))
                .child(font_pills),
        )
        .child(
            col()
                .key("settings-cli-section")
                .w_full()
                .gap(8.0)
                .child(group_label("COMMAND LINE", p))
                .child(grouped_list(
                    "settings-cli-group",
                    vec![
                        row()
                            .key("settings-cli-row")
                            .w_full()
                            .px(14.0)
                            .py(10.0)
                            .center_y()
                            .justify_between()
                            .gap(12.0)
                            .child(
                                col()
                                    .grow(1.0)
                                    .min_w(0.0)
                                    .gap(2.0)
                                    .child(
                                        text("selt CLI in PATH")
                                            .font(TextStyle::new(12.5, 500.0))
                                            .color(p.text),
                                    )
                                    .child(
                                        text(if state.cli_installed {
                                            "Installed in ~/.local/bin/selt"
                                        } else {
                                            "Link the running binary to ~/.local/bin/selt"
                                        })
                                        .font(TextStyle::new(11.0, 400.0))
                                        .color(p.text_dim),
                                    ),
                            )
                            .child(if state.cli_installed {
                                choice_pill(
                                    "settings-cli-uninstall".to_string(),
                                    "Uninstall CLI",
                                    TextStyle::new(11.5, 500.0),
                                    false,
                                    p,
                                    |s, _| s.uninstall_cli_command(),
                                )
                            } else {
                                choice_pill(
                                    "settings-cli-install".to_string(),
                                    "Install CLI",
                                    TextStyle::new(11.5, 500.0),
                                    true,
                                    p,
                                    |s, _| s.install_cli_command(),
                                )
                            }),
                    ],
                    p,
                )),
        )
        .child(web_preview_settings_section(state, p))
        .child(updates_settings_section(state, p))
}

fn web_preview_settings_section(state: &AppState, p: SeltPalette) -> El {
    let controls = if state.bg_clear_browser_data.is_some() {
        el().key("settings-clear-browser-data-busy")
            .h(26.0)
            .px(11.0)
            .shrink_by(0.0)
            .center()
            .radius(radius::SM)
            .fill(p.bg_raised)
            .child(
                text("Clearing…")
                    .font(TextStyle::new(11.5, 500.0))
                    .color(p.text_dim),
            )
    } else if state.confirm_clear_browser_data {
        row()
            .key("settings-clear-browser-confirm")
            .shrink_by(0.0)
            .center_y()
            .gap(6.0)
            .child(choice_pill(
                "settings-clear-browser-data-cancel".to_string(),
                "Cancel",
                TextStyle::new(11.5, 500.0),
                false,
                p,
                |s, tx| {
                    tx.instant();
                    s.confirm_clear_browser_data = false;
                },
            ))
            .child(
                el().key("settings-clear-browser-data-confirm")
                    .role("button")
                    .label("Confirm clear all browser data")
                    .focusable(true)
                    .h(26.0)
                    .px(11.0)
                    .shrink_by(0.0)
                    .center()
                    .radius(radius::SM)
                    .cursor(rune::Cursor::Pointer)
                    .fill(p.red)
                    .hover(p.red.alpha(0.88))
                    .on_press(|s: &mut AppState, tx: &mut Tx| {
                        tx.instant();
                        s.clear_all_browser_data_command();
                    })
                    .child(
                        text("Confirm Clear")
                            .font(TextStyle::new(11.5, 600.0))
                            .color(p.on_accent)
                            .a11y_hidden(),
                    ),
            )
    } else {
        choice_pill(
            "settings-clear-browser-data".to_string(),
            "Clear Browser Data",
            TextStyle::new(11.5, 500.0),
            false,
            p,
            |s, tx| {
                tx.instant();
                s.confirm_clear_browser_data = true;
            },
        )
    };

    col()
        .key("settings-web-preview-section")
        .w_full()
        .gap(8.0)
        .child(group_label("WEB PREVIEW", p))
        .child(grouped_list(
            "settings-web-preview-group",
            vec![
                row()
                    .key("settings-web-preview-row")
                    .w_full()
                    .px(14.0)
                    .py(10.0)
                    .center_y()
                    .justify_between()
                    .gap(12.0)
                    .instant_changes()
                    .child(
                        col()
                            .grow(1.0)
                            .shrink_by(1.0)
                            .min_w(0.0)
                            .gap(2.0)
                            .child(
                                text("Browser cookies & site data")
                                    .font(TextStyle::new(12.5, 500.0))
                                    .color(p.text),
                            )
                            .child(
                                text("Shared across projects and restarts. Use Private on a tab to isolate.")
                                    .key("settings-web-preview-subtitle")
                                    .w_full()
                                    .min_w(0.0)
                                    .wrap_anywhere()
                                    .font(TextStyle::new(11.0, 400.0))
                                    .color(p.text_dim),
                            ),
                    )
                    .child(controls),
            ],
            p,
        ))
}

fn updates_settings_section(state: &AppState, p: SeltPalette) -> El {
    let summary = crate::app_update_ui::app_update_status_summary(&state.app_update_state);
    let version = state.app_updater.current_version();
    let action_btn = match &state.app_update_state {
        AppUpdateState::Ready { version: next } => choice_pill(
            "settings-update-restart".to_string(),
            &format!("Restart to v{next}"),
            TextStyle::new(11.5, 600.0),
            true,
            p,
            |s, tx| s.request_install_app_update(tx),
        ),
        AppUpdateState::Checking
        | AppUpdateState::Available { .. }
        | AppUpdateState::Downloading { .. } => el()
            .key("settings-update-busy")
            .h(26.0)
            .px(11.0)
            .shrink_by(0.0)
            .center()
            .radius(radius::SM)
            .fill(p.bg_raised)
            .child(
                text(match &state.app_update_state {
                    AppUpdateState::Checking => "Checking…".to_string(),
                    AppUpdateState::Available { .. } => "Preparing…".to_string(),
                    AppUpdateState::Downloading { percent, .. } => {
                        format!("Downloading {percent}%")
                    }
                    _ => String::new(),
                })
                .font(TextStyle::new(11.5, 500.0))
                .color(p.text_dim),
            ),
        AppUpdateState::Disabled => el()
            .key("settings-update-disabled")
            .h(26.0)
            .px(11.0)
            .shrink_by(0.0)
            .center()
            .radius(radius::SM)
            .fill(p.bg_raised)
            .child(
                text("Packaged only")
                    .font(TextStyle::new(11.5, 500.0))
                    .color(p.text_dim),
            ),
        AppUpdateState::Current | AppUpdateState::Error { .. } => choice_pill(
            "settings-update-check".to_string(),
            if matches!(state.app_update_state, AppUpdateState::Error { .. }) {
                "Retry update"
            } else {
                "Check for Updates"
            },
            TextStyle::new(11.5, 500.0),
            false,
            p,
            |s, _| s.check_for_updates_command(),
        ),
    };

    col()
        .key("settings-updates-section")
        .w_full()
        .gap(8.0)
        .child(group_label("UPDATES", p))
        .child(grouped_list(
            "settings-updates-group",
            vec![
                row()
                    .key("settings-updates-row")
                    .w_full()
                    .px(14.0)
                    .py(10.0)
                    .center_y()
                    .justify_between()
                    .gap(12.0)
                    .child(
                        col()
                            .grow(1.0)
                            .min_w(0.0)
                            .gap(2.0)
                            .child(
                                text(format!("Selt v{version}"))
                                    .font(TextStyle::new(12.5, 500.0))
                                    .color(p.text),
                            )
                            .child(
                                text(summary)
                                    .w_full()
                                    .min_w(0.0)
                                    .wrap_anywhere()
                                    .font(TextStyle::new(11.0, 400.0))
                                    .color(match state.app_update_state {
                                        AppUpdateState::Ready { .. } => p.accent,
                                        AppUpdateState::Error { .. } => p.red,
                                        _ => p.text_dim,
                                    }),
                            ),
                    )
                    .child(action_btn),
            ],
            p,
        ))
}

pub(crate) fn editor_terminal_tab(state: &AppState, p: SeltPalette) -> El {
    col()
        .key("settings-tab-body-editor")
        .w_full()
        .gap(18.0)
        .child(section_heading(
            "Editor & Terminal",
            "Adjust live text sizing and editor buffer ergonomics.",
            p,
        ))
        .child(
            col()
                .key("settings-typography-section")
                .w_full()
                .gap(8.0)
                .child(group_label("TYPOGRAPHY", p))
                .child(grouped_list(
                    "settings-typography-group",
                    vec![
                        stepper_row(
                            "Editor Font Size",
                            "Applies immediately across open code editors",
                            state.prefs.editor_font_size,
                            ["settings-editor-font-dec", "settings-editor-font-inc"],
                            p,
                            |s, _| {
                                s.update_prefs(|prefs| {
                                    prefs.editor_font_size =
                                        prefs.editor_font_size.saturating_sub(1).max(10);
                                });
                            },
                            |s, _| {
                                s.update_prefs(|prefs| {
                                    prefs.editor_font_size = (prefs.editor_font_size + 1).min(20);
                                });
                            },
                        ),
                        stepper_row(
                            "Terminal Font Size",
                            "Resizes active PTY grid dimensions automatically",
                            state.prefs.terminal_font_size,
                            ["settings-terminal-font-dec", "settings-terminal-font-inc"],
                            p,
                            |s, _| {
                                s.update_prefs(|prefs| {
                                    prefs.terminal_font_size =
                                        prefs.terminal_font_size.saturating_sub(1).max(10);
                                });
                            },
                            |s, _| {
                                s.update_prefs(|prefs| {
                                    prefs.terminal_font_size =
                                        (prefs.terminal_font_size + 1).min(20);
                                });
                            },
                        ),
                    ],
                    p,
                )),
        )
        .child(
            col()
                .key("settings-editor-surface-section")
                .w_full()
                .gap(8.0)
                .child(group_label("EDITOR SURFACE", p))
                .child(grouped_list(
                    "settings-editor-surface-group",
                    vec![
                        switch_row(
                            "settings-toggle-word-wrap",
                            "Word Wrap",
                            "Wrap long lines inside the code editor",
                            state.prefs.word_wrap,
                            p,
                            |s, _| s.update_prefs(|prefs| prefs.word_wrap = !prefs.word_wrap),
                        ),
                        switch_row(
                            "settings-toggle-minimap",
                            "Minimap",
                            "Show overview minimap beside active code buffers",
                            state.prefs.minimap,
                            p,
                            |s, _| s.update_prefs(|prefs| prefs.minimap = !prefs.minimap),
                        ),
                    ],
                    p,
                )),
        )
}

fn os_notification_status_card(p: SeltPalette) -> El {
    let status = os_notification_status();
    let (dot_color, headline, default_detail) = match status.permission {
        OsNotificationPermission::Authorized => (
            p.green,
            "System notifications enabled",
            "Selt can deliver native system banners.",
        ),
        OsNotificationPermission::NotDetermined => (
            p.yellow,
            "System notifications not enabled",
            "Grant permission so Selt can show native banners.",
        ),
        OsNotificationPermission::Denied => (
            p.red,
            "System notifications blocked",
            "Enable Selt in System Settings -> Notifications.",
        ),
        OsNotificationPermission::Unbundled => (
            p.text_dim,
            "System notifications unavailable",
            "Only available when running from the packaged Selt.app bundle.",
        ),
        OsNotificationPermission::Unknown => (
            p.text_dim,
            "Checking system notifications...",
            "Querying OS notification permission status.",
        ),
    };

    let (detail_text, detail_color) = if let Some(err) = status.last_error.as_deref() {
        (err.to_string(), p.red)
    } else {
        (default_detail.to_string(), p.text_dim)
    };

    let mut actions = row()
        .key("settings-notify-actions")
        .center_y()
        .gap(6.0)
        .shrink_by(0.0);
    if status.permission == OsNotificationPermission::NotDetermined {
        actions = actions.child(choice_pill(
            "settings-notify-enable".to_string(),
            "Enable",
            TextStyle::new(11.0, 500.0),
            true,
            p,
            |_, _| {
                selt_runtime::os_notify::request_os_notification_permission();
            },
        ));
    }
    if let Some(err) = status.last_error.as_deref() {
        actions = actions.child(crate::copy_button::copy_icon_button::<AppState>(
            "settings-notify-error-copy",
            "Copy notification error",
            err.to_string(),
            p,
        ));
    }
    if status.permission == OsNotificationPermission::Denied || status.last_error.is_some() {
        actions = actions.child(choice_pill(
            "settings-notify-open-os".to_string(),
            "System Settings",
            TextStyle::new(11.0, 500.0),
            false,
            p,
            |_, _| {
                selt_runtime::os_notify::open_os_notification_settings();
            },
        ));
    }
    if status.permission != OsNotificationPermission::Unbundled {
        actions = actions.child(choice_pill(
            "settings-notify-test".to_string(),
            "Test",
            TextStyle::new(11.0, 500.0),
            false,
            p,
            |_, _| {
                selt_runtime::os_notify::send_os_notification(
                    "Selt",
                    "System notifications are working.",
                    None,
                    None,
                );
            },
        ));
    }

    row()
        .key("settings-notify-status-card")
        .w_full()
        .px(14.0)
        .py(10.0)
        .center_y()
        .gap(10.0)
        .child(
            el().w(7.0)
                .h(7.0)
                .radius(3.5)
                .shrink_by(0.0)
                .fill(dot_color),
        )
        .child(
            col()
                .grow(1.0)
                .shrink_by(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(headline)
                        .font(TextStyle::new(12.5, 500.0))
                        .color(p.text),
                )
                .child(
                    text(detail_text)
                        .key("settings-notify-status-detail")
                        .w_full()
                        .min_w(0.0)
                        .wrap_anywhere()
                        .font(TextStyle::new(11.0, 400.0))
                        .color(detail_color),
                ),
        )
        .child(actions)
}

pub(crate) fn agent_alerts_tab(state: &AppState, p: SeltPalette) -> El {
    let perm_pills = [
        (AgentPermissionMode::Ask, "settings-perm-ask", "Ask"),
        (
            AgentPermissionMode::Dangerous,
            "settings-perm-dangerous",
            "Dangerous",
        ),
        (
            AgentPermissionMode::Always,
            "settings-perm-always",
            "Always",
        ),
    ]
    .into_iter()
    .fold(row().w_full().gap(6.0), |r, (mode, key, label)| {
        r.child(choice_pill(
            key.to_string(),
            label,
            TextStyle::new(11.5, 500.0),
            state.prefs.default_permissions == mode,
            p,
            move |s, _| s.update_prefs(|prefs| prefs.default_permissions = mode),
        ))
    });

    let mono = TextStyle::new(11.0, 500.0).mono();
    let mut rules_box = col()
        .key("settings-perm-rules-box")
        .w_full()
        .gap(8.0)
        .padding(14.0)
        .radius(radius::MD)
        .continuous_corners()
        .clip_rounded(radius::MD)
        .fill(p.bg_panel)
        .border(1.0, p.border.alpha(0.55));
    let total_rules = state.project_permissions.bash_allow.len()
        + state.project_permissions.mcp_allow.len()
        + state.project_permissions.preview_origins.len();
    let clear_btn = {
        let btn = el()
            .key("perm-clear-all")
            .role("button")
            .label("Clear all project permission rules")
            .focusable(total_rules > 0)
            .h(22.0)
            .px(8.0)
            .shrink_by(0.0)
            .center()
            .radius(radius::SM)
            .fill(if total_rules > 0 {
                p.red.alpha(0.12)
            } else {
                p.bg_raised
            })
            .child(
                text("Clear all")
                    .font(type_::LABEL)
                    .color(if total_rules > 0 {
                        p.red
                    } else {
                        p.text_dim.alpha(0.55)
                    })
                    .a11y_hidden(),
            );
        if total_rules > 0 {
            btn.cursor(rune::Cursor::Pointer)
                .hover(p.red.alpha(0.20))
                .on_press(|s: &mut AppState| s.clear_active_project_permissions())
        } else {
            btn
        }
    };
    rules_box = rules_box.child(
        row()
            .w_full()
            .center_y()
            .justify_between()
            .child(group_label("SAVED PROJECT ALLOW RULES", p))
            .child(clear_btn),
    );
    let kind_pills = row()
        .w_full()
        .gap(6.0)
        .child(choice_pill(
            "perm-kind-bash".into(),
            "Bash prefix",
            TextStyle::new(11.0, 500.0),
            state.perm_rule_kind == PermissionRuleKind::Bash,
            p,
            |s, _| s.perm_rule_kind = PermissionRuleKind::Bash,
        ))
        .child(choice_pill(
            "perm-kind-mcp".into(),
            "MCP tool",
            TextStyle::new(11.0, 500.0),
            state.perm_rule_kind == PermissionRuleKind::Mcp,
            p,
            |s, _| s.perm_rule_kind = PermissionRuleKind::Mcp,
        ))
        .child(choice_pill(
            "perm-kind-preview".into(),
            "Preview origin",
            TextStyle::new(11.0, 500.0),
            state.perm_rule_kind == PermissionRuleKind::Preview,
            p,
            |s, _| s.perm_rule_kind = PermissionRuleKind::Preview,
        ));
    let rule_ph = match state.perm_rule_kind {
        PermissionRuleKind::Bash => "e.g. cargo test",
        PermissionRuleKind::Mcp => "e.g. github/list_issues",
        PermissionRuleKind::Preview => "e.g. https://staging.example.com",
    };
    rules_box = rules_box.child(kind_pills).child(
        row()
            .w_full()
            .center_y()
            .gap(6.0)
            .child(
                text_input(&state.perm_rule_input, mono)
                    .key("perm-add-input")
                    .label("New permission allow rule")
                    .single_line()
                    .align_y(Align::Center)
                    .grow(1.0)
                    .min_w(120.0)
                    .h(28.0)
                    .px(10.0)
                    .radius(radius::SM)
                    .fill(p.bg)
                    .border(1.0, p.border.alpha(0.55))
                    .color(p.text)
                    .placeholder(rule_ph, p.text_dim)
                    .on_edit(|s: &mut AppState| &mut s.perm_rule_input)
                    .on_submit(|s: &mut AppState, _| s.add_active_project_permission_rule()),
            )
            .child(
                el().key("perm-add-btn")
                    .role("button")
                    .label("Add permission rule")
                    .focusable(true)
                    .h(28.0)
                    .px(10.0)
                    .shrink_by(0.0)
                    .center()
                    .radius(radius::SM)
                    .cursor(rune::Cursor::Pointer)
                    .fill(p.accent.alpha(0.14))
                    .hover(p.accent.alpha(0.22))
                    .on_press(|s: &mut AppState| s.add_active_project_permission_rule())
                    .child(
                        text("+ Add")
                            .font(type_::LABEL)
                            .color(p.accent)
                            .a11y_hidden(),
                    ),
            ),
    );
    if total_rules == 0 {
        rules_box = rules_box.child(
            text("No saved allow rules for this project.")
                .key("settings-perm-empty")
                .font(type_::BODY)
                .color(p.text_dim),
        );
    } else {
        let mut idx = 0usize;
        for (kind, tag, items) in [
            (
                PermissionRuleKind::Bash,
                "bash",
                &state.project_permissions.bash_allow,
            ),
            (
                PermissionRuleKind::Mcp,
                "mcp",
                &state.project_permissions.mcp_allow,
            ),
            (
                PermissionRuleKind::Preview,
                "preview",
                &state.project_permissions.preview_origins,
            ),
        ] {
            for rule in items {
                let rule_val = rule.clone();
                let display = if kind == PermissionRuleKind::Bash {
                    format!("{rule} *")
                } else {
                    rule.clone()
                };
                rules_box = rules_box.child(
                    row()
                        .key(format!("perm-rule-{idx}"))
                        .w_full()
                        .px(8.0)
                        .py(4.0)
                        .center_y()
                        .gap(8.0)
                        .radius(radius::SM)
                        .fill(p.bg_raised)
                        .child(text(tag).font(mono).color(p.accent))
                        .child(text(display).font(mono).color(p.text).truncate())
                        .child(spacer())
                        .child(
                            el().key(format!("perm-remove-{idx}"))
                                .role("button")
                                .label(format!("Remove rule {rule}"))
                                .focusable(true)
                                .h(20.0)
                                .px(6.0)
                                .center()
                                .radius(4.0)
                                .hover(p.bg_hover)
                                .on_press(move |s: &mut AppState| {
                                    s.remove_active_project_permission_rule(kind, &rule_val);
                                })
                                .child(
                                    text("Remove").font(type_::LABEL).color(p.red).a11y_hidden(),
                                ),
                        ),
                );
                idx += 1;
            }
        }
    }

    col()
        .key("settings-tab-body-agent")
        .w_full()
        .gap(18.0)
        .child(section_heading(
            "Agent & Alerts",
            "Models, permissions, allow rules, saved memories, notifications, and alert sounds.",
            p,
        ))
        .child(crate::settings_models::agent_models_section(state, p))
        .child(
            col()
                .key("settings-default-perms-section")
                .w_full()
                .gap(8.0)
                .child(group_label("DEFAULT PERMISSIONS", p))
                .child(perm_pills),
        )
        .child(rules_box)
        .child(
            col()
                .key("settings-agent-behavior-section")
                .w_full()
                .gap(8.0)
                .child(group_label("AGENT BEHAVIOR", p))
                .child(grouped_list(
                    "settings-agent-behavior-group",
                    vec![
                        switch_row(
                            "settings-toggle-thinking",
                            "Show thinking blocks",
                            "Show agent reasoning summaries in Agent TUI sessions",
                            state.prefs.show_thinking,
                            p,
                            |s, _| {
                                s.update_prefs(|prefs| prefs.show_thinking = !prefs.show_thinking);
                                s.terminals.send_thinking_toggle(s.prefs.show_thinking);
                            },
                        ),
                        switch_row(
                            "settings-toggle-auto-open",
                            "Auto-open agent edited files",
                            "Open files modified by agents in the active editor pane",
                            state.prefs.auto_open_agent_files,
                            p,
                            |s, _| {
                                s.update_prefs(|prefs| {
                                    prefs.auto_open_agent_files = !prefs.auto_open_agent_files;
                                });
                            },
                        ),
                    ],
                    p,
                )),
        )
        .child(crate::settings_memories::agent_memories_section(state, p))
        .child(
            col()
                .key("settings-notifications-section")
                .w_full()
                .gap(8.0)
                .child(group_label("NOTIFICATIONS", p))
                .child(grouped_list(
                    "settings-notifications-group",
                    vec![
                        os_notification_status_card(p),
                        switch_row(
                            "settings-toggle-notify-blocked",
                            "Notify when blocked",
                            "System & in-app alert when an agent is blocked, fails, or needs approval/handoff",
                            state.prefs.notify_on_blocked,
                            p,
                            |s, _| {
                                s.update_prefs(|prefs| {
                                    prefs.notify_on_blocked = !prefs.notify_on_blocked
                                });
                            },
                        ),
                        switch_row(
                            "settings-toggle-notify-verify",
                            "Notify on verify result",
                            "System & in-app alert when background checks fail or time out",
                            state.prefs.notify_on_verify,
                            p,
                            |s, _| {
                                s.update_prefs(|prefs| {
                                    prefs.notify_on_verify = !prefs.notify_on_verify
                                });
                            },
                        ),
                        switch_row(
                            "settings-toggle-notify-done",
                            "Notify on task done",
                            "System & in-app alert when a background agent turn finishes",
                            state.prefs.notify_on_task_done,
                            p,
                            |s, _| {
                                s.update_prefs(|prefs| {
                                    prefs.notify_on_task_done = !prefs.notify_on_task_done;
                                });
                            },
                        ),
                        switch_row(
                            "settings-toggle-notify-unfocused",
                            "Only notify when unfocused",
                            "Suppress OS banners while Selt is focused (in-app alerts still show for background tabs)",
                            state.prefs.notify_only_when_unfocused,
                            p,
                            |s, _| {
                                s.update_prefs(|prefs| {
                                    prefs.notify_only_when_unfocused =
                                        !prefs.notify_only_when_unfocused;
                                });
                            },
                        ),
                    ],
                    p,
                )),
        )
        .child(crate::settings_sounds::sound_alerts_section(state, p))
}

pub(crate) fn shortcuts_tab(state: &AppState, p: SeltPalette) -> El {
    let mono = TextStyle::new(11.0, 500.0).mono();
    let categories = [
        CommandCategory::File,
        CommandCategory::Edit,
        CommandCategory::Terminal,
        CommandCategory::View,
        CommandCategory::Settings,
    ];
    let header = row()
        .key("settings-shortcuts-header")
        .w_full()
        .center_y()
        .justify_between()
        .gap(10.0)
        .child(section_heading(
            "Keyboard Shortcuts",
            "Click any binding to record a new key chord; Backspace clears, Esc cancels.",
            p,
        ))
        .child(
            el().key("shortcut-restore-defaults")
                .role("button")
                .label("Restore default shortcuts")
                .focusable(true)
                .h(26.0)
                .px(10.0)
                .shrink_by(0.0)
                .center()
                .radius(radius::SM)
                .cursor(rune::Cursor::Pointer)
                .fill(p.bg_raised)
                .hover(p.bg_hover)
                .on_press(|s: &mut AppState| crate::shortcuts::restore_default_shortcuts(s))
                .child(
                    text("Restore defaults")
                        .font(TextStyle::new(11.0, 500.0))
                        .color(p.text_dim)
                        .a11y_hidden(),
                ),
        );

    let mut root = col()
        .key("settings-tab-body-shortcuts")
        .w_full()
        .gap(16.0)
        .child(header);
    if let Some(msg) = &state.shortcut_recorder.feedback {
        root = root.child(
            el().key("shortcut-recorder-feedback")
                .w_full()
                .px(12.0)
                .py(8.0)
                .radius(radius::MD)
                .continuous_corners()
                .fill(p.accent.alpha(0.10))
                .border(1.0, p.accent.alpha(0.35))
                .child(text(msg.clone()).font(mono).color(p.accent)),
        );
    }

    for cat in categories {
        let mut cat_list = col()
            .w_full()
            .min_w(0.0)
            .radius(radius::MD)
            .continuous_corners()
            .clip_rounded(radius::MD)
            .fill(p.bg_panel)
            .border(1.0, p.border.alpha(0.55));
        let mut row_count = 0usize;
        for def in COMMAND_DEFINITIONS.iter().filter(|d| d.category == cat) {
            let cmd = def.command;
            let is_recording = state.shortcut_recorder.command.as_deref() == Some(cmd);
            let raw_sc = crate::shortcuts::effective_shortcut(&state.prefs, cmd);
            let display_sc = if is_recording {
                "Press a key…".to_string()
            } else if raw_sc.is_empty() {
                "—".to_string()
            } else {
                format_shortcut(raw_sc)
            };
            if row_count > 0 {
                cat_list = cat_list.child(
                    el().key(format!("shortcut-div-{cmd}"))
                        .w_full()
                        .h(1.0)
                        .fill(p.border.alpha(0.45)),
                );
            }
            cat_list = cat_list.child(
                row()
                    .key(format!("shortcut-row-{cmd}"))
                    .w_full()
                    .px(14.0)
                    .py(8.0)
                    .center_y()
                    .justify_between()
                    .gap(12.0)
                    .fill(if is_recording {
                        p.accent.alpha(0.05)
                    } else {
                        rune::Color::TRANSPARENT
                    })
                    .child(
                        col()
                            .grow(1.0)
                            .min_w(0.0)
                            .gap(1.0)
                            .child(
                                text(def.label)
                                    .font(TextStyle::new(12.5, 500.0))
                                    .color(p.text),
                            )
                            .child(
                                text(def.description)
                                    .font(TextStyle::new(11.0, 400.0))
                                    .color(p.text_dim)
                                    .truncate(),
                            ),
                    )
                    .child(
                        el().key(format!("shortcut-bind-{cmd}"))
                            .role("button")
                            .label(format!("Bind shortcut for {}", def.label))
                            .focusable(true)
                            .h(22.0)
                            .px(8.0)
                            .shrink_by(0.0)
                            .center()
                            .radius(4.0)
                            .cursor(rune::Cursor::Pointer)
                            .fill(if is_recording {
                                p.accent.alpha(0.16)
                            } else {
                                p.bg_raised
                            })
                            .hover(if is_recording {
                                p.accent.alpha(0.22)
                            } else {
                                p.bg_hover
                            })
                            .on_press(move |s: &mut AppState| {
                                if s.shortcut_recorder.command.as_deref() == Some(cmd) {
                                    s.shortcut_recorder.command = None;
                                } else {
                                    s.shortcut_recorder.command = Some(cmd.to_string());
                                    s.shortcut_recorder.feedback = None;
                                }
                            })
                            .child(text(display_sc).font(mono).color(
                                if is_recording || !raw_sc.is_empty() {
                                    p.accent
                                } else {
                                    p.text_dim
                                },
                            )),
                    ),
            );
            row_count += 1;
        }
        if row_count > 0 {
            let group = col()
                .key(format!("settings-shortcut-cat-{}", category_heading(cat)))
                .w_full()
                .gap(8.0)
                .child(group_label(category_heading(cat), p))
                .child(cat_list);
            root = root.child(group);
        }
    }
    root
}
