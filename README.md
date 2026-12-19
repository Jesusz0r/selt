# Selt

**Selt is mission control for your coding agent:** watch every edit
live, verify in one click, fork any moment, and merge only the winner —
your Git repo stays untouched.

Selt is a 100% native Rust 2024 desktop app powered by [`anomalyco/rune`](https://github.com/anomalyco/rune) (GPU UI):
the left side runs Selt's in-house Rust agent (`selt-agent`) — the real
interactive TUI inside a native GPU terminal (`alacritty_terminal` + `portable-pty`) —
and the right side is a native GPU code editor, file explorer, Change Review,
Checks, Plan Board, Worldlines, and isolated Web Preview (`selt-browser-engine`).

```
┌──────────────────────────────┬───────────────────────────────┐
│ agent TUI (real terminal, pty)│  GPU editor + file explorer   │
│  /login /models /plan /skills │   files auto-open mid-run     │
│  or Codex · Claude · Grok…    │   live-synced via notify      │
├──────────────────────────────┴───────────────────────────────┤
│ terminal tabs · timeline dots · status bar                   │
└──────────────────────────────────────────────────────────────┘
```

Everything runs locally. The terminal stays the source of truth; the app
records byte-exact source states in an app-owned snapshot store (`selt-core`)
and never writes your Git repository.

![Selt — the project rail and Attention, the explorer, the agent
terminal with its Timeline and Fork Run, and the live editor showing the
agent's edit; Verify is green with the Git handoff
buttons](docs/assets/screenshot.png)

![Worldlines — a forked run with candidates A and B in the Worldlines
tool, and Attention flagging the primary's outdated
check](docs/assets/screenshot-worldlines.png)

## User guide

New to Selt? Read **[`docs/reference/USER-GUIDE.md`](docs/reference/USER-GUIDE.md)** — a walkthrough of every feature: Change Review, Verify & Iterate, the Session Timeline, Plan Board dispatch, and Worldlines. The complete maintained-document index is [`docs/README.md`](docs/README.md).

## Features

| Feature | What it does |
|---|---|
| Focused startup | opens with the project rail and terminal visible; restores saved projects and session rosters cleanly |
| Project rail & attention | up to 12 projects in a persistent rail with factual work/attention counts and clickable cross-project Attention toasts |
| Terminal chooser | `+` or `Cmd/Ctrl+T` opens Selt's native `Agent (core)` (`selt-agent`), an external agent CLI found on `PATH` (Codex, Claude, Grok, Gemini via `agy`, Muse), or a detected shell |
| Command palette & omnibar | `Cmd/Ctrl+K` searches commands, files, content (including regex), open projects, GitHub refs, and past sessions (`Cmd/Ctrl+Shift+P`) |
| File explorer | full tree with create / rename / delete / copy / paste / duplicate, keyboard navigation & type-ahead, content search, and Mine marks |
| GPU editor & previews | native syntax-highlighted editor (`rune-kit-core`), LSP hover & diagnostics, preview/pinned tabs, drag reorder, image zoom/pan, PDF preview, and crash-durable unsaved drafts |
| Web Preview | lazy out-of-process CEF sidecar (`apps/selt-browser-engine`) with viewport presets, element inspect, console/network errors, and handoff to the agent |
| Change Review | per-terminal modified-files panel with pre-run baselines, side-by-side diffs, per-hunk Accept/Revert, Accept all, and `Commit Msg` drafting with `Send to Terminal` |
| Verify & Iterate | `✓ Verify` detects your test script, runs it in a background process (offline macOS `sandbox-exec`), enforces one-ticket-one-run, and sends failing output to the terminal |
| Session Timeline | dot strip of every agent action with on-demand snapshots, replay, and **Restore captured file** without resetting the conversation |
| Plan Board | `Cmd/Ctrl+Shift+M` parses `PLAN.md` / `.selt/plan.md` / `TODO.md`, tracks live file-edit progress, supports `@review` tasks, and dispatches tasks directly to the terminal |
| Skills & MCP | `/skills` runs discovered skills from `~/.agents/skills` and `<cwd>/.agents/skills`; MCP servers over stdio/HTTP/SSE from `~/.selt/agent/mcp.json` |
| Session Search | full-text search across past `selt-agent` JSONL sessions with one-click resume (`Cmd/Ctrl+Shift+P`) |
| Worldlines | fork runs into isolated A/B candidates via `selt-core`, compare diffs, export patches, three-way merge with durable journaling, or discard |
| Themes & shortcuts | Dark / Light / High contrast / Atom themes, editor & terminal font settings, remappable shortcuts, session retention pruning, and CLI PATH installer |

## Agent benchmark

Across 9 isolated coding and instruction-adherence tasks using the exact same model (`deepseek-v4.1-flash`, `effort: medium`), `selt-agent` matches OpenCode and Pi at a 100% pass rate while using **65.5% fewer total tokens than OpenCode** and **44.0% fewer than Pi**.

![Selt vs OpenCode vs Pi — 9-task agent harness benchmark results](docs/assets/benchmark-results.png)

> *\*Cached input & cache hit rate: larger static prompts and tool schemas send more cached tokens per turn and mechanically inflate hit %, while still consuming far more total and uncached tokens.*

## Install

Packaged releases support **macOS (Apple Silicon)** and **Linux x64**.
Download the `.dmg` (or `.tar.gz`) from the [releases page](https://github.com/Jesusz0r/selt/releases).
After launching, run `/login` in the terminal to configure your model provider.

**From source** (requires only Rust / `cargo`, pinned via `rust-toolchain.toml`):

```bash
git clone https://github.com/Jesusz0r/selt.git
cd selt
./scripts/install.sh
selt
```

Or run directly in dev mode:

```bash
cargo build -p selt-agent -p selt-core -p selt-browser-engine
cargo run -p selt
```

To bundle the optional CEF browser engine on macOS (for full HTTPS/JS Web Preview):

```bash
CEF_PATH="$HOME/.local/share/cef" ./scripts/bundle-browser-engine.sh debug
```

## Development

```bash
bash scripts/no-git-cli.sh                               # verify no git CLI in app code
cargo fmt --all -- --check                               # formatting
cargo clippy --workspace --all-targets -- -D warnings    # lint
cargo test --workspace                                   # full workspace tests (Linux)
cargo test -p selt-shared -p selt-runtime -p selt-editor \
  -p selt-terminal -p selt-agent -p selt                 # full macOS test suite
cargo run -p selt -- --snap /tmp/selt-check.png --tree /tmp/selt-check.json
```

Selt stores agent credentials and sessions under `~/.selt/agent` and strips
host `PI_*` environment variables before spawning agent/MCP children.

## Architecture

- `apps/selt` — Rune GPU desktop shell (`#![forbid(unsafe_code)]`): layout, explorer, omnibar/palette, settings, Change Review, Checks, Worldlines, Plan Board, and Web Preview canvas.
- `apps/selt-browser-engine` — lazy out-of-process CEF (`cef-rs`) sidecar for isolated Web Preview.
- `crates/selt-core` — Rust snapshot core: captures, materialization, three-way merges, preflight, diff-tree, tree queries, and trust hashes. Application code never spawns the `git` CLI.
- `crates/selt-agent` — native Rust agent kernel: 5 provider wire protocols, prompt caching, OAuth/API-key auth, tools, permissions, compaction/reclaim, MCP, skills, sessions, subagents, and interactive TUI.
- `crates/selt-runtime` — workspace file I/O & `notify` watcher, write leases, durable drafts, search, stdio LSP client, PTY lifecycle, sidecar tailer, activity reducer, Timeline, Verify, Worldlines, Plan Board, Session Search, commit message drafting, session retention, CLI installer, and preview bridge (zero `rune*` deps).
- `crates/selt-editor` — GPU code editor, diff view, media previews, and canonical Selt palettes (`#![forbid(unsafe_code)]`).
- `crates/selt-terminal` — GPU terminal widget on `alacritty_terminal` + `rune` (`#![forbid(unsafe_code)]`).
- `crates/selt-shared` — canonical shared types: preferences, command registry, permissions, project key registry, durable atomic writes, fsync helpers, and diff hunk hashing.
- `scripts/` — CI guardrails, source installer, CEF bundler, and macOS/Linux release packagers.

## Contributing

See **`CONTRIBUTING.md`** for setup, test workflow, and code conventions.

## Releasing

See **`RELEASING.md`** for the release runbook: bump `[workspace.package].version`
in `Cargo.toml`, commit, then `git tag v<version> && git push origin v<version>`.

## License

[MIT](LICENSE) © Jesus Mendoza
