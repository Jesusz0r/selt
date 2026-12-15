//! Generic Rune view builder for `EditorState`.

use std::rc::Rc;

use rune::tok::{TextStyle, space, type_};
use rune::{
    Align, Color, El, Key, Phase, ScrollSpec, SurfaceFit, TextEdit, Tx, col, el, icon, row, spacer,
    text, text_input,
};
use rune_kit_core::diff::{DiffState, DiffView};
use rune_kit_core::{CodeEditor, Kit, file_icon};
use selt_shared::preferences::ThemeId;

use crate::kit::{SeltPalette, code_font_family, palette, selt_kit};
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
    pub on_minimize: EditorTxHook<S>,
}

fn toolbar_button<S: 'static>(
    key: &'static str,
    label: &'static str,
    active: bool,
    p: SeltPalette,
    on_press: impl Fn(&mut S, &mut Tx) + 'static,
) -> El {
    el().key(key)
        .role("button")
        .label(label)
        .checked(active)
        .focusable(true)
        .h(24.0)
        .px(space::S2)
        .center()
        .radius(6.0)
        .fill(if active {
            p.bg_raised
        } else {
            Color::TRANSPARENT
        })
        .hover(p.bg_hover)
        .border(1.0, if active { p.accent } else { Color::TRANSPARENT })
        .on_press(on_press)
        .child(
            text(label)
                .font(type_::LABEL)
                .color(if active { p.accent } else { p.text_dim })
                .a11y_hidden(),
        )
}

fn tab_bar<S: 'static>(state: &EditorState, p: SeltPalette, hooks: &EditorHooks<S>) -> El {
    let mono = TextStyle::new(11.5, 500.0).mono();
    let mut tabs_row = row().center_y().gap(4.0);

    let tab_count = state.tabs.len();
    for (idx, tab) in state.tabs.iter().enumerate() {
        let is_active = state.active == Some(idx);
        let on_activate = hooks.on_activate_tab.clone();
        let on_close = hooks.on_close_tab.clone();
        let on_move = hooks.on_move_tab.clone();
        let on_pin = hooks.on_pin_tab.clone();
        let on_tab_menu = hooks.on_tab_context_menu.clone();
        let label_text = tab.title.clone();
        let close_key = format!("editor-tab-close-{idx}");
        let tab_key = format!("editor-tab-{idx}");

        let mut pill = row()
            .key(tab_key)
            .role("tab")
            .label(tab.rel_path.clone())
            .focusable(true)
            .h(26.0)
            .pl(10.0)
            .pr(6.0)
            .center_y()
            .gap(6.0)
            .radius(7.0)
            .fill(if is_active {
                p.bg_raised
            } else {
                Color::TRANSPARENT
            })
            .hover(p.bg_hover)
            .border(
                1.0,
                if is_active {
                    p.border
                } else {
                    Color::TRANSPARENT
                },
            )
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
                    .font(if tab.is_preview { mono.italic() } else { mono })
                    .color(if is_active { p.text } else { p.text_dim })
                    .a11y_hidden(),
            );
        if tab.dirty {
            pill = pill.child(
                text("M")
                    .font(TextStyle::new(10.5, 600.0).mono())
                    .color(p.accent)
                    .a11y_hidden(),
            );
        }
        let pill = pill.child(
            el().key(close_key)
                .role("button")
                .label(format!("Close {}", tab.title))
                .focusable(true)
                .size(16.0, 16.0)
                .center()
                .radius(4.0)
                .hover(p.bg_hover)
                .on_press(move |s: &mut S, tx: &mut Tx| on_close(s, idx, tx))
                .child(text("×").font(type_::LABEL).color(p.text_dim).a11y_hidden()),
        );
        tabs_row = tabs_row.child(pill);
    }

    let mut actions = row().center_y().gap(4.0);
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

        actions = actions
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
    let on_min = hooks.on_minimize.clone();
    actions = actions.child(toolbar_button(
        "editor-minimize",
        "–",
        false,
        p,
        move |s: &mut S, tx: &mut Tx| on_min(s, tx),
    ));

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
        .h(38.0)
        .px(space::S2)
        .center_y()
        .gap(space::S2)
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border)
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
    let summary = if let Some(first) = tab.diagnostics.first() {
        format!(
            "{}E {}W · L{}:{} {}",
            errors,
            warnings,
            first.line + 1,
            first.col + 1,
            first.message
        )
    } else {
        "File changed on disk while unsaved".to_string()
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
            .h(24.0)
            .px(space::S3)
            .center_y()
            .gap(space::S2)
            .fill(p.bg_panel)
            .border_sides([1.0, 0.0, 0.0, 0.0], p.border)
            .child(text(summary).font(mono).color(ink).truncate()),
    )
}

fn empty_editor(p: SeltPalette) -> El {
    let mono = TextStyle::new(11.0, 500.0).mono();
    let hint_chip = |key: &str, label: &str| -> El {
        row()
            .center_y()
            .gap(4.0)
            .child(
                el().px(5.0)
                    .h(20.0)
                    .center()
                    .radius(5.0)
                    .fill(p.bg_panel)
                    .border(1.0, p.border)
                    .child(text(key).font(mono).color(p.text)),
            )
            .child(text(label).font(type_::LABEL).color(p.text_dim))
    };

    col()
        .grow(1.0)
        .w_full()
        .center()
        .gap(10.0)
        .padding(space::S6)
        .child(text("Selt").font(TextStyle::new(18.0, 600.0)).color(p.text))
        .child(
            text("Open a folder to start — the agent edits live beside its terminal.")
                .font(type_::BODY)
                .color(p.text_dim),
        )
        .child(
            row()
                .pt(4.0)
                .gap(12.0)
                .center_y()
                .child(hint_chip("⌘O", "open folder"))
                .child(hint_chip("⌘K", "commands"))
                .child(hint_chip("⌘P", "files"))
                .child(hint_chip("⌘T", "terminal")),
        )
}

fn code_body<S: 'static>(
    s: &S,
    state: &EditorState,
    tab: &EditorTab,
    p: SeltPalette,
    kit: &Kit,
    hooks: &EditorHooks<S>,
) -> El {
    let EditorContent::Code {
        edit,
        language,
        show_diff,
        ..
    } = &tab.content
    else {
        unreachable!("code_body called for non-code tab");
    };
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
        return col()
            .key("editor-diff")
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

    let editor = CodeEditor::new(edit)
        .language(language)
        .style(style)
        .wrap(word_wrap)
        .line_numbers(true)
        .plain()
        .internal_scroll(false)
        .label(format!("Code editor: {}", tab.rel_path))
        .on_edit_opt(move |app: &mut S| -> Option<&mut TextEdit> {
            get_mut_edit(app).active_text_edit_mut()
        })
        .on_change(move |app: &mut S, tx: &mut Tx| on_after_edit(app, tx))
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
    let get_mut_jump = hooks.get_mut.clone();
    crate::minimap::with_optional_minimap(
        code_area,
        state.show_minimap,
        &edit.text,
        &tab.diagnostics,
        p,
        move |s: &mut S, line| get_mut_jump(s).goto_line_col(line + 1, 1),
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
        .h(34.0)
        .px(space::S2)
        .center_y()
        .gap(6.0)
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border)
        .child(
            text_input(&state.find_input, mono)
                .key("editor-find-input")
                .label("Find in file")
                .single_line()
                .align_y(Align::Center)
                .grow(1.0)
                .min_w(120.0)
                .h(24.0)
                .px(8.0)
                .radius(6.0)
                .fill(p.bg)
                .border(1.0, p.border)
                .color(p.text)
                .placeholder("Find in file…", p.text_dim)
                .on_edit(move |s: &mut S| &mut get_mut_edit(s).find_input)
                .on_input_change(move |s: &mut S, _| get_mut_change(s).refresh_find_matches())
                .on_submit(move |s: &mut S, _| get_mut_submit(s).step_find(true))
                .on_key(move |s: &mut S, ev, _| {
                    if matches!(ev.key, Key::Escape) {
                        get_mut_esc(s).close_find();
                        return true;
                    }
                    false
                }),
        )
        .child(
            text(count_text)
                .font(TextStyle::new(11.0, 500.0).mono())
                .color(p.text_dim),
        )
        .child(toolbar_button(
            "editor-find-prev",
            "↑",
            false,
            p,
            move |s: &mut S, _| get_mut_prev(s).step_find(false),
        ))
        .child(toolbar_button(
            "editor-find-next",
            "↓",
            false,
            p,
            move |s: &mut S, _| get_mut_next(s).step_find(true),
        ))
        .child(toolbar_button(
            "editor-find-close",
            "×",
            false,
            p,
            move |s: &mut S, _| get_mut_close(s).close_find(),
        ))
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
        .h(30.0)
        .px(space::S3)
        .center_y()
        .gap(space::S2)
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border)
        .child(
            text(format!("{} · {:.0}%", tab.rel_path, zoom * 100.0))
                .font(type_::LABEL)
                .color(p.text_dim),
        )
        .child(spacer())
        .child(toolbar_button(
            "img-zoom-out",
            "-",
            false,
            p,
            move |s: &mut S, _| {
                get_mut_out(s).adjust_image_zoom(0.8);
            },
        ))
        .child(toolbar_button(
            "img-zoom-fit",
            "100%",
            false,
            p,
            move |s: &mut S, _| {
                get_mut_fit(s).adjust_image_zoom(0.0);
            },
        ))
        .child(toolbar_button(
            "img-zoom-in",
            "+",
            false,
            p,
            move |s: &mut S, _| {
                get_mut_in(s).adjust_image_zoom(1.25);
            },
        ));

    let canvas = el()
        .grow(1.0)
        .w_full()
        .min_h(0.0)
        .scale(zoom)
        .pixels_fit(image.pixels(), SurfaceFit::Fit);

    col()
        .key("editor-image-view")
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .child(controls)
        .child(
            col()
                .grow(1.0)
                .min_h(0.0)
                .w_full()
                .center()
                .clip_rounded(0.0)
                .child(canvas),
        )
}

fn pdf_body<S: 'static>(
    tab: &EditorTab,
    page: usize,
    page_count: usize,
    rendered_page: Option<&rune::Pixels>,
    error: Option<&str>,
    p: SeltPalette,
    hooks: &EditorHooks<S>,
) -> El {
    let get_mut_prev = hooks.get_mut.clone();
    let get_mut_next = hooks.get_mut.clone();
    let controls = row()
        .w_full()
        .h(30.0)
        .px(space::S3)
        .center_y()
        .gap(space::S2)
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border)
        .child(
            text(format!(
                "{} · Page {}/{}",
                tab.rel_path,
                page + 1,
                page_count.max(1)
            ))
            .font(type_::LABEL)
            .color(p.text_dim),
        )
        .child(spacer())
        .child(toolbar_button(
            "pdf-prev",
            "Prev",
            false,
            p,
            move |s: &mut S, _| {
                get_mut_prev(s).step_pdf_page(-1);
            },
        ))
        .child(toolbar_button(
            "pdf-next",
            "Next",
            false,
            p,
            move |s: &mut S, _| {
                get_mut_next(s).step_pdf_page(1);
            },
        ));

    let body = if let Some(pixels) = rendered_page {
        el().grow(1.0)
            .w_full()
            .min_h(0.0)
            .pixels_fit(pixels, SurfaceFit::Fit)
    } else {
        col().grow(1.0).w_full().center().child(
            text(error.unwrap_or("Unable to preview PDF").to_string())
                .font(type_::BODY)
                .color(p.text_dim),
        )
    };

    col()
        .key("editor-pdf-view")
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .child(controls)
        .child(body)
}

pub fn editor_pane<S: 'static>(s: &S, theme: ThemeId, hooks: &EditorHooks<S>) -> El {
    let p = palette(theme);
    let kit = selt_kit(theme);
    let state = (hooks.get)(s);

    let mut root = col()
        .key("editor-pane")
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .h_full()
        .radius(10.0)
        .clip_rounded(10.0)
        .fill(p.bg)
        .border(1.0, p.border)
        .child(tab_bar(state, p, hooks));

    if state.find_open && state.active_tab().is_some_and(|t| t.is_code()) {
        root = root.child(find_bar(state, p, hooks));
    }

    if let Some(tab) = state.active_tab() {
        let body = match &tab.content {
            EditorContent::Code { .. } => code_body(s, state, tab, p, &kit, hooks),
            EditorContent::Image { image, zoom } => image_body(tab, image, *zoom, p, hooks),
            EditorContent::Pdf {
                page,
                page_count,
                rendered_page,
                error,
                ..
            } => pdf_body(
                tab,
                *page,
                *page_count,
                rendered_page.as_ref(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::EditorDiagnostic;
    use rune::{Env, Runtime};

    struct DemoApp {
        editor: EditorState,
    }

    fn demo_hooks() -> EditorHooks<DemoApp> {
        EditorHooks {
            get: Rc::new(|s| &s.editor),
            get_mut: Rc::new(|s| &mut s.editor),
            on_activate_tab: Rc::new(|s, idx, _| s.editor.active = Some(idx)),
            on_close_tab: Rc::new(|s, idx, _| {
                s.editor.close_tab(idx);
            }),
            on_move_tab: Rc::new(|s, from, to, _| s.editor.move_tab(from, to)),
            on_pin_tab: Rc::new(|s, idx, _| s.editor.pin_tab(idx)),
            on_tab_context_menu: Rc::new(|_, _, _, _, _| {}),
            on_save_active: Rc::new(|s, _| {
                if let Some(tab) = s.editor.active_tab() {
                    let path = tab.rel_path.clone();
                    if let EditorContent::Code { edit, .. } = &tab.content {
                        let text = edit.text.clone();
                        s.editor.mark_saved(&path, &text);
                    }
                }
            }),
            on_after_edit: Rc::new(|s, _| {
                s.editor.sync_dirty_after_edit();
            }),
            on_code_context_menu: Rc::new(|_, _, _, _| {}),
            on_toggle_wrap: Rc::new(|s, _| {
                s.editor.word_wrap = !s.editor.word_wrap;
            }),
            on_minimize: Rc::new(|_, _| {}),
        }
    }

    fn demo_view(s: &DemoApp, _: &mut rune::Cx<DemoApp>) -> El {
        editor_pane(s, ThemeId::Dark, &demo_hooks())
    }

    #[test]
    fn code_editor_renders_diff_wrap_and_diagnostics_in_rune_runtime() {
        let mut editor = EditorState::default();
        editor.open_text("src/lib.rs", "pub fn hello() -> i32 {\n    42\n}\n", false);
        editor.set_diagnostics(
            "src/lib.rs",
            vec![EditorDiagnostic {
                line: 0,
                col: 7,
                is_error: false,
                message: "unused function".into(),
                source: Some("rust-analyzer".into()),
            }],
        );

        let mut rt = Runtime::new(
            DemoApp { editor },
            demo_view,
            (900.0, 600.0),
            Env {
                system_dark: true,
                scale: 2.0,
            },
        );
        rt.frame(0.0);

        assert!(rt.find("editor-pane").is_some());
        assert!(rt.find("editor-tabs").is_some());
        assert!(rt.find("editor-code-scroll").is_some());
        assert!(rt.find("editor-diagnostics").is_some());

        rt.click("editor-wrap-toggle");
        rt.frame(1.0 / 60.0);
        assert!(rt.state.editor.word_wrap);

        rt.click("editor-diff-toggle");
        rt.frame(1.0 / 60.0);
        assert!(rt.find("editor-diff").is_some());

        rt.click("editor-find-toggle");
        rt.frame(1.0 / 60.0);
        assert!(rt.find("editor-find-bar").is_some());
        assert!(rt.find("editor-find-input").is_some());
    }
}
