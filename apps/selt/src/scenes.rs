//! Deterministic headless demo/screenshot scenes for `--scene` / `--snap`.

use std::path::PathBuf;

use selt_editor::model::EditorDiagnostic;
use selt_runtime::sidecar::{SidecarEvent, SidecarEventKind};
use selt_runtime::workspace::TreeNode;
use selt_runtime::worldline_evidence::{
    ApiEvidence, CandidateEvidence, DependencyEvidence, EvidenceProfile, EvidenceVerdict,
    FootprintEvidence, TrajectoryEvidence, VerifyEvidence,
};
use selt_runtime::worldlines::{
    CandidateInfo, WorldlineChangedFile, WorldlineComparison, WorldlineFileStatus, WorldlineLabel,
};
use serde_json::Map;

use crate::app::{AppState, RightPane};

impl AppState {
    pub(crate) fn seed_preview_scene(&mut self) {
        self.seed_workspace_scene();
        let project_key = self.active_project_key();
        self.previews.seed_demo_preview(
            &project_key,
            "http://localhost:3000/dashboard",
            "Selt Demo Preview",
        );
        self.set_right_pane(RightPane::Preview);
        let _ = self.sync_preview_pixels();
    }

    pub(crate) fn seed_workspace_scene(&mut self) {
        self.show_explorer = true;
        self.set_right_pane(RightPane::Editor);
        self.workspace
            .seed_demo_project("selt-demo", PathBuf::from("~/projects/selt-demo"));
        let key = crate::terminal_chooser::active_roster_key(self);
        self.terminals.set_active_project(key.clone());
        self.shells.set_active_project(key.clone());
        self.previews.set_active_project(key);
        self.active_branch = Some("main".to_string());
        self.expanded_dirs.insert("src".to_string());
        if self.terminals.tabs.is_empty() {
            let term_id = self.terminals.seed_demo_tab(
                "Agent",
                b"\x1b[33mselt\x1b[0m ~/pi-editor $ cargo test -p selt-terminal\r\n\
                  \x1b[32m    Finished\x1b[0m `test` profile in 0.04s\r\n\
                  test emulator::ansi_and_alt_screen ... \x1b[32mok\x1b[0m\r\n\
                  test pty_session::spawn_and_exit   ... \x1b[32mok\x1b[0m\r\n\
                  \r\n\
                  \x1b[33m>\x1b[0m Ready for prompt ",
            );
            if let Some(tab) = self.terminals.tabs.last_mut() {
                tab.kind = selt_terminal::state::TerminalTabKind::Agent {
                    session_id: None,
                    session_file: None,
                };
            }
            self.terminals.activity.apply_sidecar_event(&SidecarEvent {
                terminal_id: term_id,
                generation: 1,
                kind: SidecarEventKind::AgentSettled {
                    outcome: Some("ok".to_string()),
                    critical_class: None,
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

    pub(crate) fn seed_launch_workspace_scene(&mut self) {
        self.show_explorer = true;
        self.set_right_pane(RightPane::Editor);
        self.show_terminal = true;
        self.split_ratio = 0.47;
        self.workspace
            .seed_demo_project("api-service", PathBuf::from("~/projects/api-service"));
        let key = crate::terminal_chooser::active_roster_key(self);
        self.terminals.set_active_project(key.clone());
        self.shells.set_active_project(key.clone());
        self.previews.set_active_project(key);
        self.active_branch = Some("main".to_string());
        self.expanded_dirs.insert("src".to_string());
        self.expanded_dirs.insert("src/auth".to_string());
        self.expanded_dirs.insert("tests".to_string());

        let transcript = b"\x1b[90mmodels: 1 \xc2\xb7 *openai/gpt-6.3-astra\x1b[0m\r\n\
\r\n\
\x1b[33m>\x1b[0m Switch webhook verification to constant-time\r\n\
  HMAC-SHA256 and add a regression test.\r\n\
\r\n\
I'll inspect \x1b[36msrc/auth/verify.rs\x1b[0m, replace the\r\n\
digest check with constant-time compare, and\r\n\
run the auth test suite.\r\n\
\r\n\
\x1b[32m\xe2\x96\xb8 read_file\x1b[0m  \x1b[90msrc/auth/verify.rs\x1b[0m  \x1b[32mdone\x1b[0m\r\n\
\x1b[32m\xe2\x96\xb8 edit\x1b[0m       \x1b[90msrc/auth/verify.rs\x1b[0m  \x1b[32mdone\x1b[0m\r\n\
\x1b[32m\xe2\x96\xb8 edit\x1b[0m       \x1b[90mtests/auth_test.rs\x1b[0m  \x1b[32mdone\x1b[0m\r\n\
\x1b[32m\xe2\x96\xb8 bash\x1b[0m       \x1b[90mcargo test auth\x1b[0m     \x1b[32m18/18 ok\x1b[0m\r\n\
\r\n\
Updated \x1b[36msrc/auth/verify.rs\x1b[0m with zero new deps:\r\n\
  \xe2\x80\xa2 Constant-time byte compare via `subtle`\r\n\
  \xe2\x80\xa2 Reject malformed hex before hashing\r\n\
  \xe2\x80\xa2 18/18 tests passing in offline sandbox\r\n\
\r\n\
\x1b[90m\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\x1b[0m\r\n\
\x1b[33m>\x1b[0m \x1b[90mType a task...  @ files \xc2\xb7 / cmds \xc2\xb7 ! bash\x1b[0m\r\n\
\x1b[90m\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\x1b[0m\r\n\
\x1b[33m\xe2\x96\xb8\x1b[0m selt \xc2\xb7 openai/gpt-6.3-astra \xc2\xb7 medium \xc2\xb7 perm ask";

        let term_id = self.terminals.seed_demo_tab("api-service", transcript);
        let events = [
            SidecarEventKind::AgentStart {
                run_id: Some("run-auth-1".to_string()),
            },
            SidecarEventKind::ToolEnd {
                name: "edit".to_string(),
                ok: true,
                path: Some("src/auth/verify.rs".to_string()),
            },
            SidecarEventKind::ToolEnd {
                name: "edit".to_string(),
                ok: true,
                path: Some("tests/auth_test.rs".to_string()),
            },
            SidecarEventKind::ToolEnd {
                name: "bash".to_string(),
                ok: true,
                path: None,
            },
            SidecarEventKind::AgentSettled {
                outcome: Some("ok".to_string()),
                critical_class: None,
            },
        ];
        for kind in events {
            let ev = SidecarEvent {
                terminal_id: term_id.clone(),
                generation: 1,
                kind,
            };
            self.terminals.activity.apply_sidecar_event(&ev);
            self.timeline.record_sidecar_event(None, &ev);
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
                rel_path: "src/auth".into(),
                name: "auth".into(),
                is_dir: true,
                depth: 1,
                is_mine: false,
            },
            TreeNode {
                rel_path: "src/auth/verify.rs".into(),
                name: "verify.rs".into(),
                is_dir: false,
                depth: 2,
                is_mine: true,
            },
            TreeNode {
                rel_path: "src/auth/mod.rs".into(),
                name: "mod.rs".into(),
                is_dir: false,
                depth: 2,
                is_mine: false,
            },
            TreeNode {
                rel_path: "src/main.rs".into(),
                name: "main.rs".into(),
                is_dir: false,
                depth: 1,
                is_mine: false,
            },
            TreeNode {
                rel_path: "tests".into(),
                name: "tests".into(),
                is_dir: true,
                depth: 0,
                is_mine: false,
            },
            TreeNode {
                rel_path: "tests/auth_test.rs".into(),
                name: "auth_test.rs".into(),
                is_dir: false,
                depth: 1,
                is_mine: false,
            },
            TreeNode {
                rel_path: "Cargo.toml".into(),
                name: "Cargo.toml".into(),
                is_dir: false,
                depth: 0,
                is_mine: false,
            },
            TreeNode {
                rel_path: "README.md".into(),
                name: "README.md".into(),
                is_dir: false,
                depth: 0,
                is_mine: false,
            },
        ];

        self.editor.open_text(
            "src/auth/verify.rs",
            "use hmac::{Hmac, Mac};\n\
use sha2::Sha256;\n\
use subtle::ConstantTimeEq;\n\
\n\
type HmacSha256 = Hmac<Sha256>;\n\
\n\
/// Verify a hex webhook signature in constant time.\n\
pub fn verify_webhook_signature(\n\
    secret: &[u8],\n\
    body: &[u8],\n\
    header_hex: &str,\n\
) -> bool {\n\
    let Ok(sig) = hex::decode(header_hex.trim()) else {\n\
        return false;\n\
    };\n\
    let Ok(mut mac) = HmacSha256::new_from_slice(secret)\n\
    else {\n\
        return false;\n\
    };\n\
    mac.update(body);\n\
    let expected = mac.finalize().into_bytes();\n\
    if sig.len() != expected.len() {\n\
        return false;\n\
    }\n\
    bool::from(sig.as_slice().ct_eq(expected.as_slice()))\n\
}\n",
            false,
        );
    }

    pub(crate) fn seed_worldlines_scene(&mut self) {
        self.seed_launch_workspace_scene();
        self.show_explorer = false;
        self.split_ratio = 0.44;
        let primary_root = self
            .workspace
            .active_project()
            .map(|p| p.root.clone())
            .unwrap_or_else(|| PathBuf::from("~/projects/api-service"));
        let cmp_id = "cmp-1".to_string();
        let comparison = WorldlineComparison {
            id: cmp_id.clone(),
            primary_root: primary_root.clone(),
            source_git_dir: primary_root.join(".git"),
            object_format: "sha1".to_string(),
            store_dir: PathBuf::from("~/.selt/app/worlds/cmp-1/store"),
            store_lifecycle: Map::new(),
            base_state_id: "a4f891c2e0".to_string(),
            candidate_a: CandidateInfo {
                label: WorldlineLabel::A,
                root: PathBuf::from("~/.selt/app/worlds/cmp-1/a"),
                session_dir: None,
                head_state_id: "b7c210e4a1".to_string(),
                terminal_id: Some("term-2".to_string()),
                changed_files: vec![
                    WorldlineChangedFile {
                        rel_path: "Cargo.toml".into(),
                        status: WorldlineFileStatus::Modified,
                    },
                    WorldlineChangedFile {
                        rel_path: "src/auth/verify.rs".into(),
                        status: WorldlineFileStatus::Modified,
                    },
                    WorldlineChangedFile {
                        rel_path: "tests/auth_test.rs".into(),
                        status: WorldlineFileStatus::Modified,
                    },
                ],
            },
            candidate_b: CandidateInfo {
                label: WorldlineLabel::B,
                root: PathBuf::from("~/.selt/app/worlds/cmp-1/b"),
                session_dir: None,
                head_state_id: "d91f44b802".to_string(),
                terminal_id: Some("term-3".to_string()),
                changed_files: vec![
                    WorldlineChangedFile {
                        rel_path: "src/auth/verify.rs".into(),
                        status: WorldlineFileStatus::Modified,
                    },
                    WorldlineChangedFile {
                        rel_path: "tests/auth_test.rs".into(),
                        status: WorldlineFileStatus::Modified,
                    },
                ],
            },
            created_at_ms: 1_765_900_000_000,
            promoted: None,
            challenge_prompt: Some("Zero new dependencies · constant-time verify".to_string()),
        };
        self.worldlines.seed_demo_comparison(comparison);
        self.worldlines_ui.evidence_profile = EvidenceProfile::FewerDependencies;
        self.worldlines_ui.evidence_by_cmp.insert(
            cmp_id.clone(),
            EvidenceVerdict {
                comparison_id: cmp_id,
                profile: EvidenceProfile::FewerDependencies,
                winner: Some(WorldlineLabel::B),
                reasons: vec![
                    "Candidate B adds 0 dependencies vs +1 in Candidate A".to_string(),
                    "Both candidates pass 18/18 tests cleanly in offline sandbox".to_string(),
                    "Candidate B has a smaller diff footprint (2 files, +18/-6)".to_string(),
                ],
                candidate_a: CandidateEvidence {
                    label: WorldlineLabel::A,
                    verify: VerifyEvidence {
                        command: Some("cargo test".to_string()),
                        runs: 2,
                        passes: 2,
                        flaky: false,
                        duration_ms: 420,
                    },
                    dependencies: DependencyEvidence {
                        added: vec!["ring".to_string()],
                        removed: vec![],
                    },
                    api: ApiEvidence::default(),
                    footprint: FootprintEvidence {
                        files_changed: 3,
                        lines_added: 34,
                        lines_removed: 8,
                    },
                    benchmark: None,
                    trajectory: TrajectoryEvidence {
                        session_records: 14,
                        tool_errors: 0,
                        mine_conflicts: vec![],
                    },
                },
                candidate_b: CandidateEvidence {
                    label: WorldlineLabel::B,
                    verify: VerifyEvidence {
                        command: Some("cargo test".to_string()),
                        runs: 2,
                        passes: 2,
                        flaky: false,
                        duration_ms: 390,
                    },
                    dependencies: DependencyEvidence::default(),
                    api: ApiEvidence::default(),
                    footprint: FootprintEvidence {
                        files_changed: 2,
                        lines_added: 18,
                        lines_removed: 6,
                    },
                    benchmark: None,
                    trajectory: TrajectoryEvidence {
                        session_records: 11,
                        tool_errors: 0,
                        mine_conflicts: vec![],
                    },
                },
                evaluated_at_ms: 1_765_900_050_000,
            },
        );
        self.open_worldlines_panel();
    }
}
