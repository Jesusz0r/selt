# Selt User Guide

> **Status:** current product reference. Advisory. This guide describes
> the product. It does not govern implementation or CI.

Selt is mission control for your coding agent: watch every edit live,
verify in one click, fork any moment, and merge only the winner — your Git
repo stays untouched.

The left side runs Selt's in-house coding agent (or an external agent CLI) in
a native GPU terminal. The right side switches between a native GPU code
editor, an isolated Chromium Web Preview, a standalone shell, Change Review,
Checks, Plan Board, Worldlines, and Scheduled Tasks.

Everything runs locally. The terminal stays the source of truth: Selt
records byte-exact source states in an app-owned snapshot store and never
writes your Git repository.

```
┌───────┬──────────┬─────────────────────────┬──────────────────────────┬───┐
│ rail  │ explorer │ agent TUI (native PTY)  │ GPU editor / preview /   │ r │
│       │          │                         │ review / board / checks  │ a │
│       │          ├─────────────────────────┤                          │ i │
│       │          │ timeline strip          │                          │ l │
├───────┴──────────┴─────────────────────────┴──────────────────────────┴───┤
│ status bar · folder · Verify · usage · updates · activity                 │
└───────────────────────────────────────────────────────────────────────────┘
```

---

## Contents

1. [Getting started](#1-getting-started)
2. [The layout](#2-the-layout)
3. [Working with the agent](#3-working-with-the-agent)
4. [Watching work live](#4-watching-work-live)
5. [Change Review](#5-change-review)
6. [Verify & Iterate](#6-verify--iterate)
7. [Session Timeline](#7-session-timeline)
8. [Plan Board and Dispatch](#8-plan-board-and-dispatch)
9. [Worldlines: fork, compare, promote](#9-worldlines-fork-compare-promote)
10. [Explorer, editor, and Mine marks](#10-explorer-editor-and-mine-marks)
11. [Settings](#11-settings)
12. [The `selt` CLI](#12-the-selt-cli)
13. [Keyboard shortcuts](#13-keyboard-shortcuts)
14. [Privacy and safety model](#14-privacy-and-safety-model)
15. [Troubleshooting](#15-troubleshooting)

---

## 1. Getting started

### Install

Download the signed `.dmg` (macOS Apple Silicon) or `.tar.gz` (Linux x64)
from the [releases page](https://github.com/Jesusz0r/selt/releases). Everything
is 100% native Rust: the GPU desktop app, the Rust snapshot core, the in-house
agent, and the isolated Chromium preview engine — no Electron or Node runtime
to install.

Packaged builds check GitHub Releases automatically on startup and every 6
hours, download updates in the background with SHA-256 (and macOS code-signing)
verification, and show a **`↻ Update v…`** pill in the status bar when ready
to swap and restart. You can also check manually via **Selt → Check for
Updates…** or download releases directly from
[GitHub Releases](https://github.com/Jesusz0r/selt/releases).

### First launch

A fresh install starts empty:

1. Click **`+ New project`** (or press `Cmd/Ctrl+O`) and pick a project folder.
   You can also use the standalone **General** (`No folder`) workspace to run
   agents or shells without opening a repository.
2. In the terminal, run `/login` to configure your model provider.
3. Run `/models` to pick the default model.

The empty editor tells you about `/login` and `/models` when the agent has
no provider configured yet.

Opening a folder adds it to the project rail and starts one agent terminal in
it. Your open projects restore on the next launch — including each terminal's
plan board and last verify verdict. Dispatched worker assignments never
survive a restart; their tasks return to pending.

### Project rail

The persistent left rail lists the standalone **General** (`No folder`)
workspace above your open **Workspaces**, each with its own explorer, editor,
terminals, timeline, and worldlines. Switching projects never interrupts a
running agent. Reopening an existing folder reactivates it instead of creating
a duplicate. Folder paths distinguish projects with the same name.

Each project shows separate counts for recorded working agents and unresolved
attention items. These counts come from current work facts, not unseen
notifications; an idle agent is not proof of completion. A failure or outdated
check still counts after inspection. If facts cannot be loaded, the counts say
**unknown** rather than implying there is no work or attention.

Use `Tab` to reach a project button, `↑`/`↓` or `Home`/`End` to browse, and
`Enter` or `Space` to activate (or `Ctrl+1` … `Ctrl+9` to jump directly). The
rail always opens that project's real workspace. When a live agent has a
recorded pending permission, project entry focuses the one waiting longest;
otherwise it returns to the last-used terminal that is still available, or
another available terminal if that session closed. Explicitly selecting a
terminal always opens that exact terminal. Background notifications never
change your project, terminal, or keyboard focus. If no terminal is available,
the workspace offers agent and shell creation; selecting the project does not
create a session.

Drag vertically or use `Alt+↑`/`↓` to reorder projects. Blocking or failing
runs play a sound alert when unfocused (configurable per event under
**Settings → Agent & Alerts → Sound Alerts**; by default **Blocked / Approval**
plays `Ping`, **Run failed** plays `Basso`, and **Turn finished** is `Off`)
and raise a stacked toast at the bottom-right with a jump action and a **Copy**
button.

---

## 2. The layout

| Area | What lives there |
|---|---|
| Top bar | Explorer toggle (`◧`), active project and Git branch pill, central **Omnibar** (`Cmd/Ctrl+K`), and the **Attention** pill and popover |
| Project rail | Standalone **General** (`No folder`) workspace, open **Workspaces** with `working` and `attention` counts, and **`+ New project`** |
| Files explorer | Collapsible file tree (`Cmd/Ctrl+B`) with filter box, inline create/rename/delete, and pinned content-search results |
| Terminal pane | Agent terminal tabs, urgent subagent approval banner (when pending), and the compact **Session Timeline** strip (`‹` `▶` `›`, turn-grouped dots, and `Review N ↗`) |
| Right pane | Mutually exclusive workspace surface: **Editor** (native GPU code editor, diff, image/PDF preview), **Browser** (Web Preview), **Terminal** (standalone shell), **Plan Board**, **Review**, **Checks**, **Worldlines**, or **Schedules** |
| Right rail | Vertical icon rail on the far right edge to switch or collapse the right pane, with status dots and a modified-file count badge on **Review** |
| Status bar | Restore pill (when terminal is hidden or fullscreen), current folder path, **Verify** status button, Web Preview viewport/zoom indicator, agent token/cost usage, update pill (when an update is downloading or ready), and clickable activity/attention status |

Drag the dividers to resize the explorer (160–480 px) or split panes (20%–80%);
double-click a divider to reset it. You can also place the terminal on the
**Left**, **Right**, **Top**, or **Bottom** via **View → Terminal Layout**,
**Settings → General**, or the Command Palette.

Pane toggles:

- `Cmd/Ctrl+B` toggles the Files explorer.
- `Cmd/Ctrl+Shift+E` toggles the terminal pane.
- `Cmd/Ctrl+E` toggles the Editor pane.
- `Cmd/Ctrl+Shift+F` toggles terminal fullscreen (hides the rails, explorer,
  right pane, and timeline strip; click **Exit Fullscreen** in the status bar
  or press the shortcut again to restore).

Clicking the active icon on the right rail collapses the right pane and returns
focus to the terminal. Pressing `Escape` outside the terminal closes active
modals, popovers, or right-side tool panels (**Checks**, **Review**, **Plan
Board**, **Worldlines**, **Schedules**). `Escape` inside the terminal remains
terminal input.

---

## 3. Working with the agent

### Terminals

Click `＋` (**New terminal**) next to the terminal tabs, or press
`Cmd/Ctrl+T`, to choose an agent to open: **Agent (core)** (Selt's in-house
agent) or an installed external agent CLI detected on `PATH` (**Codex**,
**Claude**, **Grok**, **Gemini** via `agy`, or **Muse**). Press
`Cmd/Ctrl+Shift+T` to open a new **Agent (core)** tab directly. For a
standalone interactive shell (`zsh`, `bash`, …), click the **Terminal** icon
on the right rail.

Nothing starts until you pick a row. A new core agent reuses the active
agent's model when available; isolated sessions also inherit its effort. Main
retains the existing admission policy: when a live terminal overlaps the
project source, another agent opens in a separate sandboxed work area. Creation
does not submit a prompt or apply changes.

Each external CLI keeps its own login and conversation. Selt does not fork
or promote that session. External CLI tabs reopen with your project on the next
launch; Claude, Codex, Grok, and Gemini resume the conversation their own hooks
reported, and Muse starts a new one. Activity (working, waiting for permission,
or an unconfirmed stop) comes from observational hooks Selt installs alongside
any hooks you already have (requires `node` on `PATH`). A prompt alone does
not count as started work, and a stop event does not mean the task succeeded.
Grok has no documented permission hook, so a Grok approval may not show as
waiting. File changes still come from the project watcher.

**Claude** and **Codex** tabs automatically connect to Selt's stdio MCP bridge
per launch (without modifying their global MCP config), exposing 9 tools:
`board_read`, `board_post`, `sessions_list`, `sessions_read`,
`sessions_search`, `sessions_send`, `sessions_close`, `handoff`, and `preview`
(with multimodal screenshots). All external CLI tabs — including **Grok**,
**Gemini** (`agy`), and **Muse** — can also run `selt preview`, `selt board`,
`selt sessions`, and `selt handoff` from the terminal (see
[The `selt` CLI](#12-the-selt-cli)). External CLI preview access allows
`localhost` automatically and checks non-localhost origins against the
project's **Settings → Agent & Alerts → Saved Project Allow Rules** (**Preview
origin** rules); vaulted `{{secret:...}}` handles are blocked for external
CLIs.

Only **Claude** tabs with hooks installed receive live peer messages
(`sessions_send` and Plan Board broadcasts) directly into their terminal: Selt
waits until the tab has been idle with no unsent typing, pastes the queued
messages with bracketed paste, and submits them 100 ms later (cancelling
submission if you start typing). Codex, Grok, Gemini, and Muse are board-only
for incoming messages — coordinate with them via Plan Board notes or
`selt handoff` (which includes current Plan Board context in the initial
prompt).

The chooser supports arrow keys, `Home`/`End`, and `Enter`; `Escape` cancels
and returns focus to `＋`. A refused creation shows the actual error and
permits an explicit retry; it never falls back to a shell or shared-source
agent.

Opening a folder starts one **Agent (core)** tab. Agent terminal tabs carry
idle / working / blocked status dots. Cycle without the mouse: `Ctrl+Tab` /
`Ctrl+Shift+Tab` move between terminal tabs, `Cmd/Ctrl+Shift+[` / `]` or
`Ctrl+1` … `Ctrl+9` move between projects, and scrolling over a terminal tab
strip cycles its tabs.

### Talking to the agent

A core tab is a full-screen TUI with slash commands and direct shell execution
(`!<cmd>` runs a command from the composer and records its output in the
session). Every turn starts with a bounded project snapshot (top of the tree
first), so the agent is oriented without spending tool calls on discovery —
file tools always see live state.

| Command | What it does |
|---|---|
| `/login [provider] [key\|oauth\|device]` | Sign in to a model provider (interactive picker if no args) |
| `/logout [provider]` | Remove stored credentials for a provider |
| `/models [refresh] [query]` | List and filter live models (`Ctrl+L` opens picker; `Ctrl+P` cycles) |
| `/model [<provider>/<id>]` | Show or switch the active model |
| `/effort [off\|minimal\|low\|medium\|high\|xhigh\|max]` | Show or set reasoning effort (clamped per model) |
| `/permissions [ask\|dangerous\|always\|reset]` | Set the approval policy or clear saved project allow rules |
| `/skills [<name> [request]]` | List or run a discovered skill (or type `/<skill-name>`) |
| `/memory [list\|show\|delete\|clear]` | Inspect or manage persistent `user` and `project` memories |
| `/plan [<request>\|off]` | Start read-only planning for the Plan Board, or exit `/plan` mode |
| `/schedule [...]` | Create or manage persistent scheduled tasks |
| `/rename [<name>]` | Show or set a custom session title (custom titles survive `/clear`) |
| `/copy [last\|all]` | Copy selection, last reply, or full transcript (up to 4 MiB) |
| `/compact` | Compact conversation context |
| `/clear` / `/new` | Archive the current session and start fresh |
| `/resume` | Replay stored session messages into an idle conversation |
| `/mcp [...]` | List, add, authenticate, enable/disable, or reconnect MCP servers |
| `/doctor` | Show skill/instruction truncation and MCP connection diagnostics |
| `/help` / `/quit` (`/exit`) | Show commands and shortcuts / exit the TUI |

Type `@` to pick a project file; keep typing to filter. `Tab` completes,
`Enter` inserts the path, `Enter` again submits. `Esc` closes the picker and
keeps what you typed. `Ctrl+R` searches prompt history. Drag to select
transcript text; `Cmd/Ctrl+C` copies. Reasoning starts at medium; `/effort`
shows the levels available for the current model, and your last choice sticks
across new tabs (clamped to what each model supports).

Type `/skills` (or `/<skill-name>`) to run a discovered skill
(`~/.agents/skills`, then `.agents/skills` in the project). A skill with a
`paths` field in its front matter is a path-scoped rule: its body is attached
to the agent's file reads and edits of matching project files. The optional
[notes skill](../examples/skills/notes/SKILL.md) saves working notes under
`.selt-notes/` and reads them back only when asked; notes are not verified
work.

`/doctor` reports how many skills were omitted from the frozen index, whether
the skill scan was capped, whether user/project `AGENTS.md` was truncated, and
the latest MCP connection failures by server name and error code. It reads the
existing loader results without reconnecting or starting a model turn, and
never prints instruction bodies, credentials, MCP environment values, or raw
errors.

Paste a screenshot (`Cmd/Ctrl+V`) to attach it to the next prompt — up to four
images, about 4 MB each. The composer keeps that count above whatever you have
already typed, and the status line shows it too. Drop files anywhere on the
terminal: onto a tab for that terminal, anywhere else for the active one.
Dropped images attach like pasted screenshots, and a non-image project file
inserts `@path` in the composer. Files outside the project, or names the
composer cannot tag (spaces, `@`), paste as a quoted path. Extra images past
that cap paste as paths too.

Multi-line input and TUI keys:

- `Shift+Enter`, `Ctrl+Enter`, `Ctrl+J`, or `Cmd+Enter` (macOS) inserts a newline.
- `Option+Enter` (macOS) queues a follow-up message while the agent runs.
- `Ctrl+Shift+H` toggles thinking blocks; `Ctrl+L` opens the model picker;
  `Ctrl+P` cycles models; `PgUp`/`PgDn` scroll the transcript.

`Cmd/Ctrl+.` sends Ctrl+C to the selected terminal. `Cmd/Ctrl+Shift+W` closes
that terminal. When work may be affected, these commands ask for confirmation
naming the terminal, project, and current task. Shell command activity is not
inferred from output: closing or natively interrupting a live shell always
asks. Direct Ctrl+C in the terminal and the emergency-stop chord remain
immediate.

**Interrupt is not close.** Ctrl+C targets the selected terminal's foreground
work. It does not directly stop background child runs, separate dispatch
workers, or a separate verification command. If the owner exits, its background
child runs are terminated.

**Close is not detach.** Closing ends that terminal session, stops its
background child runs, cancels its verification command, and removes its
terminal-local Change Review state. Other terminal tabs, including separate
dispatch workers, remain open. Running commands are interrupted or terminated;
separately detached processes are not guaranteed to stop. Files already written
are not reverted. Cancel leaves the terminal pane and work intact. If the
target or affected work changes during confirmation, the close is rejected;
review it and close again.

Closing a project applies this warning to that project's terminals and
candidate work, while other projects keep running. Quitting or restarting for
an update applies it to all projects. Unsaved editor buffers have their
separate Save / Discard / Cancel gate; a later cancellation does not delete
their recovery copies.

Closing the window keeps the app and its terminal sessions alive on every
platform. Open Selt again to reconnect to the same sessions. Model responses
and reads can continue with the window closed. A new core-agent action that
could write waits for you to reconnect and choose **Approve once** in its
terminal, even if that terminal uses automatic approval. Quitting the app stops
the agents.

### Providers and permissions

**Providers (`/login`).** Selt supports 11 providers: **Anthropic** (API key),
**OpenAI** (ChatGPT Plus/Pro OAuth via Codex, or API key), **GitHub Copilot**
(device-code OAuth or GitHub token), **xAI** (device-code OAuth or API key),
**OpenRouter** (browser OAuth or API key), **Google Gemini** (API key),
**Mistral AI** (browser OIDC or device-code OAuth for Pro/Team, or API key),
**Alibaba Coding Plan** (Coding Plan API key), **OpenCode Go** (API key), and
**OpenCode Zen** (API key). Run `/login` for the interactive picker or
`/login <provider> [key|oauth|device|browser]`; entered API keys are masked.

**Permissions (`/permissions`).** Bash approval defaults to **Ask** (`ask`),
prompting before every command unless matched by a saved rule. Switch to
**Dangerous** (`dangerous`) to allow safe checks automatically while prompting
on destructive/privileged commands, redirections, or subshells, or **Always**
(`always`) to approve bash commands without prompting. Approval prompts can
save per-project allow rules (up to 100 each for bash prefixes, MCP
`server/tool` pairs, and preview origins); run `/permissions reset` or manage
them in **Settings → Agent & Alerts**.

### Persistent memory (`/memory`)

Selt stores durable memories as human-editable Markdown files outside your Git
tree under `~/.selt/app/memories/` in two scopes: `user` (cross-project
preferences) and `project` (repo-specific decisions and gotchas; unavailable in
the General workspace). Each scope holds up to 50 memories (8 KiB max per
entry), and a compact index (up to 4 KiB) loads into new sessions.

The agent can read, search, save, and delete memories (`read`/`list`/`search`
work in `/plan` and read-only subagents; `save`/`delete` only in primary
interactive sessions). A built-in secret guard blocks saving private keys,
`{{secret:...}}` handles, JWTs, Bearer tokens, and common API keys. Manage
memories via `/memory`, `/memory show <user|project> <slug>`,
`/memory delete <user|project> <slug>`, `/memory clear <user|project>`, or
**Settings → Agent & Alerts → Saved Memories**.

### Subagents and sub-sessions

For parallel workstreams, the core agent can spawn silent background subagents
(no hardcoded concurrency cap; up to one nesting level deep; disabled in
Worldline candidates) with optional read-only mode, exclusive write-path
claims, and model/effort overrides. Active subagents appear in the terminal
status line as `<N> sub`, and delegated runs appear beside session cost as
`(+<N>)`. Default subagent model and effort can be configured in **Settings →
Agent & Alerts → Agent Models**.

For interactive or long-running parallel work, the agent can also open visible
terminal tabs (native Selt agent or installed external CLIs) via `handoff` and
coordinate across tabs using session messaging, file claims, and Plan Board
notes.

### Secret vault (`{{secret:...}}`)

Selt maintains a RAM-only secret vault inside the desktop app (up to 64
secrets, 16 KiB each, zeroed on exit). The core agent can capture sensitive
values from Web Preview DOM elements, the OS clipboard (auto-cleared
afterward), or `.env` files and receives only opaque handles (`sec_<8hex>` /
`{{secret:sec_<8hex>}}`) plus safe metadata — raw values never enter model
context, session logs, or command output.

The agent can inject handles into Web Preview inputs, `0600` secret files or
`.env` entries, provider API keys, temporary clipboard copies (auto-cleared
after 30 seconds), or shell commands whose output is automatically redacted.
Vaulted handles are disabled in Worldline candidates and external CLIs.

### Rich terminal rendering and browser control

Assistant replies render GitHub-Flavored Markdown pipe tables as aligned
Unicode boxes, syntax-highlight fenced code blocks (Rust, TypeScript/JavaScript,
Python, Shell, Go, SQL, JSON, YAML/TOML, diff/patch, and generic code), render
`mermaid` (`flowchart`/`graph`) and `flowchart` blocks as inline Unicode
diagrams (up to 32 nodes / 64 edges, falling back to vertical layout on narrow
terminals), and convert LaTeX math to readable Unicode.

Inside Selt desktop, the core agent has a built-in `preview` tool connected to
the Web Preview pane (navigation, DOM snapshots, screenshots, clicks, form
filling, viewports, console/network logs, and human handoffs). Outside Selt
desktop, if `agent-browser` is installed on `PATH`, the agent falls back to an
isolated headless browser tool.

### MCP servers (core)

A core tab reads MCP servers from `~/.selt/agent/mcp.json` and, if present, the
project's `.mcp.json` (user-level entries take precedence on name collisions).
Both local `stdio` servers (`command`, `args`, `env`) and remote Streamable
HTTP / SSE servers (`url`, HTTPS only) are supported (up to 8 active servers in
Settings).

Use `/mcp` to inspect servers, `/mcp presets` to browse built-in presets,
`/mcp add <preset> [--token <tok>]` (or `/mcp add http ...` /
`/mcp add stdio ...`) to install one, `/mcp auth <name>` and
`/mcp logout <name>` for browser OAuth 2.1, `/mcp enable|disable|remove <name>`
to manage entries, and `/mcp reconnect` to reconnect live without restarting
the tab. Naming a configured server in a prompt also connects it on demand. You
can manage the same configuration visually under **Settings → MCP Servers**.
MCP servers run as external programs or endpoints you configured and are not
restricted to the project folder.

---

## 4. Watching work live

While the agent works:

- The file watcher pushes every disk change into open editor buffers. You see
  edits land as the agent writes them.
- Files the agent touches auto-open in a replaceable preview tab mid-run, so
  you can follow along without hunting for paths — a long run never pins a
  tab per file. Edit or double-click the tab to pin it. Turn this off in
  **Settings → Agent & Alerts → Agent Behavior → Auto-open agent edited files**.
- The **Review** pane on the right (opened from the right rail, the timeline
  strip's `Review N ↗` pill, or `Cmd/Ctrl+Shift+R`) lists every file the
  current run changed with an `A` (created), `M` (modified), or `D` (deleted)
  badge.

### Web Preview and Visual Inspector

Press `Cmd/Ctrl+Shift+L` or click **Browser** on the right rail to open an
isolated Chromium Web Preview beside your agent. Use the quick buttons for
`localhost:3000` / `localhost:5173` or enter any `http://localhost` or
`https://` URL.

- **Inspect & send to terminal:** Click **Inspect** and click any element (or
  drag a rectangle over a region) on the page. Add an optional note, toggle
  **`+ Errors`** to include recent console/page errors, and click **Send to
  terminal** to attach a cropped PNG screenshot and element details directly to
  the active agent.
- **Viewports & zoom:** Cycle **Desktop** (`1280×800`), **Tablet**
  (`768×1024`), and **Mobile** (`390×844`) from the toolbar. Use `Cmd/Ctrl+=`,
  `Cmd/Ctrl+-`, and `Cmd/Ctrl+0` to zoom while the preview is focused, and
  click `⤢` / `⤡` to expand or collapse the preview. Middle-click closes a
  preview tab.
- **DevTools drawer:** Click **DevTools** to inspect **Errors**, **Console**,
  and **Network** logs with live filtering, line copy, and **Send to terminal**
  for errors.
- **Private tabs & site data:** Open **`•••`** to toggle **Private** mode
  (isolated cookies and storage) or clear site data.
- **Manual handoff:** When an agent pauses for manual action (such as sign-in
  or a CAPTCHA), a yellow banner displays the reason with **Continue** and
  **Cancel** buttons and raises an **Attention** item.

### GitHub Issue / PR Intake

Open **View → Import from GitHub Issue / PR…**, run `Import from GitHub Issue /
PR…` in the Command Palette, or paste a GitHub URL or `owner/repo#123` (or
`#123` inside a GitHub repo) directly into the Omnibar (`Cmd/Ctrl+K`). Selt
fetches the issue or pull request title, body preview, and Markdown checklist
items so you can toggle tasks, add an optional instruction, and either **Import
to Plan Board** or **Send to Terminal**.

---

## 5. Change Review

Every run gets a **baseline**: the content of each file at the moment the run
started. Change Review compares against that baseline, not against Git.

Open **Review** from the right rail, the timeline strip's `Review N ↗` button,
or `Cmd/Ctrl+Shift+R`:

1. Switch between modified files using the file tabs (`A`, `M`, `D` badges).
2. Review diffs in **Unified** per-hunk card mode (default) or toggle **Split**
   for side-by-side diffs. Step between hunks with `↑` / `↓` in the bar or
   `Alt+↑` / `Alt+↓`.
3. Act per hunk or per file:
   - **Accept hunk** / **Revert hunk** — accept or restore a single diff hunk.
   - **Accept** / **Revert** — accept or restore the entire file. Reverting a
     file shows a one-click **Undo** banner.
   - **Open** — leave Review and open the file in the editor.
4. Use **Accept all** or two-step **Revert all** (`Confirm Revert all`) in the
   header. Click `×` or press `Esc` (outside the terminal) to close Review and
   return focus to the terminal.

### Handing off to Git

Selt never writes your Git repository — no staging, no commits, no refs. Click
**Commit** in the Review header (or **Draft Commit Message** once all changes
are reviewed) to open the **Commit Message** modal with an editable subject
(with `72`-character counter) and body. Choose **Copy message** to copy it to
your clipboard, or **Paste git commit** to paste a `git commit` command into
your terminal. You can also open a standalone shell anytime from the
**Terminal** icon on the right rail.

---

## 6. Verify & Iterate

The **Verify** button in the status bar (or the **Checks** pane on the right
rail, `Cmd/Ctrl+Shift+V`) runs your tests in a background process and feeds the
result back to the agent on its next turn. The agent sees the failure output
and can fix it without you relaying anything.

Selt detects the test command automatically from `package.json` scripts,
pytest, cargo, or go. Inside the **Checks** pane you can click **`Edit ▾`** to
enter a custom command, toggle **`Sandbox` / `Sandbox Off`** (offline sandbox
is on by default), filter output between **`All`** and **`Errors`**, and click
**`Send to Terminal`** to paste the check report into the active terminal.

States you will see:

| Badge | Meaning |
|---|---|
| `Verify` | Not tested yet |
| `⟳ Verify` | Running. Click to cancel. |
| `✓ Verify` | Passed. |
| `✗ Verify` | Failed. Open **Checks** for the summary and output. |
| `! Verify` | Timed out or cancelled. |

A failure on a background terminal tab dots that tab red (amber for timeout)
until you look at it, so an idle terminal's verdict never sits unseen. The
project rail and **Attention** popover also show the recorded issue, including
for background projects. Opening a terminal clears only its unseen
notification; it does not clear the failure or its factual attention count.

### Attention across all projects

Click the **Attention** pill in the top bar, click the activity pill in the
status bar, or press `Cmd/Ctrl+Alt+A` to toggle the **Attention** popover. It
aggregates live issues across all open projects (including **General**):
blocked agents, failed runs, pending subagent approvals, pending Web Preview
handoffs, failed or timed-out Verify runs, blocked/failing Plan Board tasks,
and missed scheduled tasks.

Each row identifies its project, work area, and reason, includes a **Copy**
button, and jumps directly to the owning terminal, preview, or schedule when
clicked. Inspection never runs or cancels checks, retries a task, accepts
changes, or resolves the item. Historical passing output remains **Outdated**
when it no longer applies to current files.

### Omnibar & Jump to work

Open the **Omnibar** with `Cmd/Ctrl+K` (or click the center bar in the top
bar). Five mode tabs let you filter across **All**, **Files**, **Commands**,
**Contents**, and **Sessions**. You can also paste a GitHub Issue/PR URL or
`owner/repo#123` directly into the Omnibar to launch GitHub Intake.

Use `↑` / `↓`, `Home` / `End`, and `Enter`, or click a result. `Escape` cancels
and restores focus to the opener. Selecting a project activates its existing
workspace without creating tasks or terminals.

### Factual work context

Use the project rail and terminal tabs to select the real workspace, then open
**Plan Board**, **Checks**, **Worldlines**, **Review**, or **Schedules** on the
right rail as needed. Shared project files and a separate candidate tree are
labelled differently; a separate tree alone is not a claim of filesystem
sandboxing.

An idle terminal is not proof of task completion. An incomplete, failed, or
interrupted dispatch remains visible on its owner's Plan Board after its worker
closes. Inspection and navigation never retry work automatically; retry remains
an explicit Plan Board action.

TypeScript projects get background typechecks: after your run settles,
`tsc --noEmit` refreshes silently into the agent's next-turn context when the
tree moved since the last clean run, at most once a minute per workspace.
Other stacks stay manual for now.

Candidate terminals (see Worldlines) detect their own test command from their
own copy of the project.

---

## 7. Session Timeline

Below the terminal sits the compact **Session Timeline** strip: turn-grouped
dots recording every stable action the agent (or its delegated subagents and
sub-sessions) took, with a running count and a `Review N ↗` pill when files are
modified.

- **Hover a dot** for the time, the tool, the file, and an on-demand diff of
  what changed at that point.
- **▶ Replay** walks through the run's snapshots step by step (`‹` / `›` step
  manually).
- **Restore captured file** in a dot's right-click menu restores only that
  file from its retained source capture in the primary project. `Shift+F10`
  opens the same menu from a focused dot. A preview without a retained capture
  cannot restore a file. Open unsaved edits to that file go through the usual
  Save / Discard / Cancel check; unrelated editor buffers stay open. Restore
  requires active writes to finish and keeps the terminal conversation intact.
- **Cmd/Ctrl+Click a forkable dot** to fork a candidate from that exact source
  state — any moment of any run becomes a branch point. See
  [Fork Any Moment](#fork-any-moment).
- **Keyboard**: `Tab` enters the strip once (not once per dot), `←`/`→` move
  the selection a moment at a time, `Home`/`End` go to the oldest and newest
  moment, `Enter` opens the selected moment, and `Cmd/Ctrl+Enter` forks a
  candidate from it. `Esc` stops a running replay.

The recorder label next to the count tells you the recording health:

- *(empty)* — recording normally.
- **indexing** — Selt is indexing the source before moments can fork.
- **paused** — moment forking is paused; no Git recording is happening.
- **degraded** — some moments could not be captured.
- **budget** — the retained-blob budget is full, so old unpinned moments are
  being evicted to make room.

Only dots with a retained source capture can fork or restore. A dot whose
capture was evicted may still have a read-only file preview.

---

## 8. Plan Board and Dispatch

When the agent plans multi-step work — type **`/plan`** or **`/plan <request>`**
in the terminal — the **Plan Board** (right rail or `Cmd/Ctrl+Shift+M`) shows
the task list with live progress: `○` pending, `◐` active, `✓` done. Ordinary
replies do not fill the board. A `/plan` turn publishes its reply; if that
reply only asks what to plan, later replies keep publishing until one contains
the list. The list stays until the next `/plan` or `/clear`.

An agent's checked box or claim that tests passed does not complete a task.
Tasks become done after a current, passing Verify and successful file-tool
outcomes for every declared task path. A passing check does not complete
unrelated or pathless tasks. Failed, cancelled, timed-out, and outdated checks
leave unfinished tasks open. Existing completed marks survive repeated plan
replies only while the task's paths remain the same.

A `/plan` request can read files, search, fetch a URL, read/search persistent
memories, discover available MCP tools, and spawn or message **read-only**
research subagents. It cannot edit files, run shell commands, call MCP tools,
or spawn writable subagents. Producing a task list does not unlock those tools
during that request. Send an ordinary message such as "implement this plan" to
allow implementation, or run `/plan off` to exit planning mode. A new ordinary
message can also steer an active planning run at its next safe boundary.
`/clear` (or `/new`) resets both the planning restriction and pending plan
publication. This restriction applies to the agent's tools, not manual editor
changes or clicking Dispatch.

### Dispatching tasks

- **Click any pending task** to send it to a parallel worker — a separate
  agent that works on the same project simultaneously. The row updates with
  the worker; failures toast.
- **Pick a worker model** on the row chip. The default is **Inherit** (this
  tab's current `/model`). Recent models and other live agent tabs are
  listed too. A task may also name `@model provider/id`; Inherit still wins
  if you choose it.
- **Schedule a task** inline with a trailing `@every 30m` / `@every 2h` /
  `@at 09:30` marker: while its terminal stays open and idle, Selt dispatches
  it to a worker on cadence through the same briefing, settle-note, and
  auto-verify loop. Intervals below 5 minutes are ignored. Scheduled workers
  inherit this tab's model unless the task has `@model`.
- **⇉ Dispatch** sends the plan's tasks out, each with its row's model.
- **Review files** by adding `@review` to a task that names existing project
  files, for example `Review src/auth.ts src/session.ts @review`. Its worker
  can only read and search; it reports findings in its terminal and never
  edits, runs commands, or completes the task. The optional
  [review skill](../examples/skills/review/SKILL.md) writes such tasks for you.

Dispatched tasks show their worker and claimed files on the board. Clicking a
dispatched task jumps to that worker's terminal (tabs are named `dispatch`).
Workers receive a mailbox briefing with their task, and settle notes flow back
to siblings so they stay aware of each other's results. A completed worker
attempt retains its successful paths, but the task waits for Verify. When the
owner is idle and no sibling worker is still running, Selt automatically runs
Verify once (when the project has a detectable test command) and reports the
verdict to your next turn — cancellable like any verify run. Shared-file tasks
use the owner's check; independent tasks use their own candidate's check. A
failing verify — manual or automatic — re-runs automatically when your next run
settles, up to 3 consecutive failed attempts; then it stops and asks for
attention. Timed-out suites never auto-retry.

### Scheduled Tasks

In addition to inline Plan Board markers, Selt includes a persistent
**Scheduled Tasks** manager stored in `~/.selt/app/schedules.json` (up to 100
tasks). Open **Schedules** from the right rail or **Open Scheduled Tasks** from
the Command Palette (`Cmd/Ctrl+K`), or manage them from any core terminal with
`/schedule`:

- `/schedule` or `/schedule list [all]` — list tasks for this project (or all projects)
- `/schedule in <15m|2h|1d> <prompt>` or `/schedule at <YYYY-MM-DD HH:MM|HH:MM> <prompt>` — one-time task
- `/schedule every <15m|1h|1d> <prompt>` — repeating interval (1m to 30d)
- `/schedule daily <HH:MM> <prompt>` — daily at local time
- `/schedule weekly <mon,wed,fri|weekdays> <HH:MM> <prompt>` — weekly on chosen days
- `/schedule pause|resume|run|delete <id>` — control an existing task

When a scheduled task fires, Selt opens a background agent tab and notifies
you. If a task was missed while Selt was closed (past a 2-minute grace window),
Selt raises an alert on startup so you can run or dismiss it. The **Schedules**
panel lets you filter by **All**, **Active**, **Missed**, or **Paused**, toggle
global pause/resume, edit schedules, or trigger **Run now**.

---

## 9. Worldlines: fork, compare, promote

Worldlines answer one question: *what if the agent had done it differently?*
A completed run can be forked into isolated candidates — full copies of the
project with their own agent sessions — that run side by side with the original.

Requirements: the project must be inside a Git repository, on macOS with
the candidate sandbox helpers available (`sandbox-exec`, `taskpolicy`).
Candidates are not supported on other platforms yet. Otherwise the
feature disables itself with a precise reason.

### Fork Run

When a terminal's last run completes, a **⇉ Fork Run** button appears above
the timeline (or in the **Worldlines** pane, `Cmd/Ctrl+Shift+B`). It forks the
run into two candidates:

- **Candidate A — Reference**: the run's final result, preserved exactly.
- **Candidate B — Alternative**: the project at the run's start, with the
  original prompt loaded. Text prompts arrive editable, so you can change the
  instructions and get a different implementation of the same task.

Both candidates open as real agent terminals (badged `A` and `B`). They are
filesystem-isolated: their own source trees, sessions, homes, and process
groups, with writes denied outside their own tree. Live candidates keep
network access (the model provider must stay reachable); only candidate
Verify and evidence workers run fully offline.

The Fork Run button is disabled with the exact reason when a run is not
replayable — for example when you steered mid-run with extra messages, another
writer touched the workspace, or you edited files during the run.

### Fork Any Moment

`Cmd/Ctrl+Click` any forkable timeline dot to fork a candidate from that exact
moment instead of a run boundary. The candidate starts from that source state
with the conversation branched at the matching point.

### Working with candidates

Each comparison gets a card pair in the Worldlines panel:

| Action | What it does |
|---|---|
| **Verify** | Runs the candidate's detected tests inside its sandbox. |
| **Compare** | Diffs the candidate head against the shared base. |
| **A ⇄ B** | Compares the two candidates file by file. |
| **▾** | Details: changed-file statistics, provenance, dependency changes. |
| **Promote** | Three-way merges the candidate back into your project. |
| **Export** | Writes a patch bundle (`candidate.patch`, `pr-body.md`, `metadata.json`) with the evidence summary — ready for `git apply` or a PR. |
| **Discard** | Removes both candidates and every app-owned resource. |

Promotion merges source changes only — never commits, branches, or staging
state. It refuses on conflicts before touching anything, journals every step
so a crash recovers cleanly, and opens the merged result in Change Review plus
a fresh terminal continuing the candidate's conversation.

Candidates are temporary. The project-close or quit warning includes candidates
with source changes or session activity. Confirmed closes discard their normal
work areas; recovery files may be retained when cleanup cannot safely finish.
Export anything you need before closing.

### Challenge Mode

When candidate A has settled, the comparison header offers **Challenge**: it
relaunches candidate B as an automatic challenger that replays the original
task under one fixed constraint:

| Profile | The challenger must… |
|---|---|
| Fewer dependencies | Solve the task adding as few dependencies as possible. |
| Preserve API | Keep the public interface unchanged. |
| Simpler implementation | Produce the smallest direct implementation. |
| Performance-first | Improve measured performance without breaking correctness. |

Ranking never asks a model for opinions. Selt measures deterministic
evidence (tests, dependency counts, API manifests, footprint, benchmark
samples) and labels the result an **evidence winner** — a measurement, not a
claim that one implementation is objectively better. Equal or noisy
measurements report a tie.

---

## 10. Explorer, editor, and Mine marks

### Explorer

Full file tree with right-click context menu: New File / New Folder, Cut /
Copy / Paste, Copy Path and Copy Relative Path, Rename (`F2`), Delete, Mark as
Mine, and Refresh. The **Filter files** box narrows the tree as you type; click
`×` or press `Escape` to clear. Opening a match from **Search file contents**
(`Cmd/Ctrl+Alt+F`, regex search skipping files larger than 2 MB) pins up to 200
results in a drawer inside the explorer.

### Editor

- **Tabs:** Single-click opens a replaceable preview tab (italic title);
  editing or double-clicking pins it. Drag tabs horizontally to reorder;
  right-click for **Pin Tab**, **Close**, **Close Others**, **Close to the
  Left/Right**, **Close All**, **Copy Relative Path**, and **Copy Path**.
- **Unsaved state:** Modified tabs show an `M` badge and highlight `Save*` in
  the toolbar. **Save** is `Cmd/Ctrl+S`; **Save all** is `Cmd/Ctrl+Alt+S`.
- **In-file tools:** Code tabs include **Save**, **Find** (`Cmd/Ctrl+F` with
  match counter and `↑`/`↓` navigation), **Diff** (inline diff toggle), and
  **Wrap**. A bottom diagnostics strip shows LSP error/warning counts and
  external disk-change conflicts.
- **Interactive minimap:** When enabled in Settings (on by default), a
  syntax-colored minimap on the right edge displays your caret, selection, LSP
  diagnostics, and Find matches. Click or drag to scrub without moving your
  caret (press `Esc` while dragging to cancel), or scroll with the wheel.

### Unsaved draft recovery

Selt asynchronously writes debounced recovery copies of unsaved editor buffers
to its private application-data directory (`drafts/`), never modifying your
project files. Reopening a project after a restart restores available drafts as
unsaved tabs. Saving or discarding a buffer removes its recovery copy;
cancelling a close keeps it. Recovery never applies text automatically.

### File previews

- **Images:** Read-only viewer with **`-`**, **`100%`**, and **`+`** zoom
  controls (25%–400%) and two-axis scrolling when zoomed.
- **PDFs:** Read-only viewer with **`-`**, **`100%`**, and **`+`** zoom
  controls (25%–400%), **`Prev`** / **`Next`** page buttons, and
  `←`/`PageUp` and `→`/`PageDown` keyboard page navigation.

Code, Markdown, HTML, and other UTF-8 text files open in the text editor;
Markdown and HTML are not rendered. Binary files without a supported preview,
and unsupported text encodings, show an error instead of opening as editable
text.

### Mine marks

Right-click any file or folder in the **Files** explorer and choose **Mark as
Mine** (or **Unmark Mine**). Marked entries display a vertical accent bar on
the right edge of their explorer row. Mine marks matter to Worldlines: a
candidate that modifies a Mine-marked file is disqualified from automatic
challenge ranking, and promotion warns and requires explicit override
confirmation before merging.

---

## 11. Settings

Open Settings with `Cmd/Ctrl+,`, **Selt → Settings…**, or **Open settings** in
the Command Palette (`Cmd/Ctrl+K`). Pressing `Cmd/Ctrl+,` again closes it.
Settings opens on **General** the first time and remembers your last tab during
the session. Use the **Search settings…** box in the left rail to filter tabs
or jump straight to matching MCP servers.

Preferences save automatically and apply immediately. Use **Reset Defaults** in
the footer to restore all settings, shortcuts, and layout splits to defaults
without closing your open projects.

### General

| Setting | Options & default |
|---|---|
| Theme | **Dark** (default), **Light**, **High Contrast**, **Atom** |
| Terminal layout | **Left** (default), **Right**, **Top**, **Bottom** |
| Code font family | **System Mono** (default), or 12 curated monospace fonts (`Departure Mono`, `SF Mono`, `Menlo`, `Monaco`, `JetBrains Mono`, `Cascadia Code`, `Cascadia Mono`, `Fira Code`, `IBM Plex Mono`, `Source Code Pro`, `Consolas`, `Courier New`) |
| `selt` CLI in PATH | **Install CLI** / **Uninstall CLI** — links or removes `~/.local/bin/selt` (never overwrites a non-symlink file). Inside Selt's own terminals, `selt` is always on `PATH` automatically. |
| Browser cookies & site data | **Clear Browser Data** (two-step confirmation) — closes open preview tabs and clears shared preview cookies and site data |
| Updates | Shows the installed version and lets packaged builds check for or restart to apply updates |

### Editor & Terminal

| Setting | Options & default |
|---|---|
| Editor Font Size | `10px`–`20px` (default `13px`) |
| Terminal Font Size | `10px`–`20px` (default `13px`) |
| Word Wrap | On / off (default off) |
| Minimap | On / off (default on) |

### Agent & Alerts

- **Agent Models** — Choose a **Compaction & summary model** (default:
  **Same as session**), a default model for **Subagents & spawned sessions**
  (default: **Same as parent**), and their default **reasoning effort**
  (**Same as parent**, or any level supported by the selected model: `Off`,
  `Minimal`, `Low`, `Medium`, `High`, `XHigh`, `Max`). Pickers list models from
  your authenticated providers.
- **Default Permissions** — **Ask** (default), **Dangerous**, or **Always**.
- **Saved Project Allow Rules** — Per-project allowlists (up to 100 rules per
  kind) for **Bash prefix** (e.g. `cargo test`), **MCP tool** (`server/tool`),
  and **Preview origin** (`http://` or `https://` origin). Add rules inline,
  remove individual rules, or click **Clear all**.
- **Agent Behavior** — **Show thinking blocks** (default on) and **Auto-open
  agent edited files** (default on).
- **Saved Memories** — Browse, expand, remove, or clear persistent **Project**
  and **User** memories.
- **Notifications** — Check or request OS notification permission, send a
  **Test** banner, and toggle **Notify when blocked** (default on), **Notify on
  verify result** (default on), **Notify on task done** (default off), and
  **Only notify when unfocused** (default on).
- **Sound Alerts** — Toggle **Sound alerts** (default on) and **Only play
  sounds when unfocused** (default on). Assign and preview sounds (`Off`,
  `Ping`, `Glass`, `Hero`, `Pop`, `Tink`, `Submarine`, `Purr`, `Funk`,
  `Sosumi`, `Basso`) per event: **Blocked / Approval** (default `Ping`),
  **Turn finished** (`Off`), **Run failed** (`Basso`), **Verify passed**
  (`Off`), **Verify failed** (`Off`), **Scheduled task** (`Off`), and
  **Terminal bell** (`Off`).

### MCP Servers

Manage servers stored in `~/.selt/agent/mcp.json` (up to 8 active servers):

- **Catalog** — Search or filter 20 built-in remote presets by category
  (`Observability`, `Cloud`, `Data & Auth`, `Code & Work`, `Design & Docs`,
  `Payments`) and add them in one click.
- **Installed** — Sign in or out with OAuth, set or clear a Bearer **Token**,
  **Test** connectivity, **Enable** / **Disable**, or **Remove** servers.
- **+ Custom** — Add any **Remote HTTP** endpoint (URL + optional Bearer token)
  or **Local stdio** server (command + arguments).

### Remote

Opt-in **Remote Companion** HTTP + SSE dashboard for checking project status
from another device. Disabled by default (zero listening sockets); if left
enabled, it restarts automatically when Selt launches:

- **Bind mode** — **Loopback (`127.0.0.1`)** (default) for local-only access,
  or **Tailscale (`100.64/10`)** to bind your Tailscale IPv4 address (falls
  back to `127.0.0.1` if Tailscale is unavailable; there is no open LAN bind).
- **Port** — `0` for automatic (default), or a fixed port (`1024`–`65535`).
- **Pairing & sessions** — Click **Start** and **Generate Pairing Code** to
  mint a single-use `XXXX-XXXX` code valid for 2 minutes (rate-limited to 5
  failed attempts per 5 minutes). Open the shown URL (**Copy URL**) and enter
  the code. Sessions use an in-memory `HttpOnly` cookie (up to 32 active
  sessions, never persisted to disk). Click **Revoke All** to sign out every
  device.
- **Scope** — Streams live project counts, terminal states, and pending
  subagent approvals, and never exposes raw terminal output or project files.

### Shortcuts

Every command (grouped under **File**, **Edit**, **Terminal**, **View**, and
**Settings**) is remappable. Click a binding to record a new chord; press
`Backspace` or `Delete` to clear it, or `Esc` to cancel. Conflicting chords are
rejected. Click **Restore defaults** to reset all shortcuts.

---

## 12. The `selt` CLI

Install `selt` onto your `PATH` from **Settings → General → Command Line →
Install CLI** (creates `~/.local/bin/selt`). Inside Selt's own terminals,
`selt` is available automatically even when Selt was launched from Finder or the
Dock.

Launching `selt --project <dir>` opens `<dir>` in the desktop app. When Selt is
already running, subcommands communicate over a local authenticated Unix
socket:

| Command | What it does |
|---|---|
| `selt open <path[:line[:col]]> [--no-focus]` | Open a folder as a project, or open a file at an optional line and column. |
| `selt verify [--wait] [--json]` | Run Verify for the active terminal (`--wait` blocks up to 5 min and exits `0` on pass, `1` on failure). |
| `selt attention` | Print the count of current attention items across open projects. |
| `selt board read [--topic <t>] [--kind <k>] [--json]` | Read active sessions, open tasks, and shared Plan Board notes (`contract`, `decision`, `status`, `blocker`). |
| `selt board post [--topic <t>] [--kind <k>] [--no-broadcast] (--stdin \| <msg...>)` | Post or update a Plan Board note (must run inside a Selt terminal; blocked in Worldline candidates). |
| `selt sessions list [--json]` | List live agent, external CLI, and shell tabs in the current project. |
| `selt sessions read (<session-id> \| --session <id> \| --terminal <id>) [--limit <n>] [--offset <n>] [--include-tool-results] [--json]` | Read a saved agent session transcript. |
| `selt sessions search <query...> [--limit <n>] [--json]` | Search saved agent session transcripts in the current project. |
| `selt sessions send (--terminal <id> \| --session <id>) [--notify-on-done] (--stdin \| <msg...>)` | Send a message to a live Selt agent or hook-backed Claude tab in the same project. |
| `selt sessions close (--terminal <id> \| --session <id>) [--force]` | Close a descendant or orphaned agent/CLI tab (refuses while busy or holding unread mail unless `--force`). |
| `selt handoff [--target <agent\|claude\|codex\|grok\|gemini\|agy\|muse>] [--provider <id>] [--model <id>] [--effort <level>] [--title <t>] [--no-focus] [--no-notify] [--path <p>]... [--cwd <dir>] [--json] (--stdin \| <prompt...>)` | Open a new interactive tab with an initial prompt (also `selt sessions spawn`; max 8 `--path` claims, max depth 1, blocked in Worldline candidates). |
| `selt preview <action\|url> ...` | Control Web Preview (`open`, `status`, `reload`, `back`, `forward`, `close`, `screenshot`, `snapshot`, `click`, `hover`, `fill`, `type`, `press`, `select_option`, `get`, `wait`, `scroll`, `viewport`, `logs`, `handoff`). Run `selt preview --help` for all flags. |
| `selt mcp-bridge` | Stdio MCP bridge used by external CLIs (requires `SELT_CLI_SOCK` and `SELT_CLI_TOKEN` in the environment). |
| `selt --help` / `selt --version` | Print CLI usage or version. |

---

## 13. Keyboard shortcuts

Defaults (all remappable in **Settings → Shortcuts**; most use `Cmd` on macOS,
`Ctrl` elsewhere — `Ctrl+Tab` and `Ctrl+1`…`9` use literal `Ctrl` on every
platform):

| Shortcut | Command |
|---|---|
| `Cmd/Ctrl+O` | Open folder |
| `Cmd/Ctrl+W` | Close window |
| `Cmd/Ctrl+T` | Choose a new agent terminal in the current project |
| `Cmd/Ctrl+Shift+T` | New Agent (core) terminal |
| `Cmd/Ctrl+Shift+W` | Close terminal |
| `Ctrl+Tab` / `Ctrl+Shift+Tab` | Next / previous terminal tab |
| `Cmd/Ctrl+.` | Interrupt (abort) the active terminal |
| `Cmd/Ctrl+Shift+H` | Toggle Thinking in core terminals |
| `Cmd/Ctrl+F` | Find in terminal or active editor |
| `Cmd/Ctrl+Shift+[` / `]` | Previous / next project |
| `Ctrl+1` … `Ctrl+9` | Switch to project 1–9 |
| `Cmd/Ctrl+Alt+A` | Toggle Attention popover |
| `Cmd/Ctrl+Alt+N` | New file |
| `Cmd/Ctrl+Alt+Shift+N` | New folder |
| `F2` | Rename selected explorer entry |
| `Cmd/Ctrl+S` | Save the active editor file |
| `Cmd/Ctrl+Alt+S` | Save all dirty editors |
| `Cmd/Ctrl+Z` / `Cmd/Ctrl+Shift+Z` | Undo / Redo |
| `Cmd/Ctrl+X` / `C` / `V` / `A` | Cut / Copy / Paste / Select all |
| `Cmd/Ctrl+B` | Toggle Files explorer |
| `Cmd/Ctrl+Shift+E` | Toggle terminal pane |
| `Cmd/Ctrl+E` | Toggle editor pane |
| `Cmd/Ctrl+Shift+F` | Terminal fullscreen |
| `Cmd/Ctrl+Shift+L` | Open Web Preview |
| `Cmd/Ctrl+Shift+R` | Open Change Review |
| `Cmd/Ctrl+Shift+V` | Open Checks |
| `Cmd/Ctrl+Shift+B` | Open Worldlines |
| `Cmd/Ctrl+Shift+M` | Open Plan Board |
| `Cmd/Ctrl+K` | Omnibar / Command palette (files, commands, projects, GitHub refs) |
| `Cmd/Ctrl+P` | Quick Open (in a focused core terminal, `Ctrl+P` cycles models instead) |
| `Cmd/Ctrl+Alt+F` | Search file contents (regex; opening a hit pins up to 200 matches in the Explorer) |
| `Cmd/Ctrl+Shift+P` | Search sessions |
| `Cmd/Ctrl+,` | Open settings |
| `Cmd/Ctrl+=` / `Cmd/Ctrl+-` / `Cmd/Ctrl+0` | Zoom in / out / reset (Web Preview zoom, or active terminal/editor font size) |
| `Alt+↑` / `Alt+↓` | Previous / next diff hunk in Change Review |
| `Shift+Enter` / `Ctrl+Enter` | Newline in the terminal input |
| `Option+Enter` (macOS) | Queue a follow-up while the agent runs |
| `Cmd/Ctrl+Click` / `Cmd/Ctrl+Enter` on a timeline dot | Fork a candidate at that moment |
| `Esc` | Close active modal/popover/find bar/right-side tool panel, cancel inspect/loading in Web Preview, or stop timeline replay |

### Session Search

`Cmd/Ctrl+Shift+P` searches past core agent sessions for the active project
across prompts, replies, and tool inputs/outputs (up to 50 recent sessions).
Leave the query empty to browse recent sessions, or type terms to filter; press
`Enter` on a result to resume that session in a new terminal tab. Closing a
core tab keeps that session on disk; `/clear` starts a fresh session and leaves
the previous one searchable.

---

## 14. Privacy and safety model

- **Local first.** Sessions, snapshots, preferences, drafts, memories, and
  events live on your machine. Outbound network traffic goes only to your
  configured model providers, any remote MCP servers or URLs you open in Web
  Preview / GitHub Intake, and — in packaged builds — GitHub Releases for
  background update checks (on startup and every 6 hours, verified with SHA-256
  and macOS code signing).
- **Opt-in Remote Companion.** Disabled by default (zero listening sockets).
  When started, it binds only to `127.0.0.1` or your Tailscale `100.64.0.0/10`
  IPv4 address and uses single-use pairing codes with in-memory cookies.
- **Your Git is read-only to Selt.** Snapshots live in an app-owned store
  outside your repository. Promotion writes files, never Git history.
- **Process isolation.** Agents and shells run in child PTY processes, Web
  Preview runs in an isolated out-of-process Chromium sidecar, LSP servers run
  as stdio child processes, and workspace writes are coordinated through write
  leases.
- **Clean environments.** Host session variables are stripped before the agent
  starts, so a host session can never attach to a terminal.
- **Primary terminals are unsandboxed.** Your main agent and shell tabs run
  with your normal user access, including network.
- **Candidate sandboxes (macOS only).** Worldline candidates run under
  OS-level profiles that deny writes outside their own tree. Live candidates
  keep network access; candidate Verify and evidence runs execute fully
  offline.
- **External effects are not isolated.** Filesystem isolation does not cover
  remote services: a command inside a sandbox can still affect an allowed cloud
  account or deployed service.

---

## 15. Troubleshooting

**The editor says to run `/login` and `/models`.**
The agent has no provider configured yet. Run `/login` in the terminal, then
pick a model with `/models`.

**Worldlines is unavailable.**
The opened folder must be inside a Git repository, on macOS with the sandbox
helpers available — candidates are not supported on other platforms yet.
Submodules, sparse checkouts, content-transforming Git filters, unresolved
merge states, or unsupported file types also disable it — the UI names the
specific reason.

**Fork Run is greyed out.**
Hover the button: it states the reason. Most often the run had steering
messages or follow-ups, another writer overlapped the workspace, or the run
was interrupted.

**A timeline dot is missing or marked evicted.**
Recording pauses when the event budget fills, and captures skip themselves when
the filesystem could not settle. The terminal keeps working either way; only
the forkable record is affected.

**Verification says no test command detected.**
Add a `test` script to `package.json`, or use pytest / cargo / go so the
detector finds your suite — or open **Checks** and click **`Edit ▾`** to set a
custom command.

**Web Preview shows "Preview engine stopped" or "Page failed to load".**
Click **Restart Preview Engine** (or **Retry**) on the overlay card. Every
error card, banner, and toast includes a **Copy** button so you can copy the
exact error text when filing a bug report.

**Selt crashed unexpectedly — where are crash logs?**
Crash reports with stack traces are written as private (`0600`) files in
`~/.selt/app/logs` (or `$SELT_CRASH_LOG_DIR` if set). Selt keeps the 25 most
recent `crash-*.log` files.

**An update failed or stalled.**
Packaged builds download updates in the background and show a **`↻ Update v…`**
pill in the status bar when ready to swap and restart. If a check or download
fails, click **`! Retry update`** in the status bar or choose **Selt → Check
for Updates…**.
