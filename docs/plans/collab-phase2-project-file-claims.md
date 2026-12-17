# Cross-Session Collaboration — Phase 2: Project-Wide File Claims & Parallel Write Coordination

> **Status:** Proposed (Phase 2 of 3) · Tracking: #486 (depends on #485, followed by #487)
> **Scope:** `crates/selt-shared`, `crates/selt-runtime`, `crates/selt-agent`, `apps/selt`
> **Prerequisites:** Phase 1 (#485, Peer Messaging) recommended for conflict negotiation; reuses `selt_shared::subagent_wire::subagent_paths_overlap`, `LeaseManager`, and `WorldlineManager`.

## 1. Goal & Non-Goals

Prevent two live top-level agent tabs (and any nested subagents) working simultaneously in the same project tree from silently overwriting each other's file edits, while giving them a clean path to either **coordinate cooperatively** (via file claims + peer messages) or **escalate to isolated trees** (via Worldlines + `selt-core` `merge3`).

### Current Gap
- `crates/selt-agent/src/subagents/claims.rs` enforces file claims only among **sibling subagents** under a single `parent_tid` (`subagent-claims-<parent_tid>.json`).
- `crates/selt-runtime/src/leases.rs` (`LeaseManager`) arbitrates editor vs. agent writes on a whole project root.
- **Gap:** Two top-level agent tabs (`term-1` and `term-2`) in the same project share the same working tree with zero per-path coordination, so `edit` / `write_file` / `bash` in `term-2` can clobber in-flight edits from `term-1`.

### Non-Goals
- Distributed locking across multiple machines or multiple Selt processes.
- Replacing `selt-core` Git/snapshot/merge3 ownership.
- Blocking read-only operations (`read_file`, `grep`, `glob`) on claimed files.

---

## 2. Canonical Ownership & Architecture

Promote path-claim ownership from per-parent-subagent to **one canonical project-wide claim registry** (no parallel claim mechanisms):

| Responsibility | Canonical Owner |
| --- | --- |
| Canonical path-overlap normalization & claim wire schema | `crates/selt-shared/src/project_claims.rs` (unifies/replaces overlap helpers in `subagent_wire.rs`) |
| Project-wide claim registry, TTL/liveness cleanup, atomic snapshot file | `crates/selt-runtime/src/project_claims.rs` (new, zero `rune*` deps) |
| Desktop IPC handlers (`claims_acquire`, `claims_release`, `claims_list`) & lifecycle hooks | `apps/selt/src/cli_bridge.rs` + `apps/selt/src/commands.rs` |
| Tool-level mutation guard (`edit`, `write_file`, `bash` sandbox) | `crates/selt-agent/src/subagents/claims.rs` (extended to read unified project claims snapshot) |

---

## 3. Data Model & On-Disk Snapshot

### 3.1 Claim Entry (`crates/selt-shared/src/project_claims.rs`)

```rust
pub const MAX_CLAIMS_PER_OWNER: usize = 32;
pub const MAX_PROJECT_CLAIMS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectPathClaim {
    pub owner_terminal_id: String,
    pub owner_run_id: Option<String>, // Some(...) for subagents, None for top-level tab
    pub owner_title: String,
    pub project_key: String,
    pub paths: Vec<String>,           // canonical relative POSIX paths (file or dir prefix)
    pub reason: Option<String>,
    pub acquired_at_ms: u64,
    pub auto_acquired: bool,          // true if implicitly claimed on first edit during an active turn
}
```

### 3.2 Snapshot File (Fast Local Enforcement Without Per-Edit IPC Roundtrips)

The desktop host (`selt-runtime::ProjectClaimsRegistry`) is the single writer of an atomic JSON file per project:
- Path: `<SELT_EVENTS_DIR>/project-claims-<project_key>.json` (`0600`, written via `durable_atomic_write`).
- Every `selt-agent` process in that project checks `<SELT_EVENTS_DIR>/project-claims-<project_key>.json` directly inside `fs_edit` (`run_edit`, `run_write_file`) and `bash` (macOS `sandbox-exec` write-deny rules), matching the exact zero-latency pattern already proven in `subagents/claims.rs`.
- Corrupt or unreadable claims file **fails closed** (refuses mutation with a clear diagnostic).

### 3.3 Explicit + Implicit (Auto-Claim) Lifecycle

1. **Explicit claims (`sessions` or `claims` IPC via `SELT_CLI_SOCK`):**
   - `claims_acquire`: `{ paths: ["crates/selt-runtime/src/auth.rs", "crates/selt-runtime/src/sessions/"], reason: "Refactoring auth" }`.
     - Validates paths stay under project root (canonicalized, symlink-checked, rejects `.git`).
     - Checks `subagent_paths_overlap` against all live claims from *other* `(owner_terminal_id, owner_run_id)`.
     - On conflict: fails with structured conflict payload:
       ```json
       {
         "conflict": true,
         "path": "crates/selt-runtime/src/auth.rs",
         "heldByTerminalId": "term-1",
         "heldByTitle": "Backend Auth",
         "suggestion": "Message term-1 via sessions(action=\"send\") or fork a Worldline for isolated parallel edits."
       }
       ```
   - `claims_release`: releases specific paths or all paths held by caller.
   - `claims_list`: lists all active claims in the project.
2. **Automatic turn-scoped claims (zero ceremony for users):**
   - When the host observes a `ToolEnd { name: "edit" | "write_file", ok: true, path: Some(p) }` sidecar event for `term-N`, it automatically registers an `auto_acquired: true` claim on `p` for `term-N` while `term-N` is `Working`.
   - Auto-claims release automatically when:
     - `term-N` settles to `Idle` (optional short grace or immediate release once the run settles), OR
     - `term-N` closes (`close_terminal_tab_by_index`) or exits (`PtyEvent::Exited`).
   - Explicit claims stay held across turns until released by the agent, the user in UI, or tab close/exit.

---

## 4. Bash Sandbox & Worldline Integration

1. **macOS `sandbox-exec` write-deny for `bash`:**
   - Extend `subagent_bash_sandbox` in `crates/selt-agent/src/subagents/claims.rs` to union sibling subagent claims **and** other live tabs' project claims into `(deny file-write* (subpath "..."))` rules.
   - On non-macOS platforms where `sandbox-exec` is unavailable, fail closed for `bash` mutations only when another live tab holds an explicit claim (matching existing `subagent_bash_sandbox` fail-closed contract).
2. **Worldline candidate isolation:**
   - Worldline candidate tabs (`SELT_WORLDLINE_CANDIDATE=1`) operate in their own isolated candidate tree (`cwd != project_root`), so they do **not** conflict with main-tree claims; when an agent hits a hard conflict on the same file, the error message explicitly offers Worldlines as the parallel escape hatch.
3. **Editor lease compatibility:**
   - Existing `LeaseManager` continues to guard editor saves vs. agent runs; UI surfaces a subtle indicator in the file explorer / editor tab tooltip only when another live agent is actively editing that file (without exposing protocol internals).

---

## 5. Security & Data-Integrity Invariants

1. **Fail-closed on corrupt claims file:** unreadable/malformed `project-claims-<project_key>.json` refuses writes rather than silently allowing overwrites.
2. **Canonical symlink resolution:** both claimed paths and target mutation paths are canonicalized (resolving parent for not-yet-created files) before checking `subagent_paths_overlap`, preventing symlink bypasses.
3. **Guaranteed cleanup:** tab close, PTY exit, and app startup (`reap_stale_project_claims`) purge stale claims from dead terminals so crashed tabs never deadlock a project.
4. **Zero `git` CLI usage:** all candidate tree comparisons/merges remain in `crates/selt-core`.

---

## 6. Implementation Steps & Acceptance Criteria

1. Consolidate path-overlap logic into `crates/selt-shared/src/project_claims.rs` and migrate `subagent_wire.rs` callers (delete duplicate helpers).
2. Implement `ProjectClaimsRegistry` in `crates/selt-runtime/src/project_claims.rs` with atomic persistence, auto-claim hooks, and stale-owner cleanup.
3. Wire `claims_acquire` / `claims_release` / `claims_list` in `apps/selt/src/cli_bridge.rs`, hook sidecar `ToolEnd` auto-claims and `Idle`/tab-close release in `apps/selt`.
4. Extend `crates/selt-agent/src/subagents/claims.rs` + `fs_edit.rs` + `bash.rs` to enforce project-wide claims alongside subagent claims.
5. **Tests:**
   - Unit tests for directory-prefix overlap (`src/auth` vs `src/auth/jwt.rs`), symlink canonicalization, corrupt file fail-closed, and stale-terminal reaping.
   - Integration test in `selt-agent` proving `term-2` cannot `edit` or `write_file` (or `bash` redirect on macOS) a path claimed by `term-1`, and succeeds immediately after `term-1` releases or settles.
   - Integration test verifying Worldline candidate trees do not conflict with main-tree claims.
