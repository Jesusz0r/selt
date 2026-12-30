# Changelog

All notable user-facing changes to Selt are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and Selt follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [v0.3.47] - 2026-12-30

### Fixed
- **Broken-pipe CLI crash (`SIGABRT` / `os error 32`)**: Replaced bare `print!`/`println!`/`eprintln!` calls across `selt` CLI subcommands, `selt-agent`, and `selt-browser-engine` with `BrokenPipe`-safe writers so piping CLI output into `head`/`grep` or closing a downstream reader exits cleanly without panicking or generating crash reports, cancels `selt-agent -p` streams early when stdout closes, and still fails loudly on genuine I/O errors such as `ENOSPC`.

## [v0.3.46] - 2026-12-30

### Improved
- **Web Preview SPA scrolling, persistent refs, and empty-snapshot diagnostics**: `preview` `scroll` without a selector now falls back automatically to the primary visible inner scrollable container when the document viewport is fixed (e.g. Google Search Console and dashboard SPAs), `@eN` refs remain valid across same-origin SPA URL/overlay updates when the element stays connected and visible, and empty snapshots return actionable diagnostics (`readyState`, `url`, and fallback hints) instead of a blank string.
- **Active-provider-first catalog loading & live context-window sync**: `selt-agent` now loads the active provider's live model catalog first on startup and propagates updated context windows into in-flight runs and scheduled sessions, while matching OpenAI Codex's 272K operational context boundary and DeepSeek V4/V4.1's 1M native context window before the live catalog arrives.
- **Desktop Computer Use capture recovery & accurate `focusStolen` reporting**: `selt-desktop-engine` now recovers from repeated transient `ScreenCaptureKit` failures with multi-stage backoff and off-screen window reactivation (when foreground execution is allowed), includes Apple `NSError` domain/code details in capture diagnostics, and reports `focusStolen: true` only when focus actually switched away from another app (separately from `usedForeground`).

### Fixed
- **Desktop Computer Use `@dN` ref drift after non-interactive snapshots**: Preserved the most recent `desktop` snapshot's node mapping and `interactive` mode across subsequent `batch` steps so clicking `@dN` refs from `snapshot(interactive: false)` never shifts onto the wrong control or fails with `not found`.
- **General workspace defaulting to `/` on macOS app launch**: Launching `Selt.app` from Finder, Spotlight, or the Dock no longer seeds General workspace terminals, subagents, or background commands with `cwd: "/"` — new and restored General workspace tabs now fall back cleanly to `$HOME`.

## [v0.3.45] - 2026-12-30

### Added
- **Unified Subagent, Background Command, Verify & Child CLI Inspector (`Cmd+Shift+A` / `Ctrl+O`)**: Added a keyboard-navigable inspector across both the Desktop app (`Cmd+Shift+A`, `Terminal` menu, and bottom Activity strip) and the `selt-agent` TUI (`Ctrl+O` or `Down` on an empty composer) to inspect running or finished background subagents, external CLI internal subagents (`SubagentStart`), `bash(background=true)` commands, Verify runs, and delegated child CLI sessions. Navigate with `Up`/`Down` (`j`/`k`), inspect with `Enter`, switch siblings with `Left`/`Right`, toggle live tail following with `f`, stop or cancel active jobs with `x`, approve or deny pending subagent commands inline, and jump directly to live tabs or Checks.
- **Inspectable bounded background shell commands (`bash(background=true)`)**: Added a private per-terminal background job registry with collision-free `bgcmd-N` IDs, `2 MiB` rolling log caps, live output tailing, graceful stop markers (`SIGTERM` → `SIGKILL` escalation), and signal-safe process-group reaping when agents exit or cancel.
- **Cross-model reviewer routing & host-verified review rounds (`plan_submit_review`)**: Submitting a Plan Board task for review can automatically route to a cross-model reviewer session (reusing live reviewers across rounds), attaches host-verified git/diff evidence, tracks multi-round iterations (`Review T# R#`), and surfaces reviewer badges in live listings and the inspector.
- **Plan Board batch fan-in, invariants & question notes**: Added `mode: "all" | "any"` batch fan-in and `until: "review"` waiting to `plan_wait`, structured task `invariants`, `question` board notes, and automatic peer broadcasts when contract notes are revised.
- **Sibling file-claim enforcement for external CLIs**: External CLI `PreToolUse` hooks now check Plan Board file claims so sibling CLIs cannot silently overwrite files claimed by another active agent.

### Improved
- **Symmetric per-pair peer hop guard**: Scoped `no_progress_hops` per peer pair with bilateral disk-edit resets so parallel multi-peer coordination and iterative reviews do not trip loop guards across unrelated peers.
- **Enriched `session_list_live` & external CLI subagent metadata**: Live session listings now report model, canonical status (`working`, `standby`, `blocked`, `idle`, `exited`), `waitingOnTasks`, `blockedReason`, `reviewTasks`, `ownerTaskText`, active subagent IDs, and live `activeBgJobs`; external CLI `SubagentStart` hooks now preserve validated `agent_type`, `description`, and dedicated `agent_transcript_path` metadata across full and truncated payloads.
- **Inspector UI craft polish**: Applied Mineral Precision design-system refinements across the inspector modal and bottom Activity strip, including a theme-aware backdrop scrim, uniform `28px` Detail header actions, token and cost summaries (`detail.usage`), `Copy error` buttons on failure cards, key-pinned row clicks, and removal of idle status dots when no background work is actively running.

### Fixed
- **Atomic `plan_complete` task reopening**: Reopening a task from `plan_complete` now atomically reconciles file claims, wakes waiting sessions, and gates in-flight work.
- **Subagent artifact retention, trace ordering & non-reaping kill safety**: Preserved settled subagent artifacts for post-run inspection, stabilized chronological trace ordering, guarded process signaling against PID reuse (`waitid(..., WNOWAIT)` and locked `.settling` writes), and ensured pre-admission cancel markers fail closed off the UI thread.
- **Worldline IPC isolation & `SecretVault` redaction**: Enforced strict Worldline candidate isolation across `session_list_live`, `session_read`, `session_search`, and the Desktop inspector, and extended `SecretVault` redaction across `session_search`, subagent traces/results, background command logs, Verify reports, and inspector metadata.
- **Desktop & TUI inspector stability**: Eliminated idle/loading `WakeKey` spin, pinned Detail views by item key (`Ended / Closed` badge when a tab closes mid-inspection), sealed modal shortcuts while preserving `Cmd/Ctrl+C` copy and exact focus restoration, fixed TUI Detail cell scrolling and `PromptBashApproval` handoff, and prevented follow-tail mode from snapping manual scroll positions on unchanged refreshes.

## [v0.3.44] - 2026-12-29

### Added
- **Full Selt MCP bridge parity for external CLIs (26 tools + `initialize` instructions)**: Exposed `desktop` (macOS Computer Use), `schedule`, `verify`, `open`, and `attention` alongside Plan Board, file claims, peer messaging, `handoff`, and `preview` over `selt-agent --mcp-bridge`, and added canonical `initialize` instructions so Claude Code, Codex, and Muse Code discover Selt's coordination and automation workflows automatically without mutating disk configs.
- **Auto-synced Selt-managed skills (`selt-tools`, `selt-browser-use`, `selt-computer-use`)**: Selt automatically installs and refreshes three canonical skills into `~/.agents/skills/` on startup (and `~/.claude/skills/` when Claude Code is present or launched) covering multi-agent coordination, Web Preview (`preview`), and macOS Desktop Computer Use (`desktop`), while preserving user-edited files and refusing symlinks.
- **`selt tools` discovery CLI**: Added `selt tools [--json | --skill [name] | --install-skill]` for offline/local tool discovery, playbook inspection, and manual skill installation from any shell or CLI.

### Improved
- **Larger Plan Board budgets and multiline contract formatting**: Increased board note bodies (`16,000` chars), contract previews (`6,000` chars with preserved newlines and indentation instead of single-line collapsing), external CLI handoff briefings (`24 KiB`), `board_read` outputs (`48 KiB`), and task limits (`1,200` chars, `12` paths per task), and updated external CLI handoff footers to guide workers toward `board_read` and `plan_submit_review`.
- **Uninterrupted multi-round coordinator code reviews**: Submitting a Plan Board task for review (`plan_submit_review`) after real worker file edits now resets the reviewer's no-progress hop counter so pure coordinator/reviewer tabs are not blocked by loop guards across multi-round reviews.

### Fixed
- **Worldline isolation and untrusted UI framing for automation tools**: Enforced Worldline candidate and scope guards on MCP `preview` and `desktop` calls, added untrusted-data framing with bidi-character stripping and frame-breakout protection to both native Selt Agent and MCP `desktop` output, and ensured `selt-desktop-engine` shuts down cleanly when the MCP bridge exits.

## [v0.3.43] - 2026-12-28

### Added
- **Maximize buttons in Editor and Terminal headers**: Added matching `⤢` / `⤡` maximize toggle buttons to the Editor, Terminals (Shell), and Agents panel headers — expanding Editor or Terminals hides the Agents panel with per-project restore semantics identical to Web Preview, while maximizing Agents toggles terminal fullscreen.

### Fixed
- **Web Preview `SIGSEGV` crash on FedCM / Google One Tap pages**: Disabled Chromium's `FedCm` and `WebIdentityDigitalCredentials` features (plus Blink `FedCm`) in windowless CEF mode so sites triggering FedCM prompts no longer crash `IdentityDialogController` on a null native `Browser*` and instead fall back cleanly to standard OAuth sign-in flows.
- **Editor tab bar breathing room at default split widths**: Raised the compact action-bar breakpoint to `640px` and tightened header icon spacing so open editor tabs stay visible alongside the new maximize button on standard split screens.

## [v0.3.42] - 2026-12-28

### Improved
- **Desktop Computer Use Chrome accessibility & `batch` schema**: Enabled Chrome/Electron accessibility trees (`AXEnhancedUserInterface` / `AXManualAccessibility`) with prioritized `AXWebArea` traversal, added macOS Space-switch settle detection and natural click pacing, surfaced ScreenCaptureKit capture retries and explicit `screenshotError` feedback, and documented all `desktop` `batch` step fields in the tool schema.

### Fixed
- **Thread-exhaustion crash during heavy file activity**: Replaced per-event background thread spawning for Change Review, Explorer tree, Palette search, and Explorer content search with single named workers using latest-wins coalescing, preventing `pthread_create` `EAGAIN` crashes during rapid file-watcher or agent-edit bursts.
- **Contextual `Cmd+F` focus routing**: Pressing `Cmd+F` now synchronizes focus with the active pane (Editor, Shell, Preview, Review, Checks, Plan Board, Worldlines, Schedules, and Editor Diff) instead of stealing focus to the Agents panel when searching from the code editor or another right-hand pane.
- **Multi-display and macOS fullscreen coordinate drift**: Aligned Desktop Computer Use captures with ScreenCaptureKit `contentRect` and display `pointPixelScale` (disabling single-window shadow padding) and guarded clicks across all active displays so fullscreen Chrome and multi-monitor windows no longer suffer pillarboxed coordinate offsets.

## [v0.3.41] - 2026-12-27

### Added
- **Cloudflare Quick Tunnel (`Tunnel (HTTPS)`) for Remote Companion**: Access Selt Remote from anywhere over HTTPS without port forwarding or bundling extra binaries. Selt automatically reuses an installed `cloudflared` binary or offers a 1-click on-demand installer (SHA-256 verified) into Selt's app folder, keeps the local server bound strictly to `127.0.0.1`, pins `POST` `Origin` validation to the active tunnel origin, and sets `Secure` session cookies over HTTPS.
- **Scannable QR code in Settings → Remote**: Renders a native QR code alongside the active Tunnel or Tailscale URL for instant phone pairing.
- **Interactive mobile Companion dashboard**: Inspect live secret-redacted agent output, filter sessions by project, send prompts with draft preservation across live updates, interrupt running agents (`Stop`), and approve or deny pending subagent requests from your phone.

### Fixed
- **macOS Tailscale CLI detection**: Remote Companion's `Tailscale` bind mode now checks `/Applications/Tailscale.app/Contents/MacOS/Tailscale` and Homebrew paths instead of relying only on the minimal macOS GUI `PATH`.

## [v0.3.40] - 2026-12-27

### Improved
- **Unified two-section `Cmd+T` / `+` session chooser**: `Cmd+T` and the `+` tab buttons in both the Agents and Terminals panels now reuse the same `New Session` modal with separate `AGENTS` (`Agent (core)` plus installed external CLIs) and `TERMINALS` (default shell first, followed by other detected shells) sections ordered contextually for the active panel, seamless keyboard navigation across sections, instant section positioning on rapid reopen, and consistent `Cmd+T` toggle dismissal.

### Fixed
- **Bidirectional cross-launch focus handoff**: Launching a terminal from the Agents panel opens the Terminals pane and transfers keyboard focus directly to the new terminal, and launching an agent from the Terminals panel automatically reveals the Agents pane if it was hidden and transfers keyboard focus directly to the new agent.

## [v0.3.39] - 2026-12-27

### Improved
- **Universal macOS keyboard layout support**: Replaced hardcoded US ANSI letter and symbol keycodes in `selt-desktop-engine` with live Carbon `TISCopyCurrentKeyboardLayoutInputSource` + `UCKeyTranslate` resolution (skipping dead keys, falling back to the ASCII-capable layout for non-Latin/CJK shortcuts and to Unicode text for bare dead-key/IME/emoji characters) so chords like `Cmd++`, `Cmd+-`, `Cmd+Z`, and layout-specific symbols work across all languages and keyboard layouts.
- **Multilingual Apple Vision OCR**: Enabled automatic language detection across all supported Apple Vision languages on macOS 13+ (falling back to system preferred languages on earlier versions) instead of restricting OCR recognition to English and Spanish.

### Fixed
- **No duplicate Selt Dock icon**: Configured `selt-desktop-engine` with `NSApplicationActivationPolicyProhibited` on startup so macOS no longer spawns a second Selt icon in the Dock or `Cmd+Tab` while keeping unified `Selt.app` TCC permissions.
- **`@ocr` batch target resolution**: `desktop` `batch` steps now automatically load OCR nodes when resolving `@ocrN` / `ocr:` selectors returned by `snapshot`.

## [v0.3.38] - 2026-12-26

### Added
- **Full Meta Muse model family & reasoning telemetry**: Extended provider, context-window, and encrypted-reasoning support to the full `muse-*` family (including `muse-ember-1.1` and `muse-glimmer-30b`) and recorded `reasoningTokens` in agent turn traces.
- **Focused typing in Web Preview batches**: `preview` `batch` `type` steps now accept omitted `selector`/`intent` to type directly into the focused element (`document.activeElement`, including Shadow DOM) after shortcuts like `Cmd+K` or prior clicks.

### Improved
- **Desktop Computer Use window tracking & coordinate clarity**: `attach` now matches localized macOS apps via normalized `bundle_id` segments (e.g. `Calculator` → `Calculadora`, `TextEdit` → `Editor de Texto`) and activates off-screen windows; batches automatically rebind when the app opens a new document (`Cmd+N`) or replaces a closed dialog; screenshots always report `logicalWidth`, `logicalHeight`, and `coordinateSpace: "logical"`; and out-of-bounds Retina pixel clicks fail with clear logical-bounds guidance.
- **Web Preview diagnostics & schema**: `get(html|text)` now flags oversized responses with `truncated: true` and `totalBytes`, and the `preview` tool schema clarifies `batch` step fields and `snapshot(interactive=false)`.
- **Tighter agent scope guidance**: Refined `FROZEN_IDENTITY` to keep edits minimal, well-modularized, and faithful to the requested contract.

### Fixed
- **macOS AX tree & MenuGraph extraction**: Fixed Objective-C JSON boolean boxing (`@YES`/`@NO` instead of integer `0`/`1`) that prevented `scan_ax_nodes` and `menu_graph` from deserializing on macOS, restoring native Plane-0 menu commands and Plane-1 AX targeting, and surfaced AX JSON errors instead of silently returning empty nodes.
- **macOS stuck keyboard modifiers & `type` reliability**: Isolated synthetic `CGEvent` input onto a private event source with explicit `CGEventSetFlags` resets and `kCGEventFlagsChanged` press/release transitions so `Shift`/`Cmd` chords no longer stick across subsequent keystrokes; paced per-character Unicode typing with native Return/Tab handling; and applied implicit `Shift` to bare uppercase key presses (e.g. `D`) without affecting chords like `Cmd+C`.

## [v0.3.37] - 2026-12-26

### Added
- **Desktop Computer Use screenshots**: `screenshot` and `batch` now return real PNG images (with automatic downscaling up to 1568 px and `0600` temp-file cleanup).
- **Web Preview selector upgrades**: Added Playwright-style text selectors (`:has-text`, `:text-is`, `:text`, `text=`) with secret-value redaction, a `ref` alias for `selector` across all preview actions, and same-root `.localhost` subdomain origin support.
- **Latency & cost telemetry**: Agent traces now record per-turn (`durationMs`, `modelDurationMs`) and per-tool (`durationMs`) latency; `opencode-go` resolves model rates cleanly with primary precedence; and `RateCatalog` caches to disk (`rate-catalog-v1.json`) so delegated subagents and `-p` runs report accurate costs immediately.
- **Code tool ergonomics**: Added single-level `{a,b}` brace globs in `grep`, `glob`, and `symbols`; optional `timeout_ms` on `bash`; and operation aliases, multi-update merging, and unified-diff line disambiguation in `patch`.
- **Public Changelog & Release Notes**: Added a curated `CHANGELOG.md` powering both GitHub Release notes and the new website changelog page.

### Improved
- **Narrated-intent recovery**: Broadened automatic recovery when an agent describes its next tool action instead of calling it (English and Spanish) while filtering out false positives.

### Fixed
- **Compaction stability**: Prevented turn-by-turn `summarize` loops and protected recently read files during `prune`.
- **Multi-session coordination**: Scoped the coordinator hop guard per target, defaulted `status` Plan Board notes to non-broadcast, isolated broadcasts by handoff family, coalesced repeated inbox topics, and clarified settled subagent errors with `spawn_subagent(resume=...)` guidance.
- **Subagent outbox isolation**: Scoped subagent outbox progress to owned runs and cleared stale terminal event artifacts.

## [v0.3.36] - 2026-12-26

### Added
- **Per-file line ranges in `read_files`**: Batch file reads now accept individual line ranges per path and include line numbers in output.

### Improved
- **Faster agent turns**: Raised `grep` per-file match caps, bounded open-ended `read_files` slices, and tuned native tool ergonomics to cut wasted search and subagent turns.
- **Subagent & compaction hardening**: Strengthened subagent lifecycle handling, settle telemetry, compaction stability, and inline edit/session bash guards.

### Fixed
- **macOS Desktop Computer Use**: Hardened window attach, focus management, key dispatch, OCR capture, and diagnostics.
- **External CLI coordination**: Fixed coordination edge cases between `selt-agent` and external CLIs.

## [v0.3.35] - 2026-12-25

### Added
- **Native macOS Desktop Computer Use**: Added the out-of-process `selt-desktop-engine` sidecar for native macOS UI inspection, actions, and clipboard paste support.
- **Shared `selt-computer` core**: Introduced `TileDiff`, causal settle detection, semantic intent targeting, foveated vision, `UiMemory` self-healing, and reactive batching shared across browser and desktop engines.
- **Web Computer Use batching**: Added multi-step preview batching, adaptive settle, semantic DOM deltas, and cache-safe image pruning.

### Improved
- **Browser automation performance**: Precompiled V8 DOM helpers, added interactive-only probes, net-diff foveation, zero-idle batch chaining, lazy delta refs, and leaner wire envelopes.

## [v0.3.34] - 2026-12-25

### Fixed
- **External CLI activity lifecycle**: Fixed working, attention, and idle state tracking across Muse Code, Claude Code, Codex, Grok, and Antigravity (`agy`) so external sessions no longer get stuck showing as working.

## [v0.3.33] - 2026-12-24

### Added
- **1:1 external CLI parity**: Brought Muse Code, Claude Code, Codex, Grok, and `agy` to full parity with `selt-agent` across the Plan Board, file claims, handoffs, multi-CLI task dispatch, bidirectional mid-turn/Stop/idle-PTY messaging, `PostToolUse` path extraction, and `sessions_read`.
- **External file access**: Allowed opening and inspecting non-sensitive files outside the active project across the UI and primary agent tools.

### Fixed
- **Muse & Codex hooks**: Injected Selt MCP and hook environment configuration for Muse Code and fixed Codex `SessionStart` output handling.

## [v0.3.32] - 2026-12-24

### Added
- **External CLI preview & context**: Automatically injected Selt CLI context on `SessionStart` across supported external CLIs and allowed external preview origins without blocking non-localhost URLs.

### Improved
- **Website & User Guide**: Switched the landing page to the canonical Selt Dark palette and refreshed the User Guide to match current features.

## [v0.3.31] - 2026-12-23

### Improved
- **Harness tool performance**: Optimized all core agent tools with shared caches and hardened edge cases across file search and editing.
- **Landing page redesign**: Rebuilt the Selt website with an interactive workspace preview, Worldlines lab, and site command palette (`⌘K`).

## [v0.3.30] - 2026-12-23

### Added
- **Accelerated code tools**: Added trigram-indexed search, SIMD prefiltering, workspace symbol lookup (`symbols`), and atomic multi-file `patch`.

## [v0.3.29] - 2026-12-23

### Added
- **Interactive editor minimap**: Added a syntax-highlighted minimap to the native GPU code editor.

## [v0.3.28] - 2026-12-23

### Fixed
- **CLI handoff & argument safety**: Added `handoff` dispatch to the CLI and MCP bridge, and prevented unknown CLI flags from accidentally spawning the desktop GUI.

## [v0.3.27] - 2026-12-23

### Added
- **More model providers**: Added Mistral AI (OIDC and API key) and Alibaba Coding Plan login support.
- **Session CLI & MCP tools**: Added `selt sessions read` and `selt sessions search` to both the CLI and MCP bridge.
- **Richer `grep` options**: Added `paths`, multi-glob filtering, `case_insensitive`, `files_only`, and context lines.

### Improved
- **Subagent delegation**: Enabled read-only subagents in `/plan` mode and improved proactive delegation for parallel work.

### Fixed
- **CLI PATH installer**: Canonicalized the source binary path to prevent self-referential `selt` symlinks.

## [v0.3.26] - 2026-12-22

### Added
- **Web Preview for external CLIs**: Exposed Web Preview controls to external CLIs via both the MCP bridge and the `selt` CLI.

### Improved
- **Parallel search & agent speed**: Parallelized `grep`, `glob`, and content search with SIMD prefiltering, and accelerated `bash`, parallel file reads, SSE prefetch, and background execution.

### Fixed
- **Subagent cancellation**: Scoped cancel markers and stale rejections by `created_at`.
