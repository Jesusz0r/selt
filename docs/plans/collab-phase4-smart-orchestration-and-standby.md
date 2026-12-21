# Cross-Session Collaboration — Phase 4: Smart Delegation, Plan Board DAG & Stand-By Workers

> **Status:** Proposed (Phase 4) · **Prerequisites:** [Phase 1 (Peer Messaging)](collab-phase1-peer-messaging.md), Phase 2 (Project File Claims), [Phase 3 (Shared Board & Plan Tasks)](collab-phase3-shared-board-and-tasks.md)
> **Scope:** `crates/selt-shared`, `crates/selt-runtime`, `crates/selt-agent`, `apps/selt`, `.agents/skills`

## 1. Goal & Non-Goals

Make multi-agent orchestration in Selt both **proportional** and **deadlock-free**:

1. **Intelligent, proportional delegation:** Default to direct execution in the current session. Only escalate to silent background `spawn_subagent` runs or parallel `handoff` sub-sessions when parallelism genuinely pays off (or the user explicitly requests it).
2. **End-to-end Plan Board DAG orchestration:** Technical design → populate tasks with explicit IDs and dependencies → launch only the needed pool of live sub-sessions → autonomous `claim → implement → publish contract → complete` loop → zero-token `StandBy` on blocked dependencies → hybrid peer-message + Plan Board auto-unblock wakeup → drain the board until every task is `Done`.

### Non-Goals
- Turning Selt into a generic project management suite or adding cloud/multi-user sync.
- Making ephemeral `--subagent-task` workers (`spawn_subagent`) long-lived interactive peers. Live sub-sessions (`handoff(target="agent")`) remain the canonical worker pool; `spawn_subagent` stays reserved for silent, turn-scoped subtasks.
- Injecting dynamic Plan Board state, task lists, or skill bodies into Zone 1 (`FROZEN_IDENTITY`) where it would break prompt prefix caching.
- Mixing `FROZEN_IDENTITY`, stall detection, or settle-logic edits into tool/transport PRs (per `AGENTS.md` harness change isolation).

---

## 2. Audit of Current Subagent & Sub-Session Invocation

Review of the current codebase uncovered 7 concrete gaps in how `spawn_subagent`, `handoff`, and `sessions` are declared, gated, and wired:

### 2.1 Tool descriptions bias toward delegation and lack "do it yourself first" negative criteria
- **`spawn_subagent`** ([`crates/selt-agent/src/subagents/mod.rs`](../../crates/selt-agent/src/subagents/mod.rs)) opens with *"Default for silent background subtasks that integrate into your current turn..."* with no negative guidance against spawning for 1–2 file reads/greps or small edits, and does not mention cold-cache cost or the 10-minute parent fan-in wait (`DEFAULT_FAN_IN_TIMEOUT_MS = 600_000` in [`engine_subagents.rs`](../../crates/selt-agent/src/engine_subagents.rs)).
- **`handoff`** ([`crates/selt-agent/src/tools/handoff.rs`](../../crates/selt-agent/src/tools/handoff.rs)) only contrasts itself against `spawn_subagent`, never against doing the work directly in the current tab. It also defaults `focus = true` in `parse_handoff_request`, causing repeated focus steals if a model spawns parallel tabs without explicitly passing `focus=false`.
- **`sessions`** ([`crates/selt-agent/src/tools/sessions.rs`](../../crates/selt-agent/src/tools/sessions.rs)) exposes 14 actions in a single tool definition with no guidance on when Plan Board orchestration is overkill.

### 2.2 Asymmetric runtime guardrails — `handoff` lacks depth, concurrency, and upfront file-claim caps
- **`spawn_subagent`** enforces `MAX_SUBAGENT_RUNS = 4`, `MAX_SUBAGENT_DEPTH = 1`, and upfront `paths` overlap rejection in `SubagentRegistry::spawn_with_defaults` ([`crates/selt-agent/src/subagents/mod.rs`](../../crates/selt-agent/src/subagents/mod.rs)).
- **`handoff`** ([`apps/selt/src/cli_bridge.rs`](../../apps/selt/src/cli_bridge.rs), [`apps/selt/src/terminal_chooser.rs`](../../apps/selt/src/terminal_chooser.rs) `spawn_core_agent_handoff`) runs child tabs as `depth = 0` interactive sessions with:
  - **No per-project live child-session cap.**
  - **No recursion/depth cap** (a handed-off sub-session can recursively call `handoff`).
  - **No upfront `paths` parameter** to acquire `project_claims` atomically before two parallel tabs race on disk.

### 2.3 Schema & IPC mismatch in background subagents (`--subagent-task`)
- `run_supervised_child` ([`crates/selt-runtime/src/subagent_host.rs`](../../crates/selt-runtime/src/subagent_host.rs)) clears child env and does **not** pass `SELT_CLI_SOCK`.
- `session_omits_tool` ([`crates/selt-agent/src/tool_eligibility.rs`](../../crates/selt-agent/src/tool_eligibility.rs)) omits `spawn_subagent`, `message_subagent`, `handoff`, `schedule`, and `secret` when `depth >= MAX_SUBAGENT_DEPTH`, and [`engine_runtime.rs`](../../crates/selt-agent/src/engine_runtime.rs) refuses mutating `sessions` actions—**yet `sessions` remains declared in `builtin_defs` with all 14 actions**. This wastes schema tokens and lets subagents call read actions (`board_read`, `claims_list`) only to fail at runtime with `SELT_CLI_SOCK is unavailable`.

### 2.4 Parallel `handoff` tabs spawned in one turn are blind to siblings spawned after them
- `tool_dispatch.rs` ([`crates/selt-agent/src/tool_dispatch.rs`](../../crates/selt-agent/src/tool_dispatch.rs)) executes `handoff` calls as sequential barrier waves. When a coordinator launches Tabs 1, 2, and 3 in one turn, Tab 1's `format_board_peers_context` ([`crates/selt-runtime/src/plan_board.rs`](../../crates/selt-runtime/src/plan_board.rs)) runs before Tabs 2 and 3 exist.
- Unlike UI Plan Board batch dispatch ([`apps/selt/src/plan_board_workers.rs`](../../apps/selt/src/plan_board_workers.rs)), which sends a `dispatch-roster` `BoardNote` to earlier children, tool-initiated parallel `handoff` never notifies earlier siblings of the full peer roster.

### 2.5 Delegated model/effort defaults conflate lightweight subagents with full worker sessions
- [`apps/selt/src/cli_bridge.rs`](../../apps/selt/src/cli_bridge.rs) passes `use_delegated_defaults = true` to `resolve_delegated_handoff_overrides` ([`apps/selt/src/terminal_chooser.rs`](../../apps/selt/src/terminal_chooser.rs)), silently routing interactive `handoff` tabs to `prefs.subagent_model` / `prefs.subagent_effort` when no model is explicitly specified—even though users commonly configure a smaller or cheaper model for background read-only subagents.

### 2.6 Missing built-in/global skill availability across user projects
- `.agents/skills/multi-agent-coordination/SKILL.md` currently lives only inside the `pi-editor` repository.
- `scan_skills` (called from [`crates/selt-agent/src/front_matter.rs`](../../crates/selt-agent/src/front_matter.rs)) only scans `~/.agents/skills` and `<cwd>/.agents/skills`, so in any external project the model has **no** multi-agent coordination skill and relies solely on tool descriptions.

### 2.7 Plan Board lifecycle gaps blocking autonomous DAG execution & `StandBy`
- **No `plan_add` tool action:** Agents must edit `PLAN.md` directly, and `refresh_plan_board()` ([`apps/selt/src/plan_board_panel.rs`](../../apps/selt/src/plan_board_panel.rs)) only auto-reloads from disk when `tasks.is_empty()` or on panel open / project switch ([`session_messaging.rs`](../../apps/selt/src/session_messaging.rs), [`unsaved.rs`](../../apps/selt/src/unsaved.rs)). Editing `PLAN.md` while tasks are already loaded leaves stale in-memory state. `MAX_PLAN_TASKS` is currently capped at `20`.
- **No stable task IDs, dependencies, or atomic next-task claim:** `PlanTask` ([`crates/selt-runtime/src/plan_board.rs`](../../crates/selt-runtime/src/plan_board.rs)) has no `id`, `depends_on`, or `waiters`, and there is no `plan_claim_next` to prevent races when two workers finish simultaneously.
- **No `StandBy` state (and premature note cleanup):** `BoardSessionStatus` only has `Working`, `Done`, `Failed`. When a waiting sub-session ends its turn, `notify_handoff_parent_if_armed` marks it `Done` ([`session_messaging.rs`](../../apps/selt/src/session_messaging.rs)). `maybe_cleanup_finished_project_collaboration` ([`plan_board_panel.rs`](../../apps/selt/src/plan_board_panel.rs)) then deletes agent-authored Plan Board contracts/notes whenever no tab is actively `Working`, has pending inbox items, or has `notify_on_settle` armed—ignoring waiting sessions and open tasks. `can_clear_board_session` can also close waiting tabs via "Clear finished".
- **`blocked` does not release or wake:** `plan_complete(outcome="blocked")` leaves the task `Active` holding `owner_terminal_id` and file claims, with no auto-unblock wakeup when a prerequisite reaches `Done`.
- **Broadcast noise & hop-guard friction:** `board_post(broadcast=true)` notifies all active/related sessions and increments each receiver's `no_progress_hops` (`MAX_NO_PROGRESS_HOPS = 4` in [`crates/selt-shared/src/session_inbox.rs`](../../crates/selt-shared/src/session_inbox.rs)). A waiting worker receiving unrelated contract broadcasts can burn its hop budget or wake unnecessarily.
- **Dual ownership fields & imprecise `notify_on_done`:** UI dispatch tracks `worker_id` while `plan_claim` tracks `owner_terminal_id`. `sessions(action="send", notify_on_done=true)` fires on the recipient's next `AgentSettled`, not on a specific task reaching `Done`.

---

## 3. Intelligent Escalation Model (Levels 0–2)

Keep the default fast and cheap; escalate only when the task shape warrants it.

| Level | When to use | Mechanism |
| --- | --- | --- |
| **0. Direct (default, ~80%)** | 1–3 files, local fixes/refactors, strictly sequential steps (`parallel_width == 1`). | Execute directly in the current session. No Plan Board, no subagents, no `handoff` tabs. |
| **1. Ephemeral `spawn_subagent`** | Parallel read-only exploration/audits, or 2–4 completely isolated file edits needing no sibling coordination. | Silent background `--subagent-task` batch inside the current turn (max 4, depth 1). |
| **2. Plan Board DAG + Live Sub-sessions (`handoff`)** | Multi-layer/multi-domain feature (e.g., backend + frontend + tests/migrations) with `>= 2` genuinely parallelizable branches (`parallel_width >= 2`) and shared contracts, **or** explicit user request. | Populate Plan Board with `id` + `depends_on` + disjoint `paths`; launch only `workers` live sub-sessions running the autonomous worker loop with `StandBy` + hybrid unblock. |

### Deterministic worker sizing
- `workers = min(MAX_LIVE_HANDOFF_WORKERS, parallel_width_of_DAG)`.
- Never spawn multiple workers for a linear chain (`T1 -> T2 -> T3`). If `parallel_width == 1`, execute sequentially in the current session.
- Group trivial subtasks (< 1 small file) instead of giving them dedicated sub-sessions.

### Progressive confirmation rule
- When the user explicitly asks to design, split into the Plan Board, and run in parallel, proceed end-to-end without re-asking.
- When the user gives a broad prompt **without** asking for parallel workers, prefer presenting the short technical design + DAG subtasks (and `parallel_width`) first and confirming before opening multiple tabs.

---

## 4. Canonical Ownership & Data Model Extensions

Extend existing canonical owners rather than creating parallel stores:

| Responsibility | Canonical Owner | Planned Extension |
| --- | --- | --- |
| Inbox event kind & hop-guard rules | `crates/selt-shared/src/session_inbox.rs` | Add `SessionInboxKind::TaskUnblocked`; exempt it from `no_progress_hops` increments in `apply_inbox_batch_hop`. Keep `MAX_NO_PROGRESS_HOPS = 4` for ungrounded peer chatter. |
| Task DAG, `StandBy` status & pure scheduling helpers | `crates/selt-runtime/src/plan_board.rs` | Add `PlanTask.id: Option<String>`, `PlanTask.depends_on: Vec<String>`, `BoardSessionStatus::StandBy`, `BoardSessionEntry.waiting_on_tasks: Vec<String>`. Add `validate_plan_dag`, `compute_dag_parallel_width`, `pick_next_ready_plan_task`, and `blocking_dependencies_for_pending_tasks`. Preserve optional inline `[id:t1] [after:t0]` tokens in `PLAN.md` round-trips. |
| IPC handlers, hybrid unblock & `handoff` guardrails | `apps/selt/src/session_messaging.rs` + `apps/selt/src/cli_bridge.rs` | Add `plan_task_add` (single/batch with DAG validation returning task IDs, `readyCount`, `parallelWidth`), `plan_task_claim_next`, `plan_task_wait`. Auto-emit `TaskUnblocked` inside `handle_cli_plan_task_complete` (`Outcome::Done`). Add targeted `notifyTerminals` on `plan_board_post`. Enforce `handoff` live-child cap (`MAX_LIVE_HANDOFF_WORKERS = 4`), recursion depth cap (`depth = parent + 1`, max 1 unless user-initiated), optional upfront `paths` claim acquisition, and batch sibling roster updates. |
| Cleanup protection & UI status | `apps/selt/src/plan_board_panel.rs` + `apps/selt/src/plan_board_view.rs` | Update `project_has_active_collaboration` so `StandBy` sessions and open owned/waited tasks prevent wiping agent-authored notes. Exclude `StandBy` from `can_clear_board_session`. Render `Stand-by` pill (showing waited task ID) and dependency badges using `SeltPalette` tokens (`docs/reference/UI-DESIGN-SYSTEM.md`) with zero protocol leakage. |
| Tool descriptions, eligibility & bundled skill | `crates/selt-agent/src/` + `.agents/skills/multi-agent-coordination/SKILL.md` | Tighten `spawn_subagent`, `handoff`, and `sessions` descriptions with Level 0–2 criteria. Omit `sessions` (or desktop-IPC-only actions) when `depth >= MAX_SUBAGENT_DEPTH` and `SELT_CLI_SOCK` is absent. Add `plan_add`, `plan_claim_next`, `plan_wait`, and `notify_terminals` on `board_post`. Distinguish subagent vs interactive `handoff` model defaults. Ship a bundled fallback coordination skill (loaded on demand, never injected into Zone 1). |

---

## 5. Hybrid Stand-By & Unblock Protocol (Walkthrough)

1. **Design & populate DAG:** Coordinator finishes the technical design and calls `sessions(action="plan_add", tasks=[...])` with disjoint `paths` and explicit `depends_on` IDs. The host validates the DAG (rejecting cycles or unknown deps) and returns `{ taskIds, readyCount, parallelWidth }`.
2. **Launch proportional pool:** If `parallelWidth >= 2`, the coordinator opens `min(MAX_LIVE_HANDOFF_WORKERS, parallelWidth)` native tabs via `handoff(target="agent", focus=false, ...)` with a concise worker-loop brief and receives their IDs. Host sends a `dispatch-roster` notice to earlier siblings if multiple tabs spawn in one turn.
3. **Claim & execute:** Each worker calls `sessions(action="plan_claim_next")`. The host atomically assigns the first `Pending` task whose `depends_on` are all `Done` and whose `paths` do not conflict with `project_claims`, acquiring the file claims in the same step.
4. **Block cleanly in `StandBy` (0 tokens):** If `plan_claim_next` reports no ready task because remaining tasks depend on in-flight work (e.g., `T3` waits on `T1` owned by `term-2`), Worker B:
   - Calls `sessions(action="plan_wait", task_ids=["T1"])` → host sets Worker B to `BoardSessionStatus::StandBy` waiting on `T1`.
   - Sends a targeted message: `sessions(action="send", terminal_id="term-2", message="Standing by on T3 waiting for T1; please publish the API contract for ...")`.
   - Ends its turn cleanly (idle TUI inbox watcher polls at zero token cost).
5. **Finish & hybrid unblock:** When Worker A finishes `T1`:
   - Publishes the contract via `sessions(action="board_post", topic="contract:...", kind="contract", notify_terminals=[...])`.
   - Calls `sessions(action="plan_complete", task_id="T1", outcome="done")`.
   - Optionally replies directly to Worker B via `sessions(action="send", ...)`.
   - **Deterministic safety net:** Inside `handle_cli_plan_task_complete`, the host finds every `StandBy` session waiting on `T1` and appends a `SessionInboxKind::TaskUnblocked` message (with the task summary and latest contract topic names), exempt from `no_progress_hops`. Even if Worker A forgets to reply, Worker B wakes up.
6. **Drain the board:** Worker B wakes up, reads the contract (`board_read`), calls `plan_claim_next` (claims `T3`), and continues. Worker A calls `plan_claim_next` (claims `T4`) until no `Pending` tasks remain.
7. **Settle & retire:** Once all tasks reach `Done`, workers settle and report back. The coordinator runs final verification and retires finished tabs with `sessions(action="close")`. Agent-authored notes are then safely eligible for automatic cleanup.

---

## 6. Phased Implementation Plan & Acceptance Criteria

### PR 1 — Phase 4A: Smart Invocation & Guardrails
- Tighten tool descriptions in `crates/selt-agent/src/subagents/mod.rs`, `crates/selt-agent/src/tools/handoff.rs`, and `crates/selt-agent/src/tools/sessions.rs` with Level 0–2 criteria and negative rules.
- Hide unavailable `sessions` desktop-IPC actions from `--subagent-task` (`tool_eligibility.rs` / `engine.rs`).
- Add `handoff` live-child cap, recursion depth cap, optional upfront `paths` claim acquisition, and batch sibling roster notice in `apps/selt/src/cli_bridge.rs` and `apps/selt/src/terminal_chooser.rs`.
- Separate or clarify `prefs.subagent_model`/`subagent_effort` vs interactive `handoff` defaults in `terminal_chooser.rs` and `settings_models.rs`.

### PR 2 — Phase 4B: Plan Board DAG & `StandBy` Runtime
- Add `SessionInboxKind::TaskUnblocked` and hop-guard exemption in `crates/selt-shared/src/session_inbox.rs`.
- Extend `PlanTask`, `BoardSessionStatus::StandBy`, DAG validation/width/picker helpers, and `PLAN.md` inline token round-trips in `crates/selt-runtime/src/plan_board.rs`.
- Add `plan_task_add`, `plan_task_claim_next`, `plan_task_wait`, hybrid auto-unblock in `handle_cli_plan_task_complete`, and targeted `notifyTerminals` on `plan_board_post` in `apps/selt/src/session_messaging.rs` and `apps/selt/src/cli_bridge.rs`.
- Extend `sessions` tool in `crates/selt-agent/src/tools/sessions.rs`.
- Update `project_has_active_collaboration`, `can_clear_board_session`, and Plan Board UI pills/badges in `apps/selt/src/plan_board_panel.rs` and `apps/selt/src/plan_board_view.rs`.

### PR 3 — Phase 4C: Coordination Skill & Verification
- Update `.agents/skills/multi-agent-coordination/SKILL.md` with the Level 0–2 escalation ladder and worker-loop protocol, and add a bundled fallback so projects without a local `.agents/skills/` still discover it on demand (never injected into Zone 1).
- Do **not** edit `FROZEN_IDENTITY`, stall detection, or settle logic in the same PR (keep harness isolation per `AGENTS.md`).

### Test Checklist (run in CI or on explicit local build request)
- `selt-shared`: `TaskUnblocked` round-trip and `apply_inbox_batch_hop` exemption.
- `selt-runtime`: DAG cycle rejection, missing dependency rejection, `compute_dag_parallel_width` (linear chain = 1 vs diamond = 2), `pick_next_ready_plan_task`, and `PLAN.md` `[id:...] [after:...]` round-trip preserving plain checklists.
- `selt-agent`: `sessions` omitted/filtered at `depth >= 1` without `SELT_CLI_SOCK`; schema validation for `plan_add`, `plan_claim_next`, `plan_wait`, and `board_post.notify_terminals`.
- `selt`: `handoff` live-child cap, depth cap, upfront `paths` conflict refusal, sibling roster broadcast; `plan_complete` auto-waking a `StandBy` waiter; `maybe_cleanup_finished_project_collaboration` and `can_clear_board_session` preserving `StandBy` tabs and contracts; Rune UI check rendering `Stand-by` pill and dependency badges without protocol leakage.
