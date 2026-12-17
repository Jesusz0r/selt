# Cross-Session Collaboration — Phase 3: Shared Project Blackboard, Plan Board Ownership & Activity View

> **Status:** Proposed (Phase 3 of 3) · Tracking: #487 (depends on #485, #486)
> **Scope:** `crates/selt-shared`, `crates/selt-runtime`, `crates/selt-agent`, `apps/selt`
> **Prerequisites:** Phase 1 (#485, Peer Messaging) and Phase 2 (#486, Project File Claims).

## 1. Goal & Non-Goals

Give multiple collaborating agent sessions in a project **durable shared memory** and **explicit task coordination** so complex features (e.g. *API + UI + QA*, or *Coordinator + Specialist Workers*) survive context compaction, model switches, and app restarts—while giving the user a clean, high-signal overview without exposing internal protocols.

### Non-Goals
- Turning Selt into a generic project management suite or external issue tracker.
- Multi-user/cloud real-time sync (strictly local per-project workspace storage).
- Putting full blackboard contents into Zone 1 (frozen system prompt) where it would break prompt caching.

---

## 2. Canonical Ownership & Architecture

Extend existing canonical owners instead of adding parallel state stores:

| Responsibility | Canonical Owner |
| --- | --- |
| Durable per-project blackboard (`board.jsonl`, bounded entries, secret redaction) | `crates/selt-runtime/src/collab_board.rs` (new, zero `rune*` deps) |
| Multi-session task claiming & review handoff state | `crates/selt-runtime/src/plan_board.rs` (extend existing `PlanTask`) |
| Desktop IPC handlers (`collab_board_*`, `plan_claim`, `plan_complete`) | `apps/selt/src/cli_bridge.rs` + `apps/selt/src/peer_collab.rs` |
| Agent tool actions (`board_get`, `board_set`, `board_list`, `plan_claim`, `plan_update`) | `crates/selt-agent/src/tools/collab.rs` (or actions on `sessions` / `plan`) |
| User-facing collaboration timeline & task ownership badges | `apps/selt/src/plan_board_panel.rs` + `apps/selt/src/activity_pane.rs` |

---

## 3. Shared Project Blackboard (`crates/selt-runtime/src/collab_board.rs`)

### 3.1 Storage & Bounds
- Location: `<appDataDir>/projects/<project_key>/collab-board.json` (keyed strictly through `ProjectKeyRegistry` — never derived ad hoc; persisted via `durable_atomic_write` with `0600` perms).
- Hard bounds to keep reads fast and context-friendly:
  - `MAX_BOARD_ENTRIES = 64` per project.
  - `MAX_KEY_CHARS = 80` (`[a-z0-9._:-]+`).
  - `MAX_VALUE_BYTES = 4096` per entry.
  - `MAX_BOARD_TOTAL_BYTES = 128 * 1024`.
- **Corrupt-file protection:** if `collab-board.json` exists and fails to parse, record `load_error` and refuse overwriting (same invariant as `ScheduledTaskStore` and `ProjectKeyRegistry`).

### 3.2 Entry Schema

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BoardEntryKind {
    Contract,  // API schemas, types, env var names (never raw secret values)
    Decision,  // Architectural choices agreed between sessions
    Status,    // Checkpoints, build/test results
    Blocker,   // Waiting on another session or human input
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoardEntry {
    pub key: String,
    pub kind: BoardEntryKind,
    pub value: String,
    pub revision: u64,              // optimistic concurrency check (CAS)
    pub author_terminal_id: String,
    pub author_session_id: Option<String>,
    pub author_title: String,
    pub updated_at_ms: u64,
}
```

### 3.3 Operations & Optimistic Concurrency
- `board_list` (optional filter by `kind` or key prefix) → compact summary (`key`, `kind`, `revision`, `author_title`, `updated_at_ms`, 120-char preview).
- `board_get(key)` → full entry (`value`, `revision`, author metadata).
- `board_set(key, kind, value, expected_revision?)`:
  - Runs `SecretVault::redact_str` on `value` before persisting.
  - If `expected_revision` is provided and mismatches current `revision`, fails with conflict error returning the latest value so concurrent writers never silently clobber a shared contract.
  - Optional `notify_terminals: Vec<String>` sends a lightweight Phase 1 peer notification (`"Updated contract 'api.invoices' (rev 3)"`) respecting the same hop cap.
- `board_delete(key)` → removes stale entries.
- **Prompt cache preservation:** the blackboard is **never** injected into Zone 1 (frozen system prompt). Agents pull only the keys they need via tool calls (progressive disclosure), preserving 100% prefix cache hit rates.

---

## 4. Multi-Session Plan Board Ownership (`crates/selt-runtime/src/plan_board.rs`)

Extend `PlanTask` (keeping full compatibility with existing `PLAN.md` checklists and worker dispatch):

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlanTaskState {
    Pending,
    Active,
    Review, // NEW: implementation done, awaiting reviewer session or human check
    Done,
}
```

Additional optional fields on `PlanTask`:
- `owner_terminal_id: Option<String>` — live tab currently owning the task (distinct from ephemeral subagent `worker_id`).
- `owner_session_id: Option<String>` — durable pointer so a resumed session can inspect who implemented it via `sessions(action="read")`.
- `reviewer_terminal_id: Option<String>` — optional second session assigned to review (`@review` tasks).
- `blocked_reason: Option<String>` — surfaces directly in Selt's cross-project Attention list when an agent blocks.

### Cooperative Workflow Enabled
1. **Claim:** Session A calls `plan_claim(task_index)` → host atomically marks task `Active`, sets `owner_terminal_id = term-1`, and (if Phase 2 is active) acquires project file claims on `task.paths`.
2. **Publish contract:** Session A publishes `board_set("api.invoices", Contract, ...)` and notifies Session B.
3. **Submit for review:** Session A calls `plan_submit_review(task_index, summary)` → state transitions `Active → Review`, releases write claims on `task.paths`, and optionally pings a reviewer session (`term-3` running a different model) via Phase 1 peer messaging.
4. **Verify & complete:** Reviewer session inspects diff/tests and marks `Done` (or sends actionable feedback back to `term-1` and returns task to `Active`).

---

## 5. User-Facing UI (Progressive Disclosure, Zero Protocol Leakage)

Follow Selt's product rules ("sensible defaults over config; progressive disclosure; terminal stays source of truth; never expose sidecars/leases/core protocol in UI"):

- **Plan Board panel (`apps/selt/src/plan_board_panel.rs`):**
  - Show compact owner pill on active tasks (e.g. `Backend UI` clickable → focuses that terminal tab) and a `Review` badge when awaiting review.
  - Add a collapsible **"Shared Notes"** section at the top of the Plan Board panel (only rendered when `board.entries().len() > 0`) showing published contracts/decisions with Clear/Copy actions—no new top-bar button needed.
- **Activity pane (`apps/selt/src/activity_pane.rs`):**
  - Show a concise, clickable row whenever one session sends a message to another (`Backend → Frontend: updated /v1/invoices schema`), allowing the user to jump straight to either tab or pause/interrupt an active peer thread.
- **Pause/Stop control:** single button / command (`Pause agent collaboration`) in the activity banner to immediately halt automated peer hops for the current project.

---

## 6. Security & Performance Invariants

1. **Zero blocking I/O in `view()`:** blackboard state is loaded once per active project into `AppState` and mutated via `CliControlServer` commands; `view()` reads purely from in-memory structs.
2. **Secret redaction:** all blackboard writes pass through `SecretVault::redact_str`; no raw secret values ever hit disk.
3. **Cache-friendly agent context:** zero dynamic blackboard injection into Zone 1.
4. **Approval policy:** `board_set` / `board_delete` / `plan_claim` respect `permission_mode` and fail closed when `approve_bash == None` outside `Always`.

---

## 7. Implementation Steps & Acceptance Criteria

1. Implement `CollabBoardStore` in `crates/selt-runtime/src/collab_board.rs` with CAS revisions, bounds, corrupt-file guard, and `durable_atomic_write`.
2. Extend `PlanTask` & `PlanTaskState::Review` in `crates/selt-runtime/src/plan_board.rs` with atomic claim/review/release transitions.
3. Wire IPC handlers in `apps/selt/src/cli_bridge.rs` / `peer_collab.rs` (including Phase 2 claim integration on `plan_claim` and release on `plan_submit_review`).
4. Add agent tool actions (`board_list`, `board_get`, `board_set`, `board_delete`, `plan_claim`, `plan_submit_review`) with fail-closed approvals.
5. Render owner pills, `Review` state, collapsible Shared Notes in `plan_board_panel.rs`, and peer-exchange rows in `activity_pane.rs` using canonical `SeltPalette` tokens.
6. **Tests:**
   - Unit tests for `CollabBoardStore` bounds, CAS revision conflict, corrupt file refusal, and secret redaction.
   - Unit tests for `PlanTask` multi-session claim/conflict/review lifecycle.
   - Rune `Runtime` UI tests verifying Shared Notes progressive disclosure (hidden when empty, visible with entries), clickable owner pills focusing the owning terminal, and zero protocol leakage in labels.
