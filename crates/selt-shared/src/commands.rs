//! Canonical command registry for Selt.
//! Defines all application commands, their default shortcuts, and metadata.

use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandCategory {
    File,
    Edit,
    Terminal,
    View,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandScope {
    Main,
    Renderer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandDefinition {
    pub command: &'static str,
    pub label: &'static str,
    pub category: CommandCategory,
    pub description: &'static str,
    pub default_shortcut: &'static str,
    pub scope: CommandScope,
}

pub const QUICK_OPEN_TERMINAL_NOTE: &str = "in a core terminal, Ctrl+P cycles models";

pub const COMMAND_DEFINITIONS: &[CommandDefinition] = &[
    CommandDefinition {
        command: "open-folder",
        label: "Open folder",
        category: CommandCategory::File,
        description: "Choose a project folder",
        default_shortcut: "CmdOrCtrl+O",
        scope: CommandScope::Main,
    },
    CommandDefinition {
        command: "new-file",
        label: "New file",
        category: CommandCategory::File,
        description: "Create a file in the explorer",
        default_shortcut: "CmdOrCtrl+Alt+N",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "new-folder",
        label: "New folder",
        category: CommandCategory::File,
        description: "Create a folder in the explorer",
        default_shortcut: "CmdOrCtrl+Alt+Shift+N",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "rename",
        label: "Rename",
        category: CommandCategory::File,
        description: "Rename the selected explorer entry",
        default_shortcut: "F2",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "delete",
        label: "Delete",
        category: CommandCategory::File,
        description: "Delete the selected explorer entry",
        default_shortcut: "",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "refresh",
        label: "Refresh explorer",
        category: CommandCategory::File,
        description: "Reload the file tree",
        default_shortcut: "",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "save",
        label: "Save",
        category: CommandCategory::File,
        description: "Save the active editor file",
        default_shortcut: "CmdOrCtrl+S",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "save-all",
        label: "Save all",
        category: CommandCategory::File,
        description: "Save every dirty editor",
        default_shortcut: "CmdOrCtrl+Alt+S",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "close-window",
        label: "Close window",
        category: CommandCategory::File,
        description: "Close the application window",
        default_shortcut: "CmdOrCtrl+W",
        scope: CommandScope::Main,
    },
    CommandDefinition {
        command: "undo",
        label: "Undo",
        category: CommandCategory::Edit,
        description: "Undo in the focused surface",
        default_shortcut: "CmdOrCtrl+Z",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "redo",
        label: "Redo",
        category: CommandCategory::Edit,
        description: "Redo in the focused surface",
        default_shortcut: "Shift+CmdOrCtrl+Z",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "cut",
        label: "Cut",
        category: CommandCategory::Edit,
        description: "Cut from the focused surface",
        default_shortcut: "CmdOrCtrl+X",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "copy",
        label: "Copy",
        category: CommandCategory::Edit,
        description: "Copy from the focused surface",
        default_shortcut: "CmdOrCtrl+C",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "paste",
        label: "Paste",
        category: CommandCategory::Edit,
        description: "Paste into the focused surface",
        default_shortcut: "CmdOrCtrl+V",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "select-all",
        label: "Select all",
        category: CommandCategory::Edit,
        description: "Select all in the focused surface",
        default_shortcut: "CmdOrCtrl+A",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "new-terminal",
        label: "New terminal",
        category: CommandCategory::Terminal,
        description: "Choose an agent or shell in the current project",
        default_shortcut: "CmdOrCtrl+T",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "terminal.new_agent",
        label: "New Agent (core) Terminal",
        category: CommandCategory::Terminal,
        description: "Launch native Rust selt-agent TUI in the active project",
        default_shortcut: "CmdOrCtrl+Shift+T",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "close-terminal",
        label: "Close terminal",
        category: CommandCategory::Terminal,
        description: "Close the active terminal",
        default_shortcut: "CmdOrCtrl+Shift+W",
        scope: CommandScope::Main,
    },
    CommandDefinition {
        command: "rename-session",
        label: "Rename session",
        category: CommandCategory::Terminal,
        description: "Rename the active terminal or agent session",
        default_shortcut: "",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "abort-terminal",
        label: "Abort terminal",
        category: CommandCategory::Terminal,
        description: "Send an interrupt to the active terminal",
        default_shortcut: "CmdOrCtrl+.",
        scope: CommandScope::Main,
    },
    CommandDefinition {
        command: "toggle-thinking",
        label: "Toggle Thinking",
        category: CommandCategory::Terminal,
        description: "Show or hide provider thinking in core terminals",
        default_shortcut: "CmdOrCtrl+Shift+H",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "toggle-agent-collaboration",
        label: "Pause / Resume Agent Collaboration",
        category: CommandCategory::Terminal,
        description: "Pause or resume automated cross-session peer messaging for the active project",
        default_shortcut: "",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "import-github",
        label: "Import from GitHub Issue / PR…",
        category: CommandCategory::Terminal,
        description: "Fetch a GitHub issue or pull request into the terminal or Plan Board",
        default_shortcut: "",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "next-terminal",
        label: "Next terminal",
        category: CommandCategory::Terminal,
        description: "Activate the next terminal tab",
        default_shortcut: "Ctrl+Tab",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "terminal-find",
        label: "Find in terminal",
        category: CommandCategory::Terminal,
        description: "Search the active terminal's scrollback",
        default_shortcut: "CmdOrCtrl+F",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "inspect-subagents",
        label: "Inspect Subagents & Child Sessions",
        category: CommandCategory::Terminal,
        description: "Inspect running or finished background subagents and delegated child CLI sessions",
        default_shortcut: "CmdOrCtrl+Shift+A",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "previous-terminal",
        label: "Previous terminal",
        category: CommandCategory::Terminal,
        description: "Activate the previous terminal tab",
        default_shortcut: "Ctrl+Shift+Tab",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "fullscreen",
        label: "Terminal fullscreen",
        category: CommandCategory::View,
        description: "Show only the terminal",
        default_shortcut: "CmdOrCtrl+Shift+F",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "layout-terminal-left",
        label: "Terminal left",
        category: CommandCategory::View,
        description: "Place the terminal on the left",
        default_shortcut: "",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "layout-terminal-right",
        label: "Terminal right",
        category: CommandCategory::View,
        description: "Place the terminal on the right",
        default_shortcut: "",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "layout-terminal-top",
        label: "Terminal top",
        category: CommandCategory::View,
        description: "Place the terminal on the top",
        default_shortcut: "",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "layout-terminal-bottom",
        label: "Terminal bottom",
        category: CommandCategory::View,
        description: "Place the terminal on the bottom",
        default_shortcut: "",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "toggle-explorer",
        label: "Toggle explorer",
        category: CommandCategory::View,
        description: "Minimize or restore the file explorer",
        default_shortcut: "CmdOrCtrl+B",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "toggle-terminal",
        label: "Toggle terminal",
        category: CommandCategory::View,
        description: "Minimize or restore the terminal",
        default_shortcut: "CmdOrCtrl+Shift+E",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "toggle-editor",
        label: "Toggle editor",
        category: CommandCategory::View,
        description: "Minimize or restore the editor",
        default_shortcut: "CmdOrCtrl+E",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "attention",
        label: "Attention across all projects",
        category: CommandCategory::View,
        description: "Inspect recorded blockers, failed attempts and outdated checks without resolving them",
        default_shortcut: "CmdOrCtrl+Alt+A",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "next-project",
        label: "Next project",
        category: CommandCategory::View,
        description: "Activate the next project tab",
        default_shortcut: "CmdOrCtrl+Shift+]",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "previous-project",
        label: "Previous project",
        category: CommandCategory::View,
        description: "Activate the previous project tab",
        default_shortcut: "CmdOrCtrl+Shift+[",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "project-1",
        label: "Project 1",
        category: CommandCategory::View,
        description: "Activate the first project tab",
        default_shortcut: "Ctrl+1",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "project-2",
        label: "Project 2",
        category: CommandCategory::View,
        description: "Activate the second project tab",
        default_shortcut: "Ctrl+2",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "project-3",
        label: "Project 3",
        category: CommandCategory::View,
        description: "Activate the third project tab",
        default_shortcut: "Ctrl+3",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "project-4",
        label: "Project 4",
        category: CommandCategory::View,
        description: "Activate the fourth project tab",
        default_shortcut: "Ctrl+4",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "project-5",
        label: "Project 5",
        category: CommandCategory::View,
        description: "Activate the fifth project tab",
        default_shortcut: "Ctrl+5",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "project-6",
        label: "Project 6",
        category: CommandCategory::View,
        description: "Activate the sixth project tab",
        default_shortcut: "Ctrl+6",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "project-7",
        label: "Project 7",
        category: CommandCategory::View,
        description: "Activate the seventh project tab",
        default_shortcut: "Ctrl+7",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "project-8",
        label: "Project 8",
        category: CommandCategory::View,
        description: "Activate the eighth project tab",
        default_shortcut: "Ctrl+8",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "project-9",
        label: "Project 9",
        category: CommandCategory::View,
        description: "Activate the ninth project tab",
        default_shortcut: "Ctrl+9",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "session-search",
        label: "Search sessions",
        category: CommandCategory::View,
        description: "Search previous agent sessions",
        default_shortcut: "CmdOrCtrl+Shift+P",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "quick-open",
        label: "Quick open",
        category: CommandCategory::View,
        description: "Open a project file by name (in a core terminal, Ctrl+P cycles models)",
        default_shortcut: "CmdOrCtrl+P",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "content-search",
        label: "Search file contents",
        category: CommandCategory::View,
        description: "Grep the project and jump to a match",
        default_shortcut: "CmdOrCtrl+Alt+F",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "command-palette",
        label: "Command palette",
        category: CommandCategory::View,
        description: "Find a project or task, or run a command by name",
        default_shortcut: "CmdOrCtrl+K",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "open-web-preview",
        label: "Open Web Preview",
        category: CommandCategory::View,
        description: "Open a live localhost web preview tab",
        default_shortcut: "CmdOrCtrl+Shift+L",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "open-review",
        label: "Open Change Review",
        category: CommandCategory::View,
        description: "Review, accept, or revert agent file changes by hunk",
        default_shortcut: "CmdOrCtrl+Shift+R",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "timeline-replay",
        label: "Toggle Timeline Replay",
        category: CommandCategory::View,
        description: "Replay or stop replaying the active terminal session timeline",
        default_shortcut: "",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "open-checks",
        label: "Open Checks",
        category: CommandCategory::View,
        description: "Inspect or run project verification checks for the active terminal",
        default_shortcut: "CmdOrCtrl+Shift+V",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "run-verify",
        label: "Run Verify",
        category: CommandCategory::View,
        description: "Run the detected project test command in the background",
        default_shortcut: "",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "open-worldlines",
        label: "Open Worldlines",
        category: CommandCategory::View,
        description: "Inspect, compare, promote, or discard isolated A/B worldline pairs",
        default_shortcut: "CmdOrCtrl+Shift+B",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "fork-worldline",
        label: "Fork Worldline A/B",
        category: CommandCategory::View,
        description: "Fork the active Git project into an isolated A/B worldline pair",
        default_shortcut: "",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "open-plan-board",
        label: "Open Plan Board",
        category: CommandCategory::View,
        description: "Inspect, add, toggle, and dispatch project plan tasks",
        default_shortcut: "CmdOrCtrl+Shift+M",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "open-schedules",
        label: "Open Scheduled Tasks",
        category: CommandCategory::View,
        description: "Create and manage recurring or one-shot scheduled agent tasks",
        default_shortcut: "",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "install-cli",
        label: "Install selt CLI in PATH",
        category: CommandCategory::Settings,
        description: "Install a ~/.local/bin/selt symlink pointing at the Selt binary",
        default_shortcut: "",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "prune-sessions",
        label: "Prune Old Sessions",
        category: CommandCategory::Settings,
        description: "Clean up old inactive agent sessions according to retention policy",
        default_shortcut: "",
        scope: CommandScope::Renderer,
    },
    CommandDefinition {
        command: "check-updates",
        label: "Check for Updates",
        category: CommandCategory::Settings,
        description: "Check for a newer version of Selt and download it in the background",
        default_shortcut: "",
        scope: CommandScope::Main,
    },
    CommandDefinition {
        command: "open-settings",
        label: "Open settings",
        category: CommandCategory::Settings,
        description: "Open this preferences window",
        default_shortcut: "CmdOrCtrl+,",
        scope: CommandScope::Renderer,
    },
];

pub type ShortcutMap = BTreeMap<String, String>;

pub fn default_shortcuts() -> ShortcutMap {
    COMMAND_DEFINITIONS
        .iter()
        .map(|def| (def.command.to_string(), def.default_shortcut.to_string()))
        .collect()
}

/// True when a resolved shortcut is owned by a focused core TUI (`ctrl+p` / `ctrl+r` / `ctrl+o`).
pub fn is_tui_owned_shortcut(resolved_shortcut: &str) -> bool {
    let chord = resolved_shortcut.to_ascii_lowercase();
    chord == "ctrl+p" || chord == "ctrl+r" || chord == "ctrl+o"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_registry_contains_all_commands() {
        assert_eq!(COMMAND_DEFINITIONS.len(), 64);
        assert!(
            COMMAND_DEFINITIONS
                .iter()
                .any(|c| c.command == "inspect-subagents")
        );
        assert!(
            COMMAND_DEFINITIONS
                .iter()
                .any(|c| c.command == "check-updates")
        );
        assert!(
            COMMAND_DEFINITIONS
                .iter()
                .any(|c| c.command == "terminal.new_agent")
        );
        assert!(
            COMMAND_DEFINITIONS
                .iter()
                .any(|c| c.command == "open-schedules")
        );
        assert!(is_tui_owned_shortcut("Ctrl+P"));
        assert!(is_tui_owned_shortcut("ctrl+r"));
        assert!(is_tui_owned_shortcut("ctrl+o"));
        assert!(!is_tui_owned_shortcut("Cmd+P"));
        assert!(!is_tui_owned_shortcut("Cmd+O"));
    }
}
