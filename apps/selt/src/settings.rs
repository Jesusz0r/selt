//! Full Mineral Precision Settings modal backed by `AppPreferences` persistence.

use rune::tok::{TextStyle, radius};
use rune::{
    Align, Color, ColorScheme, Cursor, El, ScrollSpec, TextEdit, Tx, col, el, row, spacer, text,
    text_input,
};
use selt_agent::mcp::config::{MCP_CATALOG, McpInventoryEntry, preset_matches_query};
use selt_editor::kit::{SeltPalette, palette};
use selt_shared::preferences::ThemeId;

use crate::app::{ActiveModal, AppState};
use crate::settings_companion::companion_tab;
use crate::settings_mcp::mcp_tab;
use crate::settings_mcp_ops::McpSubTab;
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

type SettingsNavItem = (SettingsTab, &'static str, &'static str, &'static str);
type SettingsNavGroup = (&'static str, &'static [SettingsNavItem]);

impl SettingsTab {
    const GROUPS: [SettingsNavGroup; 3] = [
        (
            "WORKSPACE",
            &[
                (
                    Self::General,
                    "settings-tab-general",
                    "General",
                    "theme appearance layout split font cli path preview cookies browser data updates",
                ),
                (
                    Self::EditorTerminal,
                    "settings-tab-editor",
                    "Editor & Terminal",
                    "font size word wrap minimap typography pty buffer",
                ),
            ],
        ),
        (
            "AI & INTEGRATIONS",
            &[
                (
                    Self::AgentAlerts,
                    "settings-tab-agent",
                    "Agent & Alerts",
                    "model models summary compact compaction subagent delegated effort permissions allow rules memory memories remember thinking auto open notifications alerts sound sounds audio chime ping bell mute",
                ),
                (
                    Self::Mcp,
                    "settings-tab-mcp",
                    "MCP Servers",
                    "mcp servers model context protocol integrations oauth token catalog presets",
                ),
                (
                    Self::Remote,
                    "settings-tab-remote",
                    "Remote",
                    "companion mobile qr pairing port remote access",
                ),
            ],
        ),
        (
            "SYSTEM",
            &[(
                Self::Shortcuts,
                "settings-tab-shortcuts",
                "Shortcuts",
                "keyboard keybindings chords hotkeys shortcuts",
            )],
        ),
    ];

    fn installed_matches_query(servers: &[McpInventoryEntry], query: &str) -> bool {
        let words: Vec<String> = query
            .split_whitespace()
            .map(str::to_ascii_lowercase)
            .collect();
        if words.is_empty() {
            return false;
        }
        servers.iter().any(|s| {
            let hay = format!("{} {}", s.name, s.target).to_ascii_lowercase();
            words.iter().all(|w| hay.contains(w.as_str()))
        })
    }

    fn matches_query(
        self,
        label: &str,
        keywords: &str,
        query: &str,
        servers: &[McpInventoryEntry],
    ) -> bool {
        let words: Vec<String> = query
            .split_whitespace()
            .map(str::to_ascii_lowercase)
            .collect();
        if words.is_empty() {
            return true;
        }
        let hay = format!("{label} {keywords}").to_ascii_lowercase();
        if words.iter().all(|w| hay.contains(w.as_str())) {
            return true;
        }
        self == Self::Mcp
            && (MCP_CATALOG.iter().any(|p| preset_matches_query(p, query))
                || Self::installed_matches_query(servers, query))
    }

    fn is_generic_mcp_query(query: &str) -> bool {
        let q = query.trim().to_ascii_lowercase();
        matches!(
            q.as_str(),
            "" | "mcp"
                | "mcps"
                | "server"
                | "servers"
                | "integration"
                | "integrations"
                | "catalog"
                | "preset"
                | "presets"
        )
    }

    fn activate(self, s: &mut AppState, query: &str) {
        s.shortcut_recorder.command = None;
        s.shortcut_recorder.feedback = None;
        s.confirm_clear_browser_data = false;
        s.blur_settings_inputs();
        s.settings_tab = self;
        match self {
            Self::Mcp => {
                s.refresh_mcp_inventory();
                let trimmed = query.trim();
                if !Self::is_generic_mcp_query(trimmed) {
                    if MCP_CATALOG.iter().any(|p| preset_matches_query(p, trimmed)) {
                        s.mcp_ui.sub_tab = McpSubTab::Catalog;
                        s.mcp_ui.catalog_category = None;
                        s.mcp_ui.catalog_search = TextEdit::new(trimmed);
                        s.mcp_ui.sub_tab_initialized = true;
                    } else if Self::installed_matches_query(&s.mcp_ui.servers, trimmed) {
                        s.mcp_ui.sub_tab = McpSubTab::Installed;
                        s.mcp_ui.installed_search = TextEdit::new(trimmed);
                        s.mcp_ui.sub_tab_initialized = true;
                    }
                }
            }
            Self::AgentAlerts => {
                s.refresh_project_permissions();
                s.refresh_settings_memories();
                s.refresh_authenticated_model_catalogs(false);
            }
            Self::Remote => s.refresh_companion_status(),
            _ => {}
        }
    }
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
        .child(text(title).font(TextStyle::new(14.0, 600.0)).color(p.text))
        .child(
            text(subtitle)
                .font(TextStyle::new(12.0, 400.0))
                .color(p.text_dim),
        )
}

pub(crate) fn group_label(label: &'static str, p: SeltPalette) -> El {
    text(label)
        .font(TextStyle::new(10.5, 600.0))
        .color(p.text_dim.alpha(0.7))
}

pub(crate) fn grouped_list(key: &'static str, rows: Vec<El>, p: SeltPalette) -> El {
    let mut box_el = col()
        .key(key)
        .w_full()
        .min_w(0.0)
        .radius(radius::MD)
        .continuous_corners()
        .clip_rounded(radius::MD)
        .fill(p.bg_panel)
        .border(1.0, p.border.alpha(0.55));
    for (idx, item) in rows.into_iter().enumerate() {
        if idx > 0 {
            box_el = box_el.child(
                el().key(format!("{key}-div-{idx}"))
                    .w_full()
                    .h(1.0)
                    .fill(p.border.alpha(0.45)),
            );
        }
        box_el = box_el.child(item);
    }
    box_el
}

fn nav_item(
    tab: SettingsTab,
    key: &'static str,
    label: &'static str,
    active: bool,
    badge: Option<String>,
    query_for_jump: String,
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
        .radius(6.0)
        .cursor(Cursor::Pointer)
        .fill(if active {
            p.accent.alpha(0.08)
        } else {
            Color::TRANSPARENT
        })
        .hover(if active {
            p.accent.alpha(0.11)
        } else {
            p.bg_hover.alpha(0.65)
        })
        .on_press(move |s: &mut AppState| {
            tab.activate(s, &query_for_jump);
        });
    item = item.child(
        text(label)
            .grow(1.0)
            .min_w(0.0)
            .truncate()
            .font(TextStyle::new(12.5, if active { 600.0 } else { 500.0 }))
            .color(if active { p.text } else { p.text_dim })
            .a11y_hidden(),
    );
    if let Some(b) = badge {
        item = item.child(
            el().key(format!("{key}-badge"))
                .px(6.0)
                .h(18.0)
                .shrink_by(0.0)
                .center()
                .radius(999.0)
                .fill(if active {
                    p.accent.alpha(0.14)
                } else {
                    p.bg_raised
                })
                .child(
                    text(b)
                        .font(TextStyle::new(10.0, 600.0).mono())
                        .color(if active { p.accent } else { p.text_dim })
                        .a11y_hidden(),
                ),
        );
    }
    item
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
        .h(26.0)
        .px(11.0)
        .shrink_by(0.0)
        .center()
        .radius(radius::SM)
        .cursor(Cursor::Pointer)
        .fill(if active {
            p.accent.alpha(0.14)
        } else {
            p.bg_raised
        })
        .hover(if active {
            p.accent.alpha(0.20)
        } else {
            p.bg_hover
        })
        .on_press(on_press)
        .child(
            text(label.to_string())
                .font(font)
                .color(if active { p.accent } else { p.text })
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
        .border(1.0, sw.border.alpha(0.75))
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
        .grow(1.0)
        .min_w(0.0)
        .padding(12.0)
        .gap(6.0)
        .radius(radius::MD)
        .continuous_corners()
        .clip_rounded(radius::MD)
        .cursor(Cursor::Pointer)
        .fill(if active {
            p.accent.alpha(0.08)
        } else {
            p.bg_panel
        })
        .hover(if active {
            p.accent.alpha(0.11)
        } else {
            p.bg_hover.alpha(0.65)
        })
        .border(
            1.0,
            if active {
                p.accent.alpha(0.55)
            } else {
                p.border.alpha(0.55)
            },
        )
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
                .font(TextStyle::new(11.0, 400.0))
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
        .shrink_by(0.0)
        .center_y()
        .radius(9.0)
        .fill(if enabled { p.accent } else { p.bg_raised })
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
        .px(14.0)
        .py(10.0)
        .center_y()
        .justify_between()
        .gap(12.0)
        .cursor(Cursor::Pointer)
        .fill(Color::TRANSPARENT)
        .hover(p.bg_hover.alpha(0.45))
        .on_press(on_toggle)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(title)
                        .font(TextStyle::new(12.5, 500.0))
                        .color(p.text)
                        .a11y_hidden(),
                )
                .child(
                    text(subtitle)
                        .font(TextStyle::new(11.0, 400.0))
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
            .shrink_by(0.0)
            .center()
            .radius(radius::SM)
            .fill(p.bg_raised)
            .child(
                text(label)
                    .font(TextStyle::new(13.0, 600.0).mono())
                    .color(if disabled {
                        p.text_dim.alpha(0.45)
                    } else {
                        p.text
                    })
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
        .key(format!("{dec_key}-row"))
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
                .child(text(title).font(TextStyle::new(12.5, 500.0)).color(p.text))
                .child(
                    text(subtitle)
                        .font(TextStyle::new(11.0, 400.0))
                        .color(p.text_dim),
                ),
        )
        .child(
            row()
                .center_y()
                .gap(8.0)
                .shrink_by(0.0)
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

    let query = state.settings_search.text.trim().to_string();
    let mcp_enabled = state.mcp_ui.servers.iter().filter(|s| !s.disabled).count();
    let mcp_query_hits = if query.is_empty() {
        0
    } else {
        MCP_CATALOG
            .iter()
            .filter(|pr| preset_matches_query(pr, &query))
            .count()
    };

    let mut search_bar = row()
        .key("settings-nav-search-bar")
        .w_full()
        .h(30.0)
        .px(9.0)
        .center_y()
        .gap(6.0)
        .radius(radius::SM)
        .fill(p.bg)
        .border(1.0, p.border.alpha(0.55))
        .child(
            text_input(&state.settings_search, TextStyle::new(11.5, 400.0))
                .key("settings-nav-search")
                .label("Search settings")
                .single_line()
                .align_y(Align::Center)
                .grow(1.0)
                .min_w(0.0)
                .h(26.0)
                .color(p.text)
                .placeholder("Search settings…", p.text_dim)
                .on_edit(|s: &mut AppState| &mut s.settings_search)
                .on_submit(|s: &mut AppState, _| {
                    let q = s.settings_search.text.trim().to_string();
                    if q.is_empty() {
                        return;
                    }
                    for (_, items) in SettingsTab::GROUPS {
                        for &(tab, _, label, keywords) in items {
                            if tab.matches_query(label, keywords, &q, &s.mcp_ui.servers) {
                                tab.activate(s, &q);
                                return;
                            }
                        }
                    }
                }),
        );
    if !query.is_empty() {
        search_bar = search_bar.child(
            el().key("settings-nav-search-clear")
                .role("button")
                .label("Clear settings search")
                .focusable(true)
                .size(18.0, 18.0)
                .shrink_by(0.0)
                .center()
                .radius(4.0)
                .cursor(Cursor::Pointer)
                .hover(p.bg_hover)
                .on_press(|s: &mut AppState| {
                    s.settings_search = TextEdit::new("");
                })
                .child(
                    text("×")
                        .font(TextStyle::new(12.0, 500.0))
                        .color(p.text_dim)
                        .a11y_hidden(),
                ),
        );
    }

    let mut nav_list = col().key("settings-nav-list").w_full().gap(10.0);
    let mut matched_any = false;
    for (group_name, items) in SettingsTab::GROUPS {
        let visible: Vec<_> = items
            .iter()
            .copied()
            .filter(|&(tab, _, label, keywords)| {
                tab.matches_query(label, keywords, &query, &state.mcp_ui.servers)
            })
            .collect();
        if visible.is_empty() {
            continue;
        }
        matched_any = true;
        let mut group = col()
            .key(format!("settings-nav-group-{group_name}"))
            .w_full()
            .gap(2.0)
            .child(el().px(10.0).pb(2.0).child(group_label(group_name, p)));
        for (tab, key, label, _) in visible {
            let badge = if tab == SettingsTab::Mcp {
                if !query.is_empty() && mcp_query_hits > 0 {
                    Some(format!("{mcp_query_hits}"))
                } else if mcp_enabled > 0 {
                    Some(format!("{mcp_enabled}"))
                } else {
                    None
                }
            } else {
                None
            };
            group = group.child(nav_item(
                tab,
                key,
                label,
                state.settings_tab == tab,
                badge,
                query.clone(),
                p,
            ));
        }
        nav_list = nav_list.child(group);
    }
    if !matched_any {
        nav_list = nav_list.child(
            col()
                .key("settings-nav-empty")
                .w_full()
                .px(10.0)
                .py(8.0)
                .gap(4.0)
                .child(
                    text("No matching settings")
                        .font(TextStyle::new(11.5, 500.0))
                        .color(p.text_dim),
                )
                .child(
                    text("Try \"sentry\", \"theme\", or \"shortcuts\".")
                        .font(TextStyle::new(10.5, 400.0))
                        .color(p.text_dim),
                ),
        );
    }

    let rail_w = if state.window_span[0] < 760.0 {
        176.0
    } else {
        212.0
    };
    let backdrop_pad = if state.window_span[0] < 720.0 {
        12.0
    } else {
        24.0
    };

    let nav_rail = col()
        .key("settings-nav-rail")
        .w(rail_w)
        .shrink_by(0.0)
        .h_full()
        .padding(10.0)
        .gap(10.0)
        .fill(p.bg_panel)
        .border_sides([0.0, 1.0, 0.0, 0.0], p.border.alpha(0.55))
        .child(search_bar)
        .child(
            col()
                .key("settings-nav-scroll")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(nav_list),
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
                    .child(crate::copy_button::copy_text_button::<AppState>(
                        "settings-prefs-error-copy",
                        "Copy error",
                        "Copy preferences error",
                        err.clone(),
                        p,
                    ))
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

    let body_pad = if state.window_span[0] < 720.0 {
        14.0
    } else {
        20.0
    };

    let modal = col()
        .key("settings-modal")
        .role("dialog")
        .label("Settings")
        .modal_tx(true, |s: &mut AppState, _| {
            s.handle_settings_escape();
        })
        .modal_scope("app-modal-host")
        .w_full()
        .max_w(960.0)
        .min_w(0.0)
        .h_full()
        .max_h(680.0)
        .min_h(0.0)
        .radius(radius::LG)
        .continuous_corners()
        .clip_rounded(radius::LG)
        .fill(p.bg)
        .border(1.0, p.border)
        .child(
            row()
                .key("settings-header")
                .w_full()
                .h(42.0)
                .px(16.0)
                .center_y()
                .justify_between()
                .gap(10.0)
                .fill(p.bg_panel)
                .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
                .child(
                    row()
                        .grow(1.0)
                        .min_w(0.0)
                        .center_y()
                        .gap(8.0)
                        .child(
                            text("Settings")
                                .shrink_by(0.0)
                                .font(TextStyle::new(13.0, 600.0))
                                .color(p.text),
                        )
                        .child(
                            text("·")
                                .shrink_by(0.0)
                                .font(TextStyle::new(12.0, 400.0))
                                .color(p.text_dim.alpha(0.55)),
                        )
                        .child(
                            text("Workspace, editor, agent, MCP servers, and shortcuts")
                                .min_w(0.0)
                                .truncate()
                                .font(TextStyle::new(12.0, 400.0))
                                .color(p.text_dim),
                        ),
                )
                .child(
                    el().key("settings-close")
                        .role("button")
                        .label("Close settings")
                        .focusable(true)
                        .size(26.0, 26.0)
                        .shrink_by(0.0)
                        .center()
                        .radius(6.0)
                        .cursor(Cursor::Pointer)
                        .hover(p.bg_hover)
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
            row()
                .key("settings-content-row")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(nav_rail)
                .child(
                    col()
                        .key("settings-body")
                        .grow(1.0)
                        .min_w(0.0)
                        .h_full()
                        .padding(body_pad)
                        .scroll(ScrollSpec::default())
                        .child(body_content),
                ),
        )
        .child({
            let mut footer = row()
                .key("settings-footer")
                .w_full()
                .h(40.0)
                .px(16.0)
                .center_y()
                .justify_between()
                .gap(10.0)
                .fill(p.bg_panel)
                .border_sides([1.0, 0.0, 0.0, 0.0], p.border.alpha(0.55))
                .child(
                    text("Preferences save automatically to local workspace storage")
                        .min_w(0.0)
                        .truncate()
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
            .padding(backdrop_pad)
            .justify_center()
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
