use std::thread;
use std::time::{Duration, Instant};

use selt_shared::preferences::ThemeId;

use selt_terminal::state::TerminalManager;
use selt_terminal::theme::terminal_theme;

#[test]
fn manager_spawns_real_pty_and_drains_output_into_emulator() {
    let mut mgr = TerminalManager::new(None);
    let id = mgr
        .spawn_command(
            "echo".into(),
            "/bin/sh".into(),
            vec!["-c".into(), "printf 'phase2-mgr-ok\\n'; exit 0".into()],
            std::env::temp_dir(),
        )
        .expect("spawn command");

    assert_eq!(id, "term-1");
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        mgr.poll();
        if mgr.active_tab().and_then(|t| t.exited_code).is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }

    let tab = mgr.active_tab().unwrap();
    assert_eq!(tab.exited_code, Some(0));
    let theme = terminal_theme(ThemeId::Dark, false);
    let snap = tab.emulator.snapshot(&theme, None);
    assert!(snap.lines.iter().any(|l| l.text.contains("phase2-mgr-ok")));
}

#[test]
fn set_font_size_resizes_active_tab_from_last_viewport() {
    let mut mgr = TerminalManager::new(None);
    mgr.seed_demo_tab("term", b"hello\r\n");
    assert!(mgr.resize_active_to_pixels(648.0, 384.0));
    let (cols_13, rows_13) = (mgr.tabs[0].cols, mgr.tabs[0].rows);
    mgr.set_font_size(18);
    let tab = mgr.active_tab().unwrap();
    assert_eq!(mgr.font_size, 18);
    assert!(tab.cols < cols_13 && tab.rows < rows_13);
}

#[test]
fn spawn_and_tab_switch_inherit_last_viewport_dimensions() {
    let mut mgr = TerminalManager::new(None);
    mgr.seed_demo_tab("seed", b"hello\r\n");
    assert!(mgr.resize_active_to_pixels(640.0, 800.0));
    let expected = mgr.grid_size_for_pixels(640.0, 800.0);
    assert!(expected.1 >= 40, "expected >= 40 rows, got {}", expected.1);
    let dir = std::env::temp_dir();
    mgr.spawn_shell_path(dir.clone(), "/bin/sh".into()).unwrap();
    let expected_title = dir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "sh".into());
    assert_eq!(mgr.tabs[1].title, expected_title);
    assert_eq!((mgr.tabs[1].cols, mgr.tabs[1].rows), expected);
    mgr.tabs[0].cols = 80;
    mgr.tabs[0].rows = 24;
    mgr.next_tab();
    assert_eq!(mgr.active, Some(0));
    assert_eq!((mgr.tabs[0].cols, mgr.tabs[0].rows), expected);
}

#[test]
fn per_project_isolation_keeps_tabs_independent_and_scopes_roster() {
    let mut mgr = TerminalManager::new(None);
    mgr.set_active_project("proj-a");
    let a1 = mgr.seed_demo_tab("a1", b"alpha");
    let _a2 = mgr.seed_demo_tab("a2", b"alpha2");
    assert_eq!(mgr.visible_tab_indices(), vec![0, 1]);

    mgr.set_active_project("proj-b");
    assert!(mgr.visible_tab_indices().is_empty());
    assert!(mgr.active_tab().is_none());

    mgr.spawn_shell_path(std::env::temp_dir(), "/bin/sh".to_string())
        .expect("spawn in proj-b");
    assert_eq!(mgr.visible_tab_indices(), vec![2]);
    assert_eq!(mgr.to_roster_entries().len(), 1);

    mgr.next_tab();
    assert_eq!(mgr.active, Some(2));

    mgr.set_active_project("proj-a");
    assert_eq!(mgr.visible_tab_indices(), vec![0, 1]);
    assert!(mgr.to_roster_entries().is_empty());
    mgr.next_tab();
    assert_eq!(mgr.active_tab().map(|t| t.id.as_str()), Some(a1.as_str()));
}

#[test]
fn wheel_accumulator_and_find_navigation_work_cleanly() {
    let mut mgr = TerminalManager::new(None);
    let mut buf = Vec::new();
    for i in 0..30 {
        buf.extend_from_slice(format!("row-{i:02} findme\r\n").as_bytes());
    }
    mgr.seed_demo_tab("sh", &buf);
    mgr.open_find();
    assert!(mgr.find.open);
    mgr.find.query.text = "findme".into();
    mgr.refresh_find();
    assert_eq!(mgr.find.matches.len(), 30);
    mgr.step_find(1);
    assert_eq!(mgr.find.active_index, 1);

    mgr.scroll_active_to_bottom();
    // Small sub-line wheel deltas accumulate until exceeding line_h (~18px).
    assert!(mgr.handle_wheel(10.0, 20.0, 20.0));
    assert_eq!(mgr.active_tab().unwrap().emulator.display_offset(), 0);
    assert!(mgr.handle_wheel(10.0, 20.0, 20.0));
    assert!(mgr.active_tab().unwrap().emulator.display_offset() > 0);
}

#[test]
fn ime_preedit_and_commit_delivers_accented_utf8_to_pty() {
    use rune::Ime;

    let mut mgr = TerminalManager::new(None);
    mgr.spawn_command(
        "cat".into(),
        "/bin/sh".into(),
        vec![
            "-c".into(),
            "IFS= read -r line; printf 'got:%s\\n' \"$line\"; exit 0".into(),
        ],
        std::env::temp_dir(),
    )
    .expect("spawn command");

    assert!(mgr.handle_ime(&Ime::Preedit("´".into(), Some((0, 2)), Vec::new())));
    assert_eq!(mgr.ime_preedit.as_deref(), Some("´"));

    assert!(mgr.handle_ime(&Ime::Commit("áéñ\n".into())));
    assert!(mgr.ime_preedit.is_none());

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        mgr.poll();
        if mgr.active_tab().and_then(|t| t.exited_code).is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }

    let tab = mgr.active_tab().unwrap();
    assert_eq!(tab.exited_code, Some(0));
    let theme = terminal_theme(ThemeId::Dark, false);
    let snap = tab.emulator.snapshot(&theme, None);
    assert!(
        snap.lines.iter().any(|l| l.text.contains("got:áéñ")),
        "expected accented UTF-8 committed via IME in terminal output, got: {:?}",
        snap.lines.iter().map(|l| &l.text).collect::<Vec<_>>()
    );
}

#[test]
fn terminal_view_publishes_ime_cursor_and_renders_preedit_overlay() {
    use rune::{Env, Ime, Runtime};
    use selt_terminal::view::{TerminalHooks, terminal_pane};
    use std::rc::Rc;

    struct TestApp {
        mgr: TerminalManager,
        ime_active: bool,
    }

    fn test_hooks() -> TerminalHooks<TestApp> {
        TerminalHooks {
            get: Rc::new(|s| &s.mgr),
            get_find_mut: Rc::new(|s| &mut s.mgr.find.query),
            get_tab_rename_mut: Rc::new(|s| &mut s.mgr.tab_rename.edit),
            has_project: Rc::new(|_| false),
            on_new_tab: Rc::new(|_, _| {}),
            on_new_agent: Rc::new(|_, _| {}),
            on_new_shell: Rc::new(|_, _| {}),
            on_open_folder: Rc::new(|_, _| {}),
            on_activate_tab: Rc::new(|s, idx, _| s.mgr.activate_tab(idx)),
            on_close_tab: Rc::new(|s, idx, _| s.mgr.close_tab(idx)),
            on_move_tab: Rc::new(|s, from, to, _| s.mgr.move_tab(from, to)),
            on_begin_tab_rename: Rc::new(|_, _, _| {}),
            on_commit_tab_rename: Rc::new(|_, _| {}),
            on_cancel_tab_rename: Rc::new(|_, _| {}),
            on_tab_context_menu: Rc::new(|_, _, _, _, _| {}),
            on_toggle_find: Rc::new(|_, _| {}),
            on_find_step: Rc::new(|_, _, _| {}),
            on_jump_bottom: Rc::new(|_, _| {}),
            on_viewport_layout: Rc::new(|_, _, _| {}),
            on_wheel: Rc::new(|_, _, _| false),
            on_focus: Rc::new(|_, _| {}),
            on_key: Rc::new(|_, _, _| false),
            on_paste: Rc::new(|_, _, _| {}),
            on_selection_drag: Rc::new(|_, _, _, _, _, _, _, _, _| {}),
            on_selection_drag_cancel: Rc::new(|s, _| s.mgr.end_selection_drag()),
            on_copy: Rc::new(|_, _| {}),
            on_select_all: Rc::new(|_, _| {}),
            on_open_link: Rc::new(|_, _, _| {}),
            on_transcript_fold: Rc::new(|_, _, _| {}),
            is_ime_active: Rc::new(|s| s.ime_active),
            is_drop_hover: Rc::new(|_| false),
            on_drop_hover: Rc::new(|_, _, _| {}),
            on_drop_files: Rc::new(|_, _, _| {}),
            on_context_menu: Rc::new(|_, _, _| {}),
            is_expanded: Rc::new(|_| false),
            on_toggle_expand: Rc::new(|_, _| {}),
            on_minimize: Rc::new(|_, _| {}),
        }
    }

    let mut mgr = TerminalManager::new(None);
    mgr.seed_demo_tab("agent", b"> ");

    let mut rt = Runtime::new(
        TestApp {
            mgr,
            ime_active: true,
        },
        |s, _| terminal_pane(s, ThemeId::Dark, &test_hooks()),
        (640.0, 480.0),
        Env::new(true, 1.0),
    );
    rt.frame(0.0);
    assert!(
        rt.ime_area.is_some(),
        "active terminal must advertise ime_cursor area so macOS dead keys work"
    );
    assert!(rt.presented("terminal-ime-preedit").is_none());

    rt.update(|s, _| {
        s.mgr
            .handle_ime(&Ime::Preedit("´".into(), Some((0, 2)), Vec::new()));
    });
    rt.frame(0.0);
    assert!(
        rt.presented("terminal-ime-preedit").is_some(),
        "dead-key preedit must render at the cursor"
    );

    rt.update(|s, _| {
        s.mgr.handle_ime(&Ime::Commit("á".into()));
    });
    rt.frame(0.0);
    assert!(rt.presented("terminal-ime-preedit").is_none());

    rt.update(|s, _| {
        s.ime_active = false;
    });
    rt.frame(0.0);
    assert!(
        rt.ime_area.is_none(),
        "inactive terminal must release ime_cursor area"
    );
}

#[test]
fn manager_drains_osc52_clipboard_from_active_agent_pty_and_blocks_shell_tabs() {
    let mut mgr = TerminalManager::new(None);
    // 1. Untrusted Shell tab emitting OSC 52 must NOT overwrite the clipboard.
    mgr.spawn_command(
        "shell-osc52".into(),
        "/bin/sh".into(),
        vec![
            "-c".into(),
            "printf '\\033]52;c;aGVsbG8gZnJvbSBvc2M1MgpsaW5lIDI=\\007'; exit 0".into(),
        ],
        std::env::temp_dir(),
    )
    .expect("spawn shell osc52 command");
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        mgr.poll();
        if mgr.active_tab().and_then(|t| t.exited_code).is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(
        mgr.take_clipboard_copy().is_none(),
        "shell tabs must not silently overwrite OS clipboard via OSC 52"
    );

    // 2. Active Agent tab emitting OSC 52 ("hello from osc52\nline 2") succeeds.
    mgr.spawn_agent(
        std::env::temp_dir(),
        "/bin/sh".into(),
        vec![
            "-c".into(),
            "printf '\\033]52;c;aGVsbG8gZnJvbSBvc2M1MgpsaW5lIDI=\\007'; exit 0".into(),
        ],
        Vec::new(),
        None,
        None,
    )
    .expect("spawn agent osc52 command");

    let mut copied = None;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        mgr.poll();
        if let Some(clip) = mgr.take_clipboard_copy() {
            copied = Some(clip);
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }

    assert_eq!(copied.as_deref(), Some("hello from osc52\nline 2"));
    assert!(mgr.take_clipboard_copy().is_none());
}

#[test]
fn debounced_resize_wakes_and_flushes_when_idle() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mut mgr = TerminalManager::new(None);
    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&wakes);
    mgr.set_waker(Arc::new(move || {
        wakes_cb.fetch_add(1, Ordering::SeqCst);
    }));
    mgr.seed_demo_tab("idle", b"prompt> ");

    // First resize applies immediately.
    assert!(mgr.resize_active_to_pixels(600.0, 400.0));
    let first_cols = mgr.active_tab().unwrap().cols;

    // Second resize within 50ms debounce window defers and schedules idle wake.
    assert!(!mgr.resize_active_to_pixels(900.0, 400.0));
    assert!(mgr.has_pending_resize());
    assert_eq!(mgr.active_tab().unwrap().cols, first_cols);

    // Wait for the delayed wakeup to fire even with zero PTY output.
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline && wakes.load(Ordering::SeqCst) == 0 {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        wakes.load(Ordering::SeqCst) >= 1,
        "debounced resize must trigger waker when idle"
    );
    thread::sleep(Duration::from_millis(5));
    assert!(mgr.poll());
    assert!(!mgr.has_pending_resize());
    assert!(mgr.active_tab().unwrap().cols > first_cols);
}

#[test]
fn background_tab_output_does_not_trigger_active_ui_redraw() {
    let mut mgr = TerminalManager::new(None);
    // Tab 0: background tab emitting continuous output without exiting immediately.
    mgr.spawn_command(
        "bg-worker".into(),
        "/bin/sh".into(),
        vec![
            "-c".into(),
            "printf 'bg-chunk-1\\n'; sleep 0.25; exit 0".into(),
        ],
        std::env::temp_dir(),
    )
    .expect("spawn bg tab");
    // Tab 1 (active): static demo tab.
    mgr.seed_demo_tab("active-tab", b"active\r\n");
    assert_eq!(mgr.active, Some(1));

    let mut bg_received_without_redraw = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let changed = mgr.poll();
        let theme = terminal_theme(ThemeId::Dark, false);
        let bg_snap = mgr.tabs[0].emulator.snapshot(&theme, None);
        if bg_snap.lines.iter().any(|l| l.text.contains("bg-chunk-1")) {
            if !changed && mgr.tabs[0].exited_code.is_none() {
                bg_received_without_redraw = true;
            }
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        bg_received_without_redraw,
        "background tab plain output should be ingested without triggering an active UI redraw"
    );
}

#[test]
fn agent_alt_screen_plain_click_opens_osc8_file_link_and_ignores_composer_band() {
    use rune::{Env, Runtime};
    use selt_shared::preferences::ThemeId;
    use selt_terminal::links::TerminalLinkTarget;
    use selt_terminal::state::TerminalTabKind;
    use selt_terminal::view::{TerminalHooks, terminal_pane};
    use std::rc::Rc;

    struct ClickApp {
        mgr: TerminalManager,
        opened: Vec<TerminalLinkTarget>,
    }

    fn click_hooks() -> TerminalHooks<ClickApp> {
        TerminalHooks {
            get: Rc::new(|s| &s.mgr),
            get_find_mut: Rc::new(|s| &mut s.mgr.find.query),
            get_tab_rename_mut: Rc::new(|s| &mut s.mgr.tab_rename.edit),
            has_project: Rc::new(|_| true),
            on_new_tab: Rc::new(|_, _| {}),
            on_new_agent: Rc::new(|_, _| {}),
            on_new_shell: Rc::new(|_, _| {}),
            on_open_folder: Rc::new(|_, _| {}),
            on_activate_tab: Rc::new(|s, idx, _| s.mgr.activate_tab(idx)),
            on_close_tab: Rc::new(|s, idx, _| s.mgr.close_tab(idx)),
            on_move_tab: Rc::new(|s, from, to, _| s.mgr.move_tab(from, to)),
            on_begin_tab_rename: Rc::new(|_, _, _| {}),
            on_commit_tab_rename: Rc::new(|_, _| {}),
            on_cancel_tab_rename: Rc::new(|_, _| {}),
            on_tab_context_menu: Rc::new(|_, _, _, _, _| {}),
            on_toggle_find: Rc::new(|_, _| {}),
            on_find_step: Rc::new(|_, _, _| {}),
            on_jump_bottom: Rc::new(|_, _| {}),
            on_viewport_layout: Rc::new(|s, rect, _| {
                s.mgr.resize_active_to_pixels(rect[2], rect[3]);
            }),
            on_wheel: Rc::new(|_, _, _| false),
            on_focus: Rc::new(|_, _| {}),
            on_key: Rc::new(|_, _, _| false),
            on_paste: Rc::new(|_, _, _| {}),
            on_selection_drag: Rc::new(|s, phase, x, y, _sx, _sy, clicks, _shift, _| match phase {
                rune::Phase::Down => s.mgr.start_selection(x, y, clicks),
                rune::Phase::Move => s.mgr.update_selection(x, y),
                rune::Phase::Up => s.mgr.end_selection_drag(),
            }),
            on_selection_drag_cancel: Rc::new(|s, _| s.mgr.end_selection_drag()),
            on_copy: Rc::new(|_, _| {}),
            on_select_all: Rc::new(|_, _| {}),
            on_open_link: Rc::new(|s, target, _| {
                s.mgr.end_selection_drag();
                s.opened.push(target);
            }),
            on_transcript_fold: Rc::new(|_, _, _| {}),
            is_ime_active: Rc::new(|_| false),
            is_drop_hover: Rc::new(|_| false),
            on_drop_hover: Rc::new(|_, _, _| {}),
            on_drop_files: Rc::new(|_, _, _| {}),
            on_context_menu: Rc::new(|_, _, _| {}),
            is_expanded: Rc::new(|_| false),
            on_toggle_expand: Rc::new(|_, _| {}),
            on_minimize: Rc::new(|_, _| {}),
        }
    }

    // Enter alt-screen (`\x1b[?1049h`), place an OSC 8 markdown file link on row 1
    // and a plain file path inside the bottom composer band (row 22).
    let vt = concat!(
        "\x1b[?1049h\x1b[2J\x1b[1;1H",
        "| \x1b]8;;file://selt.local/?target=docs%2Fseo%2F01-base-tecnica.md\x1b\\",
        "\x1b[36m\x1b[4mPlan de la Fase 1\x1b[0m\x1b]8;;\x1b\\ | Avance |",
        "\x1b[22;1H│ @docs/seo/README.md │",
    );
    let mut mgr = TerminalManager::new(None);
    mgr.seed_demo_tab("agent", vt.as_bytes());
    mgr.active_tab_mut().unwrap().kind = TerminalTabKind::Agent {
        session_id: Some("sess-click".into()),
        session_file: None,
    };

    let mut rt = Runtime::new(
        ClickApp {
            mgr,
            opened: Vec::new(),
        },
        |s, _| terminal_pane(s, ThemeId::Dark, &click_hooks()),
        (640.0, 480.0),
        Env::new(true, 1.0),
    );
    rt.frame(0.0);
    rt.frame(0.016);

    let vp = rt.presented("terminal-viewport").expect("viewport rect").0;
    let (cell_w, line_h) = rt.state.mgr.cell_metrics();

    // Plain click on "Plan de la Fase 1" (row 0, col 5) opens the file in the editor.
    let link_x = vp[0] + 12.0 + cell_w * 5.5;
    let link_y = vp[1] + 10.0 + line_h * 0.5;
    rt.pointer_down(link_x, link_y);
    rt.pointer_up(link_x, link_y);
    rt.frame(0.032);
    assert_eq!(
        rt.state.opened,
        vec![TerminalLinkTarget::File {
            path: "docs/seo/01-base-tecnica.md".into(),
            line: None,
            column: None,
        }]
    );

    // Plain click inside the bottom composer band must NOT open file paths.
    let comp_x = vp[0] + 12.0 + cell_w * 6.0;
    let comp_y = vp[1] + vp[3] - line_h * 1.5;
    rt.pointer_down(comp_x, comp_y);
    rt.pointer_up(comp_x, comp_y);
    rt.frame(0.048);
    assert_eq!(
        rt.state.opened.len(),
        1,
        "plain click in composer band must not trigger on_open_link"
    );
}

#[test]
fn dec_mode_2026_timeout_drains_dsr_osc11_title_and_osc52_replies() {
    use selt_terminal::theme::color_to_rgb;

    let mut mgr = TerminalManager::new(None);
    mgr.set_theme_id(ThemeId::Light);

    // Emit an unclosed DEC 2026 synchronized update containing Title, OSC 52 clipboard copy,
    // DSR cursor-position query, and OSC 11 background-color query, then block reading stdin
    // until both replies arrive after the 250ms DEC 2026 safety timeout flushes them.
    let script = concat!(
        "stty -echo -icanon min 1 time 0; ",
        "printf '\\033[?2026h\\033]0;sync-timeout-title\\007\\033]52;c;c3luYy1jbGlw\\007\\033[6n\\033]11;?\\007'; ",
        "reply=$(dd bs=1 count=30 2>/dev/null | tr '\\033\\007' 'EB'); ",
        "printf 'REPLIED:%s\\n' \"$reply\"; ",
        "exit 0"
    );
    mgr.spawn_agent(
        std::env::temp_dir(),
        "/bin/sh".into(),
        vec!["-c".into(), script.into()],
        Vec::new(),
        None,
        None,
    )
    .expect("spawn agent sync-timeout test");

    let mut copied = None;
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        mgr.poll();
        if let Some(clip) = mgr.take_clipboard_copy() {
            copied = Some(clip);
        }
        if mgr.active_tab().and_then(|t| t.exited_code).is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }

    let tab = mgr.active_tab().unwrap();
    assert_eq!(
        tab.exited_code,
        Some(0),
        "child should receive DSR and OSC 11 replies after DEC 2026 timeout and exit 0"
    );
    assert_eq!(tab.title, "sync-timeout-title");
    assert_eq!(copied.as_deref(), Some("sync-clip"));

    let light_theme = terminal_theme(ThemeId::Light, true);
    let expected_bg = color_to_rgb(light_theme.bg);
    let expected_osc11 = format!(
        "11;rgb:{:02x}{:02x}/{:02x}{:02x}/{:02x}{:02x}",
        expected_bg.r, expected_bg.r, expected_bg.g, expected_bg.g, expected_bg.b, expected_bg.b
    );
    let snap = tab.emulator.snapshot(&light_theme, None);
    let joined: String = snap
        .lines
        .iter()
        .map(|l| l.text.as_ref())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        joined.contains("[1;1R"),
        "expected DSR reply in child output, got:\n{joined}"
    );
    assert!(
        joined.contains(&expected_osc11),
        "expected Light theme OSC 11 reply ({expected_osc11}) in child output, got:\n{joined}"
    );
}

#[test]
fn default_session_titles_and_custom_title_guard_against_osc_and_auto() {
    let mut mgr = TerminalManager::new(None);
    mgr.set_active_project("proj-x");
    assert_eq!(mgr.next_default_session_title("proj-x", None), "Session 1");
    let id1 = mgr.seed_demo_tab("Session 1", b"");
    assert_eq!(mgr.next_default_session_title("proj-x", None), "Session 2");
    assert_eq!(
        mgr.next_default_session_title("proj-x", Some(&id1)),
        "Session 1"
    );

    // Inline rename start / cancel / commit.
    assert!(mgr.start_tab_rename(0));
    assert!(mgr.tab_rename.is_open());
    mgr.tab_rename.edit.text = "Cancelled".into();
    mgr.cancel_tab_rename();
    assert!(!mgr.tab_rename.is_open());
    assert_eq!(mgr.tabs[0].title, "Session 1");
    assert!(!mgr.tabs[0].custom_title);

    // Committing unchanged "Session 1" is a no-op and does not lock custom_title.
    assert!(mgr.start_tab_rename(0));
    assert_eq!(mgr.commit_tab_rename(), None);
    assert!(!mgr.tab_rename.is_open());
    assert_eq!(mgr.tabs[0].title, "Session 1");
    assert!(!mgr.tabs[0].custom_title);

    assert!(mgr.start_tab_rename(0));
    mgr.tab_rename.edit.text = "  Billing\nAudit  ".into();
    assert_eq!(mgr.commit_tab_rename(), Some((0, "Billing Audit".into())));
    assert_eq!(mgr.tabs[0].title, "Billing Audit");
    assert!(mgr.tabs[0].custom_title);

    // Auto-title does not overwrite custom title; explicit custom title does.
    let tab_gen = mgr.tabs[0].generation;
    assert!(
        mgr.apply_tab_title(&id1, tab_gen, "Auto prompt", false)
            .is_none()
    );
    assert_eq!(mgr.tabs[0].title, "Billing Audit");
    assert_eq!(
        mgr.apply_tab_title(&id1, tab_gen, "Renamed via TUI", true)
            .as_deref(),
        Some("proj-x")
    );
    assert_eq!(mgr.tabs[0].title, "Renamed via TUI");

    // Empty auto-title resets non-custom tab back to default Session N.
    let id2 = mgr.seed_demo_tab("Fix bug", b"");
    let gen2 = mgr.tabs[1].generation;
    assert_eq!(
        mgr.apply_tab_title(&id2, gen2, "", false).as_deref(),
        Some("proj-x")
    );
    assert_eq!(mgr.tabs[1].title, "Session 1");

    // Switching tabs cancels an open inline rename.
    assert!(mgr.start_tab_rename(1));
    assert!(mgr.tab_rename.is_open());
    mgr.next_tab();
    assert!(!mgr.tab_rename.is_open());
}

#[test]
fn ime_clearing_preedit_keeps_pending_commit_active_until_commit_or_cancel() {
    use rune::{Env, Ime, Key, KeyEvent, Runtime};
    use selt_terminal::view::{TerminalHooks, terminal_pane};
    use std::rc::Rc;

    let mut mgr = TerminalManager::new(None);
    mgr.spawn_command(
        "cat".into(),
        "/bin/sh".into(),
        vec![
            "-c".into(),
            "IFS= read -r line; printf 'got:%s\\n' \"$line\"; exit 0".into(),
        ],
        std::env::temp_dir(),
    )
    .expect("spawn command");

    assert!(!mgr.has_active_ime_session());
    assert!(mgr.handle_ime(&Ime::Preedit("´".into(), Some((0, 2)), Vec::new())));
    assert!(mgr.has_active_ime_session());

    // macOS queues an empty Preedit right before Commit.
    assert!(mgr.handle_ime(&Ime::Preedit(String::new(), None, Vec::new())));
    assert!(mgr.ime_preedit.is_none());
    assert!(mgr.has_active_ime_session());

    assert!(mgr.handle_ime(&Ime::Commit("á\n".into())));
    assert!(!mgr.has_active_ime_session());

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        mgr.poll();
        if mgr.active_tab().and_then(|t| t.exited_code).is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }

    let tab = mgr.active_tab().unwrap();
    assert_eq!(tab.exited_code, Some(0));
    let theme = terminal_theme(ThemeId::Dark, false);
    let snap = tab.emulator.snapshot(&theme, None);
    assert!(
        snap.lines.iter().any(|l| l.text.contains("got:á")),
        "expected pending commit to deliver accented UTF-8, got: {:?}",
        snap.lines.iter().map(|l| &l.text).collect::<Vec<_>>()
    );

    // `Ime::Disabled` clears pending commit.
    assert!(mgr.handle_ime(&Ime::Preedit("´".into(), Some((0, 2)), Vec::new())));
    assert!(mgr.handle_ime(&Ime::Preedit(String::new(), None, Vec::new())));
    assert!(mgr.has_active_ime_session());
    assert!(mgr.handle_ime(&Ime::Disabled));
    assert!(!mgr.has_active_ime_session());

    // `send_key` clears pending commit.
    mgr.seed_demo_tab("shell", b"$ ");
    assert!(mgr.handle_ime(&Ime::Preedit("´".into(), Some((0, 2)), Vec::new())));
    assert!(mgr.handle_ime(&Ime::Preedit(String::new(), None, Vec::new())));
    assert!(mgr.has_active_ime_session());
    let _ = mgr.send_key(&KeyEvent::from(Key::Text("a".into())));
    assert!(!mgr.has_active_ime_session());

    // Focusing `terminal-viewport` invokes `hooks.on_focus`.
    struct FocusApp {
        mgr: TerminalManager,
        focus_hits: usize,
    }
    fn focus_hooks() -> TerminalHooks<FocusApp> {
        TerminalHooks {
            get: Rc::new(|s| &s.mgr),
            get_find_mut: Rc::new(|s| &mut s.mgr.find.query),
            get_tab_rename_mut: Rc::new(|s| &mut s.mgr.tab_rename.edit),
            has_project: Rc::new(|_| true),
            on_new_tab: Rc::new(|_, _| {}),
            on_new_agent: Rc::new(|_, _| {}),
            on_new_shell: Rc::new(|_, _| {}),
            on_open_folder: Rc::new(|_, _| {}),
            on_activate_tab: Rc::new(|s, idx, _| s.mgr.activate_tab(idx)),
            on_close_tab: Rc::new(|s, idx, _| s.mgr.close_tab(idx)),
            on_move_tab: Rc::new(|s, from, to, _| s.mgr.move_tab(from, to)),
            on_begin_tab_rename: Rc::new(|_, _, _| {}),
            on_commit_tab_rename: Rc::new(|_, _| {}),
            on_cancel_tab_rename: Rc::new(|_, _| {}),
            on_tab_context_menu: Rc::new(|_, _, _, _, _| {}),
            on_toggle_find: Rc::new(|_, _| {}),
            on_find_step: Rc::new(|_, _, _| {}),
            on_jump_bottom: Rc::new(|_, _| {}),
            on_viewport_layout: Rc::new(|_, _, _| {}),
            on_wheel: Rc::new(|_, _, _| false),
            on_focus: Rc::new(|s, _| s.focus_hits += 1),
            on_key: Rc::new(|_, _, _| false),
            on_paste: Rc::new(|_, _, _| {}),
            on_selection_drag: Rc::new(|_, _, _, _, _, _, _, _, _| {}),
            on_selection_drag_cancel: Rc::new(|_, _| {}),
            on_copy: Rc::new(|_, _| {}),
            on_select_all: Rc::new(|_, _| {}),
            on_open_link: Rc::new(|_, _, _| {}),
            on_transcript_fold: Rc::new(|_, _, _| {}),
            is_ime_active: Rc::new(|_| true),
            is_drop_hover: Rc::new(|_| false),
            on_drop_hover: Rc::new(|_, _, _| {}),
            on_drop_files: Rc::new(|_, _, _| {}),
            on_context_menu: Rc::new(|_, _, _| {}),
            is_expanded: Rc::new(|_| false),
            on_toggle_expand: Rc::new(|_, _| {}),
            on_minimize: Rc::new(|_, _| {}),
        }
    }
    let mut rt = Runtime::new(
        FocusApp { mgr, focus_hits: 0 },
        |s, _| terminal_pane(s, ThemeId::Dark, &focus_hooks()),
        (640.0, 480.0),
        Env::new(true, 1.0),
    );
    rt.frame(0.0);
    rt.update(|_, tx| tx.focus("terminal-viewport", false));
    rt.frame(0.0);
    assert_eq!(rt.state.focus_hits, 1);
}

#[test]
fn bell_event_from_pty_is_queued_and_drained_cleanly() {
    let mut mgr = TerminalManager::new(None);
    let tid = mgr
        .spawn_command(
            "bell".into(),
            "/bin/sh".into(),
            vec!["-c".into(), "printf '\\007'; sleep 0.05".into()],
            std::env::temp_dir(),
        )
        .expect("spawn bell command");

    let mut bells = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        mgr.poll();
        bells.extend(mgr.take_bell_terminals());
        if !bells.is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }

    assert_eq!(bells, vec![tid]);
    assert!(mgr.take_bell_terminals().is_empty());
}
