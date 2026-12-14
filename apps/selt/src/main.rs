//! Selt desktop shell rendered natively via `anomalyco/rune`.

#![forbid(unsafe_code)]

mod theme;

use rune::tok::{TextStyle, radius, space, type_};
use rune::{AppSpec, Cx, El, col, el, row, spacer, text};
use selt_shared::preferences::ThemeId;

use theme::{SeltPalette, palette};

struct AppState {
    theme: ThemeId,
    show_explorer: bool,
    show_terminal: bool,
    show_editor: bool,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            theme: ThemeId::Dark,
            show_explorer: true,
            show_terminal: true,
            show_editor: true,
        }
    }
}

fn theme_key(theme: ThemeId) -> &'static str {
    match theme {
        ThemeId::Dark => "theme-dark",
        ThemeId::Light => "theme-light",
        ThemeId::HighContrast => "theme-high-contrast",
        ThemeId::Atom => "theme-atom",
    }
}

fn theme_pill(p: SeltPalette, active: ThemeId, target: ThemeId) -> El {
    let selected = active == target;
    let fill = if selected { p.accent } else { p.bg_raised };
    let fg = if selected { p.on_accent } else { p.text_dim };
    let hover = if selected { p.accent } else { p.bg_hover };

    el().key(theme_key(target))
        .role("button")
        .label(target.label())
        .checked(selected)
        .focusable(true)
        .h(24.0)
        .px(space::S2)
        .center_y()
        .radius(radius::SM)
        .fill(fill)
        .hover(hover)
        .border(1.0, if selected { p.accent } else { p.border })
        .on_press(move |s: &mut AppState| s.theme = target)
        .child(
            text(target.label())
                .font(type_::LABEL)
                .color(fg)
                .a11y_hidden(),
        )
}

fn project_rail(state: &AppState, p: SeltPalette) -> El {
    let mono_label = TextStyle::new(11.0, 600.0).mono();
    let theme_buttons = ThemeId::ALL
        .into_iter()
        .fold(col().w_full().gap(4.0), |c, id| {
            c.child(theme_pill(p, state.theme, id))
        });

    col()
        .key("project-rail")
        .w(210.0)
        .h_full()
        .padding(space::S3)
        .gap(space::S3)
        .fill(p.bg_panel)
        .border_sides([0.0, 1.0, 0.0, 0.0], p.border)
        .child(
            row()
                .w_full()
                .center_y()
                .justify_between()
                .child(text("SELT").font(mono_label).color(p.accent))
                .child(
                    el().key("toggle-explorer")
                        .role("button")
                        .label("Hide explorer")
                        .focusable(true)
                        .h(22.0)
                        .px(space::S2)
                        .center()
                        .radius(radius::SM)
                        .fill(p.bg_raised)
                        .hover(p.bg_hover)
                        .border(1.0, p.border)
                        .on_press(|s: &mut AppState| s.show_explorer = false)
                        .child(
                            text("Hide")
                                .font(type_::LABEL)
                                .color(p.text_dim)
                                .a11y_hidden(),
                        ),
                ),
        )
        .child(
            col()
                .w_full()
                .padding(space::S2)
                .gap(4.0)
                .radius(radius::SM)
                .fill(p.bg_raised)
                .border(1.0, p.border)
                .child(text("ATTENTION").font(type_::SECTION).color(p.text_dim))
                .child(text("0 items").font(type_::BODY).color(p.text)),
        )
        .child(
            col()
                .w_full()
                .gap(4.0)
                .child(text("PROJECTS").font(type_::SECTION).color(p.text_dim))
                .child(text("No folder open").font(type_::BODY).color(p.text_dim)),
        )
        .child(spacer())
        .child(
            col()
                .w_full()
                .gap(6.0)
                .child(text("THEME").font(type_::SECTION).color(p.text_dim))
                .child(theme_buttons),
        )
}

fn pane_header(title: &'static str, badge: &'static str, p: SeltPalette) -> El {
    let mono = TextStyle::new(11.5, 500.0).mono();
    row()
        .w_full()
        .h(34.0)
        .px(space::S3)
        .center_y()
        .gap(space::S2)
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border)
        .child(
            el().px(space::S2)
                .h(22.0)
                .center_y()
                .radius(radius::SM)
                .fill(p.bg_raised)
                .border(1.0, p.border)
                .child(text(title).font(mono).color(p.text)),
        )
        .child(text(badge).font(type_::LABEL).color(p.text_dim))
}

fn terminal_pane(p: SeltPalette) -> El {
    let mono = TextStyle::new(13.0, 400.0).mono();
    col()
        .key("terminal-pane")
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .fill(p.bg)
        .border_sides([0.0, 1.0, 0.0, 0.0], p.border)
        .child(pane_header("Agent (core)", "term-1", p))
        .child(
            col()
                .grow(1.0)
                .w_full()
                .center()
                .gap(space::S2)
                .padding(space::S6)
                .child(
                    text("Run /login and /models to start")
                        .font(mono)
                        .color(p.text),
                )
                .child(
                    text("Native Rune GPU shell — terminal remains source of truth")
                        .font(type_::BODY)
                        .color(p.text_dim),
                ),
        )
}

fn editor_pane(p: SeltPalette) -> El {
    col()
        .key("editor-pane")
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .fill(p.bg)
        .child(pane_header("Editor", "no file open", p))
        .child(
            col()
                .grow(1.0)
                .w_full()
                .center()
                .gap(space::S2)
                .padding(space::S6)
                .child(
                    text("Files the agent edits open here live")
                        .font(type_::TITLE)
                        .color(p.text),
                )
                .child(
                    text("Open a project folder or start an agent run to inspect changes")
                        .font(type_::BODY)
                        .color(p.text_dim),
                ),
        )
}

fn status_bar(state: &AppState, p: SeltPalette) -> El {
    let mono = TextStyle::new(11.0, 500.0).mono();
    let mut left = row().center_y().gap(space::S2);
    if !state.show_explorer {
        left = left.child(
            el().key("restore-explorer")
                .role("button")
                .label("Show explorer")
                .focusable(true)
                .h(18.0)
                .px(space::S2)
                .center()
                .radius(4.0)
                .fill(p.bg_raised)
                .hover(p.bg_hover)
                .border(1.0, p.border)
                .on_press(|s: &mut AppState| s.show_explorer = true)
                .child(
                    text("Explorer")
                        .font(type_::LABEL)
                        .color(p.text)
                        .a11y_hidden(),
                ),
        );
    }
    left = left.child(
        text(format!("Theme: {}", state.theme.label()))
            .font(mono)
            .color(p.text_dim),
    );

    row()
        .key("status-bar")
        .w_full()
        .h(26.0)
        .px(space::S3)
        .center_y()
        .justify_between()
        .fill(p.bg_panel)
        .border_sides([1.0, 0.0, 0.0, 0.0], p.border)
        .child(left)
        .child(text("Selt 0.2.0 · Rune").font(mono).color(p.accent))
}

fn view(state: &AppState, _cx: &mut Cx<AppState>) -> El {
    let p = palette(state.theme);
    let mut workspace = row().w_full().grow(1.0).min_h(0.0);

    if state.show_explorer {
        workspace = workspace.child(project_rail(state, p));
    }
    if state.show_terminal {
        workspace = workspace.child(terminal_pane(p));
    }
    if state.show_editor {
        workspace = workspace.child(editor_pane(p));
    }

    col()
        .w_full()
        .h_full()
        .fill(p.bg)
        .child(workspace)
        .child(status_bar(state, p))
}

fn main() {
    rune::run(AppSpec::<AppState> {
        scenes: &[
            ("light", |s| s.theme = ThemeId::Light),
            ("high-contrast", |s| s.theme = ThemeId::HighContrast),
            ("atom", |s| s.theme = ThemeId::Atom),
        ],
        ..AppSpec::new("Selt", (1280.0, 800.0), AppState::default, view)
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    fn test_runtime() -> Runtime<AppState> {
        let env = Env {
            system_dark: true,
            scale: 2.0,
        };
        let mut rt = Runtime::new(AppState::default(), view, (1280.0, 800.0), env);
        rt.frame(0.0);
        rt
    }

    #[test]
    fn default_layout_renders_all_primary_panes() {
        let rt = test_runtime();
        assert!(rt.presented("project-rail").is_some());
        assert!(rt.presented("terminal-pane").is_some());
        assert!(rt.presented("editor-pane").is_some());
        assert!(rt.presented("status-bar").is_some());
    }

    #[test]
    fn clicking_theme_pill_switches_active_theme() {
        let mut rt = test_runtime();
        let (x, y) = rt.find("theme-light").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.theme, ThemeId::Light);
    }

    #[test]
    fn toggle_and_restore_explorer_updates_project_rail() {
        let mut rt = test_runtime();
        let (hx, hy) = rt.find("toggle-explorer").unwrap();
        rt.pointer_down(hx, hy);
        rt.pointer_up(hx, hy);
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.show_explorer);
        assert!(rt.find("project-rail").is_none());

        let (rx, ry) = rt.find("restore-explorer").unwrap();
        rt.pointer_down(rx, ry);
        rt.pointer_up(rx, ry);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.show_explorer);
        assert!(rt.find("project-rail").is_some());
    }
}
