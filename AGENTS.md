# AGENTS.md — Selt

Hybrid coding tool: left = real agent TUI in a PTY, right = native GPU code editor + file explorer. Desktop app: Rust 2024 + `anomalyco/rune` (GPU UI), `crates/selt-core` (snapshots/Git), `crates/selt-shared`, `crates/selt-computer` (shared Computer Use algorithms), `crates/selt-runtime`, `crates/selt-editor`, `crates/selt-terminal`, `crates/selt-agent` (native Rust agent kernel + TUI), `apps/selt-browser-engine` (lazy out-of-process CEF sidecar via `cef-rs`), and `apps/selt-desktop-engine` (out-of-process Desktop Computer Use sidecar).

## Decision priority (when rules conflict)

1. Correctness / data integrity / UI-thread responsiveness (source trees, snapshots, write leases, session files)
2. Security / process isolation (UI vs runtime/core, env sanitization, sandboxes)
3. Explicit task requirements
4. Hot-path performance
5. Existing public contracts (sidecar events, on-disk formats, release tags)
6. Established architecture and conventions
7. Simplicity / reuse / locality
8. Developer convenience

Use this order for implementation tradeoffs. If a task requires changing a data-integrity or security invariant, surface the conflict before changing it. Keep blocking or expensive I/O off the Rune UI thread.

## One canonical implementation

One responsibility → one owner. Reuse, extend, or replace — never add a parallel path. When replacing: update all callers, delete the old, remove dead types/tests/docs.

- `crates/selt-core` — sole owner of application Git/snapshot operations (capture, hashing, merge3, descriptor-bound promotion). Application code must not spawn the `git` CLI (developer Git commands and isolated test-fixture setup are fine).
- `crates/selt-shared` — pure-Rust shared contracts & durability primitives (zero UI deps). Never reimplement these ad hoc:
  - **Persistence & hygiene:** `durable_atomic_write` / `reap_write_temps` (`durable_write.rs`), `sync_directory` / `sync_parent_dir` (`fsync.rs`), `ProjectKeyRegistry` / `sanitize_session_dir` (`project_keys.rs`), `AppPreferences` / `ThemeId` (`preferences.rs`), and `install_panic_hook` / `write_crash_report_to_dir` (`crash_log.rs`, in `~/.selt/app/logs`).
  - **Contracts:** `COMMAND_DEFINITIONS` (`commands.rs`), `permissions.rs`, `project_claims.rs`, `plan_task.rs`, `session_inbox.rs`, `subagent_wire.rs`, `web_preview.rs`, `frame_shm.rs`, and `desktop_use.rs`.
- `crates/selt-computer` — pure-Rust (`#![forbid(unsafe_code)]`, zero UI/OS deps) Computer Use algorithms and wire contracts (`TileGrid`, `CausalSettleMachine`, `IntentQuery`, `UiMemory`, `IconHash`) shared by `selt-browser-engine` and `selt-desktop-engine`.
- `crates/selt-runtime` — workspace file I/O & tree, `notify` watcher, write leases, draft store, quick-open/content search, JSON-RPC stdio LSP client, PTY terminal lifecycle (`portable-pty`), JSONL sidecar tailer, `agent-activity` reducer, Session Timeline, Verify/sandbox, Worldlines, Plan Board, subagent supervisor, Session Search, commit message drafting, session retention, CLI PATH installer, and preview/desktop host bridges (zero `rune*` deps).
- `crates/selt-editor` — GPU code editor, diff view, media previews (image/PDF), and canonical Selt palettes (`crates/selt-editor/src/kit.rs`, re-exported by `apps/selt/src/theme.rs`) on `rune-kit-core` (`#![forbid(unsafe_code)]`).
- `crates/selt-terminal` — GPU terminal widget on `alacritty_terminal` + `rune` (`#![forbid(unsafe_code)]`).
- `crates/selt-agent` — native Rust agent kernel, providers, prompt caching, OAuth/auth, MCP, skills, sessions, TUI, and `--subagent-task` (`#![forbid(unsafe_code)]`, zero `rune*` deps). `bash` safety classification and native-tool redirection are owned solely by `crates/selt-agent/src/permissions.rs` (don't duplicate them in prompts).
- `apps/selt` — Rune desktop shell (`#![forbid(unsafe_code)]`), layout composition, explorer rail, command palette, Change Review, Checks, Worldlines, and Plan Board panes. Only UI crates (`apps/selt`, `crates/selt-editor`, `crates/selt-terminal`) may depend on `rune*`.
  - `apps/selt/src/copy_button.rs` (`copy_icon_button`, `copy_text_button`) — every user-facing error surface (toasts, banners, overlay cards, modals) must reuse these helpers rather than shipping uncopyable error text or duplicate copy buttons.
  - Working-tree state (e.g. Change Review) is owned once per working tree via `ReviewScope` (`Project(key)` vs `Terminal(tid)` for isolated Worldline candidates), never merged ad hoc across per-terminal maps. Resolve Worldline candidate roots from `tab.cwd` / `review_root_for_scope`, not `active_root()`.
  - Event-driven background work (watcher refreshes, Git review/tree scans, searches) must use `LatestJobWorker` in `apps/selt/src/bg_ops.rs` (single lazily-spawned named thread with latest-wins coalescing and non-panicking `Builder::spawn`), never bare per-event `std::thread::spawn` that can pile up behind `selt-core::DISPATCH_LOCK` and hit OS thread limits (`EAGAIN`).
  - Pane-contextual global shortcuts (such as `Cmd+F`) must call `AppState::sync_active_pane_from_focus()` first, guard input `.focused` checks with their active/open flags (`find_open`, `tab_rename.is_open()`), and never fall through from non-searchable right panes (`Review`, `Checks`, `Preview`, `Worldlines`, `PlanBoard`, `Schedules`, or Editor Diff) to the Agents panel; non-text editor surfaces (`editor-diff`, `editor-image-view`, `editor-pdf-view`) must wire `.focusable(true).focus_on_press()`.
- `apps/selt-browser-engine` — lazy out-of-process CEF (`cef-rs`) sidecar for isolated Web Preview (`#![cfg_attr(not(feature = "cef"), forbid(unsafe_code))]`).
- `apps/selt-desktop-engine` — out-of-process Desktop Computer Use sidecar speaking NDJSON over stdio (`#![cfg_attr(not(target_os = "macos"), forbid(unsafe_code))]`); native macOS FFI stays strictly inside `src/macos/`.

An owner may be a module or directory with private helpers; its public API stays single. When adding a new cohesive lifecycle, invariant, or test surface to a file already exceeding 800 lines, prefer extracting a focused sibling module over growing the large file further.

## Rules

- **Clean-code defaults (KISS + YAGNI):** Search first and reuse if semantics match; prefer existing → compose → small change → small helper → new abstraction → new subsystem ([CONTRIBUTING.md](CONTRIBUTING.md#clean-code-methodology)). Don't add config/options/abstractions for hypothetical needs (`SELT_EVENTS_DIR` and `SELT_CORE_BIN` stay configurable).
- **Fix root causes & refactor to fit:** Change the code producing the wrong behavior rather than patching around it, and refactor awkward code rather than bolting layers on to minimize diffs.
- **No backwards compat:** Don't add shims, deprecated aliases, or feature-flagged old paths. Migrate internal callers and delete superseded code/types/tests. Temporary compat is allowed only at the narrowest boundary for legacy on-disk formats from previous releases (prefs/auth/mcp JSON, snapshot format, promotion journals), delegating to the canonical impl.
- **Dependencies must earn their cost:** language → stdlib → Rune / existing workspace deps → small local impl → new crate. Keep `rune` pinned to an exact `rev` with matching `[patch.crates-io]` entries in root `Cargo.toml`, and keep UI dependencies out of domain crates.
- **Product:** sensible defaults over config; progressive disclosure; terminal stays source of truth; never expose sidecars/leases/core protocol in UI; never introduce hardcoded concurrency caps for subagents or sub-sessions.

## Process isolation & performance

- UI code never bypasses write leases or touches protected trees directly. Use candidate sandboxes (`sandbox-exec` / Linux offline profiles) for Verify/Evidence isolation. Strip `PI_*`, `SELT_CLI_*`, `SELT_EXTERNAL_HOOK_*`, and `SELT_INITIAL_PROMPT` from spawned child env (canonical owner: `is_stripped_child_env_key` in `crates/selt-agent/src/tools/mod.rs`) so child processes cannot pin the wrong session or bypass control-socket/permission boundaries.
- Keep the Rune UI thread at 60–120 Hz: no blocking fs/git/network calls inside `view()` or UI handlers. Captures, merges, and hashing stay in `selt-core`; PTY I/O, watchers, search, and LSP run on background threads/actors.

## Styling

Theme palettes live in `crates/selt-editor/src/kit.rs` (re-exported via `apps/selt/src/theme.rs`) matching the 4 canonical Selt themes (`dark`, `light`, `high-contrast`, `atom`). Use `SeltPalette` and Rune tokens (`rune::tok`); don't scatter ad-hoc hex colors in view code. New UI panels and redesigns of existing panels must follow `docs/reference/UI-DESIGN-SYSTEM.md` (including its Interface Craft Rules, single `42px` header, underline sub-tabs, hairline lists, borderless semantic pills and subtle row washes, and read-only bottom Activity strips; canonical reference: `apps/selt/src/plan_board_view.rs` and `apps/selt/src/activity_pane.rs`).

## Live provider docs for `selt-agent`

Session memory is not truth. Before implementing or editing provider/model clients in `selt-agent` for model ids, context windows, thinking/effort fields, cache markers/keys/TTLs, protocol (Messages/Responses/Completions/generateContent), or auth headers — search live docs **in that turn**:

- Anthropic: `https://platform.claude.com/docs`
- OpenAI: `https://developers.openai.com/api/docs`
- Gemini: `https://ai.google.dev/gemini-api/docs`
- xAI: `https://docs.x.ai` · Zen: `https://opencode.ai/docs/zen` · OpenRouter: `https://openrouter.ai/docs`

Include the relevant documentation URLs in the change summary; if docs are unavailable, state that limitation and do not invent provider behavior.

## Harness & settle invariants (`selt-agent`)

- **User-facing harness:** `~/.agents/AGENTS.md`, project `AGENTS.md`, and skills (`~/.agents/skills` then `<cwd>/.agents/skills`). Skill bodies stay out of zone 1; the index lists names and the model loads `SKILL.md` with `read_file`. Future harness experiments land as a skill, a project instruction, or a change to the single `FROZEN_IDENTITY`.
- **Settle gates:** No Quiet Wins (a success claim after file edits with no observed exit-code-0 check fails closed) and one-ticket-one-run (one finding ticket maps to one verify run).
- **Harness change isolation:** A PR that edits `FROZEN_IDENTITY`, stall detection, or settle logic (`agent_settled`, No Quiet Wins / one-ticket-one-run, `pause_turn` continuation cap) must not also rewrite prompt templates, skill index formatting, host overlay copy, or environment text in the same PR (keep behavioral/telemetry changes isolated from prompt-copy rewrites so benchmarks remain attributable).

## Key references & skills

- **Workspace skills:** `.agents/skills/selt-review-and-release` (static review, release tagging, isolated dev app launch), `.agents/skills/selt-cef-preview-debugging` (out-of-process CEF sidecar & preview bridge), `.agents/skills/selt-desktop-computer-use` (macOS Desktop Computer Use engine, ScreenCaptureKit coordinates, Chrome AX, Carbon layouts, Vision OCR, and session auditing). Multi-agent coordination, Selt tools, Web Preview, and Desktop Computer Use playbooks live in the canonical Selt-managed skills (`selt-tools`, `selt-browser-use`, `selt-computer-use` in `crates/selt-shared/src/external_tools.rs`), auto-synced to `~/.agents/skills/` (and `~/.claude/skills/` for Claude Code).
- **Reference docs:** `docs/reference/AGENT-CORE.md`, `docs/reference/EXTERNAL-AGENT-CLI-EVENTS.md` (hooks/activity parity across external CLIs), `docs/reference/UI-DESIGN-SYSTEM.md`, `docs/reference/WORLDLINES.md`, `docs/reference/SESSION-CONCURRENCY.md`.

## Glossary

Run = one agent session (`agent_start` → `agent_settled`). Sidecar = JSONL per terminal in `SELT_EVENTS_DIR`. Baseline = file at run start. Snapshot = file at a moment. Dot = timeline point. Worker = one dispatched plan task. Fork point = timeline event + agent session sequence + immutable source state. Worldline = isolated candidate tree + session. See `docs/reference/AGENT-CORE.md`.

## Conventions & verification

- One task active at a time (WIP=1); define done before work, cap retries at 3 then report honestly, preserve unrelated working-tree changes, keep edits scoped to the task.
- Terminals `term-N`, app-created snapshot commits `selt <dev@selt.local>`, release tags `v<version>`, workspace root `Cargo.toml`.
- Release version-bump commits must start with `chore(release):` (e.g., `chore(release): bump version to v<version>`). A standalone single-commit push with this prefix skips duplicate `.github/workflows/lint.yml` CI; `lint.yml` also ignores `**/*.md`, `docs/**`, and `website/**`. Push code changes first (or include them in a multi-commit push) so `lint.yml` validates them before tagging.
- **No local compilation by default.** Do **not** run local Rust-compiling Cargo commands (`cargo build`, `cargo check`, `cargo clippy`, `cargo test`, `cargo run`) on the host machine unless the user explicitly asks for a local build/test run (avoids large `target/` bloat and SSD wear).
  - Observed checks safe to run locally: `bash scripts/no-git-cli.sh`, `cargo fmt --all -- --check`, and `cargo update --workspace --offline` (lockfile updates without building `target/`).
  - Run compiling checks in CI or a remote sandbox, or locally only when explicitly requested. Never claim unrun checks passed — state clearly what ran locally and what is deferred to CI.
- **Static pre-commit check when compilation is deferred to CI:** Before committing Rust edits or tests without running `cargo check`, read the defining source file to verify every referenced struct/enum field, trait impl (e.g. `Default`), parser contract, import, borrow lifetime, and `clippy --workspace --all-targets -- -D warnings` (Rust `stable`) compliance — never assume them from memory. Use UTF-8-safe slicing (`is_char_boundary`, `char_indices`, `strip_prefix`, `chars().take()`) on user/chat/plan text. Keep test fixtures deterministic and host-independent (`git -c commit.gpgsign=false`, explicit `GIT_AUTHOR_*`/`GIT_COMMITTER_*` env, no reliance on host CLIs or host `~/.selt`).
- **Platform & feature-gated sidecars:** `lint.yml` runs `cargo clippy --workspace --all-targets -- -D warnings` and `cargo build -p selt-browser-engine -p selt-desktop-engine` on Linux (**without** `feature = "cef"` and with `forbid(unsafe_code)` active on `selt-desktop-engine`), and on macOS runs CEF bundling (`scripts/bundle-browser-engine.sh`, `scripts/verify-macos-cef-no-clone.py`) **with** `feature = "cef"`. Verify both `#[cfg(feature = "cef")]` / `#[cfg(not(feature = "cef"))]` and `#[cfg(target_os = "macos")]` / non-macOS paths; never invent unverified `cef-rs` methods or leak `unsafe` outside `apps/selt-desktop-engine/src/macos/`.
- **When builds/tests run (CI, remote sandbox, or explicit user request):**
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo test --offline -p <crate>` (`selt-computer`, `selt-core`, `selt-shared`, `selt-runtime`, `selt-editor`, `selt-terminal`, `selt-agent`, `selt-desktop-engine`, `selt`). On macOS APFS, `crates/selt-core/tests/path_utf8.rs` is Linux-only (APFS rejects non-UTF-8 filenames; never `#[ignore]` it).
  - Headless UI check: `cargo run --offline -p selt -- --snap /tmp/selt-check.png --tree /tmp/selt-check.json`
- Clean up temporary `/tmp/selt-*` artifacts after verification. Never modify the host `~/.selt/agent` tree in tests.

## Test scope

Add or update tests to protect a specific behavior or detect a concrete regression. Use the smallest set that covers the relevant risks: inspect existing coverage first and extend the canonical owner's suite; test observable behavior and public contracts (including Rune `Runtime` interaction tests and `--snap`/`--tree` assertions for UI changes); scope `cargo test` runs to changed crates unless cross-cutting changes justify `--workspace`.
