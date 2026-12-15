//! Tab body builders for the Mineral Precision Settings modal.

use rune::tok::TextStyle;
use rune::{El, col, el, row, text};
use selt_editor::kit::{SeltPalette, code_font_family};
use selt_shared::commands::{COMMAND_DEFINITIONS, CommandCategory};
use selt_shared::permissions::AgentPermissionMode;
use selt_shared::preferences::{CODE_FONT_FAMILIES, ThemeId};
use selt_terminal::state::TerminalLayout;

use crate::app::AppState;
use crate::palette_view::format_shortcut;
use crate::settings::{
    choice_pill, group_label, section_heading, stepper_row, switch_row, theme_card,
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
        .into_iter()
        .fold(row().w_full().gap(8.0).flex_wrap(), |r, id| {
            r.child(theme_card(id, state.prefs.theme == id, p))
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
        .w_full()
        .gap(16.0)
        .child(section_heading(
            "General",
            "Theme, workbench split position, and shared code font family.",
            p,
        ))
        .child(
            col()
                .w_full()
                .gap(8.0)
                .child(group_label("THEME", p))
                .child(theme_cards),
        )
        .child(
            col()
                .w_full()
                .gap(8.0)
                .child(group_label("TERMINAL LAYOUT", p))
                .child(layout_pills),
        )
        .child(
            col()
                .w_full()
                .gap(8.0)
                .child(group_label("CODE FONT FAMILY", p))
                .child(font_pills),
        )
}

pub(crate) fn editor_terminal_tab(state: &AppState, p: SeltPalette) -> El {
    col()
        .w_full()
        .gap(16.0)
        .child(section_heading(
            "Editor & Terminal",
            "Adjust live text sizing and editor buffer ergonomics.",
            p,
        ))
        .child(
            col()
                .w_full()
                .gap(8.0)
                .child(group_label("TYPOGRAPHY", p))
                .child(stepper_row(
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
                ))
                .child(stepper_row(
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
                            prefs.terminal_font_size = (prefs.terminal_font_size + 1).min(20);
                        });
                    },
                )),
        )
        .child(
            col()
                .w_full()
                .gap(8.0)
                .child(group_label("EDITOR SURFACE", p))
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
                )),
        )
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

    col()
        .w_full()
        .gap(16.0)
        .child(section_heading(
            "Agent & Alerts",
            "Default permission mode, timeline display, and toast triggers.",
            p,
        ))
        .child(
            col()
                .w_full()
                .gap(8.0)
                .child(group_label("DEFAULT PERMISSIONS", p))
                .child(perm_pills),
        )
        .child(
            col()
                .w_full()
                .gap(8.0)
                .child(group_label("AGENT BEHAVIOR", p))
                .child(switch_row(
                    "settings-toggle-thinking",
                    "Show thinking blocks",
                    "Render agent reasoning summaries in timeline runs",
                    state.prefs.show_thinking,
                    p,
                    |s, _| {
                        s.update_prefs(|prefs| prefs.show_thinking = !prefs.show_thinking);
                        s.terminals.send_thinking_toggle(s.prefs.show_thinking);
                    },
                ))
                .child(switch_row(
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
                )),
        )
        .child(
            col()
                .w_full()
                .gap(8.0)
                .child(group_label("NOTIFICATIONS", p))
                .child(switch_row(
                    "settings-toggle-notify-blocked",
                    "Notify when blocked",
                    "Raise attention alert when an agent waits on confirmation",
                    state.prefs.notify_on_blocked,
                    p,
                    |s, _| {
                        s.update_prefs(|prefs| prefs.notify_on_blocked = !prefs.notify_on_blocked);
                    },
                ))
                .child(switch_row(
                    "settings-toggle-notify-verify",
                    "Notify on verify result",
                    "Alert when background checks finish or fail",
                    state.prefs.notify_on_verify,
                    p,
                    |s, _| {
                        s.update_prefs(|prefs| prefs.notify_on_verify = !prefs.notify_on_verify);
                    },
                ))
                .child(switch_row(
                    "settings-toggle-notify-done",
                    "Notify on task done",
                    "Send alert when an agent turn settles cleanly",
                    state.prefs.notify_on_task_done,
                    p,
                    |s, _| {
                        s.update_prefs(|prefs| {
                            prefs.notify_on_task_done = !prefs.notify_on_task_done;
                        });
                    },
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
                )),
        )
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
                .center()
                .radius(6.0)
                .fill(p.bg_raised)
                .hover(p.bg_hover)
                .border(1.0, p.border)
                .on_press(|s: &mut AppState| crate::shortcuts::restore_default_shortcuts(s))
                .child(
                    text("Restore defaults")
                        .font(TextStyle::new(11.0, 500.0))
                        .color(p.text_dim)
                        .a11y_hidden(),
                ),
        );

    let mut root = col().w_full().gap(14.0).child(header);
    if let Some(msg) = &state.shortcut_recorder.feedback {
        root = root.child(
            el().key("shortcut-recorder-feedback")
                .w_full()
                .px(10.0)
                .py(6.0)
                .radius(6.0)
                .fill(p.accent.alpha(0.12))
                .border(1.0, p.accent.alpha(0.45))
                .child(text(msg.clone()).font(mono).color(p.accent)),
        );
    }

    for cat in categories {
        let mut group = col()
            .w_full()
            .gap(4.0)
            .child(group_label(category_heading(cat), p));
        let mut has_rows = false;
        for def in COMMAND_DEFINITIONS.iter().filter(|d| d.category == cat) {
            has_rows = true;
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
            group = group.child(
                row()
                    .w_full()
                    .px(10.0)
                    .py(7.0)
                    .center_y()
                    .justify_between()
                    .gap(12.0)
                    .radius(rune::tok::radius::SM)
                    .fill(p.bg)
                    .border(1.0, if is_recording { p.accent } else { p.border })
                    .child(
                        col()
                            .grow(1.0)
                            .min_w(0.0)
                            .gap(1.0)
                            .child(
                                text(def.label)
                                    .font(TextStyle::new(12.0, 500.0))
                                    .color(p.text),
                            )
                            .child(
                                text(def.description)
                                    .font(TextStyle::new(10.5, 400.0))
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
                            .px(7.0)
                            .center()
                            .radius(5.0)
                            .fill(if is_recording {
                                p.accent.alpha(0.18)
                            } else {
                                p.bg_raised
                            })
                            .hover(p.bg_hover)
                            .border(1.0, if is_recording { p.accent } else { p.border })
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
        }
        if has_rows {
            root = root.child(group);
        }
    }
    root
}
