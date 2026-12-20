//! Scalable MCP Servers Settings view (`Installed` / `Catalog` / `+ Custom`).
//! State and mutations live in `crate::settings_mcp_ops`.

use rune::tok::{TextStyle, radius, type_};
use rune::{Align, Cursor, El, TextEdit, col, el, row, secret_input, text, text_input};
use selt_agent::mcp::config::{
    MAX_MCP_SERVERS, MCP_CATALOG, McpAuthPosture, McpConfigEdit, McpInventoryEntry, McpPreset,
    McpPresetAuth, McpPresetCategory, McpTransportKind, allow_loopback_mcp,
    canonical_mcp_resource_url, find_mcp_preset, preset_matches_query,
};

use crate::app::AppState;
use crate::settings::{choice_pill, group_label, section_heading};
pub(crate) use crate::settings_mcp_ops::McpSettingsUiState;
use crate::settings_mcp_ops::{McpSubTab, preset_token_hint};
use crate::theme::SeltPalette;

fn auth_badge_label(auth: McpPresetAuth) -> &'static str {
    match auth {
        McpPresetAuth::Oauth => "OAuth",
        McpPresetAuth::OauthOrBearer => "OAuth / Key",
        McpPresetAuth::Bearer => "API Key",
        McpPresetAuth::None => "Public",
    }
}

fn preset_host(url: &str) -> &str {
    url.strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url)
        .trim_end_matches('/')
}

fn small_badge(label: &str, accent: bool, p: SeltPalette) -> El {
    el().px(6.0)
        .h(18.0)
        .shrink_by(0.0)
        .center()
        .radius(4.0)
        .fill(if accent {
            p.accent.alpha(0.12)
        } else {
            p.bg_raised
        })
        .child(
            text(label.to_string())
                .font(TextStyle::new(9.5, 600.0))
                .color(if accent { p.accent } else { p.text_dim }),
        )
}

#[derive(Clone, Copy)]
enum BtnTone {
    Neutral,
    Accent,
    Danger,
    Disabled,
}

fn action_button(
    key: String,
    label: &str,
    a11y_label: String,
    tone: BtnTone,
    p: SeltPalette,
    on_press: impl Fn(&mut AppState) + 'static,
) -> El {
    let enabled = !matches!(tone, BtnTone::Disabled);
    let (fill, fg) = match tone {
        BtnTone::Disabled => (p.bg_raised.alpha(0.55), p.text_dim.alpha(0.55)),
        BtnTone::Danger => (p.red.alpha(0.12), p.red),
        BtnTone::Accent => (p.accent.alpha(0.14), p.accent),
        BtnTone::Neutral => (p.bg_raised, p.text),
    };
    let mut b = el()
        .key(key)
        .role("button")
        .label(a11y_label)
        .focusable(enabled)
        .h(24.0)
        .px(8.0)
        .shrink_by(0.0)
        .center()
        .radius(radius::SM)
        .fill(fill)
        .child(
            text(label.to_string())
                .font(type_::LABEL)
                .color(fg)
                .a11y_hidden(),
        );
    if enabled {
        b = b
            .cursor(Cursor::Pointer)
            .hover(match tone {
                BtnTone::Danger => p.red.alpha(0.20),
                BtnTone::Accent => p.accent.alpha(0.20),
                _ => p.bg_hover,
            })
            .on_press(on_press);
    }
    b
}

fn mcp_subtab(
    key: &'static str,
    label: &'static str,
    count: Option<usize>,
    target: McpSubTab,
    active: McpSubTab,
    p: SeltPalette,
) -> El {
    let is_active = target == active;
    let mut tab = row()
        .key(key)
        .role("button")
        .label(label)
        .checked(is_active)
        .focusable(true)
        .h_full()
        .px(2.0)
        .shrink_by(0.0)
        .center_y()
        .gap(6.0)
        .cursor(Cursor::Pointer)
        .border_sides(
            [0.0, 0.0, 2.0, 0.0],
            if is_active {
                p.accent
            } else {
                rune::Color::TRANSPARENT
            },
        )
        .hover(if is_active {
            rune::Color::TRANSPARENT
        } else {
            p.bg_hover.alpha(0.45)
        })
        .on_press(move |s: &mut AppState| s.set_mcp_sub_tab(target))
        .child(
            text(label)
                .font(TextStyle::new(12.0, if is_active { 600.0 } else { 500.0 }))
                .color(if is_active { p.text } else { p.text_dim })
                .a11y_hidden(),
        );
    if let Some(n) = count {
        tab = tab.child(
            el().px(6.0)
                .h(18.0)
                .shrink_by(0.0)
                .center()
                .radius(999.0)
                .fill(if is_active {
                    p.accent.alpha(0.14)
                } else {
                    p.bg_raised
                })
                .child(
                    text(format!("{n}"))
                        .font(TextStyle::new(11.0, 500.0).mono())
                        .color(if is_active { p.accent } else { p.text_dim })
                        .a11y_hidden(),
                ),
        );
    }
    tab
}

pub(crate) fn mcp_tab(state: &AppState, p: SeltPalette) -> El {
    let mono = TextStyle::new(11.0, 500.0).mono();
    let total = state.mcp_ui.servers.len();
    let enabled = state.mcp_ui.servers.iter().filter(|s| !s.disabled).count();
    let badge_text = if total > enabled {
        format!("{enabled} / {MAX_MCP_SERVERS} active · {total} saved")
    } else {
        format!("{enabled} / {MAX_MCP_SERVERS} active")
    };

    let mut root = col().key("settings-tab-body-mcp").w_full().gap(14.0).child(
        row()
            .key("mcp-header")
            .w_full()
            .center_y()
            .justify_between()
            .gap(12.0)
            .child(col().grow(1.0).min_w(0.0).child(section_heading(
                "MCP Servers",
                "Connect Model Context Protocol tools (~/.selt/agent/mcp.json).",
                p,
            )))
            .child(
                el().px(9.0)
                    .h(22.0)
                    .shrink_by(0.0)
                    .center()
                    .radius(999.0)
                    .fill(p.bg_raised)
                    .child(text(badge_text).font(mono).color(p.accent)),
            ),
    );

    let subtabs = row()
        .key("mcp-subtabs")
        .w_full()
        .h(36.0)
        .gap(20.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
        .scroll_x()
        .child(mcp_subtab(
            "mcp-subtab-catalog",
            "Catalog",
            Some(MCP_CATALOG.len()),
            McpSubTab::Catalog,
            state.mcp_ui.sub_tab,
            p,
        ))
        .child(mcp_subtab(
            "mcp-subtab-installed",
            "Installed",
            Some(total),
            McpSubTab::Installed,
            state.mcp_ui.sub_tab,
            p,
        ))
        .child(mcp_subtab(
            "mcp-subtab-custom",
            "+ Custom",
            None,
            McpSubTab::Custom,
            state.mcp_ui.sub_tab,
            p,
        ));
    root = root.child(subtabs);

    if let Some(status) = &state.mcp_ui.status {
        root = root.child(
            row()
                .key("mcp-status-banner")
                .w_full()
                .px(10.0)
                .py(6.0)
                .center_y()
                .gap(8.0)
                .radius(8.0)
                .continuous_corners()
                .fill(p.accent.alpha(0.08))
                .border(1.0, p.accent.alpha(0.28))
                .child(
                    text(status.clone())
                        .grow(1.0)
                        .min_w(0.0)
                        .wrap_anywhere()
                        .font(mono)
                        .color(p.accent),
                )
                .child(
                    el().key("mcp-status-dismiss")
                        .role("button")
                        .label("Dismiss MCP status")
                        .focusable(true)
                        .size(18.0, 18.0)
                        .shrink_by(0.0)
                        .center()
                        .radius(4.0)
                        .cursor(Cursor::Pointer)
                        .hover(p.accent.alpha(0.16))
                        .on_press(|s: &mut AppState| s.mcp_ui.status = None)
                        .child(
                            text("×")
                                .font(TextStyle::new(12.0, 500.0))
                                .color(p.accent)
                                .a11y_hidden(),
                        ),
                ),
        );
    }

    match state.mcp_ui.sub_tab {
        McpSubTab::Catalog => root.child(catalog_view(state, p)),
        McpSubTab::Installed => root.child(installed_view(state, p)),
        McpSubTab::Custom => root.child(custom_view(state, p)),
    }
}

fn catalog_card(
    preset: &'static McpPreset,
    installed_state: Option<bool>,
    show_category: bool,
    p: SeltPalette,
) -> El {
    let mono = TextStyle::new(10.0, 400.0).mono();
    let pid = preset.id;
    let is_installed = installed_state.is_some();
    let btn_label = match installed_state {
        Some(true) => "Disabled",
        Some(false) => "Added",
        None => "+ Add",
    };

    let mut badges = row().center_y().gap(4.0).shrink_by(0.0).child(small_badge(
        auth_badge_label(preset.auth),
        matches!(
            preset.auth,
            McpPresetAuth::Oauth | McpPresetAuth::OauthOrBearer
        ),
        p,
    ));
    if show_category {
        badges = badges.child(small_badge(preset.category.label(), false, p));
    }

    col()
        .key(format!("mcp-catalog-card-{pid}"))
        .grow(1.0)
        .min_w(0.0)
        .padding(12.0)
        .gap(7.0)
        .radius(radius::MD)
        .continuous_corners()
        .clip_rounded(radius::MD)
        .fill(p.bg_panel)
        .border(
            1.0,
            if is_installed {
                p.accent.alpha(0.35)
            } else {
                p.border.alpha(0.55)
            },
        )
        .child(
            row()
                .w_full()
                .center_y()
                .justify_between()
                .gap(8.0)
                .child(
                    text(preset.label)
                        .grow(1.0)
                        .min_w(0.0)
                        .font(TextStyle::new(12.5, 600.0))
                        .color(p.text)
                        .truncate(),
                )
                .child(action_button(
                    format!("mcp-preset-{pid}"),
                    btn_label,
                    if is_installed {
                        format!("Manage {} MCP", preset.label)
                    } else {
                        format!("Add {} MCP", preset.label)
                    },
                    if is_installed {
                        BtnTone::Neutral
                    } else {
                        BtnTone::Accent
                    },
                    p,
                    move |s: &mut AppState| {
                        if is_installed {
                            s.mcp_ui.installed_search = TextEdit::new("");
                            s.set_mcp_sub_tab(McpSubTab::Installed);
                        } else {
                            s.add_mcp_preset(pid);
                        }
                    },
                )),
        )
        .child(
            text(preset.description)
                .w_full()
                .min_w(0.0)
                .wrap_anywhere()
                .font(TextStyle::new(11.0, 400.0))
                .color(p.text_dim),
        )
        .child(
            row()
                .w_full()
                .center_y()
                .justify_between()
                .flex_wrap()
                .gap(6.0)
                .child(badges)
                .child(
                    text(preset_host(preset.url))
                        .min_w(0.0)
                        .font(mono)
                        .color(p.text_dim)
                        .truncate(),
                ),
        )
}

fn catalog_view(state: &AppState, p: SeltPalette) -> El {
    let query = state.mcp_ui.catalog_search.text.trim().to_string();
    let active_cat = state.mcp_ui.catalog_category;

    let mut search_bar = row()
        .key("mcp-catalog-search-bar")
        .w_full()
        .h(30.0)
        .px(10.0)
        .center_y()
        .gap(6.0)
        .radius(radius::SM)
        .fill(p.bg_panel)
        .border(1.0, p.border.alpha(0.55))
        .child(
            text_input(&state.mcp_ui.catalog_search, TextStyle::new(11.5, 400.0))
                .key("mcp-catalog-search")
                .label("Search MCP catalog")
                .single_line()
                .align_y(Align::Center)
                .grow(1.0)
                .min_w(0.0)
                .h(26.0)
                .color(p.text)
                .placeholder(
                    "Search Sentry, PostHog, Linear, Postgres, OAuth…",
                    p.text_dim,
                )
                .on_edit(|s: &mut AppState| &mut s.mcp_ui.catalog_search),
        );
    if !query.is_empty() {
        search_bar = search_bar.child(
            el().key("mcp-catalog-search-clear")
                .role("button")
                .label("Clear catalog search")
                .focusable(true)
                .size(18.0, 18.0)
                .shrink_by(0.0)
                .center()
                .radius(4.0)
                .cursor(Cursor::Pointer)
                .hover(p.bg_hover)
                .on_press(|s: &mut AppState| {
                    s.mcp_ui.catalog_search = TextEdit::new("");
                })
                .child(
                    text("×")
                        .font(TextStyle::new(12.0, 500.0))
                        .color(p.text_dim)
                        .a11y_hidden(),
                ),
        );
    }

    let mut cats = row().w_full().gap(5.0).flex_wrap().child(choice_pill(
        "mcp-cat-all".into(),
        &format!("All ({})", MCP_CATALOG.len()),
        TextStyle::new(11.0, 500.0),
        active_cat.is_none(),
        p,
        |s, _| s.mcp_ui.catalog_category = None,
    ));
    for &cat in McpPresetCategory::ALL {
        let count = MCP_CATALOG.iter().filter(|pr| pr.category == cat).count();
        cats = cats.child(choice_pill(
            format!("mcp-cat-{}", cat.key_slug()),
            &format!("{} ({count})", cat.label()),
            TextStyle::new(11.0, 500.0),
            active_cat == Some(cat),
            p,
            move |s, _| s.mcp_ui.catalog_category = Some(cat),
        ));
    }

    let filtered: Vec<&'static McpPreset> = MCP_CATALOG
        .iter()
        .filter(|pr| active_cat.is_none_or(|c| pr.category == c))
        .filter(|pr| preset_matches_query(pr, &query))
        .collect();

    let mut body = col()
        .key("mcp-catalog-view")
        .w_full()
        .gap(10.0)
        .child(search_bar)
        .child(cats);

    if active_cat.is_some() || !query.is_empty() {
        body = body.child(
            text(format!(
                "Showing {} of {} built-in MCP servers",
                filtered.len(),
                MCP_CATALOG.len()
            ))
            .key("mcp-catalog-count")
            .font(TextStyle::new(10.5, 400.0))
            .color(p.text_dim),
        );
    }

    if filtered.is_empty() {
        body = body.child(
            col()
                .key("mcp-catalog-empty")
                .w_full()
                .padding(18.0)
                .gap(8.0)
                .items_center()
                .radius(radius::MD)
                .continuous_corners()
                .clip_rounded(radius::MD)
                .fill(p.bg_panel)
                .border(1.0, p.border.alpha(0.55))
                .child(
                    text("No built-in MCP servers match your filter.")
                        .font(TextStyle::new(12.0, 500.0))
                        .color(p.text),
                )
                .child(
                    row()
                        .gap(6.0)
                        .child(choice_pill(
                            "mcp-catalog-reset".into(),
                            "Clear filters",
                            TextStyle::new(11.0, 500.0),
                            false,
                            p,
                            |s, _| {
                                s.mcp_ui.catalog_category = None;
                                s.mcp_ui.catalog_search = TextEdit::new("");
                            },
                        ))
                        .child(choice_pill(
                            "mcp-catalog-add-custom".into(),
                            "+ Add Custom Server",
                            TextStyle::new(11.0, 500.0),
                            true,
                            p,
                            |s, _| s.set_mcp_sub_tab(McpSubTab::Custom),
                        )),
                ),
        );
    } else {
        let cols = if state.window_span[0] < 920.0 { 1 } else { 2 };
        let mut grid = col().key("mcp-catalog-grid").w_full().gap(8.0);
        for (row_idx, chunk) in filtered.chunks(cols).enumerate() {
            let mut r = row()
                .key(format!("mcp-catalog-row-{row_idx}"))
                .w_full()
                .gap(8.0);
            for preset in chunk {
                let installed_state = state
                    .mcp_ui
                    .servers
                    .iter()
                    .find(|s| s.name.eq_ignore_ascii_case(preset.id))
                    .map(|s| s.disabled);
                r = r.child(catalog_card(
                    preset,
                    installed_state,
                    active_cat.is_none(),
                    p,
                ));
            }
            if cols == 2 && chunk.len() < 2 {
                r = r.child(el().grow(1.0).min_w(0.0));
            }
            grid = grid.child(r);
        }
        body = body.child(grid);
    }
    body
}

fn installed_server_card(srv: &McpInventoryEntry, state: &AppState, p: SeltPalette) -> El {
    let mono = TextStyle::new(11.0, 500.0).mono();
    let name = srv.name.clone();
    let disabled = srv.disabled;
    let is_http = srv.transport == McpTransportKind::Http;
    let allow_loop = allow_loopback_mcp();
    let matched_preset = find_mcp_preset(&srv.name)
        .filter(|pr| canonical_mcp_resource_url(pr.url, allow_loop) == srv.url);
    let oauth_busy = state.mcp_ui.bg_oauth_for.as_deref() == Some(srv.name.as_str());
    let has_oauth = srv.has_oauth;
    let editing_token = state.mcp_ui.editing_token_for.as_deref() == Some(srv.name.as_str());
    let show_oauth = (is_http
        && matched_preset.is_none_or(|pr| {
            matches!(pr.auth, McpPresetAuth::Oauth | McpPresetAuth::OauthOrBearer)
        }))
        || has_oauth
        || oauth_busy;
    let show_token = (is_http
        && matched_preset.is_none_or(|pr| {
            matches!(
                pr.auth,
                McpPresetAuth::Bearer | McpPresetAuth::OauthOrBearer
            )
        }))
        || srv.has_header_auth
        || editing_token;
    let test_busy = state.mcp_ui.bg_test_for.is_some();
    let testing_this = state.mcp_ui.bg_test_for.as_deref() == Some(srv.name.as_str());

    let transport = match srv.transport {
        McpTransportKind::Http => "HTTP",
        McpTransportKind::Stdio => "STDIO",
        McpTransportKind::Invalid => "INVALID",
    };
    let auth_label = match srv.auth {
        McpAuthPosture::Oauth => "OAuth",
        McpAuthPosture::Header => "Token",
        McpAuthPosture::Env => "Env",
        McpAuthPosture::None => "No auth",
    };
    let dot_color = if srv.problem.is_some() {
        p.red
    } else if disabled {
        p.text_dim
    } else {
        p.green
    };

    let mut actions = row().w_full().center_y().gap(5.0).flex_wrap();
    if show_oauth {
        let name_o = name.clone();
        let (lbl, a11y, is_accent) = if oauth_busy {
            ("Cancel", format!("Cancel sign-in for {name}"), false)
        } else if has_oauth {
            ("Sign out", format!("Sign out of {name}"), false)
        } else {
            ("Sign in", format!("Sign in to {name}"), true)
        };
        actions = actions.child(action_button(
            format!("mcp-oauth-{name}"),
            lbl,
            a11y,
            if disabled && !has_oauth && !oauth_busy {
                BtnTone::Disabled
            } else if is_accent && !disabled {
                BtnTone::Accent
            } else {
                BtnTone::Neutral
            },
            p,
            move |s: &mut AppState| {
                if oauth_busy {
                    s.cancel_mcp_oauth();
                } else if has_oauth {
                    s.logout_mcp_oauth(&name_o);
                } else if !disabled {
                    s.start_mcp_oauth(&name_o);
                }
            },
        ));
    }
    if show_token {
        let name_k = name.clone();
        actions = actions.child(action_button(
            format!("mcp-token-{name}"),
            "Token",
            format!("Configure token for {name}"),
            if editing_token {
                BtnTone::Accent
            } else {
                BtnTone::Neutral
            },
            p,
            move |s: &mut AppState| s.begin_edit_mcp_token(&name_k),
        ));
    }
    let name_test = name.clone();
    let name_toggle = name.clone();
    let name_rm = name.clone();
    let test_disabled = disabled || srv.problem.is_some() || test_busy;
    actions = actions
        .child(action_button(
            format!("mcp-test-{name}"),
            if testing_this { "Testing…" } else { "Test" },
            format!("Test {name}"),
            if test_disabled {
                BtnTone::Disabled
            } else {
                BtnTone::Neutral
            },
            p,
            move |s: &mut AppState| {
                if !test_disabled {
                    s.test_mcp_server(&name_test);
                }
            },
        ))
        .child(action_button(
            format!("mcp-toggle-{name}"),
            if disabled { "Enable" } else { "Disable" },
            if disabled {
                format!("Enable {name}")
            } else {
                format!("Disable {name}")
            },
            BtnTone::Neutral,
            p,
            move |s: &mut AppState| {
                let edit = if disabled {
                    McpConfigEdit::Enable {
                        name: name_toggle.clone(),
                    }
                } else {
                    McpConfigEdit::Disable {
                        name: name_toggle.clone(),
                    }
                };
                let verb = if disabled { "Enabled" } else { "Disabled" };
                s.apply_mcp_edit(edit, &format!("{verb} {name_toggle}"));
            },
        ))
        .child(action_button(
            format!("mcp-remove-{name}"),
            "Remove",
            format!("Remove {name}"),
            BtnTone::Danger,
            p,
            move |s: &mut AppState| {
                s.apply_mcp_edit(
                    McpConfigEdit::Remove {
                        name: name_rm.clone(),
                    },
                    &format!("Removed {name_rm}"),
                );
            },
        ));

    let mut title_row = row()
        .w_full()
        .min_w(0.0)
        .center_y()
        .gap(6.0)
        .child(
            text(name.clone())
                .min_w(0.0)
                .font(TextStyle::new(12.5, 600.0))
                .color(if disabled { p.text_dim } else { p.text })
                .truncate(),
        )
        .child(small_badge(transport, false, p))
        .child(small_badge(
            auth_label,
            matches!(srv.auth, McpAuthPosture::Oauth | McpAuthPosture::Header),
            p,
        ));
    if disabled {
        title_row = title_row.child(small_badge("Disabled", false, p));
    }

    let subtitle_el = if let Some(problem) = &srv.problem {
        text(problem.clone())
            .w_full()
            .min_w(0.0)
            .wrap_anywhere()
            .font(mono)
            .color(p.red)
    } else {
        text(srv.target.clone())
            .w_full()
            .min_w(0.0)
            .font(mono)
            .color(p.text_dim)
            .truncate()
    };

    let mut card = col()
        .key(format!("mcp-server-{name}"))
        .w_full()
        .padding(12.0)
        .gap(8.0)
        .radius(radius::MD)
        .continuous_corners()
        .clip_rounded(radius::MD)
        .fill(p.bg_panel)
        .border(1.0, p.border.alpha(0.55))
        .child(
            row()
                .w_full()
                .center_y()
                .gap(8.0)
                .child(
                    el().size(7.0, 7.0)
                        .shrink_by(0.0)
                        .radius(3.5)
                        .fill(dot_color),
                )
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(2.0)
                        .child(title_row)
                        .child(subtitle_el),
                ),
        )
        .child(actions);

    if editing_token {
        let name_clear = name.clone();
        let hint = preset_token_hint(&name);
        card = card.child(
            row()
                .key("mcp-token-editor")
                .w_full()
                .center_y()
                .gap(6.0)
                .pt(2.0)
                .flex_wrap()
                .child(
                    secret_input(&state.mcp_ui.token_input, mono)
                        .key("mcp-token-input")
                        .label(hint)
                        .align_y(Align::Center)
                        .grow(1.0)
                        .min_w(120.0)
                        .h(26.0)
                        .px(8.0)
                        .radius(radius::SM)
                        .fill(p.bg)
                        .border(1.0, p.border.alpha(0.55))
                        .color(p.text)
                        .placeholder(format!("Paste {hint}"), p.text_dim)
                        .on_secret_edit(|s: &mut AppState| &mut s.mcp_ui.token_input)
                        .on_submit(|s: &mut AppState, _| s.save_mcp_token()),
                )
                .child(action_button(
                    "mcp-token-save".into(),
                    "Save",
                    "Save MCP token".into(),
                    BtnTone::Accent,
                    p,
                    |s| s.save_mcp_token(),
                ))
                .child(action_button(
                    "mcp-token-clear".into(),
                    "Clear",
                    "Clear MCP token".into(),
                    BtnTone::Danger,
                    p,
                    move |s| s.clear_mcp_token(&name_clear),
                ))
                .child(action_button(
                    "mcp-token-cancel".into(),
                    "Cancel",
                    "Cancel token edit".into(),
                    BtnTone::Neutral,
                    p,
                    |s| {
                        s.mcp_ui.editing_token_for = None;
                        s.mcp_ui.token_input.clear_and_hide();
                    },
                )),
        );
    }

    card
}

fn installed_view(state: &AppState, p: SeltPalette) -> El {
    if state.mcp_ui.servers.is_empty() {
        return col()
            .key("mcp-installed-empty")
            .w_full()
            .padding(24.0)
            .gap(10.0)
            .items_center()
            .radius(radius::MD)
            .continuous_corners()
            .clip_rounded(radius::MD)
            .fill(p.bg_panel)
            .border(1.0, p.border.alpha(0.55))
            .child(
                text("No MCP servers installed yet.")
                    .font(TextStyle::new(13.0, 600.0))
                    .color(p.text),
            )
            .child(
                text("Browse the catalog for Sentry, PostHog, Linear, GitHub, and more.")
                    .font(TextStyle::new(11.5, 400.0))
                    .color(p.text_dim),
            )
            .child(
                row()
                    .gap(8.0)
                    .child(choice_pill(
                        "mcp-empty-browse".into(),
                        "Browse Catalog",
                        TextStyle::new(11.5, 500.0),
                        true,
                        p,
                        |s, _| s.set_mcp_sub_tab(McpSubTab::Catalog),
                    ))
                    .child(choice_pill(
                        "mcp-empty-custom".into(),
                        "+ Custom Server",
                        TextStyle::new(11.5, 500.0),
                        false,
                        p,
                        |s, _| s.set_mcp_sub_tab(McpSubTab::Custom),
                    )),
            );
    }

    let mut root = col().key("mcp-installed-view").w_full().gap(8.0);
    let q = state
        .mcp_ui
        .installed_search
        .text
        .trim()
        .to_ascii_lowercase();
    if state.mcp_ui.servers.len() > 4 || !q.is_empty() {
        let mut search_bar = row()
            .key("mcp-installed-search-bar")
            .w_full()
            .h(28.0)
            .px(10.0)
            .center_y()
            .gap(6.0)
            .radius(radius::SM)
            .fill(p.bg_panel)
            .border(1.0, p.border.alpha(0.55))
            .child(
                text_input(&state.mcp_ui.installed_search, TextStyle::new(11.5, 400.0))
                    .key("mcp-installed-search")
                    .label("Filter installed MCP servers")
                    .single_line()
                    .align_y(Align::Center)
                    .grow(1.0)
                    .min_w(0.0)
                    .h(24.0)
                    .color(p.text)
                    .placeholder("Filter installed servers…", p.text_dim)
                    .on_edit(|s: &mut AppState| &mut s.mcp_ui.installed_search),
            );
        if !q.is_empty() {
            search_bar = search_bar.child(
                el().key("mcp-installed-search-clear")
                    .role("button")
                    .label("Clear installed search")
                    .focusable(true)
                    .size(18.0, 18.0)
                    .shrink_by(0.0)
                    .center()
                    .radius(4.0)
                    .cursor(Cursor::Pointer)
                    .hover(p.bg_hover)
                    .on_press(|s: &mut AppState| {
                        s.mcp_ui.installed_search = TextEdit::new("");
                    })
                    .child(
                        text("×")
                            .font(TextStyle::new(12.0, 500.0))
                            .color(p.text_dim)
                            .a11y_hidden(),
                    ),
            );
        }
        root = root.child(search_bar);
    }
    let filtered: Vec<&McpInventoryEntry> = state
        .mcp_ui
        .servers
        .iter()
        .filter(|srv| {
            q.is_empty()
                || srv.name.to_ascii_lowercase().contains(&q)
                || srv.target.to_ascii_lowercase().contains(&q)
        })
        .collect();
    if filtered.is_empty() {
        root = root.child(
            col()
                .key("mcp-installed-no-match")
                .w_full()
                .padding(18.0)
                .gap(8.0)
                .items_center()
                .radius(radius::MD)
                .continuous_corners()
                .clip_rounded(radius::MD)
                .fill(p.bg_panel)
                .border(1.0, p.border.alpha(0.55))
                .child(
                    text("No installed MCP servers match your filter.")
                        .font(TextStyle::new(12.0, 500.0))
                        .color(p.text),
                )
                .child(choice_pill(
                    "mcp-installed-reset".into(),
                    "Clear filter",
                    TextStyle::new(11.0, 500.0),
                    false,
                    p,
                    |s, _| s.mcp_ui.installed_search = TextEdit::new(""),
                )),
        );
    } else {
        for srv in filtered {
            root = root.child(installed_server_card(srv, state, p));
        }
    }
    root
}

fn custom_view(state: &AppState, p: SeltPalette) -> El {
    let mono = TextStyle::new(11.0, 500.0).mono();
    let mode_row = row()
        .w_full()
        .gap(6.0)
        .child(choice_pill(
            "mcp-mode-http".into(),
            "Remote HTTP",
            TextStyle::new(11.5, 500.0),
            !state.mcp_ui.custom_stdio,
            p,
            |s, _| {
                if s.mcp_ui.custom_stdio {
                    s.mcp_ui.custom_stdio = false;
                    s.mcp_ui.custom_args_input = TextEdit::new("");
                    s.mcp_ui.custom_token_input.clear_and_hide();
                }
            },
        ))
        .child(choice_pill(
            "mcp-mode-stdio".into(),
            "Local stdio",
            TextStyle::new(11.5, 500.0),
            state.mcp_ui.custom_stdio,
            p,
            |s, _| {
                if !s.mcp_ui.custom_stdio {
                    s.mcp_ui.custom_stdio = true;
                    s.mcp_ui.custom_args_input = TextEdit::new("");
                    s.mcp_ui.custom_token_input.clear_and_hide();
                }
            },
        ));
    let target_ph = if state.mcp_ui.custom_stdio {
        "Command (e.g. npx)"
    } else {
        "https://mcp.example.com/mcp"
    };
    let extra_ph = if state.mcp_ui.custom_stdio {
        "Arguments (space-separated)"
    } else {
        "Optional Bearer token"
    };
    let extra_field = if state.mcp_ui.custom_stdio {
        text_input(&state.mcp_ui.custom_args_input, mono)
            .key("mcp-custom-extra")
            .label(extra_ph)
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
            .placeholder(extra_ph, p.text_dim)
            .on_edit(|s: &mut AppState| &mut s.mcp_ui.custom_args_input)
            .on_submit(|s: &mut AppState, _| s.add_custom_mcp_server())
    } else {
        secret_input(&state.mcp_ui.custom_token_input, mono)
            .key("mcp-custom-extra")
            .label(extra_ph)
            .align_y(Align::Center)
            .grow(1.0)
            .min_w(120.0)
            .h(28.0)
            .px(10.0)
            .radius(radius::SM)
            .fill(p.bg)
            .border(1.0, p.border.alpha(0.55))
            .color(p.text)
            .placeholder(extra_ph, p.text_dim)
            .on_secret_edit(|s: &mut AppState| &mut s.mcp_ui.custom_token_input)
            .on_submit(|s: &mut AppState, _| s.add_custom_mcp_server())
    };
    col()
        .key("mcp-custom-view")
        .w_full()
        .gap(10.0)
        .padding(14.0)
        .radius(radius::MD)
        .continuous_corners()
        .clip_rounded(radius::MD)
        .fill(p.bg_panel)
        .border(1.0, p.border.alpha(0.55))
        .child(group_label("ADD CUSTOM MCP SERVER", p))
        .child(
            text("Connect any remote Streamable HTTP endpoint or local stdio command.")
                .font(TextStyle::new(11.5, 400.0))
                .color(p.text_dim),
        )
        .child(mode_row)
        .child(
            text_input(&state.mcp_ui.name_input, mono)
                .key("mcp-custom-name")
                .label("Server name")
                .single_line()
                .align_y(Align::Center)
                .w_full()
                .h(28.0)
                .px(10.0)
                .radius(radius::SM)
                .fill(p.bg)
                .border(1.0, p.border.alpha(0.55))
                .color(p.text)
                .placeholder("Server name (e.g. my-api)", p.text_dim)
                .on_edit(|s: &mut AppState| &mut s.mcp_ui.name_input)
                .on_submit(|s: &mut AppState, _| s.add_custom_mcp_server()),
        )
        .child(
            text_input(&state.mcp_ui.target_input, mono)
                .key("mcp-custom-target")
                .label(target_ph)
                .single_line()
                .align_y(Align::Center)
                .w_full()
                .h(28.0)
                .px(10.0)
                .radius(radius::SM)
                .fill(p.bg)
                .border(1.0, p.border.alpha(0.55))
                .color(p.text)
                .placeholder(target_ph, p.text_dim)
                .on_edit(|s: &mut AppState| &mut s.mcp_ui.target_input)
                .on_submit(|s: &mut AppState, _| s.add_custom_mcp_server()),
        )
        .child(
            row()
                .w_full()
                .center_y()
                .gap(8.0)
                .child(extra_field)
                .child(action_button(
                    "mcp-custom-add".into(),
                    "Add server",
                    "Add custom MCP server".into(),
                    BtnTone::Accent,
                    p,
                    |s: &mut AppState| s.add_custom_mcp_server(),
                )),
        )
}
