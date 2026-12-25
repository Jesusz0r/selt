# AGENTS.md — Selt

Hybrid coding tool: left = real agent TUI in a PTY, right = native GPU code editor + file explorer. Desktop app: Rust 2024 + `anomalyco/rune` (GPU UI), `crates/selt-core` (snapshots/Git), `crates/selt-shared`, `crates/selt-runtime`, `crates/selt-editor`, `crates/selt-terminal`, `crates/selt-agent` (native Rust agent kernel + TUI), and `apps/selt-browser-engine` (lazy out-of-process CEF sidecar via `cef-rs`).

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
- `crates/selt-shared` — pure-Rust shared contracts & durability primitives (zero UI deps):
  - **Persistence & hygiene:** `preferences.rs` (`AppPreferences`, `ThemeId`), `fsync.rs` (`sync_directory`, `sync_parent_dir`), `durable_write.rs` (`durable_atomic_write`, `reap_write_temps`), `project_keys.rs` (`ProjectKeyRegistry`, `sanitize_session_dir` — never derive project keys ad hoc), `crash_log.rs` (`install_panic_hook`, `write_crash_report_to_dir` in `~/.selt/app/logs`), `memory.rs`, `tty.rs`.
  - **Commands, permissions & multi-session contracts:** `commands.rs` (`COMMAND_DEFINITIONS`), `permissions.rs`, `plan_task.rs`, `project_claims.rs`, `session_inbox.rs`, `session_meta.rs`, `subagent_wire.rs`, `subagent_approval.rs`, `review_hunk.rs`, `usage.rs`, `github_ref.rs`.
  - **Preview & computer use:** `web_preview.rs`, `frame_shm.rs`, `computer_use.rs`.
- `crates/selt-runtime` — workspace file I/O & tree, `notify` watcher, write leases, draft store, quick-open/content search, JSON-RPC stdio LSP client, PTY terminal lifecycle (`portable-pty`), JSONL sidecar tailer, `agent-activity` reducer, Session Timeline, Verify/sandbox, Worldlines, Plan Board, subagent supervisor, Session Search, commit message drafting, session retention, CLI PATH installer, and preview host bridge (zero `rune*` deps).
- `crates/selt-editor` — GPU code editor, diff view, media previews (image/PDF), and canonical Selt palettes (`crates/selt-editor/src/kit.rs`, re-exported by `apps/selt/src/theme.rs`) on `rune-kit-core` (`#![forbid(unsafe_code)]`).
- `crates/selt-terminal` — GPU terminal widget on `alacritty_terminal` + `rune` (`#![forbid(unsafe_code)]`).
- `crates/selt-agent` — native Rust agent kernel, providers, prompt caching, OAuth/auth, MCP, skills, sessions, TUI, and `--subagent-task` (`#![forbid(unsafe_code)]`, zero `rune*` deps).
- `apps/selt` — Rune desktop shell (`#![forbid(unsafe_code)]`), layout composition, explorer rail, command palette, Change Review, Checks, Worldlines, and Plan Board panes. Only UI crates (`apps/selt`, `crates/selt-editor`, `crates/selt-terminal`) may depend on `rune*`.
  - `apps/selt/src/copy_button.rs` (`copy_icon_button`, `copy_text_button`) — every user-facing error surface (toasts, banners, overlay cards, modals) must reuse these helpers rather than shipping uncopyable error text or duplicate copy buttons.
  - Working-tree state (e.g. Change Review) is owned once per working tree via `ReviewScope` (`Project(key)` vs `Terminal(tid)` for isolated Worldline candidates), never merged ad hoc across per-terminal maps. Resolve Worldline candidate roots from `tab.cwd` / `review_root_for_scope`, not `active_root()`.
- `apps/selt-browser-engine` — lazy out-of-process CEF (`cef-rs`) sidecar for isolated Web Preview (`#![cfg_attr(not(feature = "cef"), forbid(unsafe_code))]`).

An owner may be a module or directory with private helpers; its public API stays single. When adding a new cohesive lifecycle, invariant, or test surface to a file already exceeding 800 lines, prefer extracting a focused sibling module over growing the large file further.

## Rules

**Clean-code defaults.** Use KISS + YAGNI by default, selective SOLID at architectural boundaries, and one owner per business rule ([CONTRIBUTING.md](CONTRIBUTING.md#clean-code-methodology)).

**No backwards compat.** Don't add shims, deprecated aliases, or feature-flagged old paths. Migrate internal callers, delete the old interface. Temporary compat only at the narrowest boundary when legacy on-disk formats from previous releases force it (prefs/auth/mcp JSON, snapshot format, promotion journals); delegate to the canonical impl.

**Refactor to fit, don't bolt on.** When adding or evolving a feature, refactor, adapt, or replace existing code whenever it leads to a cleaner, faster architecture for the end goal—don't layer new functionality on top of awkward code just to minimize diffs. Update all callers and delete superseded legacy code, types, and tests cleanly.

**No overengineering / YAGNI.** Prefer in order: use existing → compose → small change → small helper → new abstraction → new subsystem. Don't add config/options/abstractions for hypothetical needs. `SELT_EVENTS_DIR` and `SELT_CORE_BIN` stay configurable.

**Fix the root cause, not a patch.** When something is wrong, change the code that produces the wrong behavior. Don't compensate around it.

**Reuse before inventing.** Search first. Reuse if semantics match.

**Dependencies must earn their cost:** language → stdlib → Rune / existing workspace deps → small local impl → new crate. Keep `rune` pinned to an exact `rev` with matching `[patch.crates-io]` entries in root `Cargo.toml`, and keep UI dependencies out of domain crates.

**Product:** sensible defaults over config; progressive disclosure; terminal stays source of truth; never expose sidecars/leases/core protocol in UI; never introduce hardcoded concurrency caps for subagents or sub-sessions.

## Process isolation & performance

- UI code never bypasses write leases or touches protected trees directly. Use candidate sandboxes (`sandbox-exec` / Linux offline profiles) for Verify/Evidence isolation. Strip `PI_SESSION_*` (and other `PI_*`) from agent and MCP child env so a leftover host install cannot pin the wrong session.
- Keep the Rune UI thread at 60–120 Hz: no blocking fs/git/network calls inside `view()` or UI handlers. Captures, merges, and hashing stay in `selt-core`; PTY I/O, watchers, search, and LSP run on background threads/actors.

## Styling

Theme palettes live in `crates/selt-editor/src/kit.rs` (re-exported via `apps/selt/src/theme.rs`) matching the 4 canonical Selt themes (`dark`, `light`, `high-contrast`, `atom`). Use `SeltPalette` and Rune tokens (`rune::tok`); don't scatter ad-hoc hex colors in view code. New UI panels and redesigns of existing panels must follow `docs/reference/UI-DESIGN-SYSTEM.md` (single `42px` header, underline sub-tabs, hairline lists, borderless semantic pills and subtle row washes, read-only bottom Activity strips; canonical reference: `apps/selt/src/plan_board_view.rs` and `apps/selt/src/activity_pane.rs`).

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
- **Harness change isolation:** A PR that edits `FROZEN_IDENTITY`, stall detection, or settle logic (`agent_settled`, No Quiet Wins / one-ticket-one-run, `pause_turn` continuation cap) must not also rewrite prompt templates, skill index formatting, host overlay copy, or environment text in the same PR.

## Key references & skills

- **Workspace skills:** `.agents/skills/selt-review-and-release` (static review, release tagging, isolated dev app launch), `.agents/skills/selt-cef-preview-debugging` (out-of-process CEF sidecar & preview bridge), `.agents/skills/multi-agent-coordination` (Plan Board contracts & subagent/session coordination).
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
- **Dual-feature `selt-browser-engine` & `cef-rs`:** `lint.yml` runs `cargo clippy --workspace --all-targets -- -D warnings` and `cargo build -p selt-browser-engine` **without** `feature = "cef"`, and macOS smoke/bundling (`scripts/bundle-browser-engine.sh`) **with** `feature = "cef"`. Verify both `#[cfg(feature = "cef")]` and `#[cfg(not(feature = "cef"))]` paths; never invent unverified `cef-rs` methods or enum variants when `cef` is not unpacked locally.
- **When builds/tests run (CI, remote sandbox, or explicit user request):**
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo test --offline -p <crate>` (`selt-core`, `selt-shared`, `selt-runtime`, `selt-editor`, `selt-terminal`, `selt-agent`, `selt`). On macOS APFS, `crates/selt-core/tests/path_utf8.rs` is Linux-only (APFS rejects non-UTF-8 filenames; never `#[ignore]` it).
  - Headless UI check: `cargo run --offline -p selt -- --snap /tmp/selt-check.png --tree /tmp/selt-check.json`
- Clean up temporary `/tmp/selt-*` artifacts after verification. Never modify the host `~/.selt/agent` tree in tests.

## Test scope

Add or update tests to protect a specific behavior or detect a concrete regression. Use the smallest set that covers the relevant risks: inspect existing coverage first and extend the canonical owner's suite; test observable behavior and public contracts (including Rune `Runtime` interaction tests and `--snap`/`--tree` assertions for UI changes); scope `cargo test` runs to changed crates unless cross-cutting changes justify `--workspace`.
