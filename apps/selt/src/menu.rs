//! Native application menu bar (`App`, `File`, `Terminal`, `View`) and key chord matching.

use std::str::FromStr;

use rune::{App, Chord, KeyEvent, MenuItem, Shortcut, Tx};

use crate::app::AppState;

fn cmd_item(
    id: &'static str,
    title: &'static str,
    menu: Option<&'static str>,
    shortcut: Option<&'static str>,
    action: fn(&mut AppState, &mut Tx),
) -> MenuItem<AppState> {
    let mut item = MenuItem::new(title, action).id(id).keys_first();
    if let Some(m) = menu {
        item = item.menu(m);
    }
    if let Some(sc) = shortcut
        && let Ok(parsed) = Shortcut::from_str(sc)
    {
        item = item.key_equivalent(parsed);
    }
    item
}

fn sub_item(
    id: &'static str,
    title: &'static str,
    action: fn(&mut AppState, &mut Tx),
) -> MenuItem<AppState> {
    MenuItem::new(title, action).id(id)
}

pub(crate) fn attach_native_menus(app: App<AppState>) -> App<AppState> {
    app
        // App menu
        .menu_item(cmd_item(
            "menu-settings",
            "Settings…",
            None,
            Some("mod+comma"),
            |s, tx| s.run_command("open-settings", tx),
        ))
        .menu_item(cmd_item(
            "menu-check-updates",
            "Check for Updates…",
            None,
            None,
            |s, tx| s.run_command("check-updates", tx),
        ))
        // File menu
        .menu_item(cmd_item(
            "menu-open-folder",
            "Open Folder…",
            Some("File"),
            Some("mod+o"),
            |s, tx| s.run_command("open-folder", tx),
        ))
        .menu_item(cmd_item(
            "menu-new-file",
            "New File",
            Some("File"),
            Some("mod+alt+n"),
            |s, tx| s.run_command("new-file", tx),
        ))
        .menu_item(cmd_item(
            "menu-new-folder",
            "New Folder",
            Some("File"),
            Some("mod+alt+shift+n"),
            |s, tx| s.run_command("new-folder", tx),
        ))
        .menu_item(MenuItem::separator().menu("File"))
        .menu_item(cmd_item(
            "menu-save",
            "Save",
            Some("File"),
            Some("mod+s"),
            |s, tx| s.run_command("save", tx),
        ))
        .menu_item(cmd_item(
            "menu-save-all",
            "Save All",
            Some("File"),
            Some("mod+alt+s"),
            |s, tx| s.run_command("save-all", tx),
        ))
        .menu_item(MenuItem::separator().menu("File"))
        .menu_item(cmd_item(
            "menu-rename",
            "Rename",
            Some("File"),
            None,
            |s, tx| s.run_command("rename", tx),
        ))
        .menu_item(cmd_item(
            "menu-delete",
            "Delete",
            Some("File"),
            None,
            |s, tx| s.run_command("delete", tx),
        ))
        .menu_item(cmd_item(
            "menu-refresh",
            "Refresh Explorer",
            Some("File"),
            None,
            |s, tx| s.run_command("refresh", tx),
        ))
        .menu_item(MenuItem::separator().menu("File"))
        .menu_item(cmd_item(
            "menu-close-window",
            "Close Window",
            Some("File"),
            Some("mod+w"),
            |s, tx| s.run_command("close-window", tx),
        ))
        // Edit menu
        .menu_item(cmd_item(
            "menu-undo",
            "Undo",
            Some("Edit"),
            Some("mod+z"),
            |s, tx| s.run_command("undo", tx),
        ))
        .menu_item(cmd_item(
            "menu-redo",
            "Redo",
            Some("Edit"),
            Some("mod+shift+z"),
            |s, tx| s.run_command("redo", tx),
        ))
        .menu_item(MenuItem::separator().menu("Edit"))
        .menu_item(cmd_item(
            "menu-cut",
            "Cut",
            Some("Edit"),
            Some("mod+x"),
            |s, tx| s.run_command("cut", tx),
        ))
        .menu_item(cmd_item(
            "menu-copy",
            "Copy",
            Some("Edit"),
            Some("mod+c"),
            |s, tx| s.run_command("copy", tx),
        ))
        .menu_item(cmd_item(
            "menu-paste",
            "Paste",
            Some("Edit"),
            Some("mod+v"),
            |s, tx| s.run_command("paste", tx),
        ))
        .menu_item(cmd_item(
            "menu-select-all",
            "Select All",
            Some("Edit"),
            Some("mod+a"),
            |s, tx| s.run_command("select-all", tx),
        ))
        .menu_item(MenuItem::separator().menu("Edit"))
        .menu_item(cmd_item(
            "menu-find",
            "Find",
            Some("Edit"),
            Some("mod+f"),
            |s, tx| s.run_command("find", tx),
        ))
        // Terminal menu
        .menu_item(cmd_item(
            "menu-new-terminal",
            "New Terminal",
            Some("Terminal"),
            Some("mod+t"),
            |s, tx| s.run_command("new-terminal", tx),
        ))
        .menu_item(cmd_item(
            "menu-new-agent",
            "New Agent (core)",
            Some("Terminal"),
            Some("mod+shift+t"),
            |s, tx| s.run_command("terminal.new_agent", tx),
        ))
        .menu_item(cmd_item(
            "menu-close-terminal",
            "Close Terminal",
            Some("Terminal"),
            Some("mod+shift+w"),
            |s, tx| s.run_command("close-terminal", tx),
        ))
        .menu_item(cmd_item(
            "menu-abort-terminal",
            "Abort Terminal",
            Some("Terminal"),
            Some("mod+period"),
            |s, tx| s.run_command("abort-terminal", tx),
        ))
        .menu_item(cmd_item(
            "menu-toggle-thinking",
            "Toggle Thinking",
            Some("Terminal"),
            Some("mod+shift+h"),
            |s, tx| s.run_command("toggle-thinking", tx),
        ))
        .menu_item(cmd_item(
            "menu-inspect-subagents",
            "Inspect Subagents & Child Sessions",
            Some("Terminal"),
            Some("mod+shift+a"),
            |s, tx| s.run_command("inspect-subagents", tx),
        ))
        .menu_item(MenuItem::separator().menu("Terminal"))
        .menu_item(cmd_item(
            "menu-find-terminal",
            "Find in Terminal",
            Some("Terminal"),
            None,
            |s, tx| s.run_command("terminal-find", tx),
        ))
        .menu_item(cmd_item(
            "menu-next-terminal",
            "Next Terminal",
            Some("Terminal"),
            None,
            |s, tx| s.run_command("next-terminal", tx),
        ))
        .menu_item(cmd_item(
            "menu-prev-terminal",
            "Previous Terminal",
            Some("Terminal"),
            None,
            |s, tx| s.run_command("previous-terminal", tx),
        ))
        // View menu
        .menu_item(cmd_item(
            "menu-command-palette",
            "Command Palette…",
            Some("View"),
            Some("mod+k"),
            |s, tx| s.run_command("command-palette", tx),
        ))
        .menu_item(cmd_item(
            "menu-quick-open",
            "Quick Open…",
            Some("View"),
            Some("mod+p"),
            |s, tx| s.run_command("quick-open", tx),
        ))
        .menu_item(cmd_item(
            "menu-content-search",
            "Search File Contents…",
            Some("View"),
            Some("mod+alt+f"),
            |s, tx| s.run_command("content-search", tx),
        ))
        .menu_item(cmd_item(
            "menu-session-search",
            "Search Sessions…",
            Some("View"),
            Some("mod+shift+p"),
            |s, tx| s.run_command("session-search", tx),
        ))
        .menu_item(cmd_item(
            "menu-import-github",
            "Import from GitHub Issue / PR…",
            Some("View"),
            None,
            |s, tx| s.run_command("import-github", tx),
        ))
        .menu_item(MenuItem::separator().menu("View"))
        .menu_item(cmd_item(
            "menu-toggle-explorer",
            "Toggle Files",
            Some("View"),
            Some("mod+b"),
            |s, tx| s.run_command("toggle-explorer", tx),
        ))
        .menu_item(cmd_item(
            "menu-toggle-editor",
            "Toggle Editor",
            Some("View"),
            Some("mod+e"),
            |s, tx| s.run_command("toggle-editor", tx),
        ))
        .menu_item(cmd_item(
            "menu-toggle-terminal",
            "Toggle Terminal",
            Some("View"),
            Some("mod+shift+e"),
            |s, tx| s.run_command("toggle-terminal", tx),
        ))
        .menu_item(cmd_item(
            "menu-open-preview",
            "Open Web Preview",
            Some("View"),
            Some("mod+shift+l"),
            |s, tx| s.run_command("open-web-preview", tx),
        ))
        .menu_item(cmd_item(
            "menu-fullscreen",
            "Terminal Fullscreen",
            Some("View"),
            Some("mod+shift+f"),
            |s, tx| s.run_command("fullscreen", tx),
        ))
        .menu_item(MenuItem::separator().menu("View"))
        .menu_item(
            MenuItem::submenu(
                "Terminal Layout",
                [
                    sub_item("menu-layout-left", "Left", |s, tx| {
                        s.run_command("layout-terminal-left", tx)
                    }),
                    sub_item("menu-layout-right", "Right", |s, tx| {
                        s.run_command("layout-terminal-right", tx)
                    }),
                    sub_item("menu-layout-top", "Top", |s, tx| {
                        s.run_command("layout-terminal-top", tx)
                    }),
                    sub_item("menu-layout-bottom", "Bottom", |s, tx| {
                        s.run_command("layout-terminal-bottom", tx)
                    }),
                ],
            )
            .id("menu-layout-sub")
            .menu("View"),
        )
        .menu_item(cmd_item(
            "menu-attention",
            "Attention",
            Some("View"),
            Some("mod+alt+a"),
            |s, tx| s.run_command("attention", tx),
        ))
        .menu_item(MenuItem::separator().menu("View"))
        .menu_item(cmd_item(
            "menu-zoom-in",
            "Zoom In",
            Some("View"),
            Some("mod+equal"),
            |s, tx| s.run_command("zoom-in", tx),
        ))
        .menu_item(cmd_item(
            "menu-zoom-out",
            "Zoom Out",
            Some("View"),
            Some("mod+minus"),
            |s, tx| s.run_command("zoom-out", tx),
        ))
        .menu_item(cmd_item(
            "menu-zoom-reset",
            "Reset Zoom",
            Some("View"),
            Some("mod+0"),
            |s, tx| s.run_command("zoom-reset", tx),
        ))
        .menu_item(MenuItem::separator().menu("View"))
        .menu_item(cmd_item(
            "menu-next-project",
            "Next Project",
            Some("View"),
            Some("mod+shift+bracketright"),
            |s, tx| s.run_command("next-project", tx),
        ))
        .menu_item(cmd_item(
            "menu-prev-project",
            "Previous Project",
            Some("View"),
            Some("mod+shift+bracketleft"),
            |s, tx| s.run_command("previous-project", tx),
        ))
}

pub(crate) fn matches_chord(chord_spec: &str, event: &KeyEvent, tx: &Tx) -> bool {
    Chord::from_str(chord_spec).is_ok_and(|c| c.matches_tx(event, tx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_shortcuts_and_global_chords_parse() {
        let menu_shortcuts = [
            "mod+comma",
            "mod+o",
            "mod+alt+n",
            "mod+alt+shift+n",
            "mod+s",
            "mod+alt+s",
            "mod+z",
            "mod+shift+z",
            "mod+x",
            "mod+c",
            "mod+v",
            "mod+a",
            "mod+t",
            "mod+shift+w",
            "mod+period",
            "mod+f",
            "mod+k",
            "mod+p",
            "mod+alt+f",
            "mod+b",
            "mod+e",
            "mod+shift+e",
            "mod+shift+l",
            "mod+shift+f",
            "mod+alt+a",
            "mod+shift+bracketright",
            "mod+shift+bracketleft",
            "mod+equal",
            "mod+minus",
            "mod+0",
        ];
        for s in menu_shortcuts {
            assert!(Shortcut::from_str(s).is_ok(), "invalid Shortcut: {s}");
        }
        for def in selt_shared::commands::COMMAND_DEFINITIONS {
            if let Some(chord) = crate::shortcuts::electron_to_rune_chord(def.default_shortcut) {
                assert!(Chord::from_str(&chord).is_ok(), "invalid Chord: {chord}");
            }
        }
        for n in 1..=9 {
            assert!(Chord::from_str(&format!("ctrl+{n}")).is_ok());
        }
    }
}
