---
name: selt-review-and-release
description: >-
  Run Selt's pre-commit static review, non-compiling local validation, fast
  verified release workflow (updating CHANGELOG.md, Cargo.toml/Cargo.lock,
  lint.yml + release.yml + pages.yml), and isolated dev app launch alongside
  production. Use when reviewing or committing Selt changes, updating the
  changelog, cutting a release tag, debugging duplicate/skipped CI runs, or
  launching a dev build without colliding with the running prod app.
---

# Selt Review, Release, and Isolated Dev Workflow

## 1. Pre-Commit Static Review

When local compilation is skipped per `AGENTS.md`:

1. Read the full diff of touched files and inspect defining source files for
   every struct/enum field, trait impl (e.g. `Default`), parser contract,
   import, and borrow lifetime used in new code or tests.
2. Check for duplication: reuse existing canonical helpers and owners instead
   of adding parallel maps or wrapper helpers (e.g. `ReviewScope` for
   working-tree state, `review_root_for_scope` / `tab.cwd` for Worldline
   candidates, `status_flags_to_kind` in `selt-core`).
3. Verify test fixtures are host-independent: pass `-c commit.gpgsign=false`
   and explicit `GIT_AUTHOR_*` / `GIT_COMMITTER_*` env to fixture `git` calls,
   and never depend on host CLIs or host `~/.selt`.
4. Check UI focus/event handlers so duplicate callbacks (e.g. `on_window_focus`
   when `prev == focused`) do not spawn redundant background work.
5. Check macro-generated trait bounds (e.g. `cef::wrap_task!` requires `Clone`
   on every field — wrap non-`Clone` handles in `Arc<Mutex<T>>`).
6. Keep `#[cfg(...)]` off macro-argument expressions such as `assert_eq!`
   (`E0658`); extract a `#[cfg]`-gated `let` binding instead. Gate imports of
   `#[cfg(unix)]` items with `#[cfg(unix)]` so non-Unix targets keep compiling.
7. Verify UTF-8-safe string handling (`is_char_boundary`, `char_indices`,
   `strip_prefix`, `chars().take()`) whenever slicing user, chat, or plan text
   that may contain Unicode or box-drawing characters.
8. In Rune `Runtime` UI tests, call `rt.click(...)` on every new interactive
   control (not just `rt.presented(...)` and bounds asserts) so lifecycle bugs
   like passive callbacks unmounting the element are caught immediately.
9. In headless Rune `Runtime` tests that assert on `terminal-find-bar` or
   `shell-terminal-find-bar` (or any viewport-hosted terminal widget), call
   `set_active_project(...)` and `seed_demo_tab(...)` on `state.terminals` /
   `state.shells` first — empty terminal managers render the empty state instead
   of the viewport and find bar.

## 2. Local Non-Compiling Validation

Run these before committing (no `cargo build` / `check` / `clippy` / `test`
unless the user explicitly asks):

1. `cargo fmt --all`
2. `bash scripts/no-git-cli.sh && cargo fmt --all -- --check`
   If the `rustup` shim fails inside the sandbox, invoke the installed
   toolchain binary directly:
   `<toolchain>/bin/rustfmt --edition 2024 --check <touched .rs files>`.
3. `git status --short && git diff --stat` — confirm only scoped files changed
   (do not stage untracked helper caches such as `scripts/__pycache__/`).

Report clearly in the summary what ran locally and what is deferred to CI.

## 3. Fast Verified Release & Changelog Flow

`release.yml` checks whether `lint.yml` already passed for `HEAD`, or for
`HEAD^` when `HEAD` touches only `Cargo.toml`, `Cargo.lock`, and `CHANGELOG.md`.

1. **Ensure code is verified on `main` first.** Push code commits first and wait
   for `lint.yml` to succeed on that SHA.
2. **Audit every commit since the last release tag.** Do not assume
   `## [Unreleased]` in `CHANGELOG.md` is complete — inspect:
   ```bash
   last_tag="$(git describe --tags --abbrev=0)"
   git log "${last_tag}..HEAD" --oneline
   ```
3. **Update `CHANGELOG.md` in English** (Keep a Changelog format):
   - Promote/merge every user-facing change since `${last_tag}` (both existing
     `## [Unreleased]` bullets and any newly landed commits) into a new heading
     `## [v<version>] - YYYY-MM-DD` (UTC date) right below an empty
     `## [Unreleased]` heading.
   - Group bullets under `### Added`, `### Improved`, and `### Fixed` (omit
     empty subsections). Write concise, user-facing English with bold lead-ins
     (`- **Feature**: ...`); omit internal noise (Clippy fixes, test-only
     tweaks, pure refactors, version bumps).
   - Verify the exact GitHub Release extractor succeeds on the new tag before
     committing:
     ```bash
     node scripts/changelog.mjs extract "v<version>"
     ```
     Confirm exit code 0 and clean rendered markdown output.
4. **Bump version + changelog in one standalone commit.** Update
   `[workspace.package].version` in `Cargo.toml`, refresh `Cargo.lock` without
   compiling (`cargo update --workspace --offline`), and commit **only**
   `Cargo.toml`, `Cargo.lock`, and `CHANGELOG.md` with message
   `chore(release): bump version to v<version>`.
5. **Tag and push.** Create tag `v<version>` matching `Cargo.toml`, push
   `origin main` and `v<version>`.
6. **Verify automation.**
   - `release.yml` skips redundant fallback `clippy` and `cargo test` when
     `lint.yml` passed on `HEAD` or qualifying `HEAD^`, and populates the GitHub
     Release notes from `CHANGELOG.md` via `scripts/changelog.mjs extract`.
   - `pages.yml` automatically stamps `website/changelog.html` (and `__VERSION__`
     tokens) from the same `CHANGELOG.md` via `scripts/stamp-website.ts`.

## 4. Isolated Dev Launch Alongside Prod

Selt resolves its default data directory from `$HOME/.selt/app` and sidecar
events from `$SELT_EVENTS_DIR`. When the user explicitly asks to launch a local
dev build without conflicting with a running production instance:

1. Preserve `CARGO_HOME` and `RUSTUP_HOME` from the real user home.
2. Run with isolated `HOME=/tmp/selt-dev-home` and
   `SELT_EVENTS_DIR=/tmp/selt-dev-events`.
3. Clean up `/tmp/selt-dev-*` and any temporary `/tmp/selt-*` artifacts once
   verification finishes.
