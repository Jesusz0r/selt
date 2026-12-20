# Contributing to Selt

Thanks for helping out. This guide covers setup, architecture, and workflow.
See `docs/reference/GOVERNORS.md` for advisory checks and `AGENTS.md` for
the authoritative invariants and decision priorities.

## Development setup

Requirements: Rust toolchain pinned in `rust-toolchain.toml` (installed
automatically via `rustup`). No Node.js, pnpm, or `git` CLI runtime dependency
is required to run Selt — all snapshot and Git operations execute inside
`crates/selt-core`.

On Linux, install the system windowing/font development packages before
building:

```bash
sudo apt-get install -y pkg-config libfontconfig1-dev libxkbcommon-dev \
  libwayland-dev libx11-dev libxcursor-dev libxi-dev libxrandr-dev libvulkan-dev
```

Build helper binaries and launch the desktop shell:

```bash
cargo build -p selt-agent -p selt-core -p selt-browser-engine
cargo run -p selt
```

For full Chromium Web Preview on macOS, export CEF once (`export-cef-dir`) and
bundle the sidecar app:

```bash
CEF_PATH="$HOME/.local/share/cef" ./scripts/bundle-browser-engine.sh debug
```

## First run

Selt runs its native Rust agent (`selt-agent`). Run `/login` in the app's
terminal and choose your provider/model via `/models`. Selt stores agent
configuration under `~/.selt/agent`.

## Project layout

| Path | What lives there |
|---|---|
| `apps/selt` | Rune GPU desktop shell (`#![forbid(unsafe_code)]`): layout, explorer, palette, settings, Review, Checks, Worldlines, Plan Board |
| `apps/selt-browser-engine` | lazy out-of-process CEF (`cef-rs`) sidecar for isolated Web Preview |
| `crates/selt-core` | Rust snapshot/Git core (`selt-core`) — sole owner of Git operations |
| `crates/selt-agent` | native Rust agent kernel, providers, caching, auth, MCP, skills, sessions, TUI |
| `crates/selt-runtime` | workspace I/O, watcher, leases, drafts, search, LSP, PTY, sidecar, Timeline, Verify, Worldlines, Plan Board, preview host (zero `rune*` deps) |
| `crates/selt-editor` | GPU code editor, diff view, media previews, and canonical palettes (`#![forbid(unsafe_code)]`) |
| `crates/selt-terminal` | GPU terminal widget on `alacritty_terminal` + `rune` (`#![forbid(unsafe_code)]`) |
| `crates/selt-shared` | shared preferences, commands, permissions, project keys, durable writes, fsync, review hunks |
| `scripts/` | CI guardrails (`no-git-cli.sh`), CEF bundler, source installer, and macOS/Linux packagers |

Keep blocking filesystem, Git, PTY, and network I/O off the Rune UI thread.
Only UI crates (`apps/selt`, `crates/selt-editor`, `crates/selt-terminal`) may
depend on `rune*`.

## Running the tests

```bash
bash scripts/no-git-cli.sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings

# Per-crate suites (fast targeted verification)
cargo test --offline -p selt-core
cargo test --offline -p selt-shared
cargo test --offline -p selt-runtime
cargo test --offline -p selt-editor
cargo test --offline -p selt-terminal
cargo test --offline -p selt-agent
cargo test --offline -p selt

# Headless Rune UI smoke verification
cargo run --offline -p selt -- --snap /tmp/selt-check.png --tree /tmp/selt-check.json
rm -f /tmp/selt-check.png /tmp/selt-check.json
```

Notes:
- Tests must never modify the host `~/.selt/agent` tree; always use isolated
  temporary directories.
- On macOS APFS, `crates/selt-core/tests/path_utf8.rs` fails at fixture setup
  because APFS rejects non-UTF-8 filenames (`EILSEQ`). Linux CI carries full
  coverage for that invariant; do not silence it with `#[ignore]`.

## Clean-code methodology

Use **KISS and YAGNI by default, selective SOLID at architectural boundaries,
and one owner for each business rule**. The [decision priorities in AGENTS.md](AGENTS.md#decision-priority-when-rules-conflict)
remain authoritative: simplicity never overrides data integrity, process
isolation, or UI-thread responsiveness.

> Use the simplest complete solution, keep each invariant under one owner,
> and introduce abstractions only when current requirements justify them.

### Defaults: KISS, YAGNI, and selective DRY

- **KISS (keep it simple):** optimize for understanding, not the fewest lines.
  Keep effects, failure paths, transaction ordering, and cleanup explicit.
- **YAGNI (you aren't going to need it):** solve the current requirement.
  Prefer existing code, composition, or a small local change over speculative
  abstractions.
- **DRY (don't repeat yourself):** centralize business rules and invariants
  under the canonical owner listed in `AGENTS.md`. Do not add parallel paths.

### Apply SOLID where it helps

- **Single responsibility:** group code by invariant, lifecycle, or reason to
  change.
- **Open/closed:** extend established extension points when needed.
- **Liskov substitution:** preserve contract semantics across implementations.
- **Interface segregation:** keep crate boundaries and host seams focused.
- **Dependency inversion:** inject dependencies at meaningful I/O and test
  seams (e.g., loopback HTTP providers, mock stdio LSP servers).

### Refactor from evidence

Extract a module when a touched file exceeds 800 lines and has a distinct
lifecycle, invariant, test surface, or reason to change. Keep cohesive
transaction sequencing visible.

### Review checklist

1. Does the change preserve data integrity, isolation, and 60–120 Hz UI responsiveness?
2. Does each business rule or invariant have one canonical owner?
3. Is this the smallest complete solution to a current requirement?
4. Are effects, failure paths, and cleanup explicit?
5. Are obsolete paths removed with no unnecessary backwards-compat shims?
6. Do targeted tests, `clippy`, `fmt`, and headless Rune checks pass after the final edit?

## Code conventions

- Keep `rune` pinned to an exact `rev` with matching `[patch.crates-io]`
  entries in root `Cargo.toml`.
- Keep `#![forbid(unsafe_code)]` in UI crates (`apps/selt`, `crates/selt-editor`,
  `crates/selt-terminal`).
- Terminal ids use `term-N`; app-created snapshot commits use
  `selt <dev@selt.local>`.

## Submitting changes

1. Branch off `main`, keep changes scoped to one task.
2. Run `bash scripts/no-git-cli.sh`, `cargo fmt --all -- --check`,
   `cargo clippy --workspace --all-targets -- -D warnings`, and relevant
   `cargo test` suites.
3. Open a pull request describing what changed and the exact checks observed.

## Releasing

Releases are tag-driven: bump `[workspace.package].version` in `Cargo.toml`,
commit with a `chore(release):` prefix (e.g. `chore(release): bump version to v<version>`)
so single-commit release bumps skip duplicate `lint.yml` CI, tag `v<version>`,
and push. See **`RELEASING.md`** for the full runbook.
