//! Generic Rune view builder for `EditorState`.

use std::rc::Rc;

use rune::tok::{TextStyle, radius, space, type_};
use rune::{
    Align, Color, Cursor, El, Icon, Key, Phase, ScrollSpec, SurfaceFit, TextEdit, Tx, col, el,
    icon, row, text, text_input,
};
use rune_kit_core::diff::{DiffState, DiffView};
use rune_kit_core::{CodeEditor, Kit, file_icon};
use selt_shared::preferences::ThemeId;

use crate::kit::{SeltPalette, code_font_family, palette, with_selt_kit};
use crate::model::{EditorContent, EditorTab};
use crate::tabs::EditorState;

pub type TabActionHook<S> = Rc<dyn Fn(&mut S, usize, &mut Tx)>;
pub type TabMoveHook<S> = Rc<dyn Fn(&mut S, usize, usize, &mut Tx)>;
pub type TabMenuHook<S> = Rc<dyn Fn(&mut S, usize, f32, f32, &mut Tx)>;
pub type EditorTxHook<S> = Rc<dyn Fn(&mut S, &mut Tx)>;
pub type EditorMenuHook<S> = Rc<dyn Fn(&mut S, f32, f32, &mut Tx)>;

#[derive(Clone)]
pub struct EditorHooks<S: 'static> {
    pub get: Rc<dyn Fn(&S) -> &EditorState>,
    pub get_mut: Rc<dyn Fn(&mut S) -> &mut EditorState>,
    pub on_activate_tab: TabActionHook<S>,
    pub on_close_tab: TabActionHook<S>,
    pub on_move_tab: TabMoveHook<S>,
    pub on_pin_tab: TabActionHook<S>,
    pub on_tab_context_menu: TabMenuHook<S>,
    pub on_save_active: EditorTxHook<S>,
    pub on_after_edit: EditorTxHook<S>,
    pub on_code_context_menu: EditorMenuHook<S>,
    pub on_toggle_wrap: EditorTxHook<S>,
    pub on_open_preview: EditorTxHook<S>,
    pub is_expanded: Rc<dyn Fn(&S) -> bool>,
    pub on_toggle_expand: EditorTxHook<S>,
    pub on_minimize: EditorTxHook<S>,
}

static BROWSER_ICON: Icon = Icon {
    name: "browser-preview",
    view: 24.0,
    body: r#"<rect x="3" y="4" width="18" height="16" rx="2" fill="none" stroke="currentColor" stroke-width="1.8"/><path d="M3 9h18" fill="none" stroke="currentColor" stroke-width="1.8"/>"#,
};

fn toolbar_button<S: 'static>(
    key: &'static str,
    label: &'static str,
    active: bool,
    p: SeltPalette,
    on_press: impl Fn(&mut S, &mut Tx) + 'static,
) -> El {
    toolbar_button_ex(key, label, label, active, false, p, on_press)
}

fn toolbar_button_ex<S: 'static>(
    key: &'static str,
    display: &'static str,
    a11y_label: &'static str,
    active: bool,
    disabled: bool,
    p: SeltPalette,
    on_press: impl Fn(&mut S, &mut Tx) + 'static,
) -> El {
    let mut btn = el()
        .key(key)
        .role("button")
        .label(a11y_label)
        .checked(active)
        .h(26.0)
        .px(6.0)
        .shrink_by(0.0)
        .center()
        .radius(6.0)
        .fill(if active {
            p.bg_raised
        } else {
            Color::TRANSPARENT
        })
        .child(
            text(display)
                .font(type_::LABEL)
                .color(if disabled {
                    p.text_dim.alpha(0.4)
                } else if active {
                    p.accent
                } else {
                    p.text_dim
                })
                .a11y_hidden(),
        );
    if !disabled {
        btn = btn
            .focusable(true)
            .cursor(Cursor::Pointer)
            .hover(p.bg_hover)
            .on_press(on_press);
    }
    btn
}

const EDITOR_COMPACT_BREAKPOINT: f32 = 640.0;

fn editor_is_compact(pane_width: f32) -> bool {
    pane_width > 0.0 && pane_width < EDITOR_COMPACT_BREAKPOINT
}

fn editor_code_actions<S: 'static>(
    state: &EditorState,
    compact: bool,
    p: SeltPalette,
    hooks: &EditorHooks<S>,
) -> El {
    let mut row_el = row().center_y().gap(4.0);
    if compact {
        row_el = row_el.w_full().min_w(0.0).flex_wrap();
    }
    if let Some(active) = state.active_tab()
        && active.is_code()
    {
        let diff_on = matches!(
            active.content,
            EditorContent::Code {
                show_diff: true,
                ..
            }
        );
        let save_label = if active.dirty { "Save*" } else { "Save" };
        let on_save = hooks.on_save_active.clone();
        let get_mut_diff = hooks.get_mut.clone();
        let on_toggle_wrap = hooks.on_toggle_wrap.clone();
        let get_mut_find = hooks.get_mut.clone();

        row_el = row_el
            .child(toolbar_button(
                "editor-save",
                save_label,
                active.dirty,
                p,
                move |s: &mut S, tx: &mut Tx| on_save(s, tx),
            ))
            .child(toolbar_button(
                "editor-find-toggle",
                "Find",
                state.find_open,
                p,
                move |s: &mut S, tx: &mut Tx| {
                    let st = get_mut_find(s);
                    if st.find_open {
                        st.close_find();
                    } else {
                        st.open_find();
                        tx.focus("editor-find-input", false);
                    }
                },
            ))
            .child(toolbar_button(
                "editor-diff-toggle",
                "Diff",
                diff_on,
                p,
                move |s: &mut S, _tx: &mut Tx| get_mut_diff(s).toggle_diff(),
            ))
            .child(toolbar_button(
                "editor-wrap-toggle",
                "Wrap",
                state.word_wrap,
                p,
                move |s: &mut S, tx: &mut Tx| on_toggle_wrap(s, tx),
            ));
    }
    row_el
}

fn tab_bar<S: 'static>(
    state: &EditorState,
    compact: bool,
    expanded: bool,
    p: SeltPalette,
    hooks: &EditorHooks<S>,
) -> El {
    let mut tabs_row = row().h_full().center_y().gap(2.0);

    let tab_count = state.tabs.len();
    for (idx, tab) in state.tabs.iter().enumerate() {
        let is_active = state.active == Some(idx);
        let on_activate = hooks.on_activate_tab.clone();
        let on_close = hooks.on_close_tab.clone();
        let on_move = hooks.on_move_tab.clone();
        let on_pin = hooks.on_pin_tab.clone();
        let on_tab_menu = hooks.on_tab_context_menu.clone();
        let label_text = tab.title.clone();
        let wrap_key = format!("editor-tab-wrap-{idx}");
        let close_key = format!("editor-tab-close-{idx}");
        let tab_key = format!("editor-tab-{idx}");

        let title_style = TextStyle::new(12.0, if is_active { 600.0 } else { 500.0 });
        let on_activate_press = hooks.on_activate_tab.clone();
        let mut body = row()
            .key(tab_key)
            .role("tab")
            .label(tab.rel_path.clone())
            .checked(is_active)
            .focusable(true)
            .h_full()
            .pl(10.0)
            .pr(4.0)
            .center_y()
            .gap(6.0)
            .cursor(Cursor::Pointer)
            .on_press(move |s: &mut S, tx: &mut Tx| on_activate_press(s, idx, tx))
            .on_drag(move |s: &mut S, drag, tx| {
                if drag.phase != Phase::Up || drag.cancelled() {
                    return;
                }
                if drag.dx.abs() >= 28.0 && tab_count > 1 {
                    let steps = (drag.dx / 96.0).round() as isize;
                    let steps = if steps == 0 {
                        if drag.dx > 0.0 { 1 } else { -1 }
                    } else {
                        steps
                    };
                    let target = (idx as isize + steps).clamp(0, (tab_count - 1) as isize) as usize;
                    if target != idx {
                        on_move(s, idx, target, tx);
                    }
                } else {
                    on_activate(s, idx, tx);
                    if drag.clicks >= 2 {
                        on_pin(s, idx, tx);
                    }
                }
            })
            .on_secondary_press(move |s: &mut S, press, tx| {
                on_tab_menu(s, idx, press.x, press.y, tx);
            })
            .child(
                icon(file_icon(&tab.title), 12.0)
                    .color(if is_active { p.accent } else { p.text_dim })
                    .a11y_hidden(),
            )
            .child(
                text(label_text)
                    .font(if tab.is_preview {
                        title_style.italic()
                    } else {
                        title_style
                    })
                    .max_w(140.0)
                    .truncate()
                    .color(if is_active { p.text } else { p.text_dim })
                    .a11y_hidden(),
            );
        if tab.dirty {
            body = body.child(
                text("M")
                    .font(TextStyle::new(10.5, 600.0).mono())
                    .color(p.accent)
                    .shrink_by(0.0)
                    .a11y_hidden(),
            );
        }
        let close_btn = el()
            .key(close_key)
            .role("button")
            .label(format!("Close {}", tab.title))
            .focusable(true)
            .size(18.0, 18.0)
            .mr(4.0)
            .shrink_by(0.0)
            .center()
            .radius(4.0)
            .cursor(Cursor::Pointer)
            .hover(p.bg_raised)
            .on_press(move |s: &mut S, tx: &mut Tx| on_close(s, idx, tx))
            .child(
                text("×")
                    .font(TextStyle::new(12.0, 400.0))
                    .color(if is_active {
                        p.text_dim
                    } else {
                        p.text_dim.alpha(0.55)
                    })
                    .a11y_hidden(),
            );
        let wrap = row()
            .key(wrap_key)
            .h_full()
            .shrink_by(0.0)
            .center_y()
            .gap(1.0)
            .fill(if is_active {
                p.accent.alpha(0.04)
            } else {
                Color::TRANSPARENT
            })
            .hover(if is_active {
                p.accent.alpha(0.04)
            } else {
                p.bg_hover.alpha(0.55)
            })
            .border_sides(
                [0.0, 0.0, 2.0, 0.0],
                if is_active {
                    p.accent
                } else {
                    Color::TRANSPARENT
                },
            )
            .child(body)
            .child(close_btn);
        tabs_row = tabs_row.child(wrap);
    }

    let mut actions = if compact {
        row().center_y().gap(4.0)
    } else {
        editor_code_actions(state, false, p, hooks)
    };
    let on_open_preview = hooks.on_open_preview.clone();
    let on_expand = hooks.on_toggle_expand.clone();
    let on_min = hooks.on_minimize.clone();
    actions = actions.child(
        row()
            .center_y()
            .gap(2.0)
            .shrink_by(0.0)
            .child(
                el().key("editor-open-preview")
                    .role("button")
                    .label("Open Web Preview")
                    .focusable(true)
                    .size(26.0, 26.0)
                    .shrink_by(0.0)
                    .center()
                    .radius(6.0)
                    .cursor(Cursor::Pointer)
                    .fill(Color::TRANSPARENT)
                    .hover(p.bg_hover)
                    .on_press(move |s: &mut S, tx: &mut Tx| on_open_preview(s, tx))
                    .child(icon(&BROWSER_ICON, 14.0).color(p.text_dim).a11y_hidden()),
            )
            .child(
                el().key("editor-expand-toggle")
                    .role("button")
                    .label(if expanded {
                        "Restore split view"
                    } else {
                        "Expand editor"
                    })
                    .help(if expanded {
                        "Restore agent panel"
                    } else {
                        "Expand editor (hide agent panel)"
                    })
                    .checked(expanded)
                    .focusable(true)
                    .size(26.0, 26.0)
                    .shrink_by(0.0)
                    .center()
                    .radius(6.0)
                    .cursor(Cursor::Pointer)
                    .fill(if expanded {
                        p.bg_raised
                    } else {
                        Color::TRANSPARENT
                    })
                    .hover(p.bg_hover)
                    .on_press(move |s: &mut S, tx: &mut Tx| on_expand(s, tx))
                    .child(
                        text(if expanded { "⤡" } else { "⤢" })
                            .font(TextStyle::new(13.5, 500.0))
                            .color(if expanded { p.accent } else { p.text_dim })
                            .a11y_hidden(),
                    ),
            )
            .child(toolbar_button_ex(
                "editor-minimize",
                "–",
                "Minimize editor",
                false,
                false,
                p,
                move |s: &mut S, tx: &mut Tx| on_min(s, tx),
            )),
    );

    let tabs_scroll = row()
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .center_y()
        .scroll_x()
        .scroll_x_wheel(true)
        .child(tabs_row);

    row()
        .key("editor-tabs")
        .w_full()
        .h(42.0)
        .pl(10.0)
        .pr(8.0)
        .center_y()
        .gap(6.0)
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
        .child(tabs_scroll)
        .child(actions)
}

fn diagnostics_strip(tab: &EditorTab, p: SeltPalette) -> Option<El> {
    if tab.diagnostics.is_empty() && !tab.disk_conflict {
        return None;
    }
    let mono = TextStyle::new(11.5, 400.0).mono();
    let errors = tab.diagnostics.iter().filter(|d| d.is_error).count();
    let warnings = tab.diagnostics.len().saturating_sub(errors);
    let summary = match (tab.disk_conflict, tab.diagnostics.first()) {
        (true, Some(first)) => format!(
            "File changed on disk · {}E {}W · L{}:{} {}",
            errors,
            warnings,
            first.line + 1,
            first.col + 1,
            first.message
        ),
        (false, Some(first)) => format!(
            "{}E {}W · L{}:{} {}",
            errors,
            warnings,
            first.line + 1,
            first.col + 1,
            first.message
        ),
        (true, None) => "File changed on disk while unsaved".to_string(),
        (false, None) => return None,
    };
    let ink = if errors > 0 || tab.disk_conflict {
        p.red
    } else {
        p.yellow
    };

    Some(
        row()
            .key("editor-diagnostics")
            .w_full()
            .min_w(0.0)
            .h(24.0)
            .px(space::S3)
            .center_y()
            .gap(space::S2)
            .fill(p.bg_panel)
            .border_sides([1.0, 0.0, 0.0, 0.0], p.border.alpha(0.55))
            .child(text(summary).font(mono).color(ink).min_w(0.0).truncate()),
    )
}

fn platform_shortcut_chip(letter: char) -> String {
    if cfg!(target_os = "macos") {
        format!("⌘{letter}")
    } else {
        format!("Ctrl+{letter}")
    }
}

fn empty_editor(p: SeltPalette) -> El {
    let mono = TextStyle::new(11.0, 500.0).mono();
    let hint_chip = |key: String, label: &str| -> El {
        row()
            .shrink_by(0.0)
            .center_y()
            .gap(4.0)
            .child(
                el().px(5.0)
                    .h(20.0)
                    .center()
                    .radius(5.0)
                    .fill(p.bg_raised)
                    .child(text(key).font(mono).color(p.text_dim)),
            )
            .child(text(label).font(type_::LABEL).color(p.text_dim))
    };

    col()
        .grow(1.0)
        .w_full()
        .min_w(0.0)
        .center()
        .gap(10.0)
        .padding(space::S6)
        .child(
            text("Selt")
                .font(TextStyle::new(18.0, 600.0))
                .color(p.text)
                .max_w_full()
                .min_w(0.0)
                .wrap(),
        )
        .child(
            text("Open a folder to start — the agent edits live beside its terminal.")
                .font(type_::BODY)
                .color(p.text_dim)
                .max_w_full()
                .min_w(0.0)
                .wrap(),
        )
        .child(
            row()
                .max_w_full()
                .min_w(0.0)
                .pt(4.0)
                .gap(10.0)
                .center()
                .flex_wrap()
                .child(hint_chip(platform_shortcut_chip('O'), "open folder"))
                .child(hint_chip(platform_shortcut_chip('K'), "commands"))
                .child(hint_chip(platform_shortcut_chip('P'), "files"))
                .child(hint_chip(platform_shortcut_chip('T'), "terminal")),
        )
}

fn code_body<S: 'static>(
    s: &S,
    state: &EditorState,
    tab: &EditorTab,
    theme: ThemeId,
    p: SeltPalette,
    kit: &Kit,
    hooks: &EditorHooks<S>,
) -> El {
    let EditorContent::Code {
        edit,
        version,
        language,
        show_diff,
        minimap_cache,
        ..
    } = &tab.content
    else {
        unreachable!("code_body called for non-code tab");
    };
    let doc_version = *version;
    let show_diff = *show_diff;
    let word_wrap = state.word_wrap;
    let font_size = state.font_size;
    if show_diff {
        let get_mut = hooks.get_mut.clone();
        let get_diff: Rc<dyn Fn(&S) -> &DiffState> = {
            let get = hooks.get.clone();
            Rc::new(move |app: &S| {
                let st = get(app);
                match st.active_tab().map(|t| &t.content) {
                    Some(EditorContent::Code { diff_state, .. }) => diff_state.as_ref(),
                    _ => unreachable!("diff view built only when active tab is code"),
                }
            })
        };
        let get_diff_mut: Rc<dyn Fn(&mut S) -> &mut DiffState> = Rc::new(move |app: &mut S| {
            get_mut(app)
                .active_diff_state_mut()
                .expect("active diff state")
        });
        let get_focus = hooks.get.clone();
        let on_focus = hooks.on_activate_tab.clone();
        return col()
            .key("editor-diff")
            .focusable(true)
            .focus_on_press()
            .on_press(move |s: &mut S, tx: &mut Tx| {
                if let Some(idx) = get_focus(s).active {
                    on_focus(s, idx, tx);
                }
            })
            .grow(1.0)
            .min_h(0.0)
            .w_full()
            .child(
                DiffView::new(move |app| get_diff(app), move |app| get_diff_mut(app)).build(s, kit),
            );
    }

    let get_mut_edit = hooks.get_mut.clone();
    let on_after_edit = hooks.on_after_edit.clone();
    let style =
        TextStyle::new(f32::from(font_size), 400.0).family(code_font_family(&state.font_family));

    let on_code_menu_editor = hooks.on_code_context_menu.clone();
    let editor = CodeEditor::new(edit)
        .language(language)
        .style(style)
        .wrap(word_wrap)
        .read_only(tab.read_only)
        .line_numbers(true)
        .plain()
        .internal_scroll(false)
        .without_field_menu()
        .label(format!("Code editor: {}", tab.rel_path))
        .on_edit_opt(move |app: &mut S| -> Option<&mut TextEdit> {
            get_mut_edit(app).active_text_edit_any_mut()
        })
        .on_change(move |app: &mut S, tx: &mut Tx| on_after_edit(app, tx))
        .on_secondary_press(move |s: &mut S, press, tx| {
            on_code_menu_editor(s, press.x, press.y, tx);
        })
        .build(kit);

    let scroll_box = col()
        .key("editor-code-scroll")
        .grow(1.0)
        .min_h(0.0)
        .w_full();
    let on_code_menu = hooks.on_code_context_menu.clone();
    let scroll_box = if word_wrap {
        scroll_box.scroll(ScrollSpec::default())
    } else {
        scroll_box.scroll_xy()
    };
    let code_area = scroll_box
        .fill(p.bg)
        .on_secondary_press(move |s: &mut S, press, tx| on_code_menu(s, press.x, press.y, tx))
        .child(editor);
    crate::minimap::with_optional_minimap(
        code_area,
        state.show_minimap,
        crate::minimap::MinimapInput {
            text: &edit.text,
            doc_version,
            language,
            caret_anchor: edit.anchor,
            caret_focus: edit.focus,
            diagnostics: &tab.diagnostics,
            find_matches: if state.find_open {
                &state.find_matches
            } else {
                &[]
            },
            find_index: if state.find_open {
                state.find_index
            } else {
                None
            },
            theme,
            palette: p,
            kit,
        },
        minimap_cache,
    )
}

fn find_bar<S: 'static>(state: &EditorState, p: SeltPalette, hooks: &EditorHooks<S>) -> El {
    let mono = TextStyle::new(11.5, 400.0).mono();
    let get_mut_edit = hooks.get_mut.clone();
    let get_mut_change = hooks.get_mut.clone();
    let get_mut_submit = hooks.get_mut.clone();
    let get_mut_esc = hooks.get_mut.clone();
    let get_mut_prev = hooks.get_mut.clone();
    let get_mut_next = hooks.get_mut.clone();
    let get_mut_close = hooks.get_mut.clone();

    let count_text = match (state.find_index, state.find_matches.len()) {
        (_, 0) => "0/0".to_string(),
        (Some(i), total) => format!("{}/{}", i + 1, total),
        (None, total) => format!("0/{total}"),
    };

    row()
        .key("editor-find-bar")
        .w_full()
        .min_w(0.0)
        .min_h(34.0)
        .py(5.0)
        .px(space::S2)
        .center_y()
        .gap(6.0)
        .flex_wrap()
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
        .child(
            text_input(&state.find_input, mono)
                .key("editor-find-input")
                .label("Find in file")
                .single_line()
                .align_y(Align::Center)
                .grow(1.0)
                .min_w(100.0)
                .h(24.0)
                .px(8.0)
                .radius(6.0)
                .fill(p.bg)
                .border(1.0, p.border)
                .color(p.text)
                .placeholder("Find in file…", p.text_dim)
                .on_edit(move |s: &mut S| &mut get_mut_edit(s).find_input)
                .on_input_change(move |s: &mut S, tx: &mut Tx| {
                    let st = get_mut_change(s);
                    st.refresh_find_matches();
                    st.scroll_active_caret_into_view(tx);
                })
                .on_submit(move |s: &mut S, tx: &mut Tx| {
                    let st = get_mut_submit(s);
                    st.step_find(true);
                    st.scroll_active_caret_into_view(tx);
                })
                .on_key(move |s: &mut S, ev, _| {
                    if matches!(ev.key, Key::Escape) {
                        get_mut_esc(s).close_find();
                        return true;
                    }
                    false
                }),
        )
        .child(
            row()
                .shrink_by(0.0)
                .center_y()
                .gap(4.0)
                .child(
                    text(count_text)
                        .font(TextStyle::new(11.0, 500.0).mono())
                        .color(p.text_dim),
                )
                .child(toolbar_button_ex(
                    "editor-find-prev",
                    "↑",
                    "Previous match",
                    false,
                    false,
                    p,
                    move |s: &mut S, tx: &mut Tx| {
                        let st = get_mut_prev(s);
                        st.step_find(false);
                        st.scroll_active_caret_into_view(tx);
                    },
                ))
                .child(toolbar_button_ex(
                    "editor-find-next",
                    "↓",
                    "Next match",
                    false,
                    false,
                    p,
                    move |s: &mut S, tx: &mut Tx| {
                        let st = get_mut_next(s);
                        st.step_find(true);
                        st.scroll_active_caret_into_view(tx);
                    },
                ))
                .child(toolbar_button_ex(
                    "editor-find-close",
                    "×",
                    "Close find",
                    false,
                    false,
                    p,
                    move |s: &mut S, _| get_mut_close(s).close_find(),
                )),
        )
}

fn image_body<S: 'static>(
    tab: &EditorTab,
    image: &rune::Image,
    zoom: f32,
    p: SeltPalette,
    hooks: &EditorHooks<S>,
) -> El {
    let get_mut_in = hooks.get_mut.clone();
    let get_mut_out = hooks.get_mut.clone();
    let get_mut_fit = hooks.get_mut.clone();
    let controls = row()
        .w_full()
        .min_w(0.0)
        .min_h(30.0)
        .py(4.0)
        .px(space::S3)
        .center_y()
        .gap(space::S2)
        .flex_wrap()
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
        .child(
            text(format!("{} · {:.0}%", tab.rel_path, zoom * 100.0))
                .font(type_::LABEL)
                .color(p.text_dim)
                .grow(1.0)
                .min_w(100.0)
                .truncate(),
        )
        .child(
            row()
                .shrink_by(0.0)
                .center_y()
                .gap(space::S2)
                .flex_wrap()
                .child(toolbar_button_ex(
                    "img-zoom-out",
                    "-",
                    "Zoom out",
                    false,
                    zoom <= 0.251,
                    p,
                    move |s: &mut S, _| {
                        get_mut_out(s).adjust_image_zoom(0.8);
                    },
                ))
                .child(toolbar_button_ex(
                    "img-zoom-fit",
                    "100%",
                    "Reset zoom",
                    false,
                    false,
                    p,
                    move |s: &mut S, _| {
                        get_mut_fit(s).adjust_image_zoom(0.0);
                    },
                ))
                .child(toolbar_button_ex(
                    "img-zoom-in",
                    "+",
                    "Zoom in",
                    false,
                    zoom >= 3.99,
                    p,
                    move |s: &mut S, _| {
                        get_mut_in(s).adjust_image_zoom(1.25);
                    },
                )),
        );

    let (iw, ih) = image.pixels().size();
    let viewport = if (zoom - 1.0).abs() > 0.01 && iw > 0 && ih > 0 {
        col()
            .key("editor-image-scroll")
            .grow(1.0)
            .min_h(0.0)
            .w_full()
            .scroll_xy()
            .child(
                el().size((iw as f32 * zoom).max(1.0), (ih as f32 * zoom).max(1.0))
                    .shrink_by(0.0)
                    .pixels_fit(image.pixels(), SurfaceFit::Fit),
            )
    } else {
        let canvas = el()
            .grow(1.0)
            .w_full()
            .min_h(0.0)
            .pixels_fit(image.pixels(), SurfaceFit::Fit);
        col()
            .grow(1.0)
            .min_h(0.0)
            .w_full()
            .center()
            .clip_rounded(0.0)
            .child(canvas)
    };

    let get_focus = hooks.get.clone();
    let on_focus = hooks.on_activate_tab.clone();
    col()
        .key("editor-image-view")
        .focusable(true)
        .focus_on_press()
        .on_press(move |s: &mut S, tx: &mut Tx| {
            if let Some(idx) = get_focus(s).active {
                on_focus(s, idx, tx);
            }
        })
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .child(controls)
        .child(viewport)
}

#[allow(clippy::too_many_arguments)]
fn pdf_body<S: 'static>(
    tab: &EditorTab,
    page: usize,
    page_count: usize,
    rendered_page: Option<&rune::Pixels>,
    loading: bool,
    zoom: f32,
    error: Option<&str>,
    p: SeltPalette,
    hooks: &EditorHooks<S>,
) -> El {
    let get_mut_prev = hooks.get_mut.clone();
    let get_mut_next = hooks.get_mut.clone();
    let get_mut_zoom_out = hooks.get_mut.clone();
    let get_mut_zoom_fit = hooks.get_mut.clone();
    let get_mut_zoom_in = hooks.get_mut.clone();
    let get_mut_key = hooks.get_mut.clone();
    let prev_disabled = loading || page == 0;
    let next_disabled = loading || page_count == 0 || page + 1 >= page_count;
    let status_text = if loading && page_count == 0 {
        format!("{} · Loading PDF…", tab.rel_path)
    } else if loading {
        format!(
            "{} · Page {}/{} · Rendering… · {:.0}%",
            tab.rel_path,
            page + 1,
            page_count.max(1),
            zoom * 100.0
        )
    } else {
        format!(
            "{} · Page {}/{} · {:.0}%",
            tab.rel_path,
            page + 1,
            page_count.max(1),
            zoom * 100.0
        )
    };
    let controls = row()
        .w_full()
        .min_w(0.0)
        .min_h(30.0)
        .py(4.0)
        .px(space::S3)
        .center_y()
        .gap(space::S2)
        .flex_wrap()
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
        .child(
            text(status_text)
                .font(type_::LABEL)
                .color(p.text_dim)
                .grow(1.0)
                .min_w(100.0)
                .truncate(),
        )
        .child(
            row()
                .shrink_by(0.0)
                .center_y()
                .gap(space::S2)
                .flex_wrap()
                .child(toolbar_button_ex(
                    "pdf-zoom-out",
                    "-",
                    "Zoom out PDF",
                    false,
                    zoom <= 0.251,
                    p,
                    move |s: &mut S, _| {
                        get_mut_zoom_out(s).adjust_pdf_zoom(0.8);
                    },
                ))
                .child(toolbar_button_ex(
                    "pdf-zoom-fit",
                    "100%",
                    "Reset PDF zoom",
                    false,
                    false,
                    p,
                    move |s: &mut S, _| {
                        get_mut_zoom_fit(s).adjust_pdf_zoom(0.0);
                    },
                ))
                .child(toolbar_button_ex(
                    "pdf-zoom-in",
                    "+",
                    "Zoom in PDF",
                    false,
                    zoom >= 3.99,
                    p,
                    move |s: &mut S, _| {
                        get_mut_zoom_in(s).adjust_pdf_zoom(1.25);
                    },
                ))
                .child(toolbar_button_ex(
                    "pdf-prev",
                    "Prev",
                    "Previous PDF page",
                    false,
                    prev_disabled,
                    p,
                    move |s: &mut S, _| {
                        get_mut_prev(s).step_pdf_page(-1);
                    },
                ))
                .child(toolbar_button_ex(
                    "pdf-next",
                    "Next",
                    "Next PDF page",
                    false,
                    next_disabled,
                    p,
                    move |s: &mut S, _| {
                        get_mut_next(s).step_pdf_page(1);
                    },
                )),
        );

    let body = if let Some(pixels) = rendered_page {
        let (pw, ph) = pixels.size();
        if (zoom - 1.0).abs() > 0.01 && pw > 0 && ph > 0 {
            col()
                .key("editor-pdf-scroll")
                .grow(1.0)
                .min_h(0.0)
                .w_full()
                .scroll_xy()
                .child(
                    el().size((pw as f32 * zoom).max(1.0), (ph as f32 * zoom).max(1.0))
                        .shrink_by(0.0)
                        .pixels_fit(pixels, SurfaceFit::Fit),
                )
        } else {
            el().grow(1.0)
                .w_full()
                .min_h(0.0)
                .pixels_fit(pixels, SurfaceFit::Fit)
        }
    } else if loading {
        col()
            .grow(1.0)
            .w_full()
            .center()
            .child(text("Loading PDF…").font(type_::BODY).color(p.text_dim))
    } else {
        col().grow(1.0).w_full().center().child(
            text(error.unwrap_or("Unable to preview PDF").to_string())
                .font(type_::BODY)
                .color(p.text_dim),
        )
    };

    let get_focus = hooks.get.clone();
    let on_focus = hooks.on_activate_tab.clone();
    col()
        .key("editor-pdf-view")
        .focusable(true)
        .focus_on_press()
        .on_press(move |s: &mut S, tx: &mut Tx| {
            if let Some(idx) = get_focus(s).active {
                on_focus(s, idx, tx);
            }
        })
        .on_key(move |s: &mut S, ev, _| {
            if ev.mods.cmd || ev.mods.ctrl || ev.mods.alt || ev.mods.shift {
                return false;
            }
            match ev.key {
                Key::Left | Key::PageUp => {
                    get_mut_key(s).step_pdf_page(-1);
                    true
                }
                Key::Right | Key::PageDown => {
                    get_mut_key(s).step_pdf_page(1);
                    true
                }
                _ => false,
            }
        })
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .child(controls)
        .child(body)
}

pub fn editor_pane<S: 'static>(s: &S, theme: ThemeId, hooks: &EditorHooks<S>) -> El {
    let p = palette(theme);
    let state = (hooks.get)(s);
    let compact = editor_is_compact(state.pane_width);
    let expanded = (hooks.is_expanded)(s);
    let get_mut_layout = hooks.get_mut.clone();

    let mut root = col()
        .key("editor-pane")
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .h_full()
        .radius(radius::LG)
        .continuous_corners()
        .clip_rounded(radius::LG)
        .fill(p.bg)
        .border(1.0, p.border)
        .on_layout_tx(move |s: &mut S, rect: [f32; 4], tx: &mut Tx| {
            let st = get_mut_layout(s);
            let prev = st.pane_width;
            st.pane_width = rect[2];
            if editor_is_compact(prev) == editor_is_compact(rect[2]) {
                tx.live_only();
            }
        })
        .child(tab_bar(state, compact, expanded, p, hooks));

    if compact && state.active_tab().is_some_and(EditorTab::is_code) {
        root = root.child(
            row()
                .key("editor-compact-actions")
                .w_full()
                .min_w(0.0)
                .min_h(32.0)
                .px(8.0)
                .py(4.0)
                .center_y()
                .flex_wrap()
                .fill(p.bg_panel)
                .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
                .child(editor_code_actions(state, true, p, hooks)),
        );
    }

    let active_shows_code_surface = state.active_tab().is_some_and(|t| {
        matches!(
            t.content,
            EditorContent::Code {
                show_diff: false,
                ..
            }
        )
    });
    if state.find_open && active_shows_code_surface {
        root = root.child(find_bar(state, p, hooks));
    }

    if let Some(tab) = state.active_tab() {
        let body = match &tab.content {
            EditorContent::Code { .. } => {
                with_selt_kit(theme, |kit| code_body(s, state, tab, theme, p, kit, hooks))
            }
            EditorContent::Image { image, zoom } => image_body(tab, image, *zoom, p, hooks),
            EditorContent::Pdf {
                page,
                page_count,
                rendered_page,
                loading,
                zoom,
                error,
                ..
            } => pdf_body(
                tab,
                *page,
                *page_count,
                rendered_page.as_ref(),
                *loading,
                *zoom,
                error.as_deref(),
                p,
                hooks,
            ),
        };
        root = root.child(body);
        if let Some(strip) = diagnostics_strip(tab, p) {
            root = root.child(strip);
        }
    } else {
        root = root.child(empty_editor(p));
    }

    root
}
