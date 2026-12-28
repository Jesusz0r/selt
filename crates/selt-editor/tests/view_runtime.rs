use std::rc::Rc;

use rune::{El, Env, Runtime};
use selt_editor::model::{EditorContent, EditorDiagnostic};
use selt_editor::tabs::EditorState;
use selt_editor::view::{EditorHooks, editor_pane};
use selt_shared::preferences::ThemeId;

struct DemoApp {
    editor: EditorState,
    preview_opened: bool,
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
        on_open_preview: Rc::new(|s, _| {
            s.preview_opened = true;
        }),
        is_expanded: Rc::new(|_| false),
        on_toggle_expand: Rc::new(|_, _| {}),
        on_minimize: Rc::new(|_, _| {}),
    }
}

fn demo_view(s: &DemoApp, _: &mut rune::Cx<DemoApp>) -> El {
    editor_pane(s, ThemeId::Dark, &demo_hooks())
}

#[test]
fn code_editor_renders_diff_wrap_preview_button_and_diagnostics_in_rune_runtime() {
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
        DemoApp {
            editor,
            preview_opened: false,
        },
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
    assert!(rt.find("editor-open-preview").is_some());
    assert!(rt.find("editor-code-scroll").is_some());
    assert!(rt.find("editor-diagnostics").is_some());

    rt.click("editor-open-preview");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.preview_opened);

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
