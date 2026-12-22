# AGENTS.md — Selt

Hybrid coding tool: left = real agent TUI in a PTY, right = native GPU code editor + file explorer. Desktop app: Rust 2024 + `anomalyco/rune` (GPU UI), `crates/selt-core` (snapshots/Git), `crates/selt-shared`, `crates/selt-runtime` (workspace/watcher/leases/drafts/search/LSP/PTY/sidecar/activity/timeline/verify/worldlines/plan-board/subagents/preview), `crates/selt-editor` (code editor/diff/media previews), `crates/selt-terminal` (VT/PTY GPU terminal via `alacritty_terminal`), `crates/selt-agent` (native Rust agent kernel + TUI), and `apps/selt-browser-engine` (lazy out-of-process CEF sidecar via `cef-rs`).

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

- `crates/selt-core` owns application Git/snapshot operations, including capture, hashing, merge3, and descriptor-bound promotion operations. Application code must not spawn the `git` CLI; this does not prohibit developer Git commands or isolated test-fixture setup.
- `crates/selt-shared/src/preferences.rs` — only prefs types, defaults, and validator/normalizer (`AppPreferences`, `ThemeId`).
- `crates/selt-shared/src/fsync.rs` — only crash-durability fsyncs (`sync_directory`, `sync_parent_dir`).
- `crates/selt-shared/src/durable_write.rs` — only durable atomic replace (`durable_atomic_write`) and the only reaper of its `<path>.<pid>.<uuid>.tmp` crash litter (`reap_write_temps`).
- `crates/selt-shared/src/project_keys.rs` — only per-project storage key registry (`ProjectKeyRegistry`, `sanitize_session_dir`). Never derive project storage keys ad hoc.
- `crates/selt-shared/src/permissions.rs` — canonical permission modes and allow-rule normalizers.
- `crates/selt-shared/src/commands.rs` — canonical command registry (`COMMAND_DEFINITIONS`) and shortcut defaults.
- `crates/selt-shared/src/crash_log.rs` — canonical panic/crash report writer (`install_panic_hook`, `write_crash_report_to_dir`) persisting private rotated logs in `~/.selt/app/logs`.
- `crates/selt-runtime` — workspace file I/O & tree, `notify` watcher, write leases, draft store, quick-open/content search, JSON-RPC stdio LSP client, PTY terminal lifecycle (`portable-pty`), JSONL sidecar tailer, `agent-activity` reducer, Session Timeline, Verify/sandbox, Worldlines, Plan Board, subagent supervisor, Session Search, commit message drafting, session retention, CLI PATH installer, and preview host bridge (zero `rune*` deps).
- `crates/selt-editor` — GPU code editor, diff view, media previews (image/PDF), and canonical Selt palettes (`crates/selt-editor/src/kit.rs`, re-exported by `apps/selt/src/theme.rs`) on `rune-kit-core` (`#![forbid(unsafe_code)]`).
- `crates/selt-terminal` — GPU terminal widget on `alacritty_terminal` + `rune` (`#![forbid(unsafe_code)]`).
- `crates/selt-agent` — native Rust agent kernel, providers, prompt caching, OAuth/auth, MCP, skills, sessions, TUI, and `--subagent-task` (zero `rune*` deps).
- `apps/selt` owns the Rune desktop shell (`#![forbid(unsafe_code)]`), layout composition, explorer rail, command palette, Change Review, Checks, Worldlines, and Plan Board panes. Only UI crates (`apps/selt`, `crates/selt-editor`, and `crates/selt-terminal`) may depend on `rune*`.
- `apps/selt/src/copy_button.rs` — canonical clipboard copy controls (`copy_icon_button`, `copy_text_button`). Every user-facing error surface (toasts, banners, overlay cards, modals) must reuse these helpers rather than shipping uncopyable error text or hand-rolling duplicate copy buttons.
- Working-tree state (such as Change Review) is owned once per working tree via `ReviewScope` (`Project(key)` vs `Terminal(tid)` for isolated Worldline candidates), never merged ad hoc across per-terminal maps. For Worldline candidate terminals, resolve filesystem roots from `tab.cwd` / `review_root_for_scope` rather than `active_root()`.
- `apps/selt-browser-engine` — lazy out-of-process CEF (`cef-rs`) sidecar for isolated Web Preview.

An owner may be a module or a directory with private helpers; its public API stays single. When a touched file exceeds 800 lines, assess extraction of cohesive responsibilities with a distinct lifecycle, test surface, or reason to change.

## Clean-code methodology

Use KISS + YAGNI by default, selective SOLID at architectural boundaries, and one owner for each business rule. Simplicity means easy to reason about, not merely fewer lines; the decision priorities above still apply. Introduce abstractions for current requirements, not hypothetical reuse. See [CONTRIBUTING.md](CONTRIBUTING.md#clean-code-methodology).

## Rules

**No backwards compat.** Don't add shims, deprecated aliases, or feature-flagged old paths. Migrate internal callers, delete the old interface. Temporary compat only at the narrowest boundary when an external file on disk forces it (e.g., `v0.1.80` prefs/auth/mcp JSON on disk, snapshot format, promotion journals from a previous build); delegate to the canonical impl.

**No overengineering / YAGNI.** Prefer in order: use existing → compose → small change → small helper → new abstraction → new subsystem. Don't add config/options/abstractions for hypothetical needs. `SELT_EVENTS_DIR` and `SELT_CORE_BIN` stay configurable.

**Fix the root cause, not a patch.** When something is wrong, change the code that produces the wrong behavior. Don't compensate around it.

**Reuse before inventing.** Search first. Reuse if semantics match.

**Dependencies must earn their cost:** language → stdlib → Rune / existing workspace deps → small local impl → new crate. Keep `rune` pinned to an exact `rev` with matching `[patch.crates-io]` entries in root `Cargo.toml`, and keep UI dependencies out of domain crates.

**Product:** sensible defaults over config; progressive disclosure; terminal stays source of truth; never expose sidecars/leases/core protocol in UI; never introduce hardcoded concurrency caps for subagents or sub-sessions.

**User-facing harness:** `~/.agents/AGENTS.md`, project `AGENTS.md`, and skills (`~/.agents/skills` then `<cwd>/.agents/skills`). Skill bodies stay out of zone 1; the index lists names and the model loads `SKILL.md` with `read_file`. Future harness experiments land as a skill, a project instruction, or a change to the single `FROZEN_IDENTITY`.

## Process isolation

UI code never bypasses write leases or touches protected trees directly. Use candidate sandboxes (`sandbox-exec` / Linux offline profiles) for Verify/Evidence isolation. Strip `PI_SESSION_*` (and other `PI_*`) from agent and MCP child env so a leftover host install cannot pin the wrong session.

## Performance

Keep the Rune UI thread at 60–120 Hz: no blocking fs/git/network calls inside `view()` or UI handlers. Captures, merges, and hashing stay in `selt-core`; PTY I/O, watchers, search, and LSP run on background threads/actors.

## Styling

Theme palettes live in `crates/selt-editor/src/kit.rs` (re-exported via `apps/selt/src/theme.rs`) matching the 4 canonical Selt themes (`dark`, `light`, `high-contrast`, `atom`). Use `SeltPalette` and Rune tokens (`rune::tok`); don't scatter ad-hoc hex colors in view code. New UI panels and redesigns of existing panels must follow `docs/reference/UI-DESIGN-SYSTEM.md` (single `42px` header, underline sub-tabs, hairline lists, borderless semantic pills and subtle row washes, read-only bottom Activity strips; canonical reference: `apps/selt/src/plan_board_view.rs` and `apps/selt/src/activity_pane.rs`).

## Live provider docs for `selt-agent`

Session memory is not truth. Before implementing or editing provider/model clients in `selt-agent` for model ids, context windows, thinking/effort fields, cache markers/keys/TTLs, protocol (Messages/Responses/Completions/generateContent), or auth headers — search live docs **in that turn**:

- Anthropic: `https://platform.claude.com/docs`
- OpenAI: `https://developers.openai.com/api/docs`
- Gemini: `https://ai.google.dev/gemini-api/docs`
- xAI: `https://docs.x.ai` · Zen: `https://opencode.ai/docs/zen` · OpenRouter: `https://openrouter.ai/docs`

Include the relevant documentation URLs in the change summary; if docs are unavailable, state that limitation and do not invent provider behavior.

## Session routine

- One task active at a time (WIP=1); finish + verify before starting the next.
- Done = requested product behavior shipped and proven by facts: define done before work; as-is vs should-be; fix before next step. Cap retries at 3, then honest report.
- No Quiet Wins (critical class): a success claim after file edits with no observed check fails closed. An observed check is a succeeding command outcome already on the run (exit code 0).
- One-ticket-one-run: one finding ticket maps to exactly one verify run.
- Leave build green, remove debug code.

## Harness change isolation

A PR that edits `FROZEN_IDENTITY`, stall detection, or settle logic (`agent_settled`, No Quiet Wins / one-ticket-one-run, `pause_turn` continuation cap) must not also rewrite prompt templates, skill index formatting, host overlay copy, or environment text in the same PR.

## Glossary

Run = one agent session (`agent_start` → `agent_settled`). Sidecar = JSONL per terminal in `SELT_EVENTS_DIR`. Baseline = file at run start. Snapshot = file at a moment. Dot = timeline point. Worker = one dispatched plan task. Fork point = timeline event + agent session sequence + immutable source state. Worldline = isolated candidate tree + session. See `docs/reference/AGENT-CORE.md`.

## Conventions & verification

- Terminals `term-N`, app-created snapshot commits `selt <dev@selt.local>`, release tags `v<version>`.
- Release version-bump commits must start with `chore(release):` (e.g., `chore(release): bump version to v<version>`). A standalone single-commit push with this prefix skips duplicate `.github/workflows/lint.yml` CI; push code changes first (or include them in a multi-commit push) so `lint.yml` validates them before tagging.
- Preserve unrelated working-tree changes. Keep edits scoped to the task.
- Cargo workspace root: `/Cargo.toml`.
- **No local compilation by default.** Do **not** run local Rust-compiling Cargo commands (`cargo build`, `cargo check`, `cargo clippy`, `cargo test`, `cargo run`) on the host machine unless the user explicitly asks for a local build/test run (avoids large `target/` bloat and SSD wear).
  - Non-compiling checks safe to run locally:
    - `bash scripts/no-git-cli.sh`
    - `cargo fmt --all -- --check`
    - `cargo update --workspace --offline` (lockfile updates without building `target/`)
  - Run compiling checks in CI or a remote sandbox, or locally only when explicitly requested. Never claim unrun checks passed — state clearly what ran locally and what is deferred to CI.
- **Static pre-commit check when compilation is deferred to CI:** Before committing Rust edits or tests without running `cargo check`, read the defining source file to verify every referenced struct/enum field, trait impl (e.g. `Default`), parser contract, import, and borrow lifetime — never assume them from memory. Use UTF-8-safe slicing (`is_char_boundary`, `char_indices`, `strip_prefix`, `chars().take()`) on user/chat/plan text. Keep test fixtures deterministic and host-independent (`git -c commit.gpgsign=false`, explicit `GIT_AUTHOR_*`/`GIT_COMMITTER_*` env, no reliance on host CLIs or host `~/.selt`).
- When builds/tests are run in CI, a remote sandbox, or by explicit user request:
  - `cargo test --offline -p selt-core`
  - `cargo test --offline -p selt-shared`
  - `cargo test --offline -p selt-runtime`
  - `cargo test --offline -p selt-editor`
  - `cargo test --offline -p selt-terminal`
  - `cargo test --offline -p selt-agent`
  - `cargo test --offline -p selt` (Rune `Runtime` UI tests)
  - Headless UI verification (always available via Rune):
    - `cargo run --offline -p selt -- --snap /tmp/selt-check.png --tree /tmp/selt-check.json`
- Clean up temporary `/tmp/selt-*` artifacts after verification. Never modify the host `~/.selt/agent` tree in tests.

## Test scope

Add or update tests to protect a specific behavior or detect a concrete regression. Use the smallest set that covers the relevant risks.

- Inspect existing coverage first and extend the canonical owner's suite.
- Test observable behavior and public contracts (including Rune `Runtime` interaction tests and `--snap`/`--tree` assertions for UI changes).
- **Relevant tests by default.** Scope `cargo test` runs to the changed crates and affected contracts unless cross-cutting changes justify a full `--workspace` run.
