# Cross-Session Collaboration — Phase 1: Live Session Discovery & Peer Messaging

> **Status:** Proposed (Phase 1 of 3) · Tracking: #485 (followed by #486, #487)
> **Scope:** `crates/selt-shared`, `crates/selt-runtime`, `crates/selt-agent`, `apps/selt`
> **Prerequisites:** Existing `sessions` tool, `handoff` tool, `CliControlServer` (`SELT_CLI_SOCK`), and `selt-agent` steering queue.

## 1. Goal & Non-Goals

Enable two or more **live** agent sessions open in the same Selt project (e.g. a Backend tab + Frontend tab, or a Coder tab + Reviewer tab running different models) to discover each other and exchange structured messages safely without spawning duplicate tabs or corrupting PTY input.

### Non-Goals (explicitly out of Phase 1)
- Cross-project discovery or messaging (strictly confined to the same `project_key`).
- Shared file write locks across top-level tabs (covered in **Phase 2**).
- Shared durable blackboard or multi-session Plan Board ownership (covered in **Phase 3**).
- Exposing sidecar files, mailbox paths, or IPC protocol details in the Rune UI.
- Editing `FROZEN_IDENTITY`, stall detection, or settle logic in the same PR as the tool/transport (per `AGENTS.md` harness isolation).

---

## 2. Canonical Ownership & Architecture

One responsibility → one owner:

| Responsibility | Canonical Owner |
| --- | --- |
| Wire types, hop-cap constants, mailbox envelope validation | `crates/selt-shared/src/peer_mailbox.rs` (new) |
| Per-terminal durable mailbox append/drain & retention | `crates/selt-runtime/src/peer_mailbox.rs` (new, zero `rune*` deps) |
| Desktop IPC handlers (`sessions_live`, `sessions_send`) & PTY wake signal | `apps/selt/src/cli_bridge.rs` + `apps/selt/src/peer_collab.rs` (new) |
| Agent tool surface (`sessions` actions `live` and `send`) | `crates/selt-agent/src/tools/sessions.rs` (extend existing owner) |
| TUI mailbox wake signal (`\x1b[?9008h`), inbox drain, steering/turn launch | `crates/selt-agent/src/tui/{term.rs,state.rs,mod.rs}` |

---

## 3. Data Model & Wire Contracts

### 3.1 Mailbox Envelope (`crates/selt-shared/src/peer_mailbox.rs`)

```rust
pub const MAX_PEER_MESSAGE_BYTES: usize = 8 * 1024;
pub const MAX_PEER_HOPS: u8 = 6;
pub const MAX_PENDING_PEER_MESSAGES: usize = 32;
pub const PEER_WAKE_SEQ: &[u8] = b"\x1b[?9008h";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PeerDeliveryMode {
    /// Inject into active turn via steering if busy, or start a new turn if idle.
    Steer,
    /// Queue until current turn settles, then start a new turn.
    Queue,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerMessageEnvelope {
    pub id: String,              // uuid v4
    pub thread_id: String,       // groups back-and-forth exchanges
    pub hop: u8,                 // 1..=MAX_PEER_HOPS
    pub from_terminal_id: String,
    pub from_session_id: Option<String>,
    pub from_title: String,
    pub to_terminal_id: String,
    pub project_key: String,
    pub mode: PeerDeliveryMode,
    pub expect_reply: bool,
    pub body: String,            // sanitized, <= MAX_PEER_MESSAGE_BYTES, no NUL/ANSI controls
    pub created_at_ms: u64,
}
```

### 3.2 Desktop IPC Commands (`SELT_CLI_SOCK`)

1. **`type: "sessions_live"`**
   - Input: `{ "type": "sessions_live", "terminalId"?: "term-1", "projectKey"?: "...", "cwd": "..." }`
   - Host resolves the caller's `project_key` (preferring the live tab for `terminalId`, then `projectKey`, then canonicalized `cwd` longest-prefix match — identical to `cli_bridge.rs` handoff resolution).
   - Output: list of live tabs in **that exact `project_key`** (excluding exited tabs, marking `isSelf: true` on caller):
     ```json
     {
       "projectKey": "proj-abc",
       "peers": [
         {
           "terminalId": "term-2",
           "sessionId": "core-8f2a...",
           "kind": "agent",
           "title": "Frontend UI",
           "model": "anthropic/claude-sonnet-4-6",
           "status": "working",
           "summary": "Editing src/components/Button.tsx",
           "recentFiles": ["src/components/Button.tsx"],
           "isSelf": false
         }
       ]
     }
     ```
2. **`type: "sessions_send"`**
   - Input:
     ```json
     {
       "type": "sessions_send",
       "terminalId": "term-1",
       "projectKey": "proj-abc",
       "toTerminalId": "term-2",
       "message": "The POST /v1/invoices response now returns { id, hostedUrl }.",
       "mode": "steer",
       "threadId": "optional-existing-thread",
       "expectReply": true
     }
     ```
   - Host validations (all fail-closed):
     1. Reject self-send (`from_terminal_id == to_terminal_id`).
     2. Target tab must exist, be alive (`pty.is_some() && exited_code.is_none()`), and have `target.project_key == caller.project_key`.
     3. Validate `body` (non-empty, `<= 8 KiB`, no NUL bytes, ANSI stripped).
     4. Run `SecretVault::redact_str` over `body` so vaulted blind secrets can never leak between sessions.
     5. Enforce thread hop budget: host tracks `thread_hops: HashMap<String, u8>` in RAM; if `next_hop > MAX_PEER_HOPS`, refuse with an actionable error instructing the agent to escalate to the user.
     6. Enforce per-target pending cap (`<= MAX_PENDING_PEER_MESSAGES`).
   - Delivery:
     - **Native `selt-agent` tab (`TerminalTabKind::Agent`):** atomically append JSONL envelope to `<SELT_EVENTS_DIR>/peer-inbox-<to_tid>.jsonl` via `selt_runtime::peer_mailbox` (0600, durable), then write `PEER_WAKE_SEQ` (`\x1b[?9008h`) to the target tab's PTY so the TUI wakes immediately without polling lag.
     - **External CLI tab (`claude`, `codex`, `gemini`, `opencode`, `pi`):** only permitted if `status == Idle` and `mode == Queue` (never inject raw PTY bytes into a busy external TUI); sent as bracketed paste + `\r` with explicit user approval.

### 3.3 Agent Tool Surface (`sessions`)

Extend `crates/selt-agent/src/tools/sessions.rs` (keeping a single canonical tool rather than proliferating parallel tools):
- `action: "live"` — read-only, no approval needed, returns live sibling sessions in the current project.
- `action: "send"` — parameters: `to_terminal_id` (required), `message` (required), `mode` (`"steer" | "queue"`, default `"steer"`), `thread_id` (optional), `expect_reply` (optional bool).
  - **Eligibility:** omitted in `read_only`, `plan_mode`, `worldline_candidate`, and nested subagents (`depth > 0`) unless explicitly enabled later.
  - **Approval gate:** fail-closed when `permission_mode != Always` (`ctx.approve_bash.as_ref().is_some_and(...)`), displaying `sessions send -> term-2 ("Frontend UI")`.

### 3.4 Recipient TUI Handling (`selt-agent`)

1. `KeyDecoder` in `crates/selt-agent/src/tui/term.rs` decodes `\x1b[?9008h` → `TuiKey::HostPeerMailboxWake`.
2. `TuiApp::handle_key` emits `TuiAction::DrainPeerMailbox` (handled BEFORE `reverse_search` so it never disrupts `Ctrl+R`).
3. `run_tui_loop` in `crates/selt-agent/src/tui/mod.rs` atomically consumes `<SELT_EVENTS_DIR>/peer-inbox-<tid>.jsonl` (rename-then-read so concurrent appends are never lost):
   - Formats a clearly delimited untrusted-peer block:
     ```text
     [Peer message from term-1 ("Backend API") · thread th-9a1b · hop 1/6]
     The POST /v1/invoices response now returns { id, hostedUrl }.
     [End peer message — reply via sessions(action="send", to_terminal_id="term-1", thread_id="th-9a1b") only if needed.]
     ```
   - Displays a distinct cyan/system notice in the transcript (`← term-1: ...`) so the user sees every cross-session exchange.
   - If `app.busy` and `mode == Steer`: pushes into `engine_actor` steering queue (`submit_or_steer_prompt`).
   - If `app.busy` and `mode == Queue`: calls `app.enqueue_prompt(...)` (processed cleanly when current turn settles).
   - If `!app.busy`: starts a turn with the formatted peer message.

---

## 4. Security & Reliability Invariants

1. **Strict project boundary:** `target.project_key == caller.project_key` enforced by the desktop host using canonical tab metadata (never trusting untrusted paths from the prompt).
2. **Fail-closed approvals:** `approve_bash == None` in non-`Always` mode refuses `sessions send`.
3. **Anti-loop protection:** `MAX_PEER_HOPS = 6` tracked in host memory per `thread_id`; resets only on a human user message in either tab.
4. **Secret isolation:** `SecretVault::redact_str` scrubs outgoing peer messages before writing to the mailbox file; `0600` permissions on mailbox files; files reaped on tab close (`close_terminal_tab_by_index`).
5. **UI thread non-blocking:** mailbox file writes happen off-UI-thread or via small bounded atomic append; no blocking reads inside `view()`.

---

## 5. Implementation Steps & Acceptance Criteria

1. Add `crates/selt-shared/src/peer_mailbox.rs` with types, validation, and unit tests.
2. Add `crates/selt-runtime/src/peer_mailbox.rs` with atomic enqueue + rename-and-drain consumer + cleanup tests.
3. Add `apps/selt/src/peer_collab.rs` and wire `sessions_live` / `sessions_send` into `apps/selt/src/cli_bridge.rs` + cleanup on `close_terminal_tab_by_index`.
4. Extend `crates/selt-agent/src/tools/sessions.rs` with `live` and `send` actions + `tool_eligibility.rs` guards.
5. Wire `\x1b[?9008h` (`HostPeerMailboxWake`) into `selt-agent/src/tui/{term.rs,state.rs,mod.rs}` and emit a user-visible transcript indicator.
6. **Tests:**
   - Unit tests for envelope bounds, hop-cap refusal, cross-project denial, self-send denial, secret redaction, and atomic rename-drain under concurrent writes.
   - E2E test in `selt-agent` verifying `HostPeerMailboxWake` steers an active turn or launches an idle turn without disrupting `Ctrl+R`.
   - Rune `Runtime` / `cli_bridge` test in `apps/selt` verifying `sessions_live` and `sessions_send` isolation across two projects.
