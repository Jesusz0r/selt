//! Full Mineral Precision Settings modal backed by `AppPreferences` persistence.

use rune::tok::{TextStyle, radius, space, type_};
use rune::{Color, ColorScheme, El, ScrollSpec, Tx, col, el, row, spacer, text};
use selt_editor::kit::SeltPalette;
use selt_shared::commands::COMMAND_DEFINITIONS;
use selt_shared::permissions::AgentPermissionMode;
use selt_shared::preferences::{CODE_FONT_FAMILIES, ThemeId};
use selt_terminal::state::TerminalLayout;

use crate::app::AppState;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SettingsTab {
    #[default]
    General,
    EditorTerminal,
    AgentAlerts,
    Shortcuts,
}

impl SettingsTab {
    const ALL: [(Self, &'static str, &'static str); 4] = [
        (Self::General, "settings-tab-general", "General"),
        (
            Self::EditorTerminal,
            "settings-tab-editor",
            "Editor & Terminal",
        ),
        (Self::AgentAlerts, "settings-tab-agent", "Agent & Alerts"),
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

fn layout_key(layout: TerminalLayout) -> &'static str {
    match layout {
        TerminalLayout::Left => "layout-left",
        TerminalLayout::Right => "layout-right",
        TerminalLayout::Top => "layout-top",
        TerminalLayout::Bottom => "layout-bottom",
    }
}

fn choice_pill(
    key: String,
    label: &str,
    active: bool,
    p: SeltPalette,
    on_press: impl Fn(&mut AppState, &mut Tx) + 'static,
) -> El {
    el().key(key)
        .role("button")
        .label(label.to_string())
        .checked(active)
        .focusable(true)
        .h(26.0)
        .px(10.0)
        .center()
        .radius(radius::SM)
        .fill(if active { p.accent } else { p.bg_raised })
        .hover(if active { p.accent } else { p.bg_hover })
        .border(1.0, if active { p.accent } else { p.border })
        .on_press(on_press)
        .child(
            text(label.to_string())
                .font(TextStyle::new(11.5, 500.0))
                .color(if active { p.on_accent } else { p.text })
                .a11y_hidden(),
        )
}

fn switch_row(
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
        .padding(8.0)
        .center_y()
        .justify_between()
        .radius(radius::MD)
        .fill(p.bg_raised)
        .hover(p.bg_hover)
        .border(1.0, p.border)
        .on_press(on_toggle)
        .child(
            col()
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

fn stepper_row(
    title: &'static str,
    size_px: u8,
    dec_key: &'static str,
    inc_key: &'static str,
    p: SeltPalette,
    on_dec: impl Fn(&mut AppState, &mut Tx) + 'static,
    on_inc: impl Fn(&mut AppState, &mut Tx) + 'static,
) -> El {
    let btn = |key: &'static str, label: &'static str, disabled: bool| {
        el().key(key)
            .role("button")
            .label(format!("{title} {label}"))
            .focusable(!disabled)
            .size(26.0, 26.0)
            .center()
            .radius(radius::SM)
            .fill(p.bg)
            .hover(p.bg_hover)
            .border(1.0, p.border)
            .child(
                text(label)
                    .font(TextStyle::new(13.0, 600.0).mono())
                    .color(if disabled { p.text_dim } else { p.text })
                    .a11y_hidden(),
            )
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
        .padding(8.0)
        .center_y()
        .justify_between()
        .radius(radius::MD)
        .fill(p.bg_raised)
        .border(1.0, p.border)
        .child(text(title).font(TextStyle::new(12.0, 500.0)).color(p.text))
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

fn general_tab(state: &AppState, p: SeltPalette) -> El {
    let theme_pills =
        ThemeId::ALL
            .into_iter()
            .fold(row().w_full().gap(6.0).flex_wrap(), |r, id| {
                r.child(choice_pill(
                    theme_key(id).to_string(),
                    id.label(),
                    state.prefs.theme == id,
                    p,
                    move |s, tx| {
                        s.update_prefs(|prefs| prefs.theme = id);
                        tx.set_color_scheme(if id == ThemeId::Light {
                            ColorScheme::Light
                        } else {
                            ColorScheme::Dark
                        });
                    },
                ))
            });

    let layout_pills = [
        TerminalLayout::Left,
        TerminalLayout::Right,
        TerminalLayout::Top,
        TerminalLayout::Bottom,
    ]
    .into_iter()
    .fold(row().w_full().gap(6.0).flex_wrap(), |r, lay| {
        r.child(choice_pill(
            layout_key(lay).to_string(),
            lay.label(),
            state.terminals.layout == lay,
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
            r.child(choice_pill(
                format!("settings-font-{idx}"),
                label,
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
        .w_full()
        .gap(14.0)
        .child(
            col()
                .w_full()
                .gap(6.0)
                .child(text("THEME").font(type_::SECTION).color(p.text_dim))
                .child(theme_pills),
        )
        .child(
            col()
                .w_full()
                .gap(6.0)
                .child(
                    text("TERMINAL LAYOUT")
                        .font(type_::SECTION)
                        .color(p.text_dim),
                )
                .child(layout_pills),
        )
        .child(
            col()
                .w_full()
                .gap(6.0)
                .child(
                    text("CODE FONT FAMILY")
                        .font(type_::SECTION)
                        .color(p.text_dim),
                )
                .child(font_pills),
        )
}

fn editor_terminal_tab(state: &AppState, p: SeltPalette) -> El {
    col()
        .w_full()
        .gap(10.0)
        .child(stepper_row(
            "Editor Font Size",
            state.prefs.editor_font_size,
            "settings-editor-font-dec",
            "settings-editor-font-inc",
            p,
            |s, _| {
                s.update_prefs(|prefs| {
                    prefs.editor_font_size = prefs.editor_font_size.saturating_sub(1).max(10);
                });
            },
            |s, _| {
                s.update_prefs(|prefs| {
                    prefs.editor_font_size = (prefs.editor_font_size + 1).min(20);
                });
            },
        ))
        .child(stepper_row(
            "Terminal Font Size",
            state.prefs.terminal_font_size,
            "settings-terminal-font-dec",
            "settings-terminal-font-inc",
            p,
            |s, _| {
                s.update_prefs(|prefs| {
                    prefs.terminal_font_size = prefs.terminal_font_size.saturating_sub(1).max(10);
                });
            },
            |s, _| {
                s.update_prefs(|prefs| {
                    prefs.terminal_font_size = (prefs.terminal_font_size + 1).min(20);
                });
            },
        ))
        .child(switch_row(
            "settings-toggle-word-wrap",
            "Word Wrap",
            "Wrap long lines inside the code editor",
            state.prefs.word_wrap,
            p,
            |s, _| s.update_prefs(|prefs| prefs.word_wrap = !prefs.word_wrap),
        ))
        .child(switch_row(
            "settings-toggle-minimap",
            "Minimap",
            "Show overview minimap beside active code buffers",
            state.prefs.minimap,
            p,
            |s, _| s.update_prefs(|prefs| prefs.minimap = !prefs.minimap),
        ))
}

fn agent_alerts_tab(state: &AppState, p: SeltPalette) -> El {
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
            state.prefs.default_permissions == mode,
            p,
            move |s, _| s.update_prefs(|prefs| prefs.default_permissions = mode),
        ))
    });

    col()
        .w_full()
        .gap(8.0)
        .child(
            col()
                .w_full()
                .gap(6.0)
                .child(
                    text("DEFAULT PERMISSIONS")
                        .font(type_::SECTION)
                        .color(p.text_dim),
                )
                .child(perm_pills),
        )
        .child(switch_row(
            "settings-toggle-thinking",
            "Show thinking blocks",
            "Render agent reasoning summaries in timeline runs",
            state.prefs.show_thinking,
            p,
            |s, _| s.update_prefs(|prefs| prefs.show_thinking = !prefs.show_thinking),
        ))
        .child(switch_row(
            "settings-toggle-auto-open",
            "Auto-open agent edited files",
            "Open files modified by agents in the active editor pane",
            state.prefs.auto_open_agent_files,
            p,
            |s, _| {
                s.update_prefs(|prefs| prefs.auto_open_agent_files = !prefs.auto_open_agent_files);
            },
        ))
        .child(switch_row(
            "settings-toggle-notify-blocked",
            "Notify when blocked",
            "Raise attention alert when an agent waits on confirmation",
            state.prefs.notify_on_blocked,
            p,
            |s, _| s.update_prefs(|prefs| prefs.notify_on_blocked = !prefs.notify_on_blocked),
        ))
        .child(switch_row(
            "settings-toggle-notify-verify",
            "Notify on verify result",
            "Alert when background checks finish or fail",
            state.prefs.notify_on_verify,
            p,
            |s, _| s.update_prefs(|prefs| prefs.notify_on_verify = !prefs.notify_on_verify),
        ))
        .child(switch_row(
            "settings-toggle-notify-done",
            "Notify on task done",
            "Send alert when an agent turn settles cleanly",
            state.prefs.notify_on_task_done,
            p,
            |s, _| s.update_prefs(|prefs| prefs.notify_on_task_done = !prefs.notify_on_task_done),
        ))
        .child(switch_row(
            "settings-toggle-notify-unfocused",
            "Only notify when unfocused",
            "Suppress OS notifications while Selt is active",
            state.prefs.notify_only_when_unfocused,
            p,
            |s, _| {
                s.update_prefs(|prefs| {
                    prefs.notify_only_when_unfocused = !prefs.notify_only_when_unfocused;
                });
            },
        ))
}

fn shortcuts_tab(state: &AppState, p: SeltPalette) -> El {
    let mono = TextStyle::new(11.0, 500.0).mono();
    let mut list = col().w_full().gap(4.0);
    for def in COMMAND_DEFINITIONS {
        let active_sc = state
            .prefs
            .shortcuts
            .get(def.command)
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(def.default_shortcut);
        list = list.child(
            row()
                .w_full()
                .h(28.0)
                .px(8.0)
                .center_y()
                .justify_between()
                .radius(radius::SM)
                .fill(p.bg_raised)
                .child(
                    text(def.label)
                        .font(TextStyle::new(12.0, 400.0))
                        .color(p.text),
                )
                .child(
                    text(if active_sc.is_empty() {
                        "—"
                    } else {
                        active_sc
                    })
                    .font(mono)
                    .color(p.accent),
                ),
        );
    }
    list
}

pub(crate) fn settings_overlay(state: &AppState, p: SeltPalette) -> Option<El> {
    if !state.settings_open {
        return None;
    }

    let tab_bar =
        SettingsTab::ALL
            .into_iter()
            .fold(row().w_full().gap(6.0), |r, (tab, key, label)| {
                r.child(choice_pill(
                    key.to_string(),
                    label,
                    state.settings_tab == tab,
                    p,
                    move |s, _| s.settings_tab = tab,
                ))
            });

    let body_content = match state.settings_tab {
        SettingsTab::General => general_tab(state, p),
        SettingsTab::EditorTerminal => editor_terminal_tab(state, p),
        SettingsTab::AgentAlerts => agent_alerts_tab(state, p),
        SettingsTab::Shortcuts => shortcuts_tab(state, p),
    };

    let modal = col()
        .key("settings-modal")
        .role("dialog")
        .label("Settings")
        .modal_tx(true, |s: &mut AppState, _| s.settings_open = false)
        .w(640.0)
        .h(520.0)
        .padding(space::S3)
        .gap(space::S3)
        .radius(radius::LG)
        .fill(p.bg_panel)
        .border(1.0, p.border)
        .child(
            row()
                .w_full()
                .center_y()
                .justify_between()
                .child(
                    text("Settings")
                        .font(TextStyle::new(14.0, 600.0))
                        .color(p.text),
                )
                .child(
                    row()
                        .center_y()
                        .gap(8.0)
                        .child(choice_pill(
                            "settings-reset-defaults".to_string(),
                            "Reset Defaults",
                            false,
                            p,
                            |s, tx| s.reset_preferences(tx),
                        ))
                        .child(
                            el().key("settings-close")
                                .role("button")
                                .label("Close settings")
                                .focusable(true)
                                .size(26.0, 26.0)
                                .center()
                                .radius(radius::SM)
                                .fill(p.bg_raised)
                                .hover(p.bg_hover)
                                .border(1.0, p.border)
                                .on_press(|s: &mut AppState| s.settings_open = false)
                                .child(
                                    text("×")
                                        .font(TextStyle::new(14.0, 500.0))
                                        .color(p.text_dim)
                                        .a11y_hidden(),
                                ),
                        ),
                ),
        )
        .child(tab_bar)
        .child(
            col()
                .key("settings-body")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(body_content),
        );

    Some(
        col()
            .key("settings-backdrop")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .pt(56.0)
            .items_center()
            .fill(Color::BLACK.alpha(0.45))
            .child(modal),
    )
}
