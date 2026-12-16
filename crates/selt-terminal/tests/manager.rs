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
