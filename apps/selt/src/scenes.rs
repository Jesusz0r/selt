//! Deterministic headless demo/screenshot scenes for `--scene` / `--snap`.

use std::path::PathBuf;

use selt_editor::model::EditorDiagnostic;
use selt_runtime::sidecar::{SidecarEvent, SidecarEventKind};
use selt_runtime::workspace::TreeNode;

use crate::app::AppState;

impl AppState {
    pub(crate) fn seed_preview_scene(&mut self) {
        self.seed_workspace_scene();
        self.previews.seed_demo_preview(
            "selt-demo",
            "http://localhost:3000/dashboard",
            "Selt Demo Preview",
        );
        self.show_preview = true;
        let _ = self.sync_preview_pixels();
    }

    pub(crate) fn seed_workspace_scene(&mut self) {
        self.show_explorer = true;
        self.show_editor = true;
        self.workspace
            .seed_demo_project("selt-demo", PathBuf::from("~/projects/selt-demo"));
        let key = crate::terminal_chooser::active_roster_key(self);
        self.terminals.set_active_project(key);
        self.active_branch = Some("main".to_string());
        self.expanded_dirs.insert("src".to_string());
        if self.terminals.tabs.is_empty() {
            let term_id = self.terminals.seed_demo_tab(
                "Agent (core) · term-1",
                b"\x1b[33mselt\x1b[0m ~/pi-editor $ cargo test -p selt-terminal\r\n\
                  \x1b[32m    Finished\x1b[0m `test` profile in 0.04s\r\n\
                  test emulator::ansi_and_alt_screen ... \x1b[32mok\x1b[0m\r\n\
                  test pty_session::spawn_and_exit   ... \x1b[32mok\x1b[0m\r\n\
                  \r\n\
                  \x1b[33m>\x1b[0m Ready for prompt ",
            );
            self.terminals.activity.apply_sidecar_event(&SidecarEvent {
                terminal_id: term_id,
                generation: 1,
                kind: SidecarEventKind::AgentSettled {
                    outcome: Some("ok".to_string()),
                },
            });
        }
        self.cached_tree = vec![
            TreeNode {
                rel_path: "src".into(),
                name: "src".into(),
                is_dir: true,
                depth: 0,
                is_mine: false,
            },
            TreeNode {
                rel_path: "src/main.rs".into(),
                name: "main.rs".into(),
                is_dir: false,
                depth: 1,
                is_mine: true,
            },
            TreeNode {
                rel_path: "Cargo.toml".into(),
                name: "Cargo.toml".into(),
                is_dir: false,
                depth: 0,
                is_mine: false,
            },
        ];
        self.editor.open_text(
            "src/main.rs",
            "fn main() {\n    let greeting = \"Selt + Rune\";\n    println!(\"{greeting}\");\n}\n",
            false,
        );
        self.editor.set_diagnostics(
            "src/main.rs",
            vec![EditorDiagnostic {
                line: 1,
                col: 8,
                is_error: false,
                message: "example diagnostic from rust-analyzer".into(),
                source: Some("rust-analyzer".into()),
            }],
        );
    }
}
